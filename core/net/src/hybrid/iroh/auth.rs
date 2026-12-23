//! Negotiate the identity sets for both directions on the first QUIC stream.
use std::collections::HashSet;
use std::convert::TryInto;

use ::iroh::endpoint::{Connection, RecvStream, SendStream};
use anyhow::{ensure, Context, Result};
use ya_core_model::NodeId;

use super::delegation::{now, History, Local, Party, Stamp, MAX_PARTY, MAX_PROOFS};

pub(super) const ALPN: &[u8] = b"golem/gsb/1";
const HELLO: u8 = 1;
const AUTHORIZE: u8 = 2;
const DELEGATIONS: u8 = 3;
const READY: u8 = 4;
const TARGET: u8 = 5;
const TARGET_PROOF: u8 = 6;
const MAX_READY: usize = 10 + MAX_PARTY * 20 + MAX_PROOFS;

pub(super) struct Authenticated {
    pub local: Party,
    pub remote: Party,
    history: History,
}

impl Drop for Authenticated {
    fn drop(&mut self) {
        self.history.unpin(&self.remote);
    }
}

impl Authenticated {
    pub fn valid(&self) -> bool {
        let at = now();
        let stamp = self.remote.stamp;
        self.local.stamp.valid(at) && self.history.known(stamp, stamp.default, at)
    }

    pub fn allows(&self, local: NodeId, remote: NodeId) -> bool {
        let at = now();
        self.local.stamp.valid(at)
            && self.local.ids.contains(&local)
            && self.remote.ids.contains(&remote)
            && self.history.known(self.remote.stamp, remote, at)
    }
}

async fn send(stream: &mut SendStream, kind: u8, data: &[u8]) -> Result<()> {
    ensure!(data.len() <= MAX_READY, "oversized authentication frame");
    let mut frame = vec![kind];
    frame.extend_from_slice(&(data.len() as u16).to_be_bytes());
    frame.extend_from_slice(data);
    stream.write_all(&frame).await?;
    Ok(())
}

async fn receive(stream: &mut RecvStream) -> Result<Option<(u8, Vec<u8>)>> {
    let mut header = [0; 3];
    if stream.read(&mut header[..1]).await?.is_none() {
        return Ok(None);
    }
    stream.read_exact(&mut header[1..]).await?;
    let size = u16::from_be_bytes([header[1], header[2]]) as usize;
    let valid = match header[0] {
        HELLO | AUTHORIZE => size == 0,
        TARGET => size == 20,
        TARGET_PROOF | DELEGATIONS => (1..=MAX_PROOFS).contains(&size),
        READY => (1..=MAX_READY).contains(&size),
        _ => false,
    };
    ensure!(valid, "invalid authentication frame");
    let mut buf = vec![0; size];
    if size != 0 {
        stream.read_exact(&mut buf).await?;
    }
    Ok(Some((header[0], buf)))
}

// The echo tells the caller which of its own credentials are missing. It
// never authorizes the sender. Only the signed tail can do that.
fn ready(local: &Local, peer: &Party) -> Vec<u8> {
    let mut out = peer.stamp.issued.to_be_bytes().to_vec();
    out.extend_from_slice(&(peer.ids.len() as u16).to_be_bytes());
    for id in &peer.ids {
        out.extend_from_slice(&id.into_array());
    }
    out.extend(local.proofs(&[]));
    out
}

fn check_ready(
    data: &[u8],
    local: &Local,
    published: Stamp,
    target: NodeId,
) -> Result<(Party, Vec<NodeId>)> {
    ensure!(data.len() >= 10, "truncated ready");
    let issued = u64::from_be_bytes(data[..8].try_into()?);
    let count = u16::from_be_bytes(data[8..10].try_into()?) as usize;
    ensure!(
        (1..=MAX_PARTY).contains(&count) && data.len() >= 10 + count * 20,
        "invalid alias count"
    );
    let (echo, signed) = data[10..].split_at(count * 20);
    let remote = Party::verify(published.endpoint, signed, now())?;
    ensure!(
        remote.stamp.default == published.default
            && remote.stamp.issued >= published.issued
            && remote.ids.contains(&target),
        "unexpected peer or target"
    );
    let mut known = Vec::new();
    if issued == local.party.stamp.issued {
        let mut seen = HashSet::new();
        for entry in echo.chunks_exact(20) {
            let id = NodeId::from(entry);
            ensure!(
                local.party.ids.contains(&id) && seen.insert(id),
                "unexpected alias in ready"
            );
            known.push(id);
        }
        ensure!(
            known.first() == Some(&local.party.stamp.default),
            "wrong default in ready"
        );
    } else {
        ensure!(
            issued < local.party.stamp.issued,
            "newer local delegation already known"
        );
    }
    Ok((remote, known))
}

// A relay lookup proves a shared relay session. Only this proof delegates
// the requested alias itself to the authenticated Iroh endpoint.
async fn prove_target(
    tx: &mut SendStream,
    rx: &mut RecvStream,
    history: &History,
    published: Stamp,
    target: NodeId,
) -> Result<Stamp> {
    if history.known(published, target, now()) {
        return Ok(published);
    }
    send(tx, TARGET, &target.into_array()).await?;
    let (kind, bytes) = receive(rx).await?.context("missing target proof")?;
    ensure!(kind == TARGET_PROOF, "expected target proof");
    let proof = Party::verify(published.endpoint, &bytes, now())?;
    ensure!(
        proof.stamp.default == published.default
            && proof.stamp.issued >= published.issued
            && proof.ids.as_slice() == [published.default, target],
        "unexpected target proof"
    );
    Ok(history.remember(proof, now())?.stamp)
}

pub(super) async fn authenticate(
    connection: &Connection,
    local: &Local,
    history: &History,
    outgoing: Option<(NodeId, NodeId, Stamp)>,
    allowed: impl Fn(NodeId) -> bool,
    admit_inbound: impl FnOnce(NodeId) -> Result<()>,
) -> Result<Authenticated> {
    let peer = connection.remote_id();
    let live = || local.party.stamp.valid(now()) && local.party.ids.iter().copied().all(&allowed);
    ensure!(
        peer != local.party.stamp.endpoint && connection.alpn() == ALPN && live(),
        "invalid endpoint, protocol or generation"
    );
    let remote = if let Some((caller, target, published)) = outgoing {
        // Discovery authenticated the acceptor's default before we disclose aliases.
        ensure!(
            published.endpoint == peer
                && history.known(published, published.default, now())
                && local.party.ids.contains(&caller),
            "unverified destination or caller"
        );
        let (mut tx, mut rx) = connection.open_bi().await?;
        send(&mut tx, HELLO, &[]).await?;
        let (kind, bytes) = receive(&mut rx).await?.context("missing response")?;
        let (mut remote, known, verified) = match kind {
            AUTHORIZE => (
                None,
                Vec::new(),
                prove_target(&mut tx, &mut rx, history, published, target).await?,
            ),
            READY => {
                let (party, ids) = check_ready(&bytes, local, published, target)?;
                let stamp = history.remember(party.clone(), now())?.stamp;
                (Some(party), ids, stamp)
            }
            _ => anyhow::bail!("unexpected hello response"),
        };
        if known.len() != local.party.ids.len() {
            ensure!(
                live() && history.known(verified, target, now()),
                "changed identity"
            );
            send(&mut tx, DELEGATIONS, &local.proofs(&known)).await?;
            let (kind, bytes) = receive(&mut rx).await?.context("missing ready")?;
            ensure!(kind == READY, "expected ready");
            let (party, ids) = check_ready(&bytes, local, published, target)?;
            ensure!(
                ids.len() == local.party.ids.len(),
                "unconfirmed local identities"
            );
            remote = Some(party);
        }
        let remote = history.remember(remote.context("missing peer proofs")?, now())?;
        ensure!(live(), "identity changed");
        // FIN ends negotiation. No additional application round trip for a known peer.
        tx.finish()?;
        connection.set_max_concurrent_bi_streams(super::STREAMS.into());
        remote
    } else {
        let (mut tx, mut rx) = connection.accept_bi().await?;
        ensure!(
            matches!(receive(&mut rx).await?, Some((HELLO, _))),
            "expected hello"
        );
        let cached = history.current(peer, now());
        let known = cached.is_some();
        let mut remote = if let Some(party) = cached {
            party
        } else {
            send(&mut tx, AUTHORIZE, &[]).await?;
            let (mut kind, mut bytes) = receive(&mut rx).await?.context("missing delegations")?;
            if kind == TARGET {
                ensure!(live(), "identity changed");
                let target = NodeId::from(bytes.as_slice());
                send(&mut tx, TARGET_PROOF, &local.target_proof(target)?).await?;
                (kind, bytes) = receive(&mut rx).await?.context("missing delegations")?;
            }
            ensure!(kind == DELEGATIONS, "expected delegations");
            Party::verify(peer, &bytes, now())?
        };
        ensure!(live(), "identity changed");
        admit_inbound(remote.stamp.default)?;
        remote = history.remember(remote, now())?;
        connection.set_max_concurrent_bi_streams(super::STREAMS.into());
        send(&mut tx, READY, &ready(local, &remote)).await?;
        // A known client can supplement or renew its credentials exactly once.
        if let Some((kind, bytes)) = receive(&mut rx).await? {
            ensure!(known && kind == DELEGATIONS && live(), "unexpected update");
            let extra = Party::verify(peer, &bytes, now())?;
            ensure!(
                extra.stamp.default == remote.stamp.default,
                "changed default"
            );
            remote = history.remember(extra, now())?;
            send(&mut tx, READY, &ready(local, &remote)).await?;
            ensure!(
                receive(&mut rx).await?.is_none(),
                "trailing authentication data"
            );
        }
        // The dialler can stop reading as soon as its final Ready arrives.
        let _ = tx.finish();
        remote
    };
    history.pin(&remote)?;
    let auth = Authenticated {
        local: local.party.clone(),
        remote,
        history: history.clone(),
    };
    ensure!(live() && auth.valid(), "identity changed");
    Ok(auth)
}
