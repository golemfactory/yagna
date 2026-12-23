use ya_client_model::node_id::ParseError;
use ya_client_model::NodeId;
use ya_service_bus::{typed as bus, RpcMessage};

use serde::{Deserialize, Serialize};
use ya_service_bus::typed::Endpoint;

pub const BUS_ID: &str = "/net";
pub const BUS_ID_UDP: &str = "/udp/net";
pub const BUS_ID_TRANSFER: &str = "/transfer/net";

// TODO: replace with dedicated endpoint/service descriptor with enum for visibility
pub const PUBLIC_PREFIX: &str = "/public";

pub const DIAGNOSTIC: &str = "/public/diagnostic/net";

/// TODO: fill docs
///
pub mod local {
    use std::net::SocketAddr;
    use std::time::Duration;

    use serde::de::DeserializeOwned;
    use serde::{Deserialize, Serialize};

    use crate::net::GenericNetError;
    use ya_client_model::NodeId;
    use ya_service_bus::RpcMessage;

    pub const BUS_ID: &str = "/local/net";

    pub trait BroadcastMessage: Serialize + DeserializeOwned {
        const TOPIC: &'static str;
    }

    #[derive(Serialize, Deserialize)]
    pub struct SendBroadcastStub {
        pub id: Option<String>,
        pub topic: String,
    }

    #[derive(Serialize, Deserialize)]
    pub struct SendBroadcastMessage<M> {
        id: Option<String>,
        topic: String,
        body: M,
    }

    impl<M: BroadcastMessage> SendBroadcastMessage<M> {
        pub fn new(body: M) -> Self {
            let id = None;
            let topic = M::TOPIC.to_owned();
            Self { id, topic, body }
        }

        pub fn body(&self) -> &M {
            &self.body
        }
    }

    impl<M> SendBroadcastMessage<M> {
        pub fn topic(&self) -> &str {
            self.topic.as_ref()
        }

        pub fn set_id(&mut self, id: String) {
            self.id = Some(id)
        }
    }

    impl<M: Send + Sync + Serialize + DeserializeOwned + 'static> RpcMessage
        for SendBroadcastMessage<M>
    {
        const ID: &'static str = "SendBroadcastMessage";
        type Item = ();
        type Error = ();
    }

    #[derive(Clone, Debug, Serialize, Deserialize, Eq, PartialEq, Hash)]
    #[serde(rename_all = "camelCase")]
    pub struct Subscribe {
        topic: String,
        endpoint: String,
    }

    impl Subscribe {
        pub fn topic(&self) -> &str {
            self.topic.as_ref()
        }

        pub fn endpoint(&self) -> &str {
            self.endpoint.as_ref()
        }
    }

    pub trait ToEndpoint<M: BroadcastMessage> {
        fn into_subscribe_msg(endpoint: impl Into<String>) -> Subscribe;
    }

    impl<M: BroadcastMessage> ToEndpoint<M> for M {
        fn into_subscribe_msg(endpoint: impl Into<String>) -> Subscribe {
            let topic = M::TOPIC.to_owned();
            let endpoint = endpoint.into();
            Subscribe { topic, endpoint }
        }
    }

    impl RpcMessage for Subscribe {
        const ID: &'static str = "Subscribe";
        type Item = u64;
        type Error = SubscribeError;
    }

    #[derive(thiserror::Error, Clone, Debug, Serialize, Deserialize)]
    #[serde(rename_all = "camelCase")]
    pub enum SubscribeError {
        #[error("{0}")]
        RuntimeException(String),
    }

    #[derive(thiserror::Error, Debug)]
    pub enum BindBroadcastError {
        #[error(transparent)]
        SubscribeError(#[from] SubscribeError),
        #[error(transparent)]
        GsbError(#[from] ya_service_bus::error::Error),
    }

    #[derive(thiserror::Error, Clone, Debug, Serialize, Deserialize)]
    pub enum StatusError {
        #[error("{0}")]
        RuntimeException(String),
    }

    #[derive(Clone, Debug, Serialize, Deserialize, Eq, PartialEq, Hash)]
    #[serde(rename_all = "camelCase")]
    pub struct Status {}

    #[derive(Clone, Debug, Serialize, Deserialize)]
    #[serde(rename_all = "camelCase")]
    pub struct StatusMetrics {
        pub tx_total: usize,
        pub tx_current: f32,
        pub tx_avg: f32,
        pub rx_total: usize,
        pub rx_current: f32,
        pub rx_avg: f32,
    }

    #[derive(Clone, Debug, Serialize, Deserialize)]
    #[serde(rename_all = "camelCase")]
    pub struct StatusResponse {
        pub node_id: NodeId,
        pub listen_address: Option<SocketAddr>,
        pub public_address: Option<SocketAddr>,
        pub sessions: usize,
        pub metrics: StatusMetrics,
    }

    impl RpcMessage for Status {
        const ID: &'static str = "Status";
        type Item = StatusResponse;
        type Error = StatusError;
    }

    /// Local relay configuration, independent of endpoint connectivity and publication.
    #[derive(Clone, Debug, Serialize, Deserialize)]
    pub struct IrohRelayStatus {}

    impl RpcMessage for IrohRelayStatus {
        const ID: &'static str = "IrohRelayStatus";
        type Item = IrohRelayStatusResponse;
        type Error = StatusError;
    }

    #[derive(Clone, Debug, Serialize, Deserialize)]
    #[serde(rename_all = "camelCase")]
    pub struct IrohRelayStatusResponse {
        pub relay_source: IrohRelaySource,
        pub relay_urls: Vec<String>,
    }

    #[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
    #[serde(rename_all = "kebab-case")]
    pub enum IrohRelaySource {
        NotBuilt,
        Disabled,
        Pending,
        GolemDns,
        Public,
        Custom,
    }

    #[derive(Clone, Debug, Serialize, Deserialize, Eq, PartialEq, Hash)]
    #[serde(rename_all = "camelCase")]
    pub struct Sessions {}

    // New local RPCs leave the RC1 wire format and the remote service untouched.
    #[derive(Copy, Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
    #[serde(rename_all = "kebab-case")]
    pub enum TransportChoice {
        Auto,
        Iroh,
        YaRelay,
    }

    #[derive(Clone, Debug, Default, Serialize, Deserialize)]
    #[serde(rename_all = "camelCase")]
    pub struct IrohStatus {
        pub endpoint: String,
        pub endpoint_id: Option<String>,
        pub relay_source: Option<IrohRelaySource>,
        pub relay_urls: Vec<String>,
        pub advertised_relays: Vec<String>,
        pub publication: String,
        pub acknowledged_at: Option<String>,
        pub acknowledgement_age_ms: Option<u64>,
        pub last_error: Option<String>,
        pub retry_after_ms: Option<u64>,
        pub connections: usize,
        pub active_streams: usize,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub inbound: Option<IrohPoolStatus>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub outbound: Option<IrohPoolStatus>,
    }

    #[derive(Clone, Debug, Default, Serialize, Deserialize)]
    #[serde(rename_all = "camelCase")]
    pub struct IrohPoolStatus {
        pub connections: usize,
        pub draining: usize,
        pub max_connections: usize,
        pub high_water_mark: usize,
        pub handshakes: usize,
        pub max_handshakes: usize,
    }

    #[derive(Clone, Debug, Serialize, Deserialize)]
    #[serde(rename_all = "camelCase")]
    pub struct PeerTicket {
        pub status: String,
        pub endpoint_id: Option<String>,
        pub relay_urls: Vec<String>,
    }

    #[derive(Clone, Debug, Serialize, Deserialize)]
    #[serde(rename_all = "camelCase")]
    pub struct IrohSession {
        pub local_id: NodeId,
        #[serde(default)]
        pub local_ids: Vec<NodeId>,
        #[serde(default)]
        pub remote_ids: Vec<NodeId>,
        pub node_id: NodeId,
        pub default_id: NodeId,
        pub endpoint_id: String,
        #[serde(default)]
        pub direction: String,
        #[serde(default)]
        pub draining: bool,
        pub path: String,
        pub age_ms: u64,
        pub active_streams: usize,
        pub sent_bytes: u64,
        pub received_bytes: u64,
        pub rtt_ms: Option<f64>,
    }

    #[derive(Clone, Debug, Default, Serialize, Deserialize)]
    #[serde(rename_all = "camelCase")]
    pub struct Route {
        pub transport: String,
        pub path: String,
        pub setup_ms: f64,
        pub reused: bool,
        pub fallback_reason: Option<String>,
        pub error: Option<String>,
    }

    #[derive(Clone, Debug, Serialize, Deserialize)]
    #[serde(rename_all = "camelCase")]
    pub struct RouteSnapshot {
        pub local_id: NodeId,
        pub node_id: NodeId,
        pub channel: String,
        pub direction: String,
        pub diagnostic: bool,
        pub decided_at: String,
        pub active_rpcs: usize,
        pub current_path: Option<String>,
        pub decision: Route,
    }

    #[derive(Clone, Debug, Serialize, Deserialize)]
    pub struct ProbeResult {
        pub legacy: GsbPingResponse,
        pub route: Route,
        pub elapsed_ms: Option<f64>,
    }

    #[derive(Clone, Debug, Serialize, Deserialize)]
    pub struct PreparedRoute {
        pub route: Route,
        pub node: Option<FindNodeResponse>,
    }

    macro_rules! net_rpc {
        ($name:ident { $($field:ident: $ty:ty),* } => $result:ty) => {
            #[derive(Clone, Debug, Serialize, Deserialize)]
            pub struct $name { $(pub $field: $ty),* }
            impl RpcMessage for $name {
                const ID: &'static str = stringify!($name);
                type Item = $result;
                type Error = StatusError;
            }
        };
    }

    net_rpc!(TransportStatus {} => IrohStatus);
    net_rpc!(TransportSessions {} => Vec<IrohSession>);
    net_rpc!(TransportRoutes { node: Option<NodeId> } => Vec<RouteSnapshot>);
    net_rpc!(TransportFind { node: NodeId } => PeerTicket);
    net_rpc!(TransportPing { node: Option<NodeId>, transport: TransportChoice } => Vec<ProbeResult>);
    net_rpc!(TransportConnect { node: NodeId, transport: TransportChoice } => PreparedRoute);

    impl RpcMessage for Sessions {
        const ID: &'static str = "Sessions";
        type Item = Vec<SessionResponse>;
        type Error = StatusError;
    }

    #[derive(Clone, Debug, Serialize, Deserialize)]
    #[serde(rename_all = "camelCase")]
    pub struct SessionResponse {
        pub node_id: Option<NodeId>,
        pub id: String,
        pub session_type: String,
        pub remote_address: SocketAddr,
        pub seen: Duration,
        pub duration: Duration,
        pub ping: Duration,
        pub metrics: StatusMetrics,
    }

    #[derive(Clone, Debug, Serialize, Deserialize, Eq, PartialEq, Hash)]
    #[serde(rename_all = "camelCase")]
    pub struct Sockets {}

    impl RpcMessage for Sockets {
        const ID: &'static str = "Sockets";
        type Item = Vec<SocketResponse>;
        type Error = StatusError;
    }

    #[derive(Clone, Debug, Serialize, Deserialize)]
    #[serde(rename_all = "camelCase")]
    pub struct SocketResponse {
        pub protocol: String,
        pub state: String,
        pub local_port: String,
        pub remote_addr: String,
        pub remote_port: String,
        pub metrics: StatusMetrics,
    }

    #[derive(Clone, Debug, Serialize, Deserialize, Eq, PartialEq, Hash)]
    #[serde(rename_all = "camelCase")]
    pub struct FindNode {
        pub node_id: String,
    }

    impl RpcMessage for FindNode {
        const ID: &'static str = "FindNode";
        type Item = FindNodeResponse;
        type Error = StatusError;
    }

    #[derive(Clone, Debug, Serialize, Deserialize)]
    #[serde(rename_all = "camelCase")]
    pub struct FindNodeResponse {
        pub identities: Vec<NodeId>,
        pub endpoints: Vec<SocketAddr>,
        pub seen: u64,
        pub slot: u32,
        pub encryption: Vec<String>,
    }

    /// Measures time between sending GSB message and getting response.
    /// This is different from session ping, because it takes into account
    /// Virtual TCP overhead. Moreover we can measure ping between Nodes
    /// using `ya-relay-server` for communication.
    #[derive(Clone, Debug, Serialize, Deserialize, Eq, PartialEq, Hash)]
    #[serde(rename_all = "camelCase")]
    pub struct GsbPing {
        pub nodes: Vec<NodeId>,
    }

    impl RpcMessage for GsbPing {
        const ID: &'static str = "GsbPing";
        type Item = Vec<GsbPingResponse>;
        type Error = StatusError;
    }

    #[derive(Clone, Debug, Serialize, Deserialize)]
    #[serde(rename_all = "camelCase")]
    pub struct GsbPingResponse {
        pub node_id: NodeId,
        pub node_alias: Option<NodeId>,
        pub tcp_ping: Option<Duration>,
        pub udp_ping: Option<Duration>,
        pub is_p2p: bool,
    }

    #[derive(Clone, Debug, Serialize, Deserialize, Eq, PartialEq, Hash)]
    #[serde(rename_all = "camelCase")]
    pub struct Connect {
        pub node: NodeId,
        /// Node will be added to neighborhood and kept until next update.
        pub keep: bool,
        /// Virtual TCP connection will be created.
        /// If non of flags `reliable_channel` and `transfer_channel` will be set, only
        /// sessions will be established. If Nodes require relay forwarding,
        /// no session will be established.
        pub reliable_channel: bool,
        /// Virtual TCP connection used for transfers will be created.
        pub transfer_channel: bool,
    }

    impl RpcMessage for Connect {
        const ID: &'static str = "Connect";
        type Item = FindNodeResponse;
        type Error = GenericNetError;
    }

    #[derive(Clone, Debug, Serialize, Deserialize, Eq, PartialEq, Hash)]
    #[serde(rename_all = "camelCase")]
    pub struct Disconnect {
        pub node: NodeId,
    }

    impl RpcMessage for Disconnect {
        const ID: &'static str = "Disconnect";
        type Item = ();
        type Error = GenericNetError;
    }

    #[derive(Clone, Serialize, Deserialize)]
    #[serde(rename_all = "camelCase")]
    pub struct NewNeighbour;

    impl BroadcastMessage for NewNeighbour {
        const TOPIC: &'static str = "new-neighbour";
    }

    #[derive(Clone, Serialize, Deserialize)]
    #[serde(rename_all = "camelCase")]
    pub struct Shutdown;

    impl RpcMessage for Shutdown {
        const ID: &'static str = "Shutdown";
        type Item = ();
        type Error = GenericNetError;
    }

    #[derive(Clone, Debug, Serialize, Deserialize, Eq, PartialEq, Hash)]
    #[serde(rename_all = "camelCase")]
    pub struct ListNeighbours {
        pub size: u32,
    }

    impl RpcMessage for ListNeighbours {
        const ID: &'static str = "ListNeighbours";
        type Item = Vec<NodeId>;
        type Error = StatusError;
    }
}

/// For documentation check local::GsbPing
#[derive(Clone, Debug, Serialize, Deserialize, Eq, PartialEq, Hash)]
#[serde(rename_all = "camelCase")]
pub struct GsbRemotePing {}

impl RpcMessage for GsbRemotePing {
    const ID: &'static str = "GsbRemotePing";
    type Item = GsbRemotePing;
    type Error = GenericNetError;
}

#[derive(thiserror::Error, Debug, Serialize, Deserialize)]
#[error("{0}")]
pub struct GenericNetError(pub String);

#[derive(thiserror::Error, Debug)]
pub enum NetApiError {
    #[error("service bus address should have {} prefix: {0}", PUBLIC_PREFIX)]
    PublicPrefixNeeded(String),
    #[error("NodeId parse error: {0}")]
    NodeIdParseError(#[from] ParseError),
}

pub trait TryRemoteEndpoint {
    fn try_service(&self, bus_addr: &str) -> Result<bus::Endpoint, NetApiError>;
}

impl TryRemoteEndpoint for NodeId {
    fn try_service(&self, bus_addr: &str) -> Result<bus::Endpoint, NetApiError> {
        if !bus_addr.starts_with(PUBLIC_PREFIX) {
            return Err(NetApiError::PublicPrefixNeeded(bus_addr.into()));
        }
        let exported_part = &bus_addr[PUBLIC_PREFIX.len()..];
        let net_bus_addr = format!("{}/{:?}{}", BUS_ID, self, exported_part);
        Ok(bus::service(net_bus_addr))
    }
}

impl TryRemoteEndpoint for &str {
    fn try_service(&self, bus_addr: &str) -> Result<bus::Endpoint, NetApiError> {
        self.parse::<NodeId>()?.try_service(bus_addr)
    }
}

pub struct NetSrc {
    src: NodeId,
}

pub struct NetDst {
    src: NodeId,
    dst: NodeId,
}

pub fn from(src: NodeId) -> NetSrc {
    NetSrc { src }
}

impl NetSrc {
    pub fn to(&self, dst: NodeId) -> NetDst {
        NetDst { src: self.src, dst }
    }
}

#[inline]
pub fn net_service(service: impl ToString) -> String {
    format!("{}/{}", BUS_ID, service.to_string())
}

#[inline]
pub fn net_service_udp(service: impl ToString) -> String {
    format!("{}/{}", BUS_ID_UDP, service.to_string())
}

#[inline]
pub fn net_transfer_service(service: impl ToString) -> String {
    format!("{}/{}", BUS_ID_TRANSFER, service.to_string())
}

fn extract_exported_part(local_service_addr: &str) -> &str {
    assert!(local_service_addr.starts_with(PUBLIC_PREFIX));
    &local_service_addr[PUBLIC_PREFIX.len()..]
}

pub trait RemoteEndpoint {
    fn service(&self, bus_addr: &str) -> bus::Endpoint;
    fn service_udp(&self, bus_addr: &str) -> bus::Endpoint;
    fn service_transfer(&self, bus_addr: &str) -> bus::Endpoint;
}

impl RemoteEndpoint for NodeId {
    fn service(&self, bus_addr: &str) -> bus::Endpoint {
        bus::service(format!(
            "{}{}",
            net_service(self),
            extract_exported_part(bus_addr)
        ))
    }

    fn service_udp(&self, bus_addr: &str) -> Endpoint {
        bus::service(format!(
            "{}{}",
            net_service_udp(self),
            extract_exported_part(bus_addr)
        ))
    }

    fn service_transfer(&self, bus_addr: &str) -> Endpoint {
        bus::service(format!(
            "{}{}",
            net_transfer_service(self),
            extract_exported_part(bus_addr)
        ))
    }
}

impl RemoteEndpoint for NetDst {
    fn service(&self, bus_addr: &str) -> bus::Endpoint {
        bus::service(format!(
            "/from/{}/to/{}{}",
            self.src,
            self.dst,
            extract_exported_part(bus_addr)
        ))
    }

    fn service_udp(&self, bus_addr: &str) -> Endpoint {
        bus::service(format!(
            "/udp/from/{}/to/{}{}",
            self.src,
            self.dst,
            extract_exported_part(bus_addr)
        ))
    }

    fn service_transfer(&self, bus_addr: &str) -> Endpoint {
        bus::service(format!(
            "/transfer/from/{}/to/{}{}",
            self.src,
            self.dst,
            extract_exported_part(bus_addr)
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ok_try_service_on_public() {
        "0xbabe000000000000000000000000000000000000"
            .try_service("/public/x")
            .unwrap();
    }

    #[test]
    fn err_try_service_on_non_public() {
        let result = "0xbabe000000000000000000000000000000000000".try_service("/zima/x");
        assert!(result.is_err());
        assert_eq!(
            result.err().unwrap().to_string(),
            "service bus address should have /public prefix: /zima/x".to_string()
        )
    }

    #[test]
    fn err_try_service_on_non_node_id() {
        assert!("lato".try_service("/zima/x").is_err());
    }

    #[test]
    fn ok_try_service_on_node_id() {
        let node_id: NodeId = "0xbabe000000000000000000000000000000000000"
            .parse()
            .unwrap();
        node_id.try_service("/public/x").unwrap();
    }

    #[test]
    fn err_try_service_on_node_id_and_non_public() {
        let node_id: NodeId = "0xbabe000000000000000000000000000000000000"
            .parse()
            .unwrap();
        assert!(node_id.try_service("/zima/x").is_err());
    }

    #[test]
    fn ok_net_node_id() {
        let node_id: NodeId = "0xbabe000000000000000000000000000000000000"
            .parse()
            .unwrap();
        assert_eq!(
            net_service(node_id),
            "/net/0xbabe000000000000000000000000000000000000".to_string()
        );
    }

    #[test]
    fn test_transfer_service() {
        let node_id: NodeId = "0xbabe000000000000000000000000000000000000"
            .parse()
            .unwrap();
        assert_eq!(
            node_id.service_transfer("/public/zima/x").addr(),
            "/transfer/net/0xbabe000000000000000000000000000000000000/zima/x"
        );
    }
}
