use std::collections::{BTreeSet, HashMap};
use std::net::IpAddr;
use std::str::FromStr;
use std::time::Duration;

use actix::prelude::*;
use futures::channel::oneshot::Canceled;
use futures::channel::{mpsc, oneshot};
use futures::{future, future::BoxFuture, Future, FutureExt, SinkExt, StreamExt};
use smoltcp::iface::Route;
use smoltcp::wire::{EthernetAddress, IpAddress, IpCidr, IpEndpoint};
use tokio_stream::wrappers::UnboundedReceiverStream;
use uuid::Uuid;

use crate::message::*;
use crate::stack::{self, Stack, TCP_CONN_TIMEOUT};
use crate::Result;

use ya_core_model::activity::{VpnControl, VpnPacket};
use ya_core_model::NodeId;
use ya_service_bus::typed::{self, Endpoint};
use ya_service_bus::{actix_rpc, RpcEndpoint, RpcEnvelope, RpcRawCall};
use ya_utils_networking::vpn::common::{to_ip, to_net};
use ya_utils_networking::vpn::stack::EgressReceiver;
use ya_utils_networking::vpn::*;

pub struct VpnSupervisor {
    networks: HashMap<String, Addr<Vpn>>,
    blueprints: HashMap<String, ya_client_model::net::Network>,
    ownership: HashMap<NodeId, BTreeSet<String>>,
    arbiter: Arbiter,
}

impl Default for VpnSupervisor {
    fn default() -> Self {
        Self {
            networks: Default::default(),
            blueprints: Default::default(),
            ownership: Default::default(),
            arbiter: Arbiter::new(),
        }
    }
}

impl VpnSupervisor {
    pub fn get_networks(&self, node_id: &NodeId) -> Vec<ya_client_model::net::Network> {
        self.ownership
            .get(node_id)
            .map(|networks| {
                networks
                    .iter()
                    .filter_map(|id| self.blueprints.get(id.as_str()))
                    .cloned()
                    .collect()
            })
            .unwrap_or_default()
    }

    pub fn get_network(&self, node_id: &NodeId, network_id: &str) -> Result<Addr<Vpn>> {
        self.owner(node_id, network_id)?;
        self.vpn(network_id)
    }

    pub fn get_blueprint(
        &self,
        node_id: &NodeId,
        network_id: &str,
    ) -> Result<ya_client_model::net::Network> {
        self.owner(node_id, network_id)?;
        self.blueprints
            .get(network_id)
            .cloned()
            .ok_or(Error::NetNotFound)
    }

    pub async fn create_network(
        &mut self,
        node_id: NodeId,
        network: ya_client_model::net::NewNetwork,
    ) -> Result<ya_client_model::net::Network> {
        let net = to_net(&network.ip, network.mask.as_ref())?;
        let node_ip = IpCidr::new(
            net.hosts()
                .next()
                .ok_or_else(|| Error::Other("No IP address found".into()))?
                .into(),
            net.prefix_len(),
        );

        let net_id = Uuid::new_v4().to_simple().to_string();
        let net_ip = IpCidr::new(net.addr().into(), net.prefix_len());

        log::info!("Creating network: {net_id} ({net_ip})");

        let net_gw = match network
            .gateway
            .as_ref()
            .map(|g| IpAddr::from_str(g))
            .transpose()?
        {
            Some(gw) => gw,
            None => net
                .hosts()
                .next()
                .ok_or_else(|| Error::NetCidr(net.addr(), net.prefix_len()))?,
        };

        let vpn_net = Network::new(&net_id, net);

        let actor = self
            .arbiter
            .spawn_ext(async move {
                let vpn = Vpn::new(
                    node_id,
                    vpn_net,
                    create_stack_network(node_ip, net_ip, net_gw)?,
                );
                Ok::<_, Error>(vpn.start())
            })
            .await?;

        let network = ya_client_model::net::Network {
            id: net_id.clone(),
            ip: net_ip.to_string(),
            mask: net.netmask().to_string(),
            gateway: net_gw.to_string(),
        };

        self.networks.insert(net_id.clone(), actor);
        self.blueprints.insert(net_id.clone(), network.clone());
        self.ownership.entry(node_id).or_default().insert(net_id);

        Ok(network)
    }

    pub fn remove_network<'a>(
        &mut self,
        node_id: &NodeId,
        network_id: &str,
    ) -> Result<BoxFuture<'a, Result<()>>> {
        log::info!("Removing network: {network_id}");

        self.owner(node_id, network_id)?;
        let vpn = self.networks.remove(network_id).ok_or(Error::NetNotFound)?;
        self.blueprints.remove(network_id);
        self.remove_ownership(node_id, network_id);
        self.forward(vpn, Shutdown {})
    }

    fn remove_ownership(&mut self, node_id: &NodeId, network_id: &str) {
        if let Some(ownership) = self.ownership.get_mut(node_id) {
            ownership.remove(network_id);
            if ownership.is_empty() {
                self.ownership.remove(node_id);
            }
        }
    }

    pub fn remove_node<'a>(
        &mut self,
        node_id: &NodeId,
        network_id: &str,
        id: String,
    ) -> Result<BoxFuture<'a, Result<()>>> {
        log::info!("Removing Node: {id} from network: {network_id}");

        self.owner(node_id, network_id)?;
        let vpn = self.vpn(network_id)?;
        self.forward(vpn, RemoveNode { id })
    }

    fn forward<'a, M, T>(
        &self,
        vpn: Addr<Vpn>,
        msg: M,
    ) -> Result<BoxFuture<'a, <M as Message>::Result>>
    where
        Vpn: Handler<M>,
        M: Message<Result = std::result::Result<T, Error>> + Send + 'static,
        <M as Message>::Result: Send + 'static,
        T: Send + 'static,
    {
        Ok(Box::pin(async move {
            match vpn.send(msg).await {
                Ok(r) => r,
                Err(_) => Err(Error::NetNotFound),
            }
        }))
    }

    fn vpn(&self, network_id: &str) -> Result<Addr<Vpn>> {
        self.networks
            .get(network_id)
            .cloned()
            .ok_or(Error::NetNotFound)
    }

    fn owner(&self, node_id: &NodeId, network_id: &str) -> Result<()> {
        self.ownership
            .get(node_id)
            .map(|s| s.contains(network_id))
            .ok_or(Error::NetNotFound)?
            .then_some(())
            .ok_or(Error::Forbidden)
    }
}

pub struct Vpn {
    node_id: String,
    vpn: Network<network::DuoEndpoint<Endpoint>>,
    stack_network: Stack,
    connections_tcp: HashMap<stack::ConnectionMeta, InternalTcpConnection>,
    connections_raw: HashMap<RawSocketDesc, InternalRawConnection>,
}

impl Vpn {
    pub fn new(
        node_id: NodeId,
        vpn: Network<network::DuoEndpoint<Endpoint>>,
        stack_network: Stack,
    ) -> Self {
        Self {
            node_id: node_id.to_string(),
            vpn,
            stack_network,
            connections_tcp: Default::default(),
            connections_raw: Default::default(),
        }
    }
}

impl Actor for Vpn {
    type Context = Context<Self>;

    fn started(&mut self, ctx: &mut Self::Context) {
        let id = self.vpn.id();
        let vpn_url = gsb_local_url(id);
        let addr = ctx.address();
        ctx.spawn(self.stack_network.clone().run().into_actor(self));

        actix_rpc::bind(&vpn_url, addr.clone().recipient());
        actix_rpc::bind_raw(&format!("{vpn_url}/raw"), addr.clone().recipient());

        let egress_rx = self
            .stack_network
            .egress_receiver()
            .expect("Egress receiver already taken");

        vpn_egress_handler(egress_rx, addr, id.clone())
            .into_actor(self)
            .spawn(ctx);

        log::info!("VPN {id} started");
    }

    fn stopping(&mut self, _: &mut Self::Context) -> Running {
        log::warn!("Stopping VPN {}", self.vpn.id());
        Running::Stop
    }

    fn stopped(&mut self, ctx: &mut Self::Context) {
        let id = self.vpn.id().clone();
        let vpn_url = gsb_local_url(&id);

        async move {
            let _ = typed::unbind(&vpn_url).await;
            let _ = typed::unbind(&format!("{vpn_url}/raw")).await;
            log::info!("VPN {id} stopped");
        }
        .into_actor(self)
        .wait(ctx);
    }
}

impl Handler<GetAddresses> for Vpn {
    type Result = <GetAddresses as Message>::Result;

    fn handle(&mut self, _: GetAddresses, _: &mut Self::Context) -> Self::Result {
        Ok(self
            .stack_network
            .addresses()
            .into_iter()
            .map(|ip| ya_client_model::net::Address { ip: ip.to_string() })
            .collect())
    }
}

impl Handler<AddAddress> for Vpn {
    type Result = <AddAddress as Message>::Result;

    fn handle(&mut self, msg: AddAddress, _: &mut Self::Context) -> Self::Result {
        log::info!(
            "Network: {} assigning new ip address: {} for identity: {}",
            self.vpn.id(),
            msg.address,
            self.node_id
        );

        let ip: IpAddr = msg.address.parse()?;

        let net = self.vpn.as_ref();
        if !net.contains(&ip) {
            return Err(Error::NetAddrMismatch(ip));
        }

        let cidr = IpCidr::new(IpAddress::from(ip), net.prefix_len());
        if !cidr.address().is_unicast() && !cidr.address().is_unspecified() {
            return Err(Error::IpAddrNotAllowed(ip));
        }

        self.stack_network.add_address(cidr)?;
        self.vpn.add_address(&msg.address)?;
        Ok(())
    }
}

impl Handler<GetNodes> for Vpn {
    type Result = <GetNodes as Message>::Result;

    fn handle(&mut self, _: GetNodes, _: &mut Self::Context) -> Self::Result {
        Ok(self
            .vpn
            .nodes()
            .iter()
            .flat_map(|(id, ips)| {
                ips.iter()
                    .map(|ip| ya_client_model::net::Node {
                        id: id.clone(),
                        ip: ip.to_string(),
                    })
                    .collect::<Vec<_>>()
            })
            .collect())
    }
}

impl Handler<AddNode> for Vpn {
    type Result = <AddNode as Message>::Result;

    fn handle(&mut self, msg: AddNode, _: &mut Self::Context) -> Self::Result {
        log::info!("Adding Node: {} to network: {}", msg.address, self.vpn.id());

        let ip = to_ip(&msg.address)?;

        match self.vpn.add_node(ip, &msg.id, gsb_remote_url) {
            Ok(_) | Err(Error::IpAddrTaken(_)) => {}
            Err(err) => return Err(err),
        }

        let vpn_id = self.vpn.id().clone();
        let futs = self
            .vpn
            .endpoints()
            .values()
            .cloned()
            .map(|e| {
                e.tcp.send(VpnControl::AddNodes {
                    network_id: vpn_id.clone(),
                    nodes: vec![(msg.address.clone(), msg.id.clone())]
                        .into_iter()
                        .collect(),
                })
            })
            .collect::<Vec<_>>();

        tokio::task::spawn_local(async move {
            let _ = future::join_all(futs).await;
        });

        Ok(())
    }
}

impl Handler<RemoveNode> for Vpn {
    type Result = <RemoveNode as Message>::Result;

    fn handle(&mut self, msg: RemoveNode, _: &mut Self::Context) -> Self::Result {
        self.vpn.remove_node(&msg.id);

        let vpn_id = self.vpn.id().clone();
        let futs = self
            .vpn
            .endpoints()
            .values()
            .cloned()
            .map(|e| {
                e.tcp.send(VpnControl::RemoveNodes {
                    network_id: vpn_id.clone(),
                    node_ids: vec![msg.id.clone()].into_iter().collect(),
                })
            })
            .collect::<Vec<_>>();

        tokio::task::spawn_local(async move {
            let _ = future::join_all(futs).await;
        });

        Ok(())
    }
}

impl Handler<ConnectTcp> for Vpn {
    type Result = ActorResponse<Self, Result<UserTcpConnection>>;

    fn handle(&mut self, msg: ConnectTcp, _: &mut Self::Context) -> Self::Result {
        let remote = match to_ip(&msg.address) {
            Ok(ip) => IpEndpoint::new(ip.into(), msg.port),
            Err(err) => return ActorResponse::reply(Err(err)),
        };

        let vpn_id = self.vpn.id().clone();
        log::info!(
            "VPN {}: connecting ({}) to {:?}",
            vpn_id,
            msg.protocol,
            remote
        );

        let network = self.stack_network.clone();

        let fut = async move { network.connect(remote, TCP_CONN_TIMEOUT).await }
            .into_actor(self)
            .map(move |result, this, ctx| {
                let stack_connection = result?;
                log::info!("VPN {}: connected (tcp) to {:?}", vpn_id, remote);
                let vpn = ctx.address().recipient();

                let (tx, rx) = mpsc::channel(1);

                let reader =
                    vpn_ingress_handler(this.stack_network.clone(), stack_connection, tx.clone())
                        .into_actor(this)
                        .map(move |reason, _, ctx| {
                            ctx.address().do_send(DisconnectTcp {
                                desc: stack_connection.meta,
                                reason,
                            });
                        });

                let (egress_tx, egress_rx) = mpsc::unbounded();
                let writer =
                    vpn_egress_writer(this.stack_network.clone(), stack_connection, egress_rx)
                        .into_actor(this)
                        .map(move |result, this, ctx| {
                            if let Err(e) = result {
                                log::warn!(
                                    "[vpn: {}] error while sending egress Packet to stack at remote: {} err: {}",
                                    stack_connection.meta.remote,
                                    this.vpn.id(),
                                    e
                                );

                                ctx.address().do_send(DisconnectTcp {
                                    desc: stack_connection.meta,
                                    reason: DisconnectReason::ConnectionError,
                                });
                            }
                        });

                this.connections_tcp.insert(
                    stack_connection.meta,
                    InternalTcpConnection {
                        stack_connection,
                        ingress_tx: tx,
                        egress_tx,
                        reader: ctx.spawn(reader),
                        writer: ctx.spawn(writer),
                    },
                );

                Ok(UserTcpConnection {
                    vpn,
                    rx,
                    stack_connection,
                })
            });

        ActorResponse::r#async(fut)
    }
}

impl Handler<ConnectRaw> for Vpn {
    type Result = ActorResponse<Self, Result<UserRawConnection>>;

    fn handle(&mut self, msg: ConnectRaw, _: &mut Self::Context) -> Self::Result {
        //todo: nicer checks without converting to string and back
        let raw_socket_desc = msg.raw_socket_desc;
        let remote = match to_ip(&raw_socket_desc.dst_addr.to_string()) {
            Ok(ip) => ip,
            Err(err) => return ActorResponse::reply(Err(err)),
        };
        let local = match to_ip(&raw_socket_desc.src_addr.to_string()) {
            Ok(ip) => ip,
            Err(err) => return ActorResponse::reply(Err(err)),
        };

        log::info!(
            "VPN {}: connecting (raw) from {} to {}",
            self.vpn.id(),
            local,
            remote
        );

        let (tx, rx) = mpsc::channel(1);

        self.connections_raw
            .insert(raw_socket_desc, InternalRawConnection { src_tx: tx });

        ActorResponse::reply(Ok(UserRawConnection { rx }))
    }
}

impl Handler<DisconnectTcp> for Vpn {
    type Result = <DisconnectTcp as Message>::Result;

    fn handle(&mut self, msg: DisconnectTcp, ctx: &mut Self::Context) -> Self::Result {
        match self.connections_tcp.remove(&msg.desc) {
            Some(mut connection) => {
                log::info!(
                    "Dropping connection to {:?}: {:?}",
                    msg.desc.remote,
                    msg.reason
                );

                connection.ingress_tx.close_channel();
                ctx.cancel_future(connection.reader);
                ctx.cancel_future(connection.writer);

                self.stack_network.disconnect(connection.stack_connection);

                Ok(())
            }
            None => Err(Error::ConnectionError(format!(
                "no connection to remote: {:?}",
                msg.desc.remote
            ))),
        }
    }
}

impl Handler<DisconnectRaw> for Vpn {
    type Result = <DisconnectRaw as Message>::Result;

    fn handle(&mut self, msg: DisconnectRaw, _: &mut Self::Context) -> Self::Result {
        match self.connections_raw.remove(&msg.raw_socket_desc) {
            Some(mut _connection) => {
                log::info!(
                    "Dropping raw connection {:?}: {:?}",
                    msg.raw_socket_desc,
                    msg.reason
                );
                Ok(())
            }
            None => {
                log::error!(
                    "Cannot disconnect, no raw connection found: {:?}",
                    msg.raw_socket_desc
                );
                Err(Error::ConnectionError(format!(
                    "Cannot disconnect, no raw connection found: {:?}",
                    msg.raw_socket_desc
                )))
            }
        }
    }
}

/// Handle egress packet from the user
impl Handler<Packet> for Vpn {
    type Result = ActorResponse<Self, Result<()>>;

    fn handle(&mut self, pkt: Packet, _: &mut Self::Context) -> Self::Result {
        match self.connections_tcp.get(&pkt.meta) {
            Some(connection) => {
                ya_packet_trace::packet_trace!("Vpn::Tx::Handler<Packet>::1", { &pkt.data });

                // Replied to at once: the websocket that sent the packet must not
                // wait for room in the stack, or it would pass nothing on to its
                // client meanwhile. The connection's writer sends the packets in order.
                ActorResponse::reply(
                    connection
                        .egress_tx
                        .unbounded_send(pkt.data)
                        .map_err(|e| Error::Other(e.to_string())),
                )
            }
            None => ActorResponse::reply(Err(Error::ConnectionError(format!(
                "no connection to remote: {:?}",
                pkt.meta.remote
            )))),
        }
    }
}

/// Handle ingress packet from the network
impl Handler<RpcEnvelope<VpnPacket>> for Vpn {
    type Result = ActorResponse<Self, <RpcEnvelope<VpnPacket> as Message>::Result>;

    fn handle(&mut self, msg: RpcEnvelope<VpnPacket>, _: &mut Self::Context) -> Self::Result {
        self.stack_network.receive(msg.into_inner().0);
        self.stack_network.poll();
        ActorResponse::reply(Ok(()))
    }
}

impl Handler<RpcRawCall> for Vpn {
    type Result = ActorResponse<Self, std::result::Result<Vec<u8>, ya_service_bus::Error>>;

    fn handle(&mut self, msg: RpcRawCall, _: &mut Self::Context) -> Self::Result {
        #[cfg(feature = "trace-raw-packets")]
        let packet_no = {
            use std::sync::atomic::{AtomicU64, Ordering};
            static PACKET_NO: AtomicU64 = AtomicU64::new(0);
            let packet_no = PACKET_NO.fetch_add(1, Ordering::Relaxed);
            log::info!("Get raw call message from {} {}", msg.caller, packet_no);
            packet_no
        };

        if !self.connections_raw.is_empty() {
            let connection_raw = self
                .connections_raw
                .iter()
                .find(|(raw_sock, _)| raw_sock.dst_id == msg.caller);

            if let Some((raw_socket_desc, connection)) = connection_raw {
                let payload = msg.body;
                #[cfg(feature = "trace-raw-packets")]
                log::info!("VPN: sending raw packet to connection.src_tx {}", packet_no);

                //Forward packet into raw connection (VpnRawSocket)
                //look for impl StreamHandler<Vec<u8>> for VpnRawSocket
                let raw_socket_desc: RawSocketDesc = (*raw_socket_desc).clone();
                let mut src_tx = connection.src_tx.clone();
                let fut = async move {
                    tokio::time::timeout(Duration::from_millis(300), src_tx.send(payload)).await
                }
                .into_actor(self)
                .map(move |res, self2, ctx| {
                    {
                        let res = match res {
                            Ok(res) => res,
                            Err(_) => {
                                log::warn!("VPN: timeout on sent to raw endpoint");
                                return Err(ya_service_bus::error::Error::RemoteError(
                                    self2.node_id.clone(),
                                    "VPN: timeout on sent to raw endpoint".into(),
                                ));
                            }
                        };
                        #[cfg(feature = "trace-raw-packets")]
                        log::info!(
                            "VPN: raw packet has been sent to connection.src_tx {}",
                            packet_no
                        );
                        res.map_err(|e| {
                            log::error!(
                                "VPN {}: cannot sent into raw endpoint: {e}",
                                self2.node_id
                            );
                            ctx.address().do_send(DisconnectRaw {
                                raw_socket_desc,
                                reason: DisconnectReason::SinkClosed,
                            });

                            ya_service_bus::error::Error::RemoteError(
                                self2.node_id.clone(),
                                format!("VPN: cannot sent into raw endpoint: {e}"),
                            )
                        })
                    }
                    .map(|_| Vec::new())
                });
                return ActorResponse::r#async(fut);
            }
            #[cfg(feature = "trace-raw-packets")]
            log::info!(
                "VPN {}: cannot find RAW connection, passing to stack",
                self.vpn.id()
            );
        }

        //Default behavior - forward packet into stack
        self.stack_network.receive(msg.body);
        self.stack_network.poll();

        ActorResponse::reply(Ok(Vec::new()))
    }
}

/// Handle egress event from stack
impl Handler<Egress> for Vpn {
    type Result = ActorResponse<Self, Result<()>>;

    fn handle(&mut self, msg: Egress, _: &mut Self::Context) -> Self::Result {
        let frame = msg.event.payload.into_vec();

        // packet tracing is also done when the packet data is no longer available,
        // so we have to make a temporary copy. This incurs no runtime overhead on builds
        // without the feature packet-trace-enable.
        #[cfg(feature = "packet-trace-enable")]
        let payload = ya_packet_trace::try_extract_from_ip_frame(&frame);

        ya_packet_trace::packet_trace_maybe!("Vpn::Tx::Handler<Egress>::1", { &payload });

        log::debug!("[vpn] egress -> runtime packet {} B", frame.len());

        match self.vpn.endpoint(msg.event.remote) {
            Some(endpoint) => {
                let fut = endpoint
                    .udp
                    .push_raw_as(&self.node_id, frame)
                    .map(|r| match r {
                        Ok(_) => Ok(()),
                        Err(e) => Err(Error::Other(e.to_string())),
                    })
                    .map(move |r| {
                        ya_packet_trace::packet_trace_maybe!("Vpn::Tx::Handler<Egress>::2", {
                            &payload
                        });

                        r
                    });

                ActorResponse::r#async(fut.into_actor(self))
            }
            None => {
                log::debug!("No endpoint for egress packet");
                ActorResponse::reply(Ok(()))
            }
        }
    }
}

impl Handler<Shutdown> for Vpn {
    type Result = <Shutdown as Message>::Result;

    fn handle(&mut self, _: Shutdown, ctx: &mut Self::Context) -> Self::Result {
        ctx.stop();
        Ok(())
    }
}

#[derive(Debug, Clone)]
struct InternalTcpConnection {
    pub stack_connection: stack::Connection,
    pub ingress_tx: mpsc::Sender<Vec<u8>>,
    /// Packets from the websocket wait here for room in the stack.
    /// Without a limit, as they waited in ya-relay-stack before.
    pub egress_tx: mpsc::UnboundedSender<Vec<u8>>,
    pub reader: SpawnHandle,
    pub writer: SpawnHandle,
}

#[derive(Debug, Clone)]
struct InternalRawConnection {
    pub src_tx: mpsc::Sender<Vec<u8>>,
}

/// Forwards what a connection receives to its websocket. Data is taken from
/// the socket once the websocket has taken the data before, so a slow websocket
/// closes the TCP window of its own connection and holds up no other.
async fn vpn_ingress_handler(
    stack: Stack,
    connection: stack::Connection,
    mut ingress_tx: mpsc::Sender<Vec<u8>>,
) -> DisconnectReason {
    while let Some(payload) = stack.recv(connection).await {
        ya_packet_trace::packet_trace!("Vpn::Tx::Handler<Ingress>", { &payload });

        if ingress_tx.send(payload).await.is_err() {
            return DisconnectReason::SinkClosed;
        }
    }
    DisconnectReason::SocketClosed
}

/// Sends the packets of a connection's websocket to the stack, one at a time:
/// the next one starts when the one before is in the socket's send buffer.
async fn vpn_egress_writer(
    stack: Stack,
    connection: stack::Connection,
    mut egress_rx: mpsc::UnboundedReceiver<Vec<u8>>,
) -> Result<()> {
    while let Some(data) = egress_rx.next().await {
        // packet tracing is also done when the packet data is no longer available,
        // so we have to make a temporary copy. This incurs no runtime overhead on builds
        // without the feature packet-trace-enable.
        #[cfg(feature = "packet-trace-enable")]
        let data_trace = data.clone();

        stack.send(data, connection).await?;

        ya_packet_trace::packet_trace!("Vpn::Tx::Handler<Packet>::2", { &data_trace });
    }
    Ok(())
}

async fn vpn_egress_handler(rx: EgressReceiver, addr: Addr<Vpn>, vpn_id: String) {
    let mut rx = UnboundedReceiverStream::new(rx);
    while let Some(event) = rx.next().await {
        if let Err(e) = addr.send(Egress { event }).await {
            log::error!(
                "[vpn: {}] egress event handler returned error: {}",
                vpn_id,
                e
            );
        }
    }

    log::warn!("[vpn: {}] egress handler stopped", vpn_id);
}

fn net_route(net: IpCidr, gateway: IpAddr) -> Route {
    Route {
        cidr: net,
        via_router: gateway.into(),
        preferred_until: None,
        expires_at: None,
    }
}

fn gsb_local_url(net_id: &str) -> String {
    format!("/public/vpn/{}", net_id)
}

fn gsb_remote_url(node_id: &str, net_id: &str) -> network::DuoEndpoint<Endpoint> {
    network::DuoEndpoint {
        tcp: typed::service(format!("/net/{}/vpn/{}", node_id, net_id)),
        udp: typed::service(format!("/udp/net/{}/vpn/{}/raw", node_id, net_id)),
    }
}

trait ArbiterExt {
    fn spawn_ext<'a, F, T, E>(&self, f: F) -> BoxFuture<'a, std::result::Result<T, E>>
    where
        F: Future<Output = std::result::Result<T, E>> + Send + 'static,
        T: Send + 'static,
        E: Send + From<Canceled> + 'static;
}

impl ArbiterExt for Arbiter {
    fn spawn_ext<'a, F, T, E>(&self, f: F) -> BoxFuture<'a, std::result::Result<T, E>>
    where
        F: Future<Output = std::result::Result<T, E>> + Send + 'static,
        T: Send + 'static,
        E: Send + From<Canceled> + 'static,
    {
        let (tx, rx) = oneshot::channel();

        let tx_fut = async move {
            let _ = tx.send(f.await);
        };
        let rx_fut = rx.then(|r| async move {
            match r {
                Ok(r) => r,
                Err(e) => Err(e.into()),
            }
        });

        self.spawn(tx_fut);
        Box::pin(rx_fut)
    }
}

fn create_ethernet_addr(ip: IpCidr) -> Result<EthernetAddress> {
    match ip.address() {
        IpAddress::Ipv4(ip4) => {
            let ip4 = ip4.octets();
            Ok(EthernetAddress([
                0xA0, 0x13, ip4[0], ip4[1], ip4[2], ip4[3],
            ]))
        }
        IpAddress::Ipv6(ip6) => {
            let ip6 = ip6.octets();
            Ok(EthernetAddress([
                0xA0, 0x13, ip6[12], ip6[13], ip6[14], ip6[15],
            ]))
        }
    }
}

fn create_stack_network(
    node_ip: IpCidr,
    network_ip: IpCidr,
    network_gateway: IpAddr,
) -> Result<Stack> {
    let ethernet_addr = create_ethernet_addr(node_ip)?;
    let route = net_route(network_ip, network_gateway);

    Ok(Stack::new(ethernet_addr, node_ip, route))
}

#[cfg(test)]
mod tests {
    use crate::network::VpnSupervisor;
    use ya_client_model::net::NewNetwork;
    use ya_core_model::NodeId;

    #[actix_rt::test]
    async fn create_remove_network() -> anyhow::Result<()> {
        let node_id = NodeId::default();

        let mut supervisor = VpnSupervisor::default();
        let network = supervisor
            .create_network(
                node_id,
                NewNetwork {
                    ip: "10.0.0.0".to_string(),
                    mask: None,
                    gateway: None,
                },
            )
            .await?;

        supervisor.get_network(&node_id, &network.id)?;
        supervisor
            .remove_network(&node_id, &network.id)?
            .await
            .unwrap();

        Ok(())
    }

    #[actix_rt::test]
    async fn create_remove_2_networks() -> anyhow::Result<()> {
        let node_id = NodeId::default();

        let mut supervisor = VpnSupervisor::default();
        let network1 = supervisor
            .create_network(
                node_id,
                NewNetwork {
                    ip: "10.0.0.0".to_string(),
                    mask: None,
                    gateway: None,
                },
            )
            .await?;
        let network2 = supervisor
            .create_network(
                node_id,
                NewNetwork {
                    ip: "10.1.0.0".to_string(),
                    mask: None,
                    gateway: None,
                },
            )
            .await?;

        assert!(supervisor.get_network(&node_id, &network1.id).is_ok());
        assert!(supervisor.get_network(&node_id, &network2.id).is_ok());

        supervisor
            .remove_network(&node_id, &network1.id)?
            .await
            .unwrap();

        assert!(supervisor.get_network(&node_id, &network1.id).is_err());
        assert!(supervisor.get_network(&node_id, &network2.id).is_ok());
        Ok(())
    }
}
