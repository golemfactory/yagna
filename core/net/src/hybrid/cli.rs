use super::transport::Router;
use futures::TryFutureExt;
use futures::{stream, StreamExt};
use std::convert::TryFrom;
use std::net::{IpAddr, SocketAddr};
use std::time::{Duration, Instant};
use ya_client_model::node_id::InvalidLengthError;
use ya_client_model::NodeId;
use ya_core_model::net::local::{Route, TransportChoice as Choice};
use ya_relay_client::model::TransportType;

use ya_core_model::net as ya_net;
use ya_core_model::net::local::{FindNodeResponse, GsbPingResponse, StatusError};
use ya_core_model::net::{
    local as model, GenericNetError, GsbRemotePing, RemoteEndpoint, DIAGNOSTIC,
};
use ya_relay_client::metrics::ChannelMetrics;
use ya_relay_client::Client;
use ya_service_bus::timeout::IntoTimeoutFuture;
use ya_service_bus::typed::ServiceBinder;
use ya_service_bus::{typed as bus, RpcEndpoint};

pub(super) fn bind_service(
    router: Router,
    #[cfg(feature = "iroh")] relays: super::iroh::RelayDiscovery,
) {
    let base_client = router.client.clone();
    let _ = bus::bind(model::BUS_ID, move |_: model::IrohRelayStatus| {
        #[cfg(feature = "iroh")]
        let status = relays.status();
        #[cfg(not(feature = "iroh"))]
        let status = model::IrohRelayStatusResponse {
            relay_source: model::IrohRelaySource::NotBuilt,
            relay_urls: Vec::new(),
        };
        futures::future::ok(status)
    });

    let status = router.clone();
    bus::bind(model::BUS_ID, move |_: model::TransportStatus| {
        let router = status.clone();
        async move { Ok(router.status().await) }
    });
    let sessions = router.clone();
    bus::bind(model::BUS_ID, move |_: model::TransportSessions| {
        futures::future::ok(sessions.sessions())
    });
    let routes = router.clone();
    bus::bind(model::BUS_ID, move |req: model::TransportRoutes| {
        let router = routes.clone();
        async move { Ok(router.routes(req.node).await) }
    });
    let find = router.clone();
    bus::bind(model::BUS_ID, move |req: model::TransportFind| {
        let router = find.clone();
        async move { Ok(router.find(req.node).await) }
    });
    let connect_router = router.clone();
    bus::bind(model::BUS_ID, move |req: model::TransportConnect| {
        let router = connect_router.clone();
        async move {
            let me = router.client.node_id();
            let route = if router.state.is_local(req.node) {
                anyhow::ensure!(
                    req.transport == Choice::Auto,
                    "cannot force a transport for local delivery"
                );
                Route {
                    transport: "local".into(),
                    path: "local".into(),
                    reused: true,
                    ..Default::default()
                }
            } else {
                router
                    .route(
                        (me, req.node, TransportType::Reliable),
                        req.transport,
                        true,
                        None,
                    )
                    .await?
            };
            let node =
                tokio::time::timeout(Duration::from_secs(3), lookup(&router.client, req.node))
                    .await
                    .ok()
                    .and_then(Result::ok);
            Ok(model::PreparedRoute { node, route })
        }
        .map_err(status_err)
    });
    let probe = router.clone();
    bus::bind(model::BUS_ID, move |req: model::TransportPing| {
        let router = probe.clone();
        async move { Ok(probes(router, req.node.into_iter().collect(), req.transport, false).await) }
    });
    let legacy = router.clone();
    let _ = bus::bind(model::BUS_ID, move |req: model::GsbPing| {
        let router = legacy.clone();
        async move {
            Ok(probes(router, req.nodes, Choice::YaRelay, true)
                .await
                .into_iter()
                .map(|p| p.legacy)
                .collect())
        }
    });
    let client = base_client.clone();
    let _ = bus::bind(model::BUS_ID, move |msg: model::Connect| {
        connect(client.clone(), msg).map_err(|e| GenericNetError(e.to_string()))
    });
    let _ = bus::bind(model::BUS_ID, move |msg: model::Disconnect| {
        let router = router.clone();
        async move {
            router
                .disconnect(msg.node)
                .await
                .map_err(|e| GenericNetError(e.to_string()))
        }
    });

    ServiceBinder::new(DIAGNOSTIC, &(), ())
        .bind(move |_, _caller: String, _msg: GsbRemotePing| async move { Ok(GsbRemotePing {}) });

    let client = base_client.clone();
    let _ = bus::bind(model::BUS_ID, move |_: model::Status| {
        let client = client.clone();
        async move {
            Ok(model::StatusResponse {
                node_id: client.node_id(),
                listen_address: client.bind_addr().await.ok(),
                public_address: client.public_addr().await,
                sessions: client.sessions().await.len(),
                metrics: to_status_metrics(&mut client.metrics()),
            })
        }
        .map_err(status_err)
    });

    let sessions_client = base_client.clone();
    let _ = bus::bind(model::BUS_ID, move |_: model::Sessions| {
        let client = sessions_client.clone();
        async move {
            let mut responses = Vec::new();
            let now = Instant::now();

            let mut metrics = client.session_metrics().await;

            for session in client.sessions().await {
                let node_id = client.remote_id(&session.remote).await;
                let kind = match node_id {
                    Some(id) => {
                        let is_p2p = client.is_p2p(id).await;
                        if is_p2p {
                            "p2p"
                        } else {
                            "relay"
                        }
                    }
                    None => "server",
                };

                let mut metric = node_id
                    .and_then(|node_id| metrics.remove(&node_id))
                    .unwrap_or_default();

                responses.push(model::SessionResponse {
                    node_id,
                    id: session.id.to_string(),
                    session_type: kind.to_string(),
                    remote_address: session.remote,
                    seen: now - session.last_seen,
                    duration: now - session.created,
                    ping: session.last_ping,
                    metrics: to_status_metrics(&mut metric),
                });
            }

            Ok(responses)
        }
        .map_err(status_err)
    });

    let sockets_client = base_client.clone();
    let _ = bus::bind(model::BUS_ID, move |_: model::Sockets| {
        let client = sockets_client.clone();
        async move {
            let sockets = client
                .sockets()
                .into_iter()
                .map(|(desc, mut state)| model::SocketResponse {
                    protocol: desc.protocol.to_string().to_lowercase(),
                    state: state.to_string(),
                    local_port: desc.local.port_repr(),
                    remote_addr: desc.remote.addr_repr(),
                    remote_port: desc.remote.port_repr(),
                    metrics: to_status_metrics(state.inner_mut()),
                })
                .collect();

            Ok(sockets)
        }
        .map_err(status_err)
    });

    let find_node_client = base_client.clone();
    let _ = bus::bind(model::BUS_ID, move |find: model::FindNode| {
        let client = find_node_client.clone();
        async move {
            let node_id: NodeId = find.node_id.parse()?;
            lookup(&client, node_id).await
        }
        .map_err(status_err)
    });
    let client_ = base_client;
    let _ = bus::bind(model::BUS_ID, move |list: model::ListNeighbours| {
        let client = client_.clone();

        async move { client.neighbours(list.size).await.map_err(status_err) }
    });
}

fn to_status_metrics(metrics: &mut ChannelMetrics) -> model::StatusMetrics {
    let time = Instant::now();
    model::StatusMetrics {
        tx_total: metrics.tx.long.sum() as usize,
        tx_avg: metrics.tx.long.average(time),
        tx_current: metrics.tx.short.average(time),
        rx_total: metrics.rx.long.sum() as usize,
        rx_avg: metrics.rx.long.average(time),
        rx_current: metrics.rx.short.average(time),
    }
}

pub async fn connect(client: Client, msg: model::Connect) -> anyhow::Result<FindNodeResponse> {
    log::info!("Connecting to Node: {}", msg.node);

    if msg.reliable_channel {
        let _ = client.forward_reliable(msg.node).await?;
    }

    if msg.transfer_channel {
        let _ = client.forward_transfer(msg.node).await?;
    }

    if !msg.reliable_channel && !msg.transfer_channel {
        let _ = client.forward_unreliable(msg.node).await?;
    }

    lookup(&client, msg.node).await
}

async fn lookup(client: &Client, node_id: NodeId) -> anyhow::Result<FindNodeResponse> {
    let node = client.find_node(node_id).await?;
    Ok(FindNodeResponse {
        identities: node
            .identities
            .into_iter()
            .map(|id| NodeId::try_from(&id.node_id))
            .collect::<Result<Vec<NodeId>, InvalidLengthError>>()?,
        endpoints: node
            .endpoints
            .into_iter()
            .map(|ep| {
                ep.address
                    .parse()
                    .map(|ip: IpAddr| SocketAddr::new(ip, ep.port as u16))
            })
            .collect::<Result<Vec<_>, _>>()?,
        seen: node.seen_ts,
        slot: node.slot,
        encryption: node.supported_encryptions,
    })
}

async fn probes(
    router: Router,
    nodes: Vec<NodeId>,
    choice: Choice,
    legacy: bool,
) -> Vec<model::ProbeResult> {
    let me = router.client.node_id();
    let peers = if nodes.is_empty() {
        let mut peers = std::collections::HashMap::new();
        if choice != Choice::Iroh {
            for (id, alias) in router.client.connected_nodes().await {
                if id != NodeId::default() && !router.state.is_local(id) {
                    peers.insert(id, alias);
                }
            }
        }
        if choice != Choice::YaRelay {
            for session in router.sessions() {
                if !router.state.is_local(session.node_id) {
                    peers.entry(session.node_id).or_insert(None);
                }
            }
        }
        let mut peers = peers.into_iter().collect::<Vec<_>>();
        peers.sort_by_key(|(id, _)| id.into_array());
        peers
    } else {
        nodes.into_iter().map(|id| (id, None)).collect()
    };
    stream::iter(peers)
        .map(|(node_id, node_alias)| {
            let router = router.clone();
            async move {
                let mut route = Route {
                    transport: match choice {
                        Choice::Auto => "unknown",
                        Choice::Iroh => "iroh",
                        Choice::YaRelay => "ya-relay",
                    }
                    .into(),
                    path: "unknown".into(),
                    ..Default::default()
                };
                let limit = Duration::from_secs(10);
                let reliable = async {
                    let start = Instant::now();
                    match tokio::time::timeout(
                        limit,
                        router.reliable_ping(node_id, choice, &mut route),
                    )
                    .await
                    {
                        Ok(Ok(())) => Some(start.elapsed()),
                        Ok(Err(err)) => {
                            route.error = Some(err.to_string());
                            None
                        }
                        Err(_) => {
                            route.error = Some("timeout".into());
                            None
                        }
                    }
                };
                let udp = async {
                    if choice != Choice::Auto && !legacy {
                        return None;
                    }
                    let start = Instant::now();
                    let result = ya_net::from(me)
                        .to(node_id)
                        .service_udp(DIAGNOSTIC)
                        .send(GsbRemotePing {})
                        .timeout(Some(limit))
                        .await;
                    matches!(result, Ok(Ok(Ok(_)))).then(|| start.elapsed())
                };
                let (elapsed, udp_ping) = futures::join!(reliable, udp);
                let tcp_ping = elapsed.filter(|_| route.transport == "ya-relay");
                let is_p2p = router.client.is_p2p(node_id).await;
                model::ProbeResult {
                    legacy: GsbPingResponse {
                        node_id,
                        node_alias,
                        tcp_ping,
                        udp_ping,
                        is_p2p,
                    },
                    route,
                    elapsed_ms: elapsed.map(|d| d.as_secs_f64() * 1000.0),
                }
            }
        })
        .buffered(8)
        .collect()
        .await
}

#[inline]
fn status_err(e: anyhow::Error) -> StatusError {
    StatusError::RuntimeException(e.to_string())
}
