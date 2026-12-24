//! Relay-only Iroh transport. Discovery hints are never an identity proof.

mod auth;
mod delegation;
mod pool;
mod rpc;
mod runtime;
mod tickets;

pub(super) use rpc::{RpcStream, MAX_FRAME};
pub(super) use runtime::Runtime;
const STREAMS: u32 = 16;

use std::time::Duration;

use ::iroh::{RelayConfig, RelayMap, RelayMode, RelayUrl};
use tokio::sync::watch;
use tokio::time::timeout;
use ya_core_model::net::local::{IrohRelaySource, IrohRelayStatusResponse};
use ya_utils_networking::resolver;

const SRV_PREFIX: &str = "_iroh_relay._tcp";
const LOOKUP_TIMEOUT: Duration = Duration::from_secs(3);
const REFRESH_INTERVAL: Duration = Duration::from_secs(300);

#[derive(PartialEq, Eq)]
struct RelayPool {
    source: IrohRelaySource,
    map: RelayMap,
}

impl RelayPool {
    fn empty(source: IrohRelaySource) -> Self {
        Self {
            source,
            map: RelayMap::empty(),
        }
    }

    // An explicit operator allowlist replaces DNS and the public fallback.
    // Reject the whole list if any entry is invalid.
    fn custom(raw: &str) -> Option<Self> {
        let map: RelayMap = raw
            .split(',')
            .map(|value| {
                let value = value.trim();
                let authority = value.strip_prefix("https://")?.trim_end_matches('/');
                let url: RelayUrl = value.parse().ok()?;
                if authority.is_empty()
                    || authority.contains(['/', '@', '?', '#', '\\'])
                    || authority.chars().any(char::is_whitespace)
                    || url.host().is_none()
                    || url.port() == Some(0)
                    || url.path() != "/"
                    || url.query().is_some()
                    || url.fragment().is_some()
                {
                    return None;
                }
                Some(RelayConfig::new(url, None))
            })
            .collect::<Option<_>>()?;
        Some(Self {
            source: IrohRelaySource::Custom,
            map,
        })
    }

    fn from_targets(targets: Vec<(String, u16)>) -> Self {
        let map: RelayMap = targets
            .into_iter()
            .filter_map(|(host, port)| relay_url(&host, port))
            // The TCP SRV record advertises HTTPS, not a QUIC discovery service.
            .map(|url| RelayConfig::new(url, None))
            .collect();
        if map.is_empty() {
            Self {
                source: IrohRelaySource::Public,
                map: RelayMode::Default.relay_map(),
            }
        } else {
            Self {
                source: IrohRelaySource::GolemDns,
                map,
            }
        }
    }

    fn update(&mut self, result: std::io::Result<Vec<(String, u16)>>) -> bool {
        let targets = match result {
            Ok(targets) => targets,
            Err(err) => {
                log::warn!("Iroh relay SRV lookup failed: {err}");
                // A failed refresh gives no evidence that the SRV records were removed.
                if self.source != IrohRelaySource::Pending {
                    return false;
                }
                Vec::new()
            }
        };
        let next = Self::from_targets(targets);
        if *self == next {
            return false;
        }
        log::debug!(
            "Iroh relay source {:?}, {} relays",
            next.source,
            next.map.len()
        );
        *self = next;
        true
    }

    fn status(&self) -> IrohRelayStatusResponse {
        let mut relay_urls: Vec<_> = self
            .map
            .urls::<Vec<_>>()
            .into_iter()
            .map(|url| url.to_string())
            .collect();
        relay_urls.sort_unstable();
        IrohRelayStatusResponse {
            relay_source: self.source,
            relay_urls,
        }
    }
}

fn relay_url(host: &str, port: u16) -> Option<RelayUrl> {
    let host = host.strip_suffix('.').unwrap_or(host).to_ascii_lowercase();
    if port == 0
        || !host.ends_with(".golem.network")
        || host.split('.').any(|label| {
            label.is_empty()
                || label.starts_with('-')
                || label.ends_with('-')
                || !label
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
    {
        return None;
    }
    format!("https://{host}:{port}/").parse().ok()
}

#[derive(Clone)]
pub(super) struct RelayDiscovery(watch::Receiver<RelayPool>);

impl RelayDiscovery {
    pub(super) fn start(enabled: bool) -> Self {
        if !enabled {
            return Self(watch::channel(RelayPool::empty(IrohRelaySource::Disabled)).1);
        }

        if let Some(raw) = std::env::var_os("YA_NET_IROH_RELAY_URLS") {
            let pool = raw.to_str().and_then(RelayPool::custom).unwrap_or_else(|| {
                log::warn!("Invalid YA_NET_IROH_RELAY_URLS, disabling Iroh");
                RelayPool::empty(IrohRelaySource::Disabled)
            });
            return Self(watch::channel(pool).1);
        }
        let (tx, rx) = watch::channel(RelayPool::empty(IrohRelaySource::Pending));
        tokio::task::spawn_local(async move {
            loop {
                let result = timeout(
                    LOOKUP_TIMEOUT,
                    resolver::resolve_yagna_srv_targets(SRV_PREFIX),
                )
                .await
                .map_err(std::io::Error::other)
                .and_then(|result| result);
                tx.send_if_modified(|pool| pool.update(result));
                if timeout(REFRESH_INTERVAL, tx.closed()).await.is_ok() {
                    break;
                }
            }
        });
        Self(rx)
    }

    pub(super) fn enabled(&self) -> bool {
        self.0.borrow().source != IrohRelaySource::Disabled
    }

    pub(super) fn status(&self) -> IrohRelayStatusResponse {
        self.0.borrow().status()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Keep the live relay out of the hermetic suite. This probe uses ephemeral
    // Iroh IDs only. It never loads a Golem identity or publishes a ticket.
    #[actix_web::test]
    #[ignore = "requires the Golem development relay and external DNS"]
    async fn dev_relay_round_trip() {
        use ::iroh::{endpoint::presets, Endpoint};

        const ALPN: &[u8] = b"golem/relay-probe/1";
        let targets = timeout(
            LOOKUP_TIMEOUT,
            resolver::resolve_yagna_srv_targets(SRV_PREFIX),
        )
        .await
        .expect("SRV lookup timed out")
        .expect("SRV lookup failed");
        let pool = RelayPool::from_targets(targets);
        assert_eq!(pool.source, IrohRelaySource::GolemDns);
        let expected: RelayUrl = "https://iroh.dev.golem.network/".parse().unwrap();
        assert_eq!(pool.map.len(), 1);
        assert!(pool.map.get(&expected).is_some());
        let builder = || {
            Endpoint::builder(presets::Minimal)
                .relay_mode(RelayMode::Custom(pool.map.clone()))
                .clear_ip_transports()
                .alpns(vec![ALPN.to_vec()])
        };
        timeout(Duration::from_secs(45), async {
            let server = builder().bind().await.unwrap();
            let client = builder().bind().await.unwrap();
            futures::join!(server.online(), client.online());
            for endpoint in [&server, &client] {
                let addr = endpoint.addr();
                assert!(addr.ip_addrs().next().is_none());
                assert!(addr.relay_urls().eq([&expected]));
            }
            let (outbound, inbound) = futures::join!(client.connect(server.addr(), ALPN), async {
                server.accept().await.unwrap().await.unwrap()
            });
            let outbound = outbound.unwrap();
            assert_eq!(outbound.remote_id(), server.id());
            assert_eq!(inbound.remote_id(), client.id());

            // Hold the first reply until the second call has finished.
            let (mut first, mut first_reply) = outbound.open_bi().await.unwrap();
            first.write_all(b"first").await.unwrap();
            first.finish().unwrap();
            let (mut second, mut second_reply) = outbound.open_bi().await.unwrap();
            second.write_all(b"second").await.unwrap();
            second.finish().unwrap();
            let (mut reply1, mut request1) = inbound.accept_bi().await.unwrap();
            let (mut reply2, mut request2) = inbound.accept_bi().await.unwrap();
            assert_eq!(request1.read_to_end(16).await.unwrap(), b"first");
            assert_eq!(request2.read_to_end(16).await.unwrap(), b"second");
            reply2.write_all(b"two").await.unwrap();
            reply2.finish().unwrap();
            assert_eq!(second_reply.read_to_end(16).await.unwrap(), b"two");
            reply1.write_all(b"one").await.unwrap();
            reply1.finish().unwrap();
            assert_eq!(first_reply.read_to_end(16).await.unwrap(), b"one");
            futures::join!(client.close(), server.close());
        })
        .await
        .expect("relay-only QUIC round trip timed out");
    }

    #[test]
    fn custom_relays_are_an_exclusive_https_allowlist() {
        let pool =
            RelayPool::custom("https://relay.example:8443, https://relay.example:8443/").unwrap();
        assert_eq!(pool.source, IrohRelaySource::Custom);
        assert_eq!(pool.status().relay_urls, ["https://relay.example:8443/"]);
        for entry in [
            "",
            "http://host",
            "https://host:0",
            "https://a@host",
            "https://host/path",
            "https://host/?key",
            "https://host/#x",
            "https://host/../",
        ] {
            assert!(RelayPool::custom(&format!("https://valid.example,{entry}")).is_none());
        }
    }

    #[test]
    fn disabled_discovery_does_not_require_a_runtime() {
        let status = RelayDiscovery::start(false).status();
        assert_eq!(status.relay_source, IrohRelaySource::Disabled);
        assert!(status.relay_urls.is_empty());
    }

    #[test]
    fn refresh_distinguishes_record_removal_from_transient_errors() {
        let mut pool = RelayPool::empty(IrohRelaySource::Pending);
        let timeout = || Err(std::io::ErrorKind::TimedOut.into());
        let golem = || Ok(vec![("iroh.dev.golem.network.".to_owned(), 443)]);
        assert!(pool.update(timeout()));
        assert_eq!(pool.source, IrohRelaySource::Public);
        assert!(pool.update(golem()));
        assert!(!pool.update(golem()));
        assert!(!pool.update(timeout()));
        assert_eq!(pool.source, IrohRelaySource::GolemDns);
        assert!(pool.update(Ok(Vec::new())));
        assert_eq!(pool.source, IrohRelaySource::Public);
    }

    #[test]
    fn golem_srv_selects_only_the_advertised_https_relay() {
        let pool = RelayPool::from_targets(vec![("iroh.dev.golem.network.".into(), 443)]);
        assert_eq!(pool.source, IrohRelaySource::GolemDns);
        assert_eq!(
            pool.status().relay_urls,
            ["https://iroh.dev.golem.network/"]
        );
        let url: RelayUrl = "https://iroh.dev.golem.network/".parse().unwrap();
        assert!(pool.map.get(&url).unwrap().quic.is_none());
        assert_eq!(
            serde_json::to_value(pool.status()).unwrap(),
            serde_json::json!({
                "relaySource": "golem-dns",
                "relayUrls": ["https://iroh.dev.golem.network/"]
            })
        );
    }

    #[test]
    fn relay_map_deduplicates_names_and_preserves_distinct_ports() {
        let pool = RelayPool::from_targets(vec![
            ("iroh1.golem.network.".into(), 443),
            ("IROH1.GOLEM.NETWORK".into(), 443),
            ("iroh2.golem.network.".into(), 8443),
            ("ignored.example.".into(), 443),
        ]);
        assert_eq!(
            pool.status().relay_urls,
            [
                "https://iroh1.golem.network/",
                "https://iroh2.golem.network:8443/"
            ]
        );
    }

    #[test]
    fn missing_or_unusable_targets_use_iroh_production_defaults() {
        let invalid = vec![
            (".".into(), 443),
            ("localhost.".into(), 443),
            ("127.0.0.1".into(), 443),
            ("invalid.golem.network.".into(), 0),
            ("iroh.golem.network.example.".into(), 443),
            ("bad/path.golem.network.".into(), 443),
        ];
        for targets in [vec![], invalid] {
            let pool = RelayPool::from_targets(targets);
            assert_eq!(pool.source, IrohRelaySource::Public);
            assert!(!pool.map.is_empty());
            assert_eq!(pool.map, ::iroh::defaults::prod::default_relay_map());
        }
    }
}
