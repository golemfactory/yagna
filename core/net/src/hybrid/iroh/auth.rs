//! Bind both Golem identities to this TLS session before any GSB dispatch.
use std::convert::TryInto;

use ::iroh::{
    endpoint::{Connection, RecvStream, SendStream},
    EndpointId,
};
use anyhow::{ensure, Context, Result};
use ethsign::Signature;
use rand::{rngs::OsRng, RngCore};
use sha2::{Digest, Sha256};
use ya_core_model::NodeId;
use ya_relay_client::crypto::CryptoProvider;

pub(super) const ALPN: &[u8] = b"golem/gsb/1";
const DOMAIN: &[u8] = b"golem/iroh/gsb/auth/v1\0";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Party {
    pub default: NodeId,
    pub acting: NodeId,
}

impl Party {
    fn ids(self) -> impl Iterator<Item = NodeId> {
        std::iter::once(self.default).chain((self.acting != self.default).then_some(self.acting))
    }

    fn from_bytes(bytes: &[u8]) -> Self {
        Self {
            default: NodeId::from(&bytes[..20]),
            acting: NodeId::from(&bytes[20..40]),
        }
    }
}

pub(super) struct Authenticated {
    pub local: Party,
    pub remote: Party,
    pub control: (SendStream, RecvStream),
}

fn nonce() -> Result<[u8; 32]> {
    let mut nonce = [0; 32];
    OsRng
        .try_fill_bytes(&mut nonce)
        .map_err(|_| anyhow::anyhow!("no entropy"))?;
    Ok(nonce)
}

async fn send(stream: &mut SendStream, kind: u8, data: &[u8]) -> Result<()> {
    let mut frame = vec![kind];
    frame.extend_from_slice(&(data.len() as u16).to_be_bytes());
    frame.extend_from_slice(data);
    stream.write_all(&frame).await?;
    Ok(())
}

async fn receive(stream: &mut RecvStream, kind: u8, size: usize) -> Result<Vec<u8>> {
    let mut header = [0; 3];
    stream.read_exact(&mut header).await?;
    ensure!(
        header == [kind, 0, size as u8] && size <= 130,
        "invalid authentication frame"
    );
    let mut buf = vec![0; size];
    stream.read_exact(&mut buf).await?;
    Ok(buf)
}

struct Transcript {
    base: Sha256,
}

impl Transcript {
    fn new(
        binding: [u8; 32],
        endpoints: [EndpointId; 2],
        nonces: [&[u8]; 2],
        parties: [Party; 2],
    ) -> Self {
        let mut base = Sha256::new();
        base.update(DOMAIN);
        base.update([ALPN.len() as u8]);
        base.update(ALPN);
        base.update(binding);
        for id in endpoints {
            base.update(id.as_bytes());
        }
        for n in nonces {
            base.update(n);
        }
        for p in parties {
            base.update(p.default.into_array());
            base.update(p.acting.into_array());
        }
        Self { base }
    }

    fn digest(&self, role: u8, id: NodeId) -> [u8; 32] {
        self.base
            .clone()
            .chain_update([role])
            .chain_update(id.into_array())
            .finalize()
            .into()
    }

    async fn prove(&self, crypto: &impl CryptoProvider, role: u8, party: Party) -> Result<Vec<u8>> {
        let mut out = Vec::new();
        for id in party.ids() {
            let key = crypto.get(id).await?;
            let proof = key.sign(&self.digest(role, id)).await?;
            out.push(proof.v);
            out.extend_from_slice(&proof.r);
            out.extend_from_slice(&proof.s);
        }
        Ok(out)
    }

    fn verify(&self, role: u8, party: Party, data: &[u8]) -> Result<()> {
        ensure!(
            data.len() == 65 * party.ids().count(),
            "invalid proof count"
        );
        for (id, proof) in party.ids().zip(data.chunks_exact(65)) {
            let sig = Signature {
                v: proof[0],
                r: proof[1..33].try_into()?,
                s: proof[33..].try_into()?,
            };
            let key = sig
                .recover(&self.digest(role, id))
                .map_err(|_| anyhow::anyhow!("bad proof"))?;
            ensure!(*key.address() == id.into_array(), "unexpected signer");
        }
        Ok(())
    }
}

pub(super) async fn authenticate(
    connection: &Connection,
    endpoint: EndpointId,
    crypto: &impl CryptoProvider,
    outgoing: Option<(NodeId, NodeId)>,
    allowed: impl Fn(NodeId) -> bool,
    admit_inbound: impl FnOnce(NodeId) -> Result<()>,
) -> Result<Authenticated> {
    let peer = connection.remote_id();
    ensure!(
        peer != endpoint && connection.alpn() == ALPN,
        "invalid endpoint or protocol"
    );
    let mut binding = [0; 32];
    connection
        .export_keying_material(&mut binding, b"EXPORTER-Channel-Binding", b"")
        .ok()
        .context("TLS exporter unavailable")?;
    let default = crypto.default_id().await?;
    ensure!(allowed(default), "locked default identity");
    let fresh = nonce()?;
    if let Some((caller, target)) = outgoing {
        ensure!(allowed(caller), "locked caller");
        let (mut tx, mut rx) = connection.open_bi().await?;
        let local = Party {
            default,
            acting: caller,
        };
        let mut hello = fresh.to_vec();
        for id in [default, caller, target] {
            hello.extend_from_slice(&id.into_array());
        }
        send(&mut tx, 1, &hello).await?;
        let answer = receive(&mut rx, 2, 52).await?;
        let remote = Party {
            default: NodeId::from(&answer[32..]),
            acting: target,
        };
        let transcript = Transcript::new(
            binding,
            [endpoint, peer],
            [&fresh, &answer[..32]],
            [local, remote],
        );
        let proof = transcript.prove(crypto, 1, local).await?;
        ensure!(allowed(default) && allowed(caller), "identity changed");
        send(&mut tx, 3, &proof).await?;
        let proofs = receive(&mut rx, 4, remote.ids().count() * 65).await?;
        transcript.verify(2, remote, &proofs)?;
        ensure!(allowed(default) && allowed(caller), "identity changed");
        connection.set_max_concurrent_bi_streams(super::STREAMS.into());
        send(&mut tx, 5, &[]).await?;
        Ok(Authenticated {
            local,
            remote,
            control: (tx, rx),
        })
    } else {
        let (mut tx, mut rx) = connection.accept_bi().await?;
        let hello = receive(&mut rx, 1, 92).await?;
        let remote = Party::from_bytes(&hello[32..72]);
        let target = NodeId::from(&hello[72..]);
        ensure!(allowed(target), "unknown or locked target");
        let local = Party {
            default,
            acting: target,
        };
        let mut challenge = fresh.to_vec();
        challenge.extend_from_slice(&default.into_array());
        send(&mut tx, 2, &challenge).await?;
        let transcript = Transcript::new(
            binding,
            [peer, endpoint],
            [&hello[..32], &fresh],
            [remote, local],
        );
        let proofs = receive(&mut rx, 3, remote.ids().count() * 65).await?;
        transcript.verify(1, remote, &proofs)?;
        admit_inbound(remote.default)?;
        ensure!(allowed(default) && allowed(target), "identity changed");
        let proof = transcript.prove(crypto, 2, local).await?;
        ensure!(allowed(default) && allowed(target), "identity changed");
        send(&mut tx, 4, &proof).await?;
        receive(&mut rx, 5, 0).await?;
        connection.set_max_concurrent_bi_streams((super::STREAMS + 1).into());
        Ok(Authenticated {
            local,
            remote,
            control: (tx, rx),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn proofs_bind_alias_channel_endpoints_and_role() {
        let signers = [
            ethsign::SecretKey::from_raw(&[1; 32]).unwrap(),
            ethsign::SecretKey::from_raw(&[2; 32]).unwrap(),
        ];
        let [default, acting] = signers
            .each_ref()
            .map(|k| NodeId::from(*k.public().address()));
        let peer = Party { default, acting };
        let other = Party {
            default,
            acting: default,
        };
        let endpoints = [1, 2].map(|b| ::iroh::SecretKey::from_bytes(&[b; 32]).public());
        let build =
            |binding, eps| Transcript::new(binding, eps, [&[3; 32], &[4; 32]], [peer, other]);
        let t = build([0; 32], endpoints);
        let mut proofs = Vec::new();
        for (id, key) in peer.ids().zip(signers.iter()) {
            let sig = key.sign(&t.digest(1, id)).unwrap();
            proofs.push(sig.v);
            proofs.extend(sig.r);
            proofs.extend(sig.s);
        }
        t.verify(1, peer, &proofs).unwrap();
        assert!(t.verify(2, peer, &proofs).is_err());
        assert!(t.verify(1, peer, &proofs[..65]).is_err());
        assert!(t
            .verify(
                1,
                Party {
                    default: acting,
                    acting: default
                },
                &proofs
            )
            .is_err());
        assert!(build([1; 32], endpoints).verify(1, peer, &proofs).is_err());
        assert!(build([0; 32], [endpoints[1], endpoints[0]])
            .verify(1, peer, &proofs)
            .is_err());
    }
}
