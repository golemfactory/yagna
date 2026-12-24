use std::cell::RefCell;
use std::collections::HashMap;
use std::convert::TryFrom;
use std::rc::Rc;
use std::time::{Duration, Instant};

use ::iroh::{EndpointAddr, RelayMap};
use iroh_tickets::{endpoint::EndpointTicket, Ticket};
use tokio::sync::Mutex;
use tokio::time::timeout;
use ya_core_model::{net::local::PeerTicket, NodeId};
use ya_relay_client::{
    model::{AlternativeAddress, IROH_TICKET_V1, MAX_ADDRESS_BYTES},
    Client,
};
use ya_relay_core::server_session::NodeInfo;

use super::{
    delegation::{now, History, Party, Stamp},
    RelayDiscovery, LOOKUP_TIMEOUT,
};

const DELEGATION: &str = "iroh-delegation.v1";

// Only the endpoint supervisor updates the local list. Publish and withdraw
// both entries in the same signed revision, preserving other transports.
pub(super) fn update(
    mut entries: Vec<AlternativeAddress>,
    publication: Option<(Vec<u8>, Vec<u8>)>,
) -> Vec<AlternativeAddress> {
    entries.retain(|a| a.network != IROH_TICKET_V1 && a.network != DELEGATION);
    if let Some((ticket, delegation)) = publication {
        for (network, address) in [(IROH_TICKET_V1, ticket), (DELEGATION, delegation)] {
            entries.push(AlternativeAddress {
                network: network.into(),
                address,
            });
        }
    }
    entries
}

// A remote ticket may never introduce a relay or IP path to the endpoint.
pub(super) fn approved(addr: &EndpointAddr, map: &RelayMap) -> Option<EndpointAddr> {
    let url = addr.relay_urls().find(|url| map.get(url).is_some())?;
    Some(EndpointAddr::new(addr.id).with_relay_url(url.clone()))
}

pub(super) fn publication(addr: &EndpointAddr, map: &RelayMap) -> Option<Vec<u8>> {
    let ticket = EndpointTicket::new(approved(addr, map)?).encode_bytes();
    (ticket.len() <= MAX_ADDRESS_BYTES).then_some(ticket)
}

fn decode(bytes: &[u8], map: &RelayMap) -> Option<EndpointAddr> {
    if bytes.is_empty() || bytes.len() > MAX_ADDRESS_BYTES {
        return None;
    }
    let ticket = EndpointTicket::decode_bytes(bytes).ok()?;
    if ticket.encode_bytes() != bytes {
        return None;
    }
    approved(ticket.endpoint_addr(), map)
}

pub(super) type Hint = Result<(EndpointAddr, Stamp), &'static str>;

// The client verifies the signed list for the requested ID, but returns only
// the entries. For an alias, additionally require both identities to prove
// possession of the same relay session key. Never trust raw node metadata.
fn verify_alias(
    mut node: ya_relay_client::model::Node,
    owner: NodeId,
    peer: NodeId,
) -> Result<(), &'static str> {
    if node.identities.len() > super::delegation::MAX_PARTY {
        return Err("rejected");
    }
    node.endpoints.clear();
    let info = NodeInfo::try_from(node).map_err(|_| "rejected")?;
    if info.identities.first().map(|id| id.node_id) != Some(owner)
        || !info.authenticated_identities.contains(&owner)
        || !info.authenticated_identities.contains(&peer)
    {
        return Err("rejected");
    }
    Ok(())
}

async fn lookup_node(
    client: &Client,
    relays: &RelayDiscovery,
    peer: NodeId,
    history: &History,
) -> Hint {
    let entries = client
        .find_alternative_addresses(peer)
        .await
        .map_err(|_| "unavailable")?;
    let (addr, proof) = published(&entries, &relays.0.borrow().map)?;
    let owner = proof.stamp.default;
    if owner != peer && !history.known(proof.stamp, peer, now()) {
        let node = client.find_node(peer).await.map_err(|_| "unavailable")?;
        verify_alias(node, owner, peer)?;
    }
    let stamp = history
        .remember(proof, now())
        .map_err(|_| "rejected")?
        .stamp;
    Ok((addr, stamp))
}

fn published(
    entries: &[AlternativeAddress],
    map: &RelayMap,
) -> Result<(EndpointAddr, Party), &'static str> {
    let get = |network: &str| {
        let mut values = entries.iter().filter(|e| e.network == network);
        let value = values.next().ok_or("absent")?;
        if values.next().is_some() {
            return Err("rejected");
        }
        Ok(value.address.as_slice())
    };
    let addr = decode(get(IROH_TICKET_V1)?, map).ok_or("rejected")?;
    let at = now();
    let delegation = Party::verify_default(addr.id, get(DELEGATION).map_err(|_| "rejected")?, at)
        .map_err(|_| "rejected")?;
    Ok((addr, delegation))
}

pub(super) fn describe(hint: Hint) -> PeerTicket {
    match hint {
        Ok((addr, _)) => PeerTicket {
            status: "usable".into(),
            endpoint_id: Some(addr.id.to_string()),
            relay_urls: addr.relay_urls().map(ToString::to_string).collect(),
        },
        Err(error) => PeerTicket {
            status: error.into(),
            endpoint_id: None,
            relay_urls: vec![],
        },
    }
}

#[derive(Default)]
struct Entry {
    cached: Option<(Instant, Hint)>,
    failures: u32,
}

pub(super) struct Cache {
    pub limit: usize,
    entries: RefCell<HashMap<NodeId, Rc<Mutex<Entry>>>>,
    pub history: History,
}

impl Cache {
    pub fn new(outbound: usize) -> Self {
        Self {
            limit: outbound.max(1024),
            entries: Default::default(),
            history: Default::default(),
        }
    }

    pub fn clear(&self) {
        self.entries.borrow_mut().clear();
    }
    pub fn forget(&self, peer: NodeId) {
        self.entries.borrow_mut().remove(&peer);
    }

    // Hold the per-identity lock through the bounded relay query, never a RefCell borrow.
    pub async fn lookup(&self, client: &Client, relays: &RelayDiscovery, peer: NodeId) -> Hint {
        let slot = {
            let mut entries = self.entries.borrow_mut();
            if entries.len() >= self.limit && !entries.contains_key(&peer) {
                let key = entries
                    .iter()
                    .filter(|(_, slot)| Rc::strong_count(slot) == 1)
                    .min_by_key(|(_, slot)| {
                        slot.try_lock()
                            .ok()
                            .and_then(|v| v.cached.as_ref().map(|(expiry, _)| *expiry))
                    })
                    .map(|(id, _)| *id)
                    .ok_or("unavailable")?;
                entries.remove(&key);
            }
            entries.entry(peer).or_default().clone()
        };
        let mut entry = slot.lock().await;
        if let Some((until, hint)) = &entry.cached {
            let current = match hint {
                Ok((_, stamp)) => self.history.known(*stamp, stamp.default, now()),
                Err(_) => true,
            };
            if *until > Instant::now() && current {
                metrics::counter!("net.iroh.cache_hit", 1);
                return hint.clone();
            }
        }
        let hint = timeout(
            LOOKUP_TIMEOUT,
            lookup_node(client, relays, peer, &self.history),
        )
        .await
        .unwrap_or(Err("unavailable"));
        let ttl = match &hint {
            Ok(_) => {
                entry.failures = 0;
                30
            }
            Err("absent") => {
                entry.failures = 0;
                5
            }
            Err(_) => {
                entry.failures = (entry.failures + 1).min(5);
                1 << entry.failures
            }
        };
        entry.cached = Some((Instant::now() + Duration::from_secs(ttl), hint.clone()));
        hint
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hybrid::iroh::RelayPool;
    #[actix_web::test]
    async fn copied_delegation_cannot_redirect_a_lookup_to_another_owner() {
        use ya_relay_core::{
            challenge,
            crypto::{FallbackCrypto, SessionCrypto},
            identity::Identity,
            key::generate,
        };
        let signer = generate();
        let owner = Identity::from(signer.public());
        let signer2 = generate();
        let alias = Identity::from(signer2.public());
        let key = SessionCrypto::generate().unwrap().pub_key();
        let proofs = challenge::solve::<challenge::ChallengeDigest, _>(
            vec![0; 16],
            0,
            vec![FallbackCrypto::from(signer), FallbackCrypto::from(signer2)],
            key,
        )
        .await
        .unwrap();
        let mut node = ya_relay_client::model::Node {
            identities: vec![(&owner).into(), (&alias).into()],
            session_pub_key: proofs.session_pub_key,
            session_key_proofs: proofs.session_sign,
            ..Default::default()
        };
        let other_owner = Identity::from(generate().public()).node_id;
        assert!(verify_alias(node.clone(), owner.node_id, alias.node_id).is_ok());
        assert_eq!(
            verify_alias(node.clone(), other_owner, owner.node_id),
            Err("rejected")
        );
        assert_eq!(
            verify_alias(node.clone(), other_owner, alias.node_id),
            Err("rejected")
        );
        node.session_key_proofs[1].clear();
        assert_eq!(
            verify_alias(node, owner.node_id, alias.node_id),
            Err("rejected")
        );
    }

    #[actix_web::test]
    async fn relay_record_preserves_other_transports_and_rejects_stale_keys() {
        use super::super::delegation::Local;
        use ya_relay_client::crypto::FallbackCryptoProvider;
        let map = RelayPool::from_targets(vec![("iroh.dev.golem.network.".into(), 443)]).map;
        let history = History::default();
        let other = vec![AlternativeAddress {
            network: "other".into(),
            address: vec![1],
        }];
        let signer = FallbackCryptoProvider::default();
        let id = signer.default_node_id();
        let at = now();
        let mut entries = other.clone();
        let mut old = Vec::new();
        for seed in 1..=2 {
            let ep = ::iroh::SecretKey::from_bytes(&[seed; 32]).public();
            let addr = EndpointAddr::new(ep)
                .with_relay_url("https://iroh.dev.golem.network/".parse().unwrap());
            let local = Local::issue(&signer, ep, &[id], at - 2 + u64::from(seed))
                .await
                .unwrap();
            let ticket = publication(&addr, &map).unwrap();
            entries = update(entries, Some((ticket, local.publication())));
            assert_eq!(entries.len(), 3);
            let (decoded, proof) = published(&entries, &map).unwrap();
            assert_eq!(decoded, addr);
            assert_eq!(
                history.remember(proof, now()).unwrap().stamp,
                local.party.stamp
            );
            if seed == 1 {
                old = entries.clone();
            }
        }
        let (_, stale) = published(&old, &map).unwrap();
        assert!(history.remember(stale, now()).is_err());
        assert!(published(&entries[..2], &map).is_err());
        entries[2].address = old[2].address.clone();
        assert!(published(&entries, &map).is_err());
        assert_eq!(update(entries, None), other);
    }

    #[test]
    fn only_a_canonical_ticket_with_a_selected_path_can_be_used() {
        let map = RelayPool::from_targets(vec![("iroh.dev.golem.network.".into(), 443)]).map;
        let id = ::iroh::SecretKey::from_bytes(&[3; 32]).public();
        let private = EndpointAddr::new(id).with_ip_addr("127.0.0.1:8080".parse().unwrap());
        assert!(publication(&private, &map).is_none());
        let malicious =
            private.with_relay_url("https://iroh.dev.golem.network:8443".parse().unwrap());
        assert!(decode(&EndpointTicket::new(malicious.clone()).encode_bytes(), &map).is_none());
        let addr = malicious.with_relay_url("https://iroh.dev.golem.network/".parse().unwrap());
        let mut bytes = publication(&addr, &map).unwrap();
        let decoded = decode(&bytes, &map).unwrap();
        assert_eq!(decoded.id, id);
        assert_eq!(decoded.addrs.len(), 1);
        assert_eq!(
            decode(&EndpointTicket::new(addr).encode_bytes(), &map),
            Some(decoded)
        );
        bytes.push(0);
        assert!(decode(&bytes, &map).is_none());
        assert!(decode(&[0; MAX_ADDRESS_BYTES + 1], &map).is_none());
        assert!(decode(&[99], &map).is_none());
    }
}
