//! Direct link between a control machine and an ExeUnit.
//!
//! Each side opens an iroh endpoint with a fresh key that is kept in memory
//! only. Its address is a ticket: the public key, the relay and the direct
//! addresses. The tickets are exchanged over GSB (`GetExeUnitAddress`,
//! `AddControlMachine`), then the control machine connects straight to the
//! ExeUnit, which takes only the keys it was told to admit.
//!
//! A call owns one QUIC stream. The request is two frames: the id of the
//! method and the message, serialized as for GSB. The reply is what the GSB
//! handler of the ExeUnit answers, one frame for a plain call and one per
//! item for a streaming call. A failed call resets its stream. Frames carry
//! a length prefix ([`LengthDelimitedCodec`] with its defaults).

pub use iroh;

use std::time::Duration;

use anyhow::Context;
use futures::{SinkExt, Stream, StreamExt, TryFutureExt};
use iroh::endpoint::{presets, Connection, PortmapperConfig, RecvStream, SendStream};
use iroh::{Endpoint, EndpointAddr, EndpointId, RelayConfig, RelayMode, RelayUrl};
use iroh_tickets::endpoint::EndpointTicket;
use tokio::time::timeout;
use tokio_util::codec::{FramedRead, FramedWrite, LengthDelimitedCodec};
use ya_service_bus::{serialization, untyped as bus, Error, RpcMessage, RpcStreamMessage};
use ya_utils_networking::resolver;

/// Carries the version of the link protocol.
pub const ALPN: &[u8] = b"golem/exeunit-link/1";
/// Relays and direct addresses in a ticket, ours or a peer's.
const MAX_TICKET_ADDRS: usize = 24;
/// Longest ticket of a peer that is decoded, in characters.
const MAX_TICKET_LEN: usize = 4096;
const LOOKUP_TIMEOUT: Duration = Duration::from_secs(3);
/// How long a new endpoint waits for its relay, so that its ticket is full.
const RELAY_TIMEOUT: Duration = Duration::from_secs(5);

/// The link follows the switch of the iroh transport between daemons.
// Open: ya-net keeps its reader of this variable private. An ExeUnit sees the
// variable only if ya-provider runs with it.
pub fn enabled() -> bool {
    matches!(
        std::env::var("YA_NET_IROH_ENABLED").as_deref(),
        Err(std::env::VarError::NotPresent) | Ok("true" | "1")
    )
}

/// Golem's iroh relays, from the SRV record that the transport between
/// daemons reads (`core/net/src/hybrid/iroh.rs`).
// Open: that lookup is private to ya-net, so the record is read again here,
// without its checks of the host names and without its fallback to iroh's
// public relays: with no record an endpoint has direct addresses only.
// Whether an ExeUnit should look the relay up itself or be told by the
// provider is not settled.
pub async fn golem_relays() -> RelayMode {
    let lookup = resolver::resolve_yagna_srv_targets("_iroh_relay._tcp");
    let targets = match timeout(LOOKUP_TIMEOUT, lookup).await {
        Ok(Ok(targets)) => targets,
        _ => {
            log::warn!("ExeUnit link: iroh relay SRV lookup failed");
            Vec::new()
        }
    };
    RelayMode::Custom(
        targets
            .into_iter()
            .filter_map(|(host, port)| {
                let host = host.trim_end_matches('.');
                format!("https://{host}:{port}/").parse::<RelayUrl>().ok()
            })
            // The TCP SRV record advertises HTTPS, not a QUIC discovery service.
            .map(|url| RelayConfig::new(url, None))
            .collect(),
    )
}

/// Opens an endpoint of the link. Its key is generated here and never stored.
pub async fn bind(relays: RelayMode) -> anyhow::Result<Endpoint> {
    let has_relays = !relays.relay_map().is_empty();
    let endpoint = Endpoint::builder(presets::Minimal)
        .relay_mode(relays)
        // Open: iroh would ask the router for a port mapping (UPnP, PCP,
        // NAT-PMP) by default. Off until that is decided.
        .portmapper_config(PortmapperConfig::Disabled)
        .alpns(vec![ALPN.to_vec()])
        .bind()
        .await?;
    if has_relays && timeout(RELAY_TIMEOUT, endpoint.online()).await.is_err() {
        log::warn!("ExeUnit link: no iroh relay connection yet");
    }
    Ok(endpoint)
}

/// The ticket for the address of an endpoint ([`Endpoint::addr`]).
// Open: every address iroh lists goes into the ticket, private ones included.
pub fn ticket(addr: EndpointAddr) -> String {
    let EndpointAddr { id, addrs } = addr;
    // Relays sort first, so the cut drops direct addresses.
    let addrs = addrs.into_iter().take(MAX_TICKET_ADDRS);
    EndpointTicket::new(EndpointAddr::from_parts(id, addrs)).to_string()
}

/// The key and the addresses in the ticket of a peer.
// Open: the relays and addresses of a ticket are dialed as they are. The
// transport between daemons takes only relays of its own map (`tickets.rs`).
pub fn parse_ticket(ticket: &str) -> anyhow::Result<EndpointAddr> {
    anyhow::ensure!(
        ticket.len() <= MAX_TICKET_LEN,
        "ticket of {} characters",
        ticket.len()
    );
    let addr = EndpointAddr::from(ticket.parse::<EndpointTicket>()?);
    anyhow::ensure!(
        addr.addrs.len() <= MAX_TICKET_ADDRS,
        "ticket with {} addresses",
        addr.addrs.len()
    );
    Ok(addr)
}

/// Serves the calls of control machines on the endpoint of an ExeUnit, until
/// the endpoint closes.
///
/// A connection is taken if `admitted` knows its key; it names the GSB caller
/// that the machine acts for. The calls go to the handlers of `methods` bound
/// at `bus_addr`, as if that caller had sent them over GSB.
// Open: no limit on handshakes, connections or calls in progress.
pub async fn serve(
    endpoint: Endpoint,
    bus_addr: String,
    methods: &'static [&'static str],
    admitted: impl Fn(&EndpointId) -> Option<String> + Clone + 'static,
) {
    while let Some(incoming) = endpoint.accept().await {
        let (bus_addr, admitted) = (bus_addr.clone(), admitted.clone());
        tokio::task::spawn_local(async move {
            let Ok(conn) = incoming.await else {
                return;
            };
            let Some(caller) = admitted(&conn.remote_id()) else {
                return conn.close(0u32.into(), b"not admitted");
            };
            while let Ok((send, recv)) = conn.accept_bi().await {
                let call = call(send, recv, bus_addr.clone(), methods, caller.clone());
                tokio::task::spawn_local(call);
            }
        });
    }
}

async fn call(
    send: SendStream,
    recv: RecvStream,
    bus_addr: String,
    methods: &[&str],
    caller: String,
) {
    let mut reply = FramedWrite::new(send, LengthDelimitedCodec::new());
    let forward = async {
        let mut request = FramedRead::new(recv, LengthDelimitedCodec::new());
        let method = request.next().await.context("no method")??;
        let msg = request.next().await.context("no message")??;
        let method = methods
            .iter()
            .find(|served| served.as_bytes() == &method[..])
            .context("method not served")?;
        // Until the caller gives up: the events of a batch have no end.
        let mut chunks = bus::call_stream(&format!("{bus_addr}/{method}"), &caller, &msg)
            .take_until(Box::pin(reply.get_ref().stopped()));
        while let Some(chunk) = chunks.next().await {
            reply.send(chunk?.into_bytes().into()).await?;
        }
        reply.close().await?;
        anyhow::Ok(())
    };
    if let Err(e) = forward.await {
        log::debug!("ExeUnit link: call failed: {e}");
        // A dropped stream would end the reply as if it were complete.
        reply.get_mut().reset(0u32.into()).ok();
    }
}

fn failure(e: impl std::fmt::Display) -> Error {
    Error::GsbFailure(format!("ExeUnit link: {e}"))
}

/// Sends a request on a stream of its own. Returns the frames of the reply.
async fn request(
    conn: &Connection,
    method: &'static str,
    msg: Vec<u8>,
) -> Result<FramedRead<RecvStream, LengthDelimitedCodec>, Error> {
    let (send, recv) = conn.open_bi().await.map_err(failure)?;
    let mut send = FramedWrite::new(send, LengthDelimitedCodec::new());
    send.send(method.as_bytes().into()).await.map_err(failure)?;
    send.send(msg.into()).await.map_err(failure)?;
    send.close().await.map_err(failure)?;
    Ok(FramedRead::new(recv, LengthDelimitedCodec::new()))
}

/// Calls the ExeUnit over the link. Gives what `send` of a GSB endpoint gives.
pub async fn send<T: RpcMessage>(
    conn: &Connection,
    msg: &T,
) -> Result<Result<T::Item, T::Error>, Error> {
    let mut reply = request(conn, T::ID, serialization::to_vec(msg)?).await?;
    let frame = reply.next().await.ok_or_else(|| failure("no reply"))?;
    Ok(serialization::from_slice(&frame.map_err(failure)?)?)
}

/// Streaming call over the link. Gives what `call_streaming` of a GSB
/// endpoint gives.
pub fn call_streaming<T: RpcStreamMessage>(
    conn: Connection,
    msg: &T,
) -> impl Stream<Item = Result<Result<T::Item, T::Error>, Error>> {
    let msg = serialization::to_vec(msg).map_err(Error::from);
    async move { request(&conn, T::ID, msg?).await }
        .map_ok(|reply| reply.map(|frame| Ok(serialization::from_slice(&frame.map_err(failure)?)?)))
        .try_flatten_stream()
}

#[cfg(test)]
mod tests {
    use super::*;
    use iroh::TransportAddr;

    #[test]
    fn oversized_tickets_are_refused() {
        let id = iroh::SecretKey::from_bytes(&[1; 32]).public();
        let ticket = |addrs: usize| {
            let addrs = (0..addrs).map(|n| TransportAddr::Ip(([127, 0, 0, 1], n as u16).into()));
            EndpointTicket::new(EndpointAddr::from_parts(id, addrs)).to_string()
        };

        assert_eq!(parse_ticket(&ticket(MAX_TICKET_ADDRS)).unwrap().id, id);
        assert!(parse_ticket(&ticket(MAX_TICKET_ADDRS + 1)).is_err());
        assert!(parse_ticket("not a ticket").is_err());

        let long = parse_ticket(&"a".repeat(MAX_TICKET_LEN + 1)).unwrap_err();
        assert!(long.to_string().contains("characters"));
    }
}
