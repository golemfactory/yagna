use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::time::{Duration, Instant};

use ::iroh::{EndpointAddr, RelayMap};
use iroh_tickets::{endpoint::EndpointTicket, Ticket};
use tokio::sync::Mutex;
use tokio::time::timeout;
use ya_core_model::{net::local::PeerTicket, NodeId};
use ya_relay_client::{
    model::{IROH_TICKET_V1, MAX_ADDRESS_BYTES},
    Client,
};

use super::{RelayDiscovery, LOOKUP_TIMEOUT};

const MAX_LOOKUPS: usize = 256;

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

pub(super) type Hint = Result<EndpointAddr, &'static str>;

pub(super) fn describe(hint: Hint) -> PeerTicket {
    match hint {
        Ok(addr) => PeerTicket {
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

#[derive(Default)]
pub(super) struct Cache(RefCell<HashMap<NodeId, Rc<Mutex<Entry>>>>);

impl Cache {
    pub fn clear(&self) {
        self.0.borrow_mut().clear();
    }
    pub fn forget(&self, peer: NodeId) {
        self.0.borrow_mut().remove(&peer);
    }

    // Hold the per-identity lock through the bounded relay query, never a RefCell borrow.
    pub async fn lookup(&self, client: &Client, relays: &RelayDiscovery, peer: NodeId) -> Hint {
        let slot = {
            let mut entries = self.0.borrow_mut();
            if entries.len() >= MAX_LOOKUPS && !entries.contains_key(&peer) {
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
            if *until > Instant::now() {
                metrics::counter!("net.iroh.cache_hit", 1);
                return hint.clone();
            }
        }
        let hint = match timeout(
            LOOKUP_TIMEOUT,
            client.find_alternative_address(peer, IROH_TICKET_V1),
        )
        .await
        {
            Ok(Ok(Some(bytes))) => decode(&bytes, &relays.0.borrow().map).ok_or("rejected"),
            Ok(Ok(None)) => Err("absent"),
            _ => Err("unavailable"),
        };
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
