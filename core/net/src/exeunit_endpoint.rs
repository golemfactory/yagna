//! ExeUnits' own endpoints, in both roles.
//!
//! * Provider: what the ExeUnits ask before they start an endpoint of
//!   their own (`GetDataChannelConfig`): whether to, and which relays it
//!   uses.
//! * Requestor: a `Create` answer says the ExeUnit runs an endpoint of its
//!   own; the activity service has the link connected
//!   (`ConnectExeUnitLink`, see [`requestor`]). The allowlisted calls of
//!   that activity (`Exec` and the batch result calls) then go straight to
//!   the ExeUnit, on an iroh endpoint of this process. Every other call,
//!   and every call of an activity without a link, goes through this net
//!   as before.
//!
//! The endpoints are plain iroh endpoints apart from this net; their relays
//! are iroh relays, not the ya-relay server of this net
//! (`YA_NET_RELAY_HOST`). Without a relay they use direct paths only: a
//! requestor reaches an ExeUnit when it can reach one of its addresses, and
//! otherwise sends its calls through this net, as before. With public
//! addresses only (`YA_EXEUNIT_ENDPOINT_ADDRESSES`, the default) and no
//! relay, an ExeUnit behind a NAT has no address to list and registers no
//! endpoint.
//!
//! The settings are read once, when the net starts, and are the same for
//! both roles; an invalid one turns ExeUnit endpoints off (with a warning)
//! and never stops yagna.

use std::path::PathBuf;

use structopt::StructOpt;
use strum::{EnumString, IntoStaticStr};

use ya_core_model::net;
use ya_core_model::net::local::{DataChannelConfig, GetDataChannelConfig};
use ya_core_model::NodeId;
use ya_data_channel::endpoint::relay_configs;
use ya_data_channel::exeunit::CALLS_VERSION;
use ya_service_bus::typed;

/// The requestor's links: everything that runs on this side.
mod requestor;

pub(crate) use requestor::LinkCall;

#[derive(StructOpt, Clone, Debug)]
#[structopt(rename_all = "kebab-case")]
pub struct Settings {
    /// ExeUnits get endpoints of their own, and requestors that know them
    /// send `Exec` and the batch result calls straight there (`on` or
    /// `off`). `off` for the whole node, in both roles: the ExeUnits run,
    /// and the calls of activities go, as before.
    #[structopt(long, env = "YA_EXEUNIT_ENDPOINT", default_value = "on")]
    pub exeunit_endpoint: Switch,
    /// iroh relays of those endpoints, and of the requestor's that dials
    /// them (https URLs, comma separated). A URL may be followed by
    /// `quic=PORT` or `quic=off`: the UDP port of the relay's QUIC address
    /// discovery, or none. None by default: direct paths only.
    #[structopt(long, env = "YA_EXEUNIT_ENDPOINT_RELAYS", use_delimiter = true)]
    pub exeunit_endpoint_relays: Vec<String>,
    /// PEM file with extra trusted certificates for those relays, for a
    /// relay with a self-signed or private-CA certificate.
    #[structopt(long, env = "YA_EXEUNIT_ENDPOINT_RELAY_CA")]
    pub exeunit_endpoint_relay_ca: Option<PathBuf>,
    /// `auto`, or `relay-only`: the other side does not learn the
    /// addresses of this machine (requestors those of the provider's,
    /// ExeUnits and providers those of the requestor's). `relay-only` needs
    /// a relay.
    #[structopt(long, env = "YA_EXEUNIT_ENDPOINT_TRANSPORT", default_value = "auto")]
    pub exeunit_endpoint_transport: Transport,
    /// Which addresses of this machine the endpoints list in their tickets,
    /// which the other side gets: `public` (only those reachable from the
    /// internet: no private, link-local, loopback or shared address, none
    /// on a VPN interface; public addresses the relays saw stay) or `all`
    /// (nodes on one LAN, tests on one machine). Hole punching still shows
    /// a connected peer every address of this machine; only `relay-only`
    /// shows none.
    #[structopt(long, env = "YA_EXEUNIT_ENDPOINT_ADDRESSES", default_value = "public")]
    pub exeunit_endpoint_addresses: Addresses,
}

/// An `off`/`on` switch.
#[derive(EnumString, IntoStaticStr, Copy, Clone, Debug, Default, Eq, PartialEq)]
#[strum(serialize_all = "kebab-case")]
pub enum Switch {
    Off,
    #[default]
    On,
}

/// `YA_EXEUNIT_ENDPOINT_TRANSPORT`, as `DataChannelConfig` names it.
#[derive(EnumString, IntoStaticStr, Copy, Clone, Debug, Default, Eq, PartialEq)]
#[strum(serialize_all = "kebab-case")]
pub enum Transport {
    #[default]
    Auto,
    RelayOnly,
}

/// `YA_EXEUNIT_ENDPOINT_ADDRESSES`, as `DataChannelConfig` names it.
#[derive(EnumString, IntoStaticStr, Copy, Clone, Debug, Default, Eq, PartialEq)]
#[strum(serialize_all = "kebab-case")]
pub enum Addresses {
    #[default]
    Public,
    All,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            exeunit_endpoint: Switch::On,
            exeunit_endpoint_relays: Vec::new(),
            exeunit_endpoint_relay_ca: None,
            exeunit_endpoint_transport: Transport::Auto,
            exeunit_endpoint_addresses: Addresses::Public,
        }
    }
}

impl Settings {
    pub fn from_env() -> Result<Settings, structopt::clap::Error> {
        // No command line: environment variables or defaults.
        Settings::from_iter_safe([""])
    }
}

fn off() -> DataChannelConfig {
    DataChannelConfig {
        relay_urls: Vec::new(),
        relay_ca_pem: None,
        transport: "auto".into(),
        versions: Vec::new(),
        exeunit_endpoint: false,
        addresses: "public".into(),
    }
}

/// The answer to `GetDataChannelConfig`, or why ExeUnit endpoints are off.
pub fn config_answer(settings: &Settings) -> Result<DataChannelConfig, String> {
    if settings.exeunit_endpoint == Switch::Off {
        return Err("switched off (YA_EXEUNIT_ENDPOINT)".into());
    }
    let relays = relay_configs(&settings.exeunit_endpoint_relays)
        .map_err(|e| format!("YA_EXEUNIT_ENDPOINT_RELAYS: {e}"))?;
    if relays.is_empty() && settings.exeunit_endpoint_transport == Transport::RelayOnly {
        return Err("relay-only without a relay (YA_EXEUNIT_ENDPOINT_RELAYS)".into());
    }
    // The ExeUnit may not share our filesystem: the CA goes as text.
    let relay_ca_pem = match &settings.exeunit_endpoint_relay_ca {
        Some(path) => Some(std::fs::read_to_string(path).map_err(|e| {
            format!(
                "YA_EXEUNIT_ENDPOINT_RELAY_CA: reading {}: {e}",
                path.display()
            )
        })?),
        None => None,
    };
    Ok(DataChannelConfig {
        relay_urls: settings.exeunit_endpoint_relays.clone(),
        relay_ca_pem,
        transport: <&str>::from(settings.exeunit_endpoint_transport).into(),
        versions: vec![CALLS_VERSION],
        exeunit_endpoint: true,
        addresses: <&str>::from(settings.exeunit_endpoint_addresses).into(),
    })
}

/// What the requestor's links did so far, and what there is now.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LinkCounters {
    /// Calls sent to an ExeUnit on its link.
    pub link_calls: u64,
    /// Allowlisted calls of an activity with a link that went through the
    /// net: the link was down, the path rule or the size ruled it out.
    pub old_path_calls: u64,
    /// Calls tried on a link that went through the net after all, as the
    /// ExeUnit cannot have dispatched them.
    pub fallbacks: u64,
    /// Calls cut off on a link after the ExeUnit may have dispatched them;
    /// the caller got an error.
    pub failed_calls: u64,
    /// Dials of a link after its first one.
    pub redials: u64,
    /// Offers taken from providers (`ConnectEndpoint`) after the first
    /// one of a link.
    pub refreshed_offers: u64,
    /// Links now.
    pub links: usize,
    /// Links with a connection now.
    pub connected: usize,
    /// The links' endpoint now, one for the process: bound, being bound,
    /// or failed (bound again for the next link); 0 or 1.
    pub endpoints: usize,
    /// Connection attempts that endpoint refused before their handshake,
    /// the NAT openings of ExeUnits among them.
    pub refused_attempts: u64,
}

/// The counters of the requestor's links since the start of the process.
/// They also go to the metrics (`net.exeunit-link.*`).
pub fn link_counters() -> LinkCounters {
    requestor::snapshot()
}

/// The link a call from `caller` to `remote` (after the net resolved its
/// address) may go on.
pub(crate) fn link_for(caller: NodeId, remote: NodeId, address: &str) -> Option<LinkCall> {
    requestor::link_for(caller, remote, address)
}

/// Answers `GetDataChannelConfig` with `settings`, and admits the
/// requestor's links with them.
pub fn bind(settings: &Settings) {
    let config = config_answer(settings);
    match &config {
        Ok(answer) if answer.relay_urls.is_empty() => {
            log::info!(
                "ExeUnit endpoints on, without a relay: direct paths only ({} addresses)",
                answer.addresses
            );
        }
        Ok(answer) => {
            log::info!(
                "ExeUnit endpoints on, relays {:?} ({}, {} addresses)",
                answer.relay_urls,
                answer.transport,
                answer.addresses
            );
        }
        Err(reason) => {
            if settings.exeunit_endpoint == Switch::Off {
                log::info!("ExeUnit endpoints off: {reason}");
            } else {
                log::warn!("ExeUnit endpoints off: {reason}");
            }
        }
    }
    let answer = config.clone().unwrap_or_else(|_| off());
    let _ = typed::bind(net::local::BUS_ID, move |_: GetDataChannelConfig| {
        futures::future::ok(answer.clone())
    });

    requestor::bind(
        config
            .as_ref()
            .map(requestor::Config::of)
            .map_err(|reason| {
                // Not a failure of the activity: its calls go through the net.
                format!("ExeUnit endpoints off: {reason}")
            }),
    );
}

/// [`bind`] with the settings of the environment.
pub fn bind_gsb() {
    match Settings::from_env() {
        Ok(settings) => bind(&settings),
        Err(e) => {
            log::warn!("ExeUnit endpoints off: {e}");
            bind(&Settings {
                exeunit_endpoint: Switch::Off,
                ..Default::default()
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ya_service_bus::RpcEndpoint;

    fn relays(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    /// On by default, without a relay: the endpoint runs on direct paths
    /// only.
    #[test]
    fn defaults() {
        let settings = Settings::from_iter_safe([""]).unwrap();
        // Unless the environment of the test sets them.
        if std::env::vars().all(|(k, _)| !k.starts_with("YA_EXEUNIT_ENDPOINT")) {
            assert_eq!(settings.exeunit_endpoint, Switch::On);
            assert!(settings.exeunit_endpoint_relays.is_empty());
            assert_eq!(settings.exeunit_endpoint_relay_ca, None);
            assert_eq!(settings.exeunit_endpoint_transport, Transport::Auto);
            assert_eq!(settings.exeunit_endpoint_addresses, Addresses::Public);
        }
        let answer = config_answer(&Settings::default()).unwrap();
        assert!(answer.exeunit_endpoint);
        assert!(answer.relay_urls.is_empty());
        assert_eq!(answer.relay_ca_pem, None);
        assert_eq!(answer.transport, "auto");
        assert_eq!(answer.versions, vec![CALLS_VERSION]);
        assert_eq!(answer.addresses, "public");
    }

    #[test]
    fn settings() {
        let settings = Settings::from_iter_safe([
            "",
            "--exeunit-endpoint",
            "off",
            "--exeunit-endpoint-relays",
            "https://relay.example:8443/,quic=7843",
            "--exeunit-endpoint-transport",
            "relay-only",
            "--exeunit-endpoint-addresses",
            "all",
        ])
        .unwrap();
        assert_eq!(settings.exeunit_endpoint, Switch::Off);
        assert_eq!(
            settings.exeunit_endpoint_relays,
            relays(&["https://relay.example:8443/", "quic=7843"])
        );
        assert_eq!(settings.exeunit_endpoint_transport, Transport::RelayOnly);
        assert_eq!(settings.exeunit_endpoint_addresses, Addresses::All);
        assert!(Settings::from_iter_safe(["", "--exeunit-endpoint", "maybe"]).is_err());
        assert!(Settings::from_iter_safe(["", "--exeunit-endpoint-addresses", "lan"]).is_err());
    }

    #[test]
    fn answers() {
        let with_relay = Settings {
            exeunit_endpoint_relays: relays(&["https://relay.example:8443/", "quic=off"]),
            exeunit_endpoint_transport: Transport::RelayOnly,
            ..Default::default()
        };
        let answer = config_answer(&with_relay).unwrap();
        assert!(answer.exeunit_endpoint);
        assert_eq!(answer.relay_urls, with_relay.exeunit_endpoint_relays);
        assert_eq!(answer.transport, "relay-only");
        let all = Settings {
            exeunit_endpoint_addresses: Addresses::All,
            ..Default::default()
        };
        assert_eq!(config_answer(&all).unwrap().addresses, "all");

        // Off: switched off, a broken relay item, a relay that is not
        // https, relay-only without a relay, a CA that cannot be read.
        let switched_off = Settings {
            exeunit_endpoint: Switch::Off,
            ..with_relay.clone()
        };
        let broken = Settings {
            exeunit_endpoint_relays: relays(&["quic=1"]),
            ..Default::default()
        };
        let plain_http = Settings {
            exeunit_endpoint_relays: relays(&["http://relay.example:8080/"]),
            ..Default::default()
        };
        let no_relay = Settings {
            exeunit_endpoint_transport: Transport::RelayOnly,
            ..Default::default()
        };
        let no_ca = Settings {
            exeunit_endpoint_relay_ca: Some("/nonexistent/relay-ca.pem".into()),
            ..Default::default()
        };
        for settings in [switched_off, broken, plain_http, no_relay, no_ca] {
            assert!(config_answer(&settings).is_err(), "{:?}", settings);
        }
    }

    /// The ExeUnit's call, over the bus; switched off, it says so.
    #[actix_rt::test]
    async fn bound_answer() {
        bind(&Settings::default());
        let answer = typed::service(net::local::BUS_ID)
            .send(GetDataChannelConfig {})
            .await
            .unwrap()
            .unwrap();
        assert!(answer.exeunit_endpoint);
        assert!(answer.relay_urls.is_empty());

        bind(&Settings {
            exeunit_endpoint: Switch::Off,
            ..Default::default()
        });
        let answer = typed::service(net::local::BUS_ID)
            .send(GetDataChannelConfig {})
            .await
            .unwrap()
            .unwrap();
        assert!(!answer.exeunit_endpoint);
        assert!(answer.versions.is_empty());
    }
}
