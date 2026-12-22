//! Activity service bus API.
//!
//! Top level objects constitutes public activity API.
//! Local and Exeunit are in dedicated submodules.
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};

use ya_client_model::activity::{
    ActivityState, ActivityUsage, ExeScriptCommand, ExeScriptCommandResult, ExeScriptCommandState,
    RuntimeEvent,
};
use ya_client_model::NodeId;
use ya_service_bus::{RpcMessage, RpcStreamMessage};

/// Public Activity bus address.
///
/// # See also
///  * [`local::BUS_ID`](local/constant.BUS_ID.html)
///  * [`exeunit::bus_id`](exeunit/fn.bus_id.html)
pub const BUS_ID: &str = "/public/activity";

/// Public Exe Unit service bus API.
pub mod exeunit {
    /// Public exeunit bus address for given `activity_id`.
    pub fn bus_id(activity_id: &str) -> String {
        format!("/public/exeunit/{}", activity_id)
    }

    /// Local exeunit bus address for given `activity_id`, for the
    /// provider's yagna only ([`super::local::AdmitRequestorEndpoint`]).
    pub fn local_bus_id(activity_id: &str) -> String {
        format!("/local/exeunit/{}", activity_id)
    }

    /// Public network VPN bus address for given `network_id`.
    pub fn network_id(network_id: &str) -> String {
        format!("/public/vpn/{}", network_id)
    }
}

// --------

/// Create activity. Returns `activity_id`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Create {
    pub provider_id: NodeId,
    pub agreement_id: String,
    pub timeout: Option<f32>,
    // secp256k1 - public key
    #[serde(default)]
    pub requestor_pub_key: Option<Vec<u8>>,
}

impl RpcMessage for Create {
    const ID: &'static str = "CreateActivity";
    type Item = CreateResponseCompat;
    type Error = RpcMessageError;
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateResponse {
    pub activity_id: String,
    pub credentials: Option<local::Credentials>,
    /// The ExeUnit runs an endpoint of its own for the requestor's calls;
    /// the requestor connects to it with `ConnectEndpoint`. Older
    /// requestors skip the unknown key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub endpoint: Option<ExeUnitEndpoint>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum CreateResponseCompat {
    ActivityId(String),
    Response(CreateResponse),
}

impl CreateResponseCompat {
    pub fn activity_id(&self) -> &str {
        match self {
            Self::ActivityId(v) => v.as_ref(),
            Self::Response(r) => r.activity_id.as_ref(),
        }
    }

    pub fn credentials(&self) -> Option<&local::Credentials> {
        match self {
            Self::ActivityId(_) => None,
            Self::Response(r) => r.credentials.as_ref(),
        }
    }

    pub fn endpoint(&self) -> Option<&ExeUnitEndpoint> {
        match self {
            Self::ActivityId(_) => None,
            Self::Response(r) => r.endpoint.as_ref(),
        }
    }
}

impl From<CreateResponseCompat> for CreateResponse {
    fn from(compat: CreateResponseCompat) -> Self {
        match compat {
            CreateResponseCompat::ActivityId(activity_id) => CreateResponse {
                activity_id,
                credentials: None,
                endpoint: None,
            },
            CreateResponseCompat::Response(response) => response,
        }
    }
}

impl From<CreateResponse> for CreateResponseCompat {
    fn from(response: CreateResponse) -> Self {
        CreateResponseCompat::Response(response)
    }
}

/// Destroy activity.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Destroy {
    pub agreement_id: String,
    pub activity_id: String,
    pub timeout: Option<f32>,
}

impl RpcMessage for Destroy {
    const ID: &'static str = "DestroyActivity";
    type Item = ();
    type Error = RpcMessageError;
}

/// Get state of the activity.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GetState {
    pub activity_id: String,
    pub timeout: Option<f32>,
}

impl RpcMessage for GetState {
    const ID: &'static str = "GetActivityState";
    type Item = ActivityState;
    type Error = RpcMessageError;
}

/// Get the activity usage counters.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GetUsage {
    pub activity_id: String,
    pub timeout: Option<f32>,
}

impl RpcMessage for GetUsage {
    const ID: &'static str = "GetActivityUsage";
    type Item = ActivityUsage;
    type Error = RpcMessageError;
}

/// The agreement's requestor connects to the activity's ExeUnit endpoint:
/// the ExeUnit admits the requestor endpoint of `ticket` (in place of any
/// earlier one) and opens its NAT toward it; then the provider answers with
/// a new voucher and the ExeUnit endpoint's current ticket. The first
/// connection and every later one go through this call. `None` if the
/// activity has no endpoint (any more); the requestor then keeps using the
/// provider's yagna, as it does when a provider does not know the call.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConnectEndpoint {
    pub activity_id: String,
    /// The requestor endpoint's iroh endpoint ticket.
    pub ticket: String,
    /// Link protocol versions the requestor speaks.
    pub versions: Vec<u16>,
}

impl RpcMessage for ConnectEndpoint {
    const ID: &'static str = "ConnectActivityEndpoint";
    type Item = Option<EndpointOffer>;
    type Error = RpcMessageError;
}

/// Update remote network configuration
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum VpnControl {
    AddNodes {
        network_id: String,
        nodes: HashMap<String, String>, // IP -> NodeId
    },
    RemoveNodes {
        network_id: String,
        node_ids: HashSet<String>,
    },
}

impl VpnControl {
    pub fn add_node(network_id: String, node_ip: String, node_id: String) -> Self {
        VpnControl::AddNodes {
            network_id,
            nodes: vec![(node_ip, node_id)].into_iter().collect(),
        }
    }

    pub fn remove_node(network_id: String, node_id: String) -> Self {
        VpnControl::RemoveNodes {
            network_id,
            node_ids: vec![(node_id)].into_iter().collect(),
        }
    }
}

impl RpcMessage for VpnControl {
    const ID: &'static str = "VpnControl";
    type Item = ();
    type Error = RpcMessageError;
}

/// Network data
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VpnPacket(pub Vec<u8>);

impl RpcMessage for VpnPacket {
    const ID: &'static str = "VpnPacket";
    type Item = ();
    type Error = RpcMessageError;
}

pub mod sgx {
    use super::*;

    #[derive(Clone, Serialize, Deserialize)]
    #[serde(rename_all = "camelCase")]
    pub struct CallEncryptedService {
        pub activity_id: String,
        pub sender: NodeId,
        pub bytes: Vec<u8>,
    }

    impl RpcMessage for CallEncryptedService {
        const ID: &'static str = "CallEncryptedService";
        type Item = Vec<u8>;
        type Error = RpcMessageError;
    }
}

/// Execute a script within the activity. Returns `batch_id`.
///
/// Commands are executed sequentially.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Exec {
    pub activity_id: String,
    pub batch_id: String,
    pub exe_script: Vec<ExeScriptCommand>,
    pub timeout: Option<f32>,
}

impl RpcMessage for Exec {
    const ID: &'static str = "Exec";
    type Item = String;
    type Error = RpcMessageError;
}

/// Get script execution results.
///
/// Returns vector of results: one for every **already executed** script command.
/// Results are populated upon consecutive exe script commands finish.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GetExecBatchResults {
    pub activity_id: String,
    pub batch_id: String,
    pub timeout: Option<f32>,
    pub command_index: Option<usize>,
}

impl RpcMessage for GetExecBatchResults {
    const ID: &'static str = "GetExecBatchResults";
    type Item = Vec<ExeScriptCommandResult>;
    type Error = RpcMessageError;
}

/// Stream script execution events.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StreamExecBatchResults {
    pub activity_id: String,
    pub batch_id: String,
}

impl RpcStreamMessage for StreamExecBatchResults {
    const ID: &'static str = "StreamExecBatchResults";
    type Item = RuntimeEvent;
    type Error = RpcMessageError;
}

/// Get currently running command and its state.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GetRunningCommand {
    pub activity_id: String,
    pub timeout: Option<f32>,
}

impl RpcMessage for GetRunningCommand {
    const ID: &'static str = "GetRunningCommand";
    type Item = Vec<ExeScriptCommandState>;
    type Error = RpcMessageError;
}

/// In the `Create` answer: the ExeUnit runs an endpoint of its own
/// ([`CreateResponse::endpoint`]).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExeUnitEndpoint {
    /// Link protocol versions the ExeUnit speaks.
    pub versions: Vec<u16>,
}

/// The answer to [`ConnectEndpoint`]: the ExeUnit's iroh endpoint, vouched
/// for by the agreement's provider identity.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EndpointOffer {
    /// `postcard(SignedVoucher)`, see `ya_data_channel::voucher`.
    #[serde(with = "serde_bytes")]
    pub voucher: Vec<u8>,
    /// The ExeUnit endpoint's iroh endpoint ticket.
    pub ticket: String,
    /// Link protocol versions the ExeUnit speaks.
    pub versions: Vec<u16>,
}

/// Local activity bus API (used by ExeUnit).
///
/// Should be accessible only from local service bus (not via net ie. from remote hosts).
pub mod local {
    use super::*;
    use chrono::{DateTime, Utc};
    use std::collections::BTreeMap;
    use ya_client_model::market::Role;

    /// Local activity bus address.
    pub const BUS_ID: &str = "/local/activity";

    /// Set state of the activity.
    #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(rename_all = "camelCase")]
    pub struct Stats {
        pub identity: NodeId,
    }

    #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(rename_all = "camelCase")]
    pub struct StatsResult {
        pub total: BTreeMap<String, u64>,
        pub last_1h: BTreeMap<String, u64>,
        pub last_activity_ts: Option<DateTime<Utc>>,
    }

    impl RpcMessage for Stats {
        const ID: &'static str = "Stats";
        type Item = StatsResult;
        type Error = RpcMessageError;
    }

    /// Set state of the activity.
    #[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
    #[serde(rename_all = "camelCase")]
    pub struct SetState {
        pub activity_id: String,
        pub state: ActivityState,
        pub timeout: Option<f32>,
        #[serde(default)]
        pub credentials: Option<Credentials>,
        /// With `Initialized`: the ID `RegisterEndpoint` answered, if the
        /// ExeUnit's endpoint is still up. Without it the provider drops the
        /// registration. Older yagnas skip the key.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub endpoint_registration: Option<String>,
    }

    impl SetState {
        pub fn new(
            activity_id: String,
            state: ActivityState,
            credentials: Option<Credentials>,
        ) -> Self {
            SetState {
                activity_id,
                state,
                timeout: Default::default(),
                credentials,
                endpoint_registration: None,
            }
        }
    }

    impl RpcMessage for SetState {
        const ID: &'static str = "SetActivityState";
        type Item = ();
        type Error = RpcMessageError;
    }

    #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(rename_all = "camelCase")]
    pub enum Credentials {
        Sgx {
            requestor: Vec<u8>,
            enclave: Vec<u8>,
            // sha3-256
            payload_sha3: [u8; 32],
            enclave_hash: [u8; 32],
            ias_report: String,
            ias_sig: Vec<u8>,
        },
    }

    /// Set usage counters for the activity.
    #[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
    #[serde(rename_all = "camelCase")]
    pub struct SetUsage {
        pub activity_id: String,
        pub usage: ActivityUsage,
        pub timeout: Option<f32>,
    }

    impl RpcMessage for SetUsage {
        const ID: &'static str = "SetActivityUsage";
        type Item = ();
        type Error = RpcMessageError;
    }

    /// Get agreement ID of the activity.
    #[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
    #[serde(rename_all = "camelCase")]
    pub struct GetAgreementId {
        pub activity_id: String,
        pub timeout: Option<f32>,
        pub role: Role,
    }

    impl RpcMessage for GetAgreementId {
        const ID: &'static str = "GetAgreementId";
        type Item = String;
        type Error = RpcMessageError;
    }

    /// The ExeUnit's own endpoint, for the requestor's calls of this
    /// activity. Sent once, before `SetState(Initialized)`; the provider
    /// keeps it, and says so in the `Create` answer if `Initialized`
    /// repeats the registration. Authorized like `SetState`: by knowing the
    /// activity ID.
    #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(rename_all = "camelCase")]
    pub struct RegisterEndpoint {
        pub activity_id: String,
        /// The ExeUnit endpoint's iroh endpoint ticket.
        pub ticket: String,
        pub versions: Vec<u16>,
    }

    impl RpcMessage for RegisterEndpoint {
        const ID: &'static str = "RegisterEndpoint";
        type Item = RegisterEndpointResult;
        type Error = RpcMessageError;
    }

    #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(rename_all = "camelCase")]
    pub enum RegisterEndpointResult {
        /// Provisional: the requestor learns of the endpoint only if
        /// `SetState(Initialized)` repeats `registration_id`.
        #[serde(rename_all = "camelCase")]
        Registered { registration_id: String },
        /// The activity uses the provider's yagna only.
        #[serde(rename_all = "camelCase")]
        Unavailable { reason: String },
    }

    /// A new ticket of an endpoint registered with `RegisterEndpoint`, when
    /// its addresses changed, or its closure. The endpoint stays the same.
    /// Authorized by the registration ID.
    #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(rename_all = "camelCase")]
    pub struct UpdateEndpoint {
        pub activity_id: String,
        pub registration_id: String,
        /// The endpoint's iroh endpoint ticket; `None`: the endpoint
        /// closed.
        #[serde(default)]
        pub ticket: Option<String>,
    }

    impl RpcMessage for UpdateEndpoint {
        const ID: &'static str = "UpdateEndpoint";
        type Item = ();
        type Error = RpcMessageError;
    }

    /// Served by the ExeUnit, at [`super::exeunit::local_bus_id`], for the
    /// provider's yagna: the agreement's requestor connects from the
    /// endpoint of `ticket` (`ConnectEndpoint`). The ExeUnit takes
    /// connections from that endpoint only, in place of any earlier one,
    /// and opens its NAT toward it before it answers with its own current
    /// ticket.
    #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(rename_all = "camelCase")]
    pub struct AdmitRequestorEndpoint {
        pub activity_id: String,
        /// The requestor endpoint's iroh endpoint ticket.
        pub ticket: String,
    }

    impl RpcMessage for AdmitRequestorEndpoint {
        const ID: &'static str = "AdmitRequestorEndpoint";
        /// The ExeUnit endpoint's ticket now.
        type Item = String;
        type Error = RpcMessageError;
    }
}

/// Error message for activity service bus API.
#[derive(thiserror::Error, Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum RpcMessageError {
    #[error("Service error: {0}")]
    Service(String),
    #[error("Activity API error: {0}")]
    Activity(String),
    #[error("Bad request: {0}")]
    BadRequest(String),
    #[error("Usage limit exceeded: {0}")]
    UsageLimitExceeded(String),
    #[error("Not found: {0}")]
    NotFound(String),
    #[error("Forbidden: {0}")]
    Forbidden(String),
    #[error("Timeout")]
    Timeout,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::de::DeserializeOwned;
    use std::sync::Mutex;
    use ya_service_bus::serialization;

    /// The messages as they are in 0.18.2.
    mod old {
        use serde::{Deserialize, Serialize};
        use ya_client_model::activity::ActivityState;
        use ya_client_model::NodeId;

        #[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
        #[serde(rename_all = "camelCase")]
        pub struct Create {
            pub provider_id: NodeId,
            pub agreement_id: String,
            pub timeout: Option<f32>,
            // secp256k1 - public key
            #[serde(default)]
            pub requestor_pub_key: Option<Vec<u8>>,
        }

        #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
        #[serde(rename_all = "camelCase")]
        pub struct CreateResponse {
            pub activity_id: String,
            pub credentials: Option<Credentials>,
        }

        #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
        #[serde(untagged)]
        pub enum CreateResponseCompat {
            ActivityId(String),
            Response(CreateResponse),
        }

        #[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
        #[serde(rename_all = "camelCase")]
        pub struct SetState {
            pub activity_id: String,
            pub state: ActivityState,
            pub timeout: Option<f32>,
            #[serde(default)]
            pub credentials: Option<Credentials>,
        }

        #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
        #[serde(rename_all = "camelCase")]
        pub enum Credentials {
            Sgx {
                requestor: Vec<u8>,
                enclave: Vec<u8>,
                // sha3-256
                payload_sha3: [u8; 32],
                enclave_hash: [u8; 32],
                ias_report: String,
                ias_sig: Vec<u8>,
            },
        }
    }

    /// The bus compresses bodies or not by a process wide switch (the net
    /// turns it on). Every encode here holds this lock.
    static COMPRESS: Mutex<()> = Mutex::new(());

    /// A body as the bus writes it.
    fn encode<T: Serialize>(value: &T, compress: bool) -> Vec<u8> {
        let _guard = COMPRESS.lock().unwrap_or_else(|e| e.into_inner());
        serialization::CONFIG.set_compress(compress);
        let body = serialization::to_vec(value);
        serialization::CONFIG.set_compress(false);
        body.unwrap()
    }

    /// A reply body as the bus writes it: the handler's result.
    fn reply<T: Serialize>(item: T, compress: bool) -> Vec<u8> {
        encode(&Ok::<_, RpcMessageError>(item), compress)
    }

    fn decode<T: DeserializeOwned>(body: &[u8]) -> T {
        serialization::from_slice(body).unwrap()
    }

    fn endpoint() -> ExeUnitEndpoint {
        ExeUnitEndpoint {
            versions: vec![2, 3],
        }
    }

    fn offer() -> EndpointOffer {
        EndpointOffer {
            voucher: (0..200u8).collect(),
            ticket: format!("endpoint{}", "a".repeat(100)),
            versions: vec![3],
        }
    }

    /// `Create` is the request of 0.18.2, byte for byte, in every case;
    /// each side reads the other's.
    #[test]
    fn create_request_is_unchanged() {
        let provider_id: NodeId = "0x95369fc6fd02afeca110b9c32a21fb8ad899ee0a"
            .parse()
            .unwrap();
        for compress in [false, true] {
            for timeout in [None, Some(30.0)] {
                for requestor_pub_key in [None, Some(vec![2; 33])] {
                    let new = Create {
                        provider_id,
                        agreement_id: "g1".into(),
                        timeout,
                        requestor_pub_key: requestor_pub_key.clone(),
                    };
                    let old = old::Create {
                        provider_id,
                        agreement_id: "g1".into(),
                        timeout,
                        requestor_pub_key,
                    };
                    assert_eq!(encode(&new, compress), encode(&old, compress));
                    let back: Create = decode(&encode(&old, compress));
                    assert_eq!(back, new);
                    let back: old::Create = decode(&encode(&new, compress));
                    assert_eq!(back, old);
                }
            }
        }
    }

    /// The same credentials as the new and the old type: none, and SGX.
    fn credentials() -> [(Option<local::Credentials>, Option<old::Credentials>); 2] {
        let sgx = local::Credentials::Sgx {
            requestor: vec![1, 2, 3],
            enclave: vec![4, 5],
            payload_sha3: [6; 32],
            enclave_hash: [7; 32],
            ias_report: "report".into(),
            ias_sig: vec![8; 16],
        };
        let sgx_old = old::Credentials::Sgx {
            requestor: vec![1, 2, 3],
            enclave: vec![4, 5],
            payload_sha3: [6; 32],
            enclave_hash: [7; 32],
            ias_report: "report".into(),
            ias_sig: vec![8; 16],
        };
        [(None, None), (Some(sgx), Some(sgx_old))]
    }

    /// Without an endpoint the answer is byte for byte the old one.
    #[test]
    fn create_answer_without_endpoint_is_unchanged() {
        for compress in [false, true] {
            for (credentials, old_credentials) in credentials() {
                let new = CreateResponseCompat::Response(CreateResponse {
                    activity_id: "a1".into(),
                    credentials,
                    endpoint: None,
                });
                let old = old::CreateResponseCompat::Response(old::CreateResponse {
                    activity_id: "a1".into(),
                    credentials: old_credentials,
                });
                assert_eq!(encode(&new, compress), encode(&old, compress));
                assert_eq!(reply(new, compress), reply(old, compress));
            }
            assert_eq!(
                reply(CreateResponseCompat::ActivityId("a1".into()), compress),
                reply(old::CreateResponseCompat::ActivityId("a1".into()), compress)
            );
        }
    }

    /// An old requestor skips the endpoint; a new one reads it back.
    #[test]
    fn old_reads_create_answer_with_endpoint() {
        for compress in [false, true] {
            for (credentials, old_credentials) in credentials() {
                let new = CreateResponseCompat::Response(CreateResponse {
                    activity_id: "a1".into(),
                    credentials,
                    endpoint: Some(endpoint()),
                });
                let expected = old::CreateResponseCompat::Response(old::CreateResponse {
                    activity_id: "a1".into(),
                    credentials: old_credentials,
                });

                let old: old::CreateResponseCompat = decode(&encode(&new, compress));
                assert_eq!(old, expected, "compress {compress}");
                let old: Result<old::CreateResponseCompat, RpcMessageError> =
                    decode(&reply(new.clone(), compress));
                assert_eq!(old.unwrap(), expected, "compress {compress}");

                let back: Result<CreateResponseCompat, RpcMessageError> =
                    decode(&reply(new.clone(), compress));
                let back = back.unwrap();
                assert_eq!(back, new);
                assert_eq!(back.endpoint(), Some(&endpoint()));
            }
        }
    }

    /// A new requestor reads both forms of an old provider's answer.
    #[test]
    fn new_reads_old_create_answer() {
        for compress in [false, true] {
            for (credentials, old_credentials) in credentials() {
                let old = old::CreateResponseCompat::Response(old::CreateResponse {
                    activity_id: "a1".into(),
                    credentials: old_credentials,
                });
                let expected = CreateResponseCompat::Response(CreateResponse {
                    activity_id: "a1".into(),
                    credentials,
                    endpoint: None,
                });

                let new: CreateResponseCompat = decode(&encode(&old, compress));
                assert_eq!(new, expected, "compress {compress}");
                let new: Result<CreateResponseCompat, RpcMessageError> =
                    decode(&reply(old, compress));
                let new = new.unwrap();
                assert_eq!(new, expected, "compress {compress}");
                assert_eq!(new.endpoint(), None);
            }

            let new: Result<CreateResponseCompat, RpcMessageError> = decode(&reply(
                old::CreateResponseCompat::ActivityId("a1".into()),
                compress,
            ));
            let new = new.unwrap();
            assert_eq!(new, CreateResponseCompat::ActivityId("a1".into()));
            assert_eq!(new.endpoint(), None);
            assert_eq!(CreateResponse::from(new).endpoint, None);
        }
    }

    /// Without a registration `SetState` is the old message; each side
    /// reads the other's.
    #[test]
    fn set_state_registration_compat() {
        let initialized = || {
            ActivityState::from(ya_client_model::activity::StatePair(
                ya_client_model::activity::State::Initialized,
                None,
            ))
        };
        for compress in [false, true] {
            for (credentials, old_credentials) in credentials() {
                let mut new = local::SetState::new("a1".into(), initialized(), credentials);
                let old = old::SetState {
                    activity_id: "a1".into(),
                    state: initialized(),
                    timeout: None,
                    credentials: old_credentials,
                };
                assert_eq!(encode(&new, compress), encode(&old, compress));
                let back: local::SetState = decode(&encode(&old, compress));
                assert_eq!(back, new);

                new.endpoint_registration = Some("r1".into());
                let read: old::SetState = decode(&encode(&new, compress));
                assert_eq!(read, old, "compress {compress}");
                let back: local::SetState = decode(&encode(&new, compress));
                assert_eq!(back.endpoint_registration.as_deref(), Some("r1"));
            }
        }
    }

    /// `ConnectEndpoint` is new (an older provider answers it with a bus
    /// error): its request and every form of its answer read back, also
    /// with keys a later version may add.
    #[test]
    fn connect_endpoint_compat() {
        /// A later requestor's request.
        #[derive(Serialize)]
        #[serde(rename_all = "camelCase")]
        struct LaterRequest {
            activity_id: String,
            ticket: String,
            versions: Vec<u16>,
            max_age: u32,
        }
        /// A later provider's offer.
        #[derive(Clone, Serialize)]
        #[serde(rename_all = "camelCase")]
        struct LaterOffer {
            #[serde(with = "serde_bytes")]
            voucher: Vec<u8>,
            ticket: String,
            versions: Vec<u16>,
            relay_hint: String,
        }

        for compress in [false, true] {
            let request = ConnectEndpoint {
                activity_id: "a1".into(),
                ticket: "endpointabc".into(),
                versions: vec![3],
            };
            let back: ConnectEndpoint = decode(&encode(&request, compress));
            assert_eq!(back, request);
            let later = LaterRequest {
                activity_id: "a1".into(),
                ticket: "endpointabc".into(),
                versions: vec![3],
                max_age: 5,
            };
            let back: ConnectEndpoint = decode(&encode(&later, compress));
            assert_eq!(back, request, "compress {compress}");

            for answer in [Some(offer()), None] {
                let back: Result<Option<EndpointOffer>, RpcMessageError> =
                    decode(&reply(answer.clone(), compress));
                assert_eq!(back.unwrap(), answer, "compress {compress}");
            }
            let later = LaterOffer {
                voucher: offer().voucher,
                ticket: offer().ticket,
                versions: offer().versions,
                relay_hint: "relay".into(),
            };
            let back: Result<Option<EndpointOffer>, RpcMessageError> =
                decode(&reply(Some(later), compress));
            assert_eq!(back.unwrap(), Some(offer()), "compress {compress}");
            let back: Result<Option<EndpointOffer>, RpcMessageError> = decode(&encode(
                &Err::<Option<EndpointOffer>, _>(RpcMessageError::Forbidden("no".into())),
                compress,
            ));
            assert!(matches!(back, Err(RpcMessageError::Forbidden(_))));
        }
    }

    /// The local calls between the provider's yagna and the ExeUnit read
    /// back: the registration and its answers, the updates with a ticket
    /// and without one (the endpoint closed), the admission and its answer.
    #[test]
    fn local_endpoint_calls_compat() {
        for compress in [false, true] {
            let register = local::RegisterEndpoint {
                activity_id: "a1".into(),
                ticket: "endpointabc".into(),
                versions: vec![3],
            };
            let back: local::RegisterEndpoint = decode(&encode(&register, compress));
            assert_eq!(back, register);
            for answer in [
                local::RegisterEndpointResult::Registered {
                    registration_id: "r1".into(),
                },
                local::RegisterEndpointResult::Unavailable {
                    reason: "no".into(),
                },
            ] {
                let back: Result<local::RegisterEndpointResult, RpcMessageError> =
                    decode(&reply(answer.clone(), compress));
                assert_eq!(back.unwrap(), answer, "compress {compress}");
            }
            for ticket in [Some("endpointabc".to_string()), None] {
                let msg = local::UpdateEndpoint {
                    activity_id: "a1".into(),
                    registration_id: "r1".into(),
                    ticket,
                };
                let back: local::UpdateEndpoint = decode(&encode(&msg, compress));
                assert_eq!(back, msg, "compress {compress}");
            }
            let admit = local::AdmitRequestorEndpoint {
                activity_id: "a1".into(),
                ticket: "endpointabc".into(),
            };
            let back: local::AdmitRequestorEndpoint = decode(&encode(&admit, compress));
            assert_eq!(back, admit);
            let back: Result<String, RpcMessageError> =
                decode(&reply("endpointdef".to_string(), compress));
            assert_eq!(back.unwrap(), "endpointdef");
        }
    }
}
