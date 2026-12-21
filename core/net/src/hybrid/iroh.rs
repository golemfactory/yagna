//! Select Iroh relays independently of the UDP ya-relay server.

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

pub(super) struct RelayDiscovery(watch::Receiver<RelayPool>);

impl RelayDiscovery {
    pub(super) fn start(enabled: bool) -> Self {
        if !enabled {
            return Self(watch::channel(RelayPool::empty(IrohRelaySource::Disabled)).1);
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

    pub(super) fn status(&self) -> IrohRelayStatusResponse {
        self.0.borrow().status()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
