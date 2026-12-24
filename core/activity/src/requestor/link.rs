//! Calls of the requestor to an ExeUnit: over a direct link to it when there
//! is one, otherwise through the provider's daemon as before.

use futures::stream::{Stream, StreamExt};
use ya_service_bus::typed::Endpoint;
use ya_service_bus::{Error, RpcMessage, RpcStreamMessage};

/// `present` is the address of the ExeUnit through the provider's daemon.
pub(crate) async fn send<T: RpcMessage + Unpin>(
    present: &Endpoint,
    activity_id: &str,
    msg: T,
) -> Result<Result<T::Item, T::Error>, Error> {
    #[cfg(feature = "iroh")]
    if let Some(conn) = direct::connection(present, activity_id) {
        match ya_exeunit_link::send(&conn, &msg).await {
            Ok(reply) => return Ok(reply),
            // Open: an `Exec` that reached the ExeUnit before the link failed
            // runs, but its repetition below is refused ("already exists").
            Err(e) => log::warn!("Activity {activity_id}: {e}, calling through the provider"),
        }
    }
    present.call(msg).await
}

pub(crate) fn call_streaming<T: RpcStreamMessage>(
    present: &Endpoint,
    activity_id: &str,
    msg: T,
) -> impl Stream<Item = Result<Result<T::Item, T::Error>, Error>> {
    #[cfg(feature = "iroh")]
    if let Some(conn) = direct::connection(present, activity_id) {
        return ya_exeunit_link::call_streaming(conn, &msg).boxed_local();
    }
    present.call_streaming(msg).boxed_local()
}

/// Drops the link of a destroyed activity.
pub(crate) fn forget(activity_id: &str) {
    #[cfg(feature = "iroh")]
    direct::LINKS.lock().unwrap().remove(activity_id);
}

#[cfg(feature = "iroh")]
mod direct {
    use std::collections::BTreeMap;
    use std::sync::Mutex;
    use std::time::Duration;

    use tokio::sync::OnceCell;
    use ya_core_model::activity::{AddControlMachine, GetExeUnitAddress};
    use ya_exeunit_link::iroh::endpoint::Connection;
    use ya_service_bus::typed::Endpoint;

    const SETUP_TIMEOUT: Duration = Duration::from_secs(30);

    /// The link endpoint of this daemon: the control machine of its
    /// activities. Its key changes with every start of the daemon.
    // It is not the endpoint of the transport between daemons: that one is
    // private to ya-net and relay-only. Joining them is a later iteration.
    static ENDPOINT: OnceCell<ya_exeunit_link::iroh::Endpoint> = OnceCell::const_new();

    /// The link of each activity; `None` while it is set up and after it
    /// failed.
    // Open: an activity that ends without `destroy_activity` keeps its entry
    // until the daemon restarts.
    pub(super) static LINKS: Mutex<BTreeMap<String, Option<Connection>>> =
        Mutex::new(BTreeMap::new());

    /// The link to the ExeUnit of `activity_id`, if it is up.
    ///
    /// The first call for an activity starts the setup and does not wait for
    /// it. A link that could not be set up, or broke, is not set up again:
    /// there is no reconnecting in this iteration.
    pub(super) fn connection(present: &Endpoint, activity_id: &str) -> Option<Connection> {
        if !ya_exeunit_link::enabled() {
            return None;
        }
        let mut links = LINKS.lock().unwrap();
        let Some(link) = links.get_mut(activity_id) else {
            links.insert(activity_id.to_string(), None);
            tokio::task::spawn_local(setup(present.clone(), activity_id.to_string()));
            return None;
        };
        link.take_if(|conn| conn.close_reason().is_some());
        link.clone()
    }

    async fn setup(present: Endpoint, activity_id: String) {
        let link = async {
            let endpoint = ENDPOINT
                .get_or_try_init(|| async {
                    let relays = ya_exeunit_link::golem_relays().await;
                    let endpoint = ya_exeunit_link::bind(relays).await?;
                    // This endpoint only dials.
                    let incoming = endpoint.clone();
                    tokio::task::spawn_local(async move {
                        while let Some(incoming) = incoming.accept().await {
                            incoming.refuse();
                        }
                    });
                    anyhow::Ok(endpoint)
                })
                .await?;
            // A provider without the link answers with an unknown method.
            let get = GetExeUnitAddress {
                activity_id: activity_id.clone(),
            };
            let exe_unit = ya_exeunit_link::parse_ticket(&present.call(get).await??)?;
            let add = AddControlMachine {
                activity_id: activity_id.clone(),
                iroh_public_details: ya_exeunit_link::ticket(endpoint.addr()),
                vpn: Default::default(),
            };
            present.call(add).await??;
            // iroh connects only to the key of the ticket.
            anyhow::Ok(endpoint.connect(exe_unit, ya_exeunit_link::ALPN).await?)
        };
        match tokio::time::timeout(SETUP_TIMEOUT, link).await {
            Ok(Ok(conn)) => {
                log::info!("Activity {activity_id}: direct link to the ExeUnit");
                if let Some(link) = LINKS.lock().unwrap().get_mut(&activity_id) {
                    *link = Some(conn);
                }
            }
            // Not at debug: a release build of yagna has no debug lines.
            Ok(Err(e)) => log::info!("Activity {activity_id}: no link to the ExeUnit: {e}"),
            Err(_) => log::info!("Activity {activity_id}: no link to the ExeUnit: timeout"),
        }
    }
}
