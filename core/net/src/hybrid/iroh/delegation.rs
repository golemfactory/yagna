//! Golem keys authorize a single Iroh endpoint. TLS proves possession of its secret.
use std::cell::RefCell;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::convert::TryInto;
use std::rc::Rc;

use ::iroh::EndpointId;
use anyhow::{ensure, Result};
use ethsign::Signature;
use sha2::{Digest, Sha256};
use ya_core_model::NodeId;
use ya_relay_client::crypto::CryptoProvider;

const DOMAIN: &[u8] = b"golem/iroh/gsb/delegation/v1\0";
const DAY: u64 = 24 * 60 * 60 * 1000;
const SKEW: u64 = 60 * 1000;
const SIGNATURE: usize = 65;
const ENTRY: usize = 20 + SIGNATURE;
const MAX_IDS: usize = 262_144;
pub(super) const MAX_PARTY: usize = 128;
pub(super) const MAX_PROOFS: usize = 8 + MAX_PARTY * ENTRY;

pub(super) fn now() -> u64 {
    chrono::Utc::now().timestamp_millis().max(0) as u64
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Stamp {
    pub default: NodeId,
    pub endpoint: EndpointId,
    pub issued: u64,
}

impl Stamp {
    pub fn valid(self, at: u64) -> bool {
        self.issued <= at.saturating_add(SKEW) && at.saturating_sub(self.issued) < 2 * DAY
    }

    fn digest(self, signer: NodeId) -> [u8; 32] {
        Sha256::new()
            .chain_update(DOMAIN)
            .chain_update(self.endpoint.as_bytes())
            .chain_update(self.default.into_array())
            .chain_update(signer.into_array())
            .chain_update(self.issued.to_be_bytes())
            .finalize()
            .into()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Party {
    pub stamp: Stamp,
    pub ids: Vec<NodeId>,
}

impl Party {
    // The first signature always belongs to the default ID. Reject a whole
    // batch if even one additional identity has no valid proof.
    pub fn verify(endpoint: EndpointId, bytes: &[u8], at: u64) -> Result<Self> {
        ensure!(
            (8 + ENTRY..=MAX_PROOFS).contains(&bytes.len()),
            "invalid delegation size"
        );
        let stamp = Stamp {
            default: NodeId::from(&bytes[8..28]),
            endpoint,
            issued: u64::from_be_bytes(bytes[..8].try_into()?),
        };
        ensure!(stamp.valid(at), "invalid delegation time");
        let entries = bytes[8..].chunks_exact(ENTRY);
        ensure!(entries.remainder().is_empty(), "partial delegation");
        let mut ids = Vec::with_capacity(entries.len());
        let mut seen = HashSet::new();
        for entry in entries {
            let id = NodeId::from(&entry[..20]);
            ensure!(seen.insert(id), "duplicate identity");
            let sig = Signature {
                v: entry[20],
                r: entry[21..53].try_into()?,
                s: entry[53..].try_into()?,
            };
            let key = sig
                .recover(&stamp.digest(id))
                .map_err(|_| anyhow::anyhow!("bad delegation"))?;
            ensure!(*key.address() == id.into_array(), "unexpected signer");
            ids.push(id);
        }
        Ok(Self { stamp, ids })
    }

    pub fn verify_default(endpoint: EndpointId, bytes: &[u8], at: u64) -> Result<Self> {
        ensure!(bytes.len() == 8 + ENTRY, "invalid default delegation");
        Self::verify(endpoint, bytes, at)
    }
}

/// One immutable set per identity generation. Only the supervisor can sign.
pub(super) struct Local {
    pub party: Party,
    signatures: HashMap<NodeId, [u8; SIGNATURE]>,
}

impl Local {
    pub async fn issue(
        crypto: &impl CryptoProvider,
        endpoint: EndpointId,
        ids: &[NodeId],
        issued: u64,
    ) -> Result<Self> {
        let default = crypto.default_id().await?;
        ensure!(ids.contains(&default), "default locked");
        let stamp = Stamp {
            default,
            endpoint,
            issued,
        };
        let mut ids = ids.to_vec();
        ids.sort_unstable_by_key(|id| (*id != default, id.into_array()));
        ids.dedup();
        ensure!(ids.len() <= MAX_PARTY, "too many identities");
        let mut signatures = HashMap::new();
        for &id in &ids {
            let sig = crypto.get(id).await?.sign(&stamp.digest(id)).await?;
            let mut proof = [0; SIGNATURE];
            proof[0] = sig.v;
            proof[1..33].copy_from_slice(&sig.r);
            proof[33..].copy_from_slice(&sig.s);
            signatures.insert(id, proof);
        }
        Ok(Self {
            party: Party { stamp, ids },
            signatures,
        })
    }

    pub fn renew(&self, at: u64) -> bool {
        at.saturating_sub(self.party.stamp.issued) >= DAY
    }

    pub fn publication(&self) -> Vec<u8> {
        let stamp = self.party.stamp;
        let mut bytes = stamp.issued.to_be_bytes().to_vec();
        bytes.extend_from_slice(&stamp.default.into_array());
        bytes.extend_from_slice(&self.signatures[&stamp.default]);
        bytes
    }

    pub fn target_proof(&self, target: NodeId) -> Result<Vec<u8>> {
        ensure!(target != self.party.stamp.default, "expected alias");
        let signature = self
            .signatures
            .get(&target)
            .ok_or_else(|| anyhow::anyhow!("unknown alias"))?;
        let mut out = self.publication();
        out.extend_from_slice(&target.into_array());
        out.extend_from_slice(signature);
        Ok(out)
    }

    // Repeat the default proof so that each batch is independently verifiable.
    pub fn proofs(&self, known: &[NodeId]) -> Vec<u8> {
        let mut out = self.publication();
        for id in self
            .party
            .ids
            .iter()
            .skip(1)
            .filter(|id| !known.contains(id))
        {
            out.extend_from_slice(&id.into_array());
            out.extend_from_slice(&self.signatures[id]);
        }
        out
    }
}

struct Binding {
    stamp: Stamp,
    touched: u64,
    pins: usize,
}

#[derive(Default)]
struct Records {
    latest: HashMap<NodeId, Binding>,
    endpoints: HashMap<EndpointId, Party>,
    inactive: BTreeSet<(u64, [u8; 20])>,
    sequence: u64,
}

impl Records {
    // Use insertion order even when a whole batch is processed in one clock tick.
    fn next_touch(&mut self) -> u64 {
        self.sequence += 1;
        self.sequence
    }

    fn stamp(&self, id: NodeId) -> Option<Stamp> {
        self.latest.get(&id).map(|b| b.stamp)
    }

    fn remove(&mut self, id: NodeId) {
        if let Some(binding) = self.latest.remove(&id) {
            self.inactive.remove(&(binding.touched, id.into_array()));
            if binding.stamp.default == id {
                self.endpoints.remove(&binding.stamp.endpoint);
            }
        }
    }

    // Only inactive bindings count against the history limit. Active ones
    // are bounded separately by the session and identity limits.
    fn trim(&mut self, limit: usize) {
        while self.inactive.len() > limit {
            let (_, id) = *self.inactive.first().unwrap();
            self.remove(NodeId::from(id));
        }
    }
}

/// Independent of the short-lived address cache. A disconnect cannot undo a rotation.
#[derive(Clone, Default)]
pub(super) struct History(Rc<RefCell<Records>>);

impl History {
    pub fn known(&self, stamp: Stamp, id: NodeId, at: u64) -> bool {
        let entries = self.0.borrow();
        stamp.valid(at)
            && entries.stamp(stamp.default) == Some(stamp)
            && entries.stamp(id) == Some(stamp)
    }

    pub fn current(&self, endpoint: EndpointId, at: u64) -> Option<Party> {
        let mut party = self.0.borrow().endpoints.get(&endpoint)?.clone();
        let stamp = party.stamp;
        party.ids.retain(|id| self.known(stamp, *id, at));
        (!party.ids.is_empty()).then_some(party)
    }

    // Check an entire verified batch before changing either index.
    pub fn remember(&self, mut party: Party, at: u64) -> Result<Party> {
        let stamp = party.stamp;
        ensure!(stamp.valid(at), "invalid delegation time");
        let mut records = self.0.borrow_mut();
        for &id in &party.ids {
            if let Some(old) = records.stamp(id) {
                ensure!(
                    stamp == old || stamp.issued > old.issued,
                    "stale or conflicting delegation"
                );
            }
        }
        if let Some(old) = records.endpoints.get(&stamp.endpoint) {
            ensure!(
                old.stamp.default == stamp.default,
                "unexpected default identity"
            );
            if old.stamp == stamp {
                for &id in &old.ids {
                    if records.stamp(id) == Some(stamp) && !party.ids.contains(&id) {
                        party.ids.push(id);
                    }
                }
            }
        }
        ensure!(party.ids.len() <= MAX_PARTY, "too many identities");
        for &id in &party.ids {
            let touched = records.next_touch();
            let mut pins = 0;
            if let Some(old) = records.latest.remove(&id) {
                records.inactive.remove(&(old.touched, id.into_array()));
                if old.stamp.default == id && old.stamp.endpoint != stamp.endpoint {
                    records.endpoints.remove(&old.stamp.endpoint);
                }
                pins = old.pins;
            }
            records.latest.insert(
                id,
                Binding {
                    stamp,
                    touched,
                    pins,
                },
            );
            if pins == 0 {
                records.inactive.insert((touched, id.into_array()));
            }
        }
        records.endpoints.insert(stamp.endpoint, party.clone());
        records.trim(MAX_IDS);
        Ok(party)
    }

    pub fn pin(&self, party: &Party) -> Result<()> {
        let mut records = self.0.borrow_mut();
        ensure!(
            party
                .ids
                .iter()
                .all(|id| records.stamp(*id) == Some(party.stamp)),
            "delegation changed"
        );
        for &id in &party.ids {
            let entry = records.latest.get_mut(&id).unwrap();
            entry.pins += 1;
            let touched = entry.touched;
            records.inactive.remove(&(touched, id.into_array()));
        }
        Ok(())
    }

    pub fn unpin(&self, party: &Party) {
        let mut records = self.0.borrow_mut();
        for &id in &party.ids {
            let touched = records.next_touch();
            let entry = records.latest.get_mut(&id).unwrap();
            entry.pins -= 1;
            if entry.pins == 0 {
                entry.touched = touched;
                records.inactive.insert((touched, id.into_array()));
            }
        }
        records.trim(MAX_IDS);
    }

    pub fn expire(&self, at: u64) {
        let mut records = self.0.borrow_mut();
        let stale: Vec<_> = records
            .latest
            .iter()
            .filter(|(_, b)| b.pins == 0 && at.saturating_sub(b.stamp.issued) >= 2 * DAY)
            .map(|(&id, _)| id)
            .collect();
        for id in stale {
            records.remove(id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ya_relay_client::crypto::FallbackCryptoProvider;

    fn endpoint(seed: u8) -> EndpointId {
        ::iroh::SecretKey::from_bytes(&[seed; 32]).public()
    }

    #[actix_web::test]
    async fn every_alias_needs_its_own_signature_for_this_endpoint_and_time() {
        let mut provider = FallbackCryptoProvider::default();
        let key = ethsign::SecretKey::from_raw(&[1; 32]).unwrap();
        let alias = NodeId::from(*key.public().address());
        provider.add(key);
        let default = provider.default_node_id();
        let at = 3 * DAY;
        let local = Local::issue(&provider, endpoint(1), &[alias, default, alias], at)
            .await
            .unwrap();
        drop(provider);
        let published = local.publication();
        assert_eq!(
            Party::verify_default(endpoint(1), &published, at)
                .unwrap()
                .ids,
            vec![default]
        );
        assert!(!local.renew(at + DAY - 1));
        assert!(local.renew(at + DAY));
        let proofs = local.proofs(&[]);
        assert_eq!(published, local.proofs(&[alias]));
        assert_eq!(
            Party::verify(endpoint(1), &proofs, at + 2 * DAY - 1).unwrap(),
            local.party
        );
        assert!(Party::verify(endpoint(1), &proofs, at + 2 * DAY).is_err());
        assert!(Party::verify(endpoint(1), &proofs, at - SKEW - 1).is_err());
        assert!(Party::verify(endpoint(2), &proofs, at).is_err());
        assert!(Party::verify(endpoint(1), &proofs[..proofs.len() - 1], at).is_err());
        assert!(Party::verify_default(endpoint(1), &proofs, at).is_err());
        let mut forged = proofs.clone();
        let victim = FallbackCryptoProvider::default().default_node_id();
        forged[8 + ENTRY..28 + ENTRY].copy_from_slice(&victim.into_array());
        assert!(Party::verify(endpoint(1), &forged, at).is_err());
        forged[28 + ENTRY..].copy_from_slice(&published[28..]);
        assert!(Party::verify(endpoint(1), &forged, at).is_err());
        let mut changed = proofs.clone();
        changed[7] ^= 1;
        assert!(Party::verify(endpoint(1), &changed, at).is_err());
        let mut duplicated = proofs.clone();
        duplicated.extend_from_slice(&proofs[8 + ENTRY..]);
        assert!(Party::verify(endpoint(1), &duplicated, at).is_err());
    }

    #[test]
    fn history_pressure_preserves_pinned_sessions_and_accepts_new_peers() {
        let cache = History::default();
        let make = |n| {
            let default = NodeId::from([n; 20]);
            Party {
                stamp: Stamp {
                    default,
                    endpoint: endpoint(n),
                    issued: DAY,
                },
                ids: vec![default],
            }
        };
        let live = cache.remember(make(1), DAY).unwrap();
        cache.pin(&live).unwrap();
        for n in 2..12 {
            cache.remember(make(n), DAY).unwrap();
            cache.0.borrow_mut().trim(2);
        }
        assert_eq!(cache.0.borrow().latest.len(), 3);
        assert!(cache.current(endpoint(2), DAY).is_none());
        assert!(cache.current(endpoint(11), DAY).is_some());
        assert!(cache.current(endpoint(1), DAY).is_some());
        cache.unpin(&live);
        cache.expire(3 * DAY);
        assert!(cache.0.borrow().inactive.is_empty());
        assert!(cache.0.borrow().endpoints.is_empty());
    }

    #[test]
    fn eviction_preserves_new_proofs_even_when_ids_sort_first() {
        let cache = History::default();
        let make = |n| {
            let default = NodeId::from([n; 20]);
            Party {
                stamp: Stamp {
                    default,
                    endpoint: endpoint(n),
                    issued: DAY,
                },
                ids: vec![default, NodeId::from([n - 1; 20])],
            }
        };
        let old = cache.remember(make(9), DAY).unwrap();
        cache.pin(&old).unwrap();
        cache.unpin(&old);
        let fresh = cache.remember(make(2), DAY).unwrap();
        {
            let mut records = cache.0.borrow_mut();
            // The default and alias of a single batch also have a strict order.
            assert!(records.latest[&fresh.ids[0]].touched < records.latest[&fresh.ids[1]].touched);
            records.trim(2);
            assert_eq!(records.endpoints.len(), 1);
            assert!(!records.endpoints.contains_key(&old.stamp.endpoint));
        }
        cache.pin(&fresh).unwrap();
        assert_eq!(
            cache.current(fresh.stamp.endpoint, DAY),
            Some(fresh.clone())
        );
        cache.unpin(&fresh);
    }

    #[test]
    fn only_a_newer_delegation_can_replace_a_key() {
        let cache = History::default();
        let default = NodeId::from([1; 20]);
        let alias = NodeId::from([2; 20]);
        let first = Stamp {
            default,
            endpoint: endpoint(1),
            issued: DAY,
        };
        let next = Stamp {
            endpoint: endpoint(2),
            issued: DAY + 1,
            ..first
        };
        let full = |stamp| Party {
            stamp,
            ids: vec![default, alias],
        };
        cache.remember(full(first), DAY).unwrap();
        assert!(cache.known(first, alias, DAY));
        assert!(cache
            .remember(
                full(Stamp {
                    issued: DAY,
                    ..next
                }),
                DAY
            )
            .is_err());
        cache
            .remember(
                Party {
                    stamp: next,
                    ids: vec![default],
                },
                DAY,
            )
            .unwrap();
        assert!(!cache.known(first, alias, DAY));
        assert!(cache.current(first.endpoint, DAY).is_none());
        assert!(!cache.known(next, alias, DAY));
        assert!(cache.remember(full(first), DAY).is_err());
        cache.remember(full(next), DAY).unwrap();
        let other = Stamp {
            default: NodeId::from([3; 20]),
            ..first
        };
        assert!(cache
            .remember(
                Party {
                    stamp: other,
                    ids: vec![other.default, alias]
                },
                DAY
            )
            .is_err());
        assert!(!cache.known(other, other.default, DAY));
        cache.expire(next.issued + 2 * DAY);
        assert!(cache.current(next.endpoint, next.issued).is_none());
    }
}
