use anyhow::Context;
use std::cmp::Ordering;
use std::fmt::Display;
use std::str::FromStr;
use std::time::Duration;

use chrono::DateTime;
use humantime::format_duration;
use structopt::*;
use ya_client_model::NodeId;

use serde_json::{json, Value};
use ya_core_model::net::local as model;
use ya_core_model::net::local::TransportChoice as Choice;
use ya_service_api::{CliCtx, CommandOutput, ResponseTable};
use ya_service_bus::{typed as bus, RpcEndpoint};

#[derive(StructOpt, Debug)]
#[structopt(setting = clap::AppSettings::DeriveDisplayOrder, rename_all = "kebab-case")]
/// Network management
pub enum NetCommand {
    /// Show network status
    Status {
        /// Include endpoint, relay URLs, publication and traffic details.
        #[structopt(long)]
        details: bool,
    },
    /// Inspect local ya-relay sessions and authenticated Iroh connections
    Sessions {
        #[structopt(long)]
        details: bool,
    },
    /// Inspect local routing decisions without dialing a peer
    Routes { node_id: Option<NodeId> },
    /// List smoltcp virtual sockets (excludes QUIC streams)
    Sockets {},
    /// Query the relay for a node without dialing it
    Find {
        /// Node information to query for
        node_id: String,
        /// Include the verified endpoint ID and allowed relay addresses
        #[structopt(long)]
        details: bool,
    },
    /// Send a Reliable GSB probe and, in auto mode, an independent UDP probe
    Ping {
        /// If None, all connected Nodes will be pinged.
        node_id: Option<String>,
        #[structopt(long,default_value="auto",possible_values=&["auto","iroh","ya-relay"],parse(try_from_str=parse_transport))]
        transport: Choice,
    },
    /// Establish connection to other Node
    Connect {
        node_id: String,
        /// Add Node to neighborhood
        #[structopt(long)]
        keep_alive: bool,
        #[structopt(long)]
        details: bool,
        #[structopt(long,default_value="auto",possible_values=&["auto","iroh","ya-relay"],parse(try_from_str=parse_transport))]
        transport: Choice,
    },
    /// Disconnect Node
    Disconnect { node_id: String },
    /// Query the ya-relay neighbourhood without probing peers
    ListNeighbors { size: u32 },
}

impl NetCommand {
    pub async fn run_command(self, ctx: &CliCtx) -> anyhow::Result<CommandOutput> {
        let is_json = ctx.json_output;

        match self {
            NetCommand::Status { details } => {
                let status = bus::service(model::BUS_ID).send(model::Status {}).await??;

                let mut output = serde_json::json!({
                    "nodeId": status.node_id,
                    "listenAddress": status.listen_address,
                    "publicAddress": status.public_address,
                    "sessions": status.sessions,
                    "bandwidth": {
                        "outKiBps": to_kib(status.metrics.tx_current, is_json),
                        "outAvgKiBps": to_kib(status.metrics.tx_avg, is_json),
                        "outMib": to_mib(status.metrics.tx_total, is_json),
                        "inKiBps": to_kib(status.metrics.rx_current, is_json),
                        "inAvgKiBps": to_kib(status.metrics.rx_avg, is_json),
                        "inMib": to_mib(status.metrics.rx_total, is_json),
                    }
                });
                if let Some(snapshot) = capability().await? {
                    if details {
                        output["iroh"] = json!(snapshot);
                    } else if !is_json {
                        output["iroh"] = json!({"endpoint":snapshot.endpoint,"publication":snapshot.publication,"connections":snapshot.connections,"activeStreams":snapshot.active_streams});
                    }
                } else if details {
                    let relays = bus::service(model::BUS_ID)
                        .send(model::IrohRelayStatus {})
                        .await
                        .context("Iroh status requires a compatible hybrid daemon")??;
                    output["iroh"] = json!(relays);
                }
                CommandOutput::object(output)
            }
            NetCommand::Routes { node_id } => {
                require_transport().await?;
                let rows = bus::service(model::BUS_ID)
                    .send(model::TransportRoutes { node: node_id })
                    .await??;
                if is_json {
                    return CommandOutput::object(rows);
                }
                Ok(ResponseTable {
                    columns: [
                        "Peer",
                        "Local",
                        "Channel",
                        "Direction",
                        "Source",
                        "Transport",
                        "Path",
                        "Current",
                        "Active RPCs",
                        "Fallback",
                    ]
                    .map(String::from)
                    .to_vec(),
                    values: rows
                        .into_iter()
                        .map(|r| {
                            json!([
                                r.node_id,
                                r.local_id,
                                r.channel,
                                r.direction,
                                if r.diagnostic {
                                    "diagnostic"
                                } else {
                                    "application"
                                },
                                r.decision.transport,
                                r.decision.path,
                                r.current_path,
                                r.active_rpcs,
                                r.decision.fallback_reason
                            ])
                        })
                        .collect(),
                }
                .into())
            }
            NetCommand::Sessions { details } => {
                let mut sessions: Vec<model::SessionResponse> = bus::service(model::BUS_ID)
                    .send(model::Sessions {})
                    .await
                    .map_err(anyhow::Error::msg)??;

                sessions.sort_by_key(|s| s.node_id.unwrap_or_default().into_array());

                let table = ResponseTable {
                    columns: [
                        "nodeId",
                        "address",
                        "type",
                        "seen",
                        "time",
                        "ping",
                        "in [MiB]",
                        "out [MiB]",
                    ]
                    .map(String::from)
                    .to_vec(),
                    values: sessions
                        .iter()
                        .map(|s| {
                            let seen = Duration::from_secs(s.seen.as_secs());
                            let duration = Duration::from_secs(s.duration.as_secs());
                            let ping = Duration::from_millis(s.ping.as_millis() as u64);
                            let (rx, tx) = (s.metrics.rx_total, s.metrics.tx_total);
                            json!([
                                s.node_id.map(|n| n.to_string()).unwrap_or_default(),
                                s.remote_address.to_string(),
                                s.session_type,
                                format_duration(seen).to_string(),
                                format_duration(duration).to_string(),
                                format_duration(ping).to_string(),
                                to_mib(if is_json { tx } else { rx }, is_json),
                                to_mib(if is_json { rx } else { tx }, is_json)
                            ])
                        })
                        .collect(),
                };
                let supported = capability().await?.is_some();
                anyhow::ensure!(
                    !details || supported,
                    "session details require a transport-aware hybrid daemon"
                );
                if !supported || (is_json && !details) {
                    return Ok(table.into());
                }
                let connections = bus::service(model::BUS_ID)
                    .send(model::TransportSessions {})
                    .await??;
                if is_json {
                    let relay=sessions.into_iter().map(|s|json!({"nodeId":s.node_id,"address":s.remote_address,"type":s.session_type,"ageMs":s.duration.as_millis() as u64,
                        "sentBytes":s.metrics.tx_total,"receivedBytes":s.metrics.rx_total,"rttMs":s.ping.as_secs_f64()*1000.0})).collect::<Vec<_>>();
                    return CommandOutput::object(
                        json!({"yaRelaySessions":relay,"irohConnections":connections}),
                    );
                }
                let mut quic = ResponseTable {
                    columns: [
                        "Peer",
                        "Local",
                        "Path",
                        "Age (ms)",
                        "Active RPCs",
                        "RTT (ms)",
                        "Received (B)",
                        "Sent (B)",
                    ]
                    .map(String::from)
                    .to_vec(),
                    values: connections
                        .iter()
                        .map(|c| {
                            json!([
                                c.node_id,
                                c.local_id,
                                c.path,
                                c.age_ms,
                                c.active_streams,
                                c.rtt_ms,
                                c.received_bytes,
                                c.sent_bytes
                            ])
                        })
                        .collect(),
                };
                if details {
                    quic.columns
                        .extend(["Endpoint", "Direction", "Draining"].map(String::from));
                    for (row, conn) in quic.values.iter_mut().zip(connections) {
                        if let Value::Array(values) = row {
                            values.push(conn.endpoint_id.into());
                            values.push(conn.direction.into());
                            values.push(conn.draining.into());
                        }
                    }
                }
                Ok(CommandOutput::MultiTable {
                    tables: vec![
                        table.with_header("ya-relay".into()),
                        quic.with_header("Iroh".into()),
                    ],
                })
            }
            NetCommand::Sockets {} => {
                let mut sockets: Vec<model::SocketResponse> = bus::service(model::BUS_ID)
                    .send(model::Sockets {})
                    .await
                    .map_err(anyhow::Error::msg)??;

                sockets.sort_by(|l, r| match l.remote_addr.cmp(&r.remote_addr) {
                    Ordering::Equal => l.remote_port.cmp(&r.remote_port),
                    result => result,
                });

                Ok(ResponseTable {
                    columns: vec![
                        "type".into(),
                        "port".into(),
                        "to addr".into(),
                        "to port".into(),
                        "state".into(),
                        "out [KiB/s]".into(),
                        "in [KiB/s]".into(),
                    ],
                    values: sockets
                        .into_iter()
                        .map(|s| {
                            serde_json::json! {[
                                s.protocol,
                                s.local_port,
                                s.remote_addr,
                                s.remote_port,
                                s.state,
                                to_kib(s.metrics.tx_current, is_json),
                                to_kib(s.metrics.rx_current, is_json),
                            ]}
                        })
                        .collect(),
                }
                .into())
            }
            NetCommand::Find { node_id, details } => {
                let peer = node_id.parse()?;
                let node = bus::service(model::BUS_ID)
                    .send(model::FindNode { node_id })
                    .await??;
                let mut output = node_value(node)?;
                let ticket = match capability().await {
                    Ok(Some(_)) => bus::service(model::BUS_ID)
                        .send(model::TransportFind { node: peer })
                        .await
                        .ok()
                        .and_then(Result::ok),
                    Ok(None) => {
                        anyhow::ensure!(
                            !details,
                            "Iroh discovery requires a transport-aware hybrid daemon"
                        );
                        return CommandOutput::object(output);
                    }
                    Err(_) => None,
                }
                .unwrap_or_else(|| model::PeerTicket {
                    status: "unavailable".into(),
                    endpoint_id: None,
                    relay_urls: vec![],
                });
                if details {
                    output["iroh"] = json!(ticket);
                } else if !is_json {
                    output["iroh"] = json!({"status":ticket.status});
                }
                CommandOutput::object(output)
            }
            NetCommand::Ping { node_id, transport } => {
                let node = node_id.map(|s| NodeId::from_str(&s)).transpose()?;
                let probes = if capability().await?.is_some() {
                    bus::service(model::BUS_ID)
                        .send(model::TransportPing { node, transport })
                        .await??
                } else {
                    anyhow::ensure!(
                        transport == Choice::Auto,
                        "transport override unavailable on this daemon"
                    );
                    let old = bus::service(model::BUS_ID)
                        .send(model::GsbPing {
                            nodes: node.into_iter().collect(),
                        })
                        .await??;
                    old.into_iter()
                        .map(|legacy| model::ProbeResult {
                            elapsed_ms: legacy.tcp_ping.map(|p| p.as_secs_f64() * 1000.0),
                            legacy,
                            route: model::Route {
                                transport: "ya-relay".into(),
                                path: "unknown".into(),
                                ..Default::default()
                            },
                        })
                        .collect()
                };
                if node.is_some() && transport != Choice::Auto {
                    let p = probes.first().context("missing forced probe result")?;
                    anyhow::ensure!(
                        p.elapsed_ms.is_some(),
                        "{}",
                        p.route.error.as_deref().unwrap_or("probe failed")
                    );
                }
                if is_json {
                    return CommandOutput::object(
                        probes.into_iter().map(probe_json).collect::<Vec<_>>(),
                    );
                }
                Ok(ResponseTable {
                    columns: [
                        "nodeId",
                        "alias",
                        "p2p",
                        "Reliable",
                        "Setup",
                        "Transport",
                        "Path",
                        "UDP",
                        "Fallback",
                        "Error",
                    ]
                    .map(String::from)
                    .to_vec(),
                    values: probes
                        .into_iter()
                        .map(|p| {
                            let s = p.legacy;
                            json!([
                                s.node_id,
                                s.node_alias,
                                s.is_p2p,
                                to_ms(p.elapsed_ms, false),
                                to_ms(Some(p.route.setup_ms), false),
                                p.route.transport,
                                p.route.path,
                                to_ms(s.udp_ping.map(|d| d.as_secs_f64() * 1000.0), false),
                                p.route.fallback_reason,
                                p.route.error
                            ])
                        })
                        .collect(),
                }
                .into())
            }
            NetCommand::Connect {
                node_id,
                keep_alive,
                details,
                transport,
            } => {
                let node = NodeId::from_str(&node_id)?;
                if keep_alive {
                    eprintln!("Warning: the hybrid daemon does not implement neighbourhood retention (--keep-alive).");
                }
                let supported = capability().await?.is_some();
                let extended = details || transport != Choice::Auto;
                if !supported {
                    anyhow::ensure!(
                        !extended,
                        "transport selection and details require a compatible hybrid daemon"
                    );
                    let result = bus::service(model::BUS_ID)
                        .send(model::Connect {
                            node,
                            keep: keep_alive,
                            reliable_channel: true,
                            transfer_channel: false,
                        })
                        .await??;
                    return CommandOutput::object(node_value(result)?);
                }
                let prepared = bus::service(model::BUS_ID)
                    .send(model::TransportConnect { node, transport })
                    .await??;
                let mut output = match prepared.node {
                    Some(node) => node_value(node)?,
                    None if extended => json!({"metadata":null}),
                    None => anyhow::bail!("route prepared but node metadata unavailable"),
                };
                if extended || !is_json {
                    let mut route = json!(prepared.route);
                    route["outcome"] = json!(if prepared.route.reused {
                        "reused"
                    } else {
                        "new"
                    });
                    output["route"] = route;
                }
                CommandOutput::object(output)
            }
            NetCommand::Disconnect { node_id } => {
                bus::service(model::BUS_ID)
                    .send(model::Disconnect {
                        node: NodeId::from_str(&node_id)?,
                    })
                    .await
                    .map_err(anyhow::Error::msg)??;
                Ok(CommandOutput::NoOutput)
            }
            NetCommand::ListNeighbors { size } => {
                let list = bus::service(model::BUS_ID)
                    .send(model::ListNeighbours { size })
                    .await
                    .map_err(anyhow::Error::msg)??;
                CommandOutput::object(serde_json::json!(list))
            }
        }
    }
}

#[inline]
fn to_ms(value: Option<f64>, is_json: bool) -> serde_json::Value {
    #[allow(clippy::collapsible_else_if)]
    if !is_json {
        if let Some(value) = value {
            format!("{:.1}ms", value).into()
        } else {
            "N/A".into()
        }
    } else {
        if let Some(value) = value {
            format!("{:.3}", value).into()
        } else {
            serde_json::Value::Null
        }
    }
}

#[inline]
fn to_kib(value: f32, is_json: bool) -> serde_json::Value {
    format_number(value / 1024., is_json)
}

#[inline]
fn to_mib(value: usize, is_json: bool) -> serde_json::Value {
    format_number(value as f64 / (1024. * 1024.), is_json)
}

fn parse_transport(value: &str) -> Result<Choice, String> {
    match value {
        "auto" => Ok(Choice::Auto),
        "iroh" => Ok(Choice::Iroh),
        "ya-relay" => Ok(Choice::YaRelay),
        _ => Err("invalid transport".into()),
    }
}

// Never infer support from a mutating call or repeat a command after a timeout.
async fn capability() -> anyhow::Result<Option<model::IrohStatus>> {
    match bus::service(model::BUS_ID)
        .send(model::TransportStatus {})
        .await
    {
        Ok(result) => Ok(Some(result?)),
        Err(ya_service_bus::Error::NoEndpoint(_)) => Ok(None),
        Err(ya_service_bus::Error::GsbBadRequest(msg)) if msg == "endpoint address not found" => {
            Ok(None)
        }
        Err(err) => Err(err.into()),
    }
}

async fn require_transport() -> anyhow::Result<()> {
    capability()
        .await?
        .context("requires a transport-aware hybrid daemon")?;
    Ok(())
}

fn probe_json(p: model::ProbeResult) -> Value {
    let s = p.legacy;
    let mut reliable = json!(p.route);
    reliable["elapsedMs"] = json!(p.elapsed_ms);
    json!({"nodeId":s.node_id,"alias":s.node_alias,"p2p":s.is_p2p,
        "ping (tcp)":to_ms(s.tcp_ping.map(|d|d.as_secs_f64()*1000.0),true),
        "ping (udp)":to_ms(s.udp_ping.map(|d|d.as_secs_f64()*1000.0),true),"reliable":reliable})
}

fn node_value(response: model::FindNodeResponse) -> anyhow::Result<Value> {
    let seen = DateTime::from_timestamp(response.seen as i64, 0)
        .context("Failed on out-of-range number of seconds")?;

    Ok(serde_json::json!({
        "identities": response.identities.into_iter().map(|n| n.to_string()).collect::<Vec<_>>(),
        "endpoints": response.endpoints.into_iter().map(|n| n.to_string()).collect::<Vec<_>>(),
        "seen": seen.to_string(),
        "slot": response.slot,
        "encryption": response.encryption,
    }))
}

fn format_number<T>(value: T, is_json: bool) -> serde_json::Value
where
    T: Display,
    f64: From<T>,
{
    let value: f64 = value.into();
    if is_json {
        return serde_json::Value::Number(
            serde_json::Number::from_f64(value).unwrap_or_else(|| serde_json::Number::from(0)),
        );
    }
    serde_json::Value::String(format!("{:.2}", value))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transport_cli_preserves_defaults_and_rejects_bad_flags() {
        assert!(matches!(
            NetCommand::from_iter_safe(["net", "status"]),
            Ok(NetCommand::Status { details: false })
        ));
        assert!(matches!(
            NetCommand::from_iter_safe(["net", "status", "--details"]),
            Ok(NetCommand::Status { details: true })
        ));
        for cmd in ["status", "sessions"] {
            assert!(NetCommand::from_iter_safe(["net", cmd, "--details"]).is_ok());
        }
        for cmd in ["find", "connect"] {
            assert!(NetCommand::from_iter_safe(["net", cmd, "peer", "--details"]).is_ok());
        }
        assert!(NetCommand::from_iter_safe(["net", "routes"]).is_ok());
        assert!(NetCommand::from_iter_safe(["net", "sockets", "--details"]).is_err());
        assert!(
            NetCommand::from_iter_safe(["net", "find", "peer", "--transport", "iroh"]).is_err()
        );
        assert!(NetCommand::from_iter_safe(["net", "ping", "--transport", "bad"]).is_err());
        for transport in ["auto", "ya-relay", "iroh"] {
            assert!(NetCommand::from_iter_safe(["net", "ping", "--transport", transport]).is_ok());
            assert!(NetCommand::from_iter_safe([
                "net",
                "connect",
                "peer",
                "--transport",
                transport
            ])
            .is_ok());
        }
    }

    #[test]
    fn quic_does_not_invent_tcp_latency() {
        let value = probe_json(model::ProbeResult {
            legacy: model::GsbPingResponse {
                node_id: NodeId::default(),
                node_alias: None,
                is_p2p: false,
                tcp_ping: None,
                udp_ping: Some(Duration::from_millis(12)),
            },
            route: model::Route {
                transport: "iroh".into(),
                path: "relay".into(),
                ..Default::default()
            },
            elapsed_ms: Some(5.5),
        });
        assert!(value["ping (tcp)"].is_null());
        assert_eq!(value["ping (udp)"], "12.000");
        assert_eq!(value["reliable"]["elapsedMs"], 5.5);
        assert_eq!(value["reliable"]["transport"], "iroh");
    }
}
