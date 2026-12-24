//! The ExeUnit's own iroh endpoint and the control machines admitted to it.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use ya_core_model::activity::{
    AddControlMachine, Exec, GetExecBatchResults, StreamExecBatchResults,
};
use ya_exeunit_link::iroh::{Endpoint, EndpointId};
use ya_service_bus::{RpcMessage, RpcStreamMessage};

/// What a control machine may call over its connection. VPN and file transfer
/// stay on GSB, and a control machine cannot admit another one.
const METHODS: &[&str] = &[
    <Exec as RpcMessage>::ID,
    <GetExecBatchResults as RpcMessage>::ID,
    <StreamExecBatchResults as RpcStreamMessage>::ID,
];
// There is no RemoveControlMachine (not approved): the key of a requestor's
// daemon stays admitted after that daemon restarts, until the activity ends,
// and each restart takes one more of these places.
const MAX_CONTROL_MACHINES: usize = 4;

struct ControlMachine {
    /// Who admitted it. Its calls reach the handlers as calls of that caller.
    caller: String,
    /// Its ticket and VPN addresses, only stored in this iteration.
    #[allow(dead_code)]
    details: AddControlMachine,
}

type Admitted = HashMap<EndpointId, ControlMachine>;

pub(crate) struct Link {
    endpoint: Endpoint,
    admitted: Rc<RefCell<Admitted>>,
}

impl Link {
    /// Opens the endpoint and serves the calls of admitted machines to the
    /// handlers bound at `bus_addr`.
    // Open: every ExeUnit with an activity opens the endpoint, also when no
    // requestor ever asks for its address. iroh opens NAT by itself once
    // both sides reach a relay; nothing more is done about NAT here.
    pub async fn start(bus_addr: String) -> Option<Link> {
        if !ya_exeunit_link::enabled() {
            return None;
        }
        let relays = ya_exeunit_link::golem_relays().await;
        let endpoint = ya_exeunit_link::bind(relays)
            .await
            .inspect_err(|e| log::warn!("Cannot open the ExeUnit link endpoint: {e}"))
            .ok()?;
        log::info!("ExeUnit link endpoint: {}", endpoint.id());

        let admitted = Rc::new(RefCell::new(Admitted::new()));
        let callers = admitted.clone();
        let caller = move |key: &EndpointId| callers.borrow().get(key).map(|m| m.caller.clone());
        let serve = ya_exeunit_link::serve(endpoint.clone(), bus_addr, METHODS, caller);
        tokio::task::spawn_local(serve);
        Some(Link { endpoint, admitted })
    }

    pub fn ticket(&self) -> String {
        ya_exeunit_link::ticket(self.endpoint.addr())
    }

    pub fn admit(&self, caller: String, details: AddControlMachine) -> Result<(), String> {
        admit(&mut self.admitted.borrow_mut(), caller, details)
    }
}

/// Admits the key of the ticket in `details`. A key admitted before keeps its
/// place and gets the new details.
fn admit(
    admitted: &mut Admitted,
    caller: String,
    details: AddControlMachine,
) -> Result<(), String> {
    let key = ya_exeunit_link::parse_ticket(&details.iroh_public_details)
        .map_err(|e| e.to_string())?
        .id;
    if admitted.len() >= MAX_CONTROL_MACHINES && !admitted.contains_key(&key) {
        return Err(format!(
            "{MAX_CONTROL_MACHINES} control machines admitted already"
        ));
    }
    admitted.insert(key, ControlMachine { caller, details });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use ya_exeunit_link::iroh::{EndpointAddr, SecretKey};

    fn key(seed: u8) -> EndpointId {
        SecretKey::from_bytes(&[seed; 32]).public()
    }

    fn details(seed: u8, vpn_ip: &str) -> AddControlMachine {
        AddControlMachine {
            activity_id: "activity".into(),
            iroh_public_details: ya_exeunit_link::ticket(EndpointAddr::new(key(seed))),
            vpn: [("net".to_string(), vpn_ip.to_string())].into(),
        }
    }

    #[test]
    fn keys_are_added_up_to_the_limit_and_refreshed() {
        let mut admitted = Admitted::new();
        for seed in 0..MAX_CONTROL_MACHINES as u8 {
            admit(&mut admitted, "requestor".into(), details(seed, "10.0.0.1")).unwrap();
        }
        assert!(admit(&mut admitted, "requestor".into(), details(100, "10.0.0.1")).is_err());
        assert!(!admitted.contains_key(&key(100)));

        admit(&mut admitted, "other".into(), details(0, "10.0.0.2")).unwrap();
        assert_eq!(admitted.len(), MAX_CONTROL_MACHINES);
        assert_eq!(admitted[&key(0)].caller, "other");
        assert_eq!(admitted[&key(0)].details, details(0, "10.0.0.2"));
    }

    #[test]
    fn only_a_ticket_is_admitted() {
        let mut no_ticket = details(0, "10.0.0.1");
        no_ticket.iroh_public_details = key(0).to_string();
        assert!(admit(&mut Admitted::new(), "requestor".into(), no_ticket).is_err());
    }
}
