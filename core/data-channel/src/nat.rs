//! Who sends the first packet of a direct path.
//!
//! A dial sends its QUIC Initial to the other side's direct addresses at
//! once. Toward a side behind a NAT, that first packet arrives on the NAT's
//! public address and matches no mapping. A Linux NAT that does not drop
//! such packets on input (plain masquerade, no input filter) takes it for
//! itself: it answers ICMP port unreachable and keeps a conntrack entry for
//! that address pair. When the packets of the side behind the NAT go out
//! later (QUIC NAT traversal), the masquerade cannot use the same public
//! port for them and picks another one. A stateful firewall in front of the
//! dialer (e.g. ufw) drops packets from that port, and the dialer keeps
//! sending to the old one: the connection stays on the relay for good.
//! Measured between a public provider with ufw and a requestor behind such
//! a NAT (port-restricted cone): every link stayed relayed, while a
//! connection dialed from behind the NAT to the same provider went direct.
//!
//! So the side behind the NAT has to send first. The requestor dials the
//! ExeUnit only after `ConnectEndpoint` was answered, and the provider's
//! yagna answers only after the ExeUnit admitted the requestor's endpoint:
//! an ExeUnit behind a NAT sends a few packets from its endpoint's socket
//! to the requestor's direct addresses ([`open_nat`]) before that, so the
//! requestor's first packet finds the mapping in place. It does so again
//! when a connection of the requestor closes, before the requestor redials.
//! An ExeUnit with a public address does nothing: a requestor behind a NAT
//! sends first anyway, as the dialer.

use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};
use std::time::Duration;

use iroh::endpoint::ConnectOptions;
use iroh::{Endpoint, EndpointAddr, TransportAddr};

/// ALPN of the opening attempt. No endpoint serves it: a requestor's
/// endpoint refuses the attempt before the TLS handshake.
pub const OPEN_NAT_ALPN: &[u8] = b"yagna/exeunit-link/open-nat/1";
/// The attempt is kept this long: its retransmissions keep the mapping
/// fresh until the requestor has dialed.
pub const OPEN_NAT_FOR: Duration = Duration::from_secs(3);
const OPEN_NAT_SEND: Duration = Duration::from_millis(10);

fn is_public_v4(ip: &Ipv4Addr) -> bool {
    let [a, b, ..] = ip.octets();
    !(ip.is_private()
        || ip.is_loopback()
        || ip.is_link_local()
        || ip.is_unspecified()
        || ip.is_broadcast()
        || ip.is_multicast()
        || ip.is_documentation()
        // Shared address space (carrier-grade NAT), 100.64.0.0/10.
        || (a == 100 && (b & 0xc0) == 64))
}

/// Whether `ip` is an address of this host (binding to it works).
fn is_local(ip: IpAddr) -> bool {
    UdpSocket::bind(SocketAddr::new(ip, 0)).is_ok()
}

/// Whether an endpoint with the direct addresses `addrs` (our own) is
/// behind a NAT on IPv4: they include a public IPv4 address that is on no
/// local interface, i.e. one the relays saw (QUIC address discovery).
pub fn behind_nat(addrs: &[SocketAddr]) -> bool {
    behind_nat_with(addrs, is_local)
}

fn behind_nat_with(addrs: &[SocketAddr], is_local: impl Fn(IpAddr) -> bool) -> bool {
    addrs.iter().any(|addr| match addr {
        SocketAddr::V4(a) => is_public_v4(a.ip()) && !is_local(IpAddr::V4(*a.ip())),
        SocketAddr::V6(_) => false,
    })
}

/// Starts sending from `ep`'s sockets to the direct addresses of `peer`, so
/// that a NAT in front of `ep` maps them before `peer`'s first packet
/// arrives. Resolves once the first packets are on their way (iroh sends a
/// new connection's Initial to all addresses it was given); the attempt
/// itself runs on, in the background, for [`OPEN_NAT_FOR`], and never
/// completes a handshake. Returns the number of addresses.
pub async fn open_nat(ep: &Endpoint, peer: &EndpointAddr) -> usize {
    let addrs: Vec<SocketAddr> = peer.ip_addrs().copied().collect();
    if addrs.is_empty() {
        return 0;
    }
    let n = addrs.len();
    let target = EndpointAddr::from_parts(peer.id, addrs.iter().copied().map(TransportAddr::Ip));
    match ep
        .connect_with_opts(target, OPEN_NAT_ALPN, ConnectOptions::new())
        .await
    {
        Ok(connecting) => {
            log::debug!(
                "ExeUnit link: opening the NAT toward endpoint {} at {:?}",
                peer.id.fmt_short(),
                addrs
            );
            tokio::spawn(async move {
                // Refused or timed out: either way it has done its job.
                let _ = tokio::time::timeout(OPEN_NAT_FOR, connecting).await;
            });
            // The Initial is queued; let the endpoint's driver send it. The
            // requestor's first packet cannot come sooner than a round trip
            // through the provider anyway.
            tokio::time::sleep(OPEN_NAT_SEND).await;
            n
        }
        Err(e) => {
            log::debug!(
                "ExeUnit link: cannot open the NAT toward endpoint {}: {e}",
                peer.id.fmt_short()
            );
            0
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn addr(s: &str) -> SocketAddr {
        s.parse().unwrap()
    }

    #[test]
    fn nat_from_the_addresses() {
        let local = |ip: IpAddr| ip == "1.2.3.4".parse::<IpAddr>().unwrap();
        // Public address on an interface (and IPv6): not behind a NAT.
        assert!(!behind_nat_with(
            &[addr("1.2.3.4:40758"), addr("[2001:db8::2]:42561")],
            local
        ));
        // The relays saw a public address this host does not have.
        assert!(behind_nat_with(
            &[addr("5.6.7.8:48569"), addr("10.0.0.10:48569")],
            local
        ));
        // Private and CGNAT addresses only: no public address known, no
        // evidence of a NAT either; nothing to open toward.
        assert!(!behind_nat_with(
            &[
                addr("10.0.0.2:1"),
                addr("100.64.1.1:1"),
                addr("192.168.1.2:1")
            ],
            local
        ));
        assert!(!behind_nat_with(&[], local));
    }

    #[test]
    fn local_addresses() {
        assert!(is_local("127.0.0.1".parse().unwrap()));
        // TEST-NET-3, never assigned to a host.
        assert!(!is_local("203.0.113.7".parse().unwrap()));
    }
}
