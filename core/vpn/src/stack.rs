//! The requestor's TCP/IP stack of one VPN network: smoltcp 0.14 as released,
//! on Ethernet frames, with the TCP connections the requestor opens to the VMs.
//!
//! Only the requestor's VPN runs on it. The ExeUnit and the hybrid net keep
//! `ya-relay-stack`, which still provides the errors, the address book and the
//! parsing of sent frames used here.

use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::future::{poll_fn, Future};
use std::rc::Rc;
use std::task::Poll;
use std::time::Duration;

use rand::Rng;
use smoltcp::iface::{Config, Interface, Route, SocketHandle, SocketSet};
use smoltcp::phy::{self, DeviceCapabilities, Medium};
use smoltcp::socket::tcp::{self, State};
use smoltcp::socket::AnySocket;
use smoltcp::time::Instant as SmolInstant;
use smoltcp::wire::{EthernetAddress, HardwareAddress, IpCidr, IpEndpoint};
use tokio::sync::mpsc::{unbounded_channel, UnboundedSender};
use tokio::sync::Notify;
use tokio::time::Instant;

use ya_utils_networking::vpn::stack::{EgressEvent, EgressReceiver};
use ya_utils_networking::vpn::Error;

use crate::Result;

pub const TCP_CONN_TIMEOUT: Duration = Duration::from_secs(5);
const TCP_TIMEOUT: Duration = Duration::from_secs(120);
const TCP_KEEP_ALIVE: Duration = Duration::from_secs(30);
const TCP_ACK_DELAY: Duration = Duration::from_millis(40);
/// Maximum size of an Ethernet frame, its header included.
const MAX_TRANSMISSION_UNIT: usize = 1400;

// Open: both sizes were measured with another carrier of the frames. The hybrid net
// tells the VPN nothing about the frames it drops, so they need measuring with it.
/// Receive buffer of a connection, in bytes.
const RECEIVE_BUFFER_ENV_VAR: &str = "REQUESTOR_RECEIVE_TCP_STACK_SIZE";
const DEFAULT_RECEIVE_BUFFER: usize = 200 * 1024;
/// What all connections to one provider may hold in their send buffers, in bytes.
const SEND_BUDGET_ENV_VAR: &str = "REQUESTOR_SHARED_SEND_TCP_STACK_SIZE";
const DEFAULT_SEND_BUDGET: usize = 400 * 1024;
/// The least a connection may hold, however many share the budget: with the
/// default budget, more than 100 connections sending at once exceed it.
const MIN_SEND_SHARE: usize = 4 * 1024;

/// Local ports of connections are chosen at random from this one up.
const FIRST_PORT: u16 = 1000;
/// The stack is not polled again sooner than this, whatever smoltcp asks for.
const MIN_POLL_DELAY: Duration = Duration::from_millis(1);

/// A size that cannot be used is ignored.
fn env_size(var: &str, default: usize) -> usize {
    std::env::var(var)
        .ok()
        .and_then(|s| s.parse().ok())
        .filter(|size| (1..=1 << 30).contains(size))
        .unwrap_or(default)
}

/// What each of `active` connections to a provider may hold in its send buffer.
fn send_share(budget: usize, active: usize) -> usize {
    (budget / active).max(MIN_SEND_SHARE)
}

/// Endpoints of a TCP connection: the requestor's and the VM's.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ConnectionMeta {
    pub local: IpEndpoint,
    pub remote: IpEndpoint,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Connection {
    /// Not reused, unlike smoltcp's socket handles.
    id: u64,
    pub meta: ConnectionMeta,
}

#[derive(Clone)]
pub struct Stack {
    inner: Rc<RefCell<Inner>>,
    /// Notified after each poll: the time of the next one may have changed.
    polled: Rc<Notify>,
}

struct Inner {
    iface: Interface,
    device: Device,
    sockets: SocketSet<'static>,
    /// Socket of each connection, and whether the VPN has disconnected it.
    connections: HashMap<u64, (SocketHandle, bool)>,
    last_id: u64,
    receive_buffer: usize,
    send_budget: usize,
    /// smoltcp's time is counted from here.
    started: Instant,
    next_poll: Option<Instant>,
    egress: Option<EgressReceiver>,
}

impl Stack {
    pub fn new(mac: EthernetAddress, address: IpCidr, route: Route) -> Self {
        let (tx, rx) = unbounded_channel();
        let mut device = Device {
            rx_queue: Default::default(),
            tx,
        };
        let mut config = Config::new(HardwareAddress::Ethernet(mac));
        config.random_seed = rand::random();
        let mut iface = Interface::new(config, &mut device, SmolInstant::ZERO);
        // The first address and the first route always fit.
        iface.update_ip_addrs(|addrs| addrs.extend([address]));
        iface.routes_mut().update(|routes| routes.extend([route]));

        Self {
            inner: Rc::new(RefCell::new(Inner {
                iface,
                device,
                sockets: SocketSet::new(Vec::new()),
                connections: Default::default(),
                last_id: 0,
                receive_buffer: env_size(RECEIVE_BUFFER_ENV_VAR, DEFAULT_RECEIVE_BUFFER),
                send_budget: env_size(SEND_BUDGET_ENV_VAR, DEFAULT_SEND_BUDGET),
                started: Instant::now(),
                next_poll: None,
                egress: Some(rx),
            })),
            polled: Default::default(),
        }
    }

    /// Take the egress traffic receive channel
    pub fn egress_receiver(&self) -> Option<EgressReceiver> {
        self.inner.borrow_mut().egress.take()
    }

    pub fn addresses(&self) -> Vec<IpCidr> {
        self.inner.borrow().iface.ip_addrs().to_vec()
    }

    pub fn add_address(&self, address: IpCidr) -> Result<()> {
        let mut result = Ok(());
        self.inner.borrow_mut().iface.update_ip_addrs(|addrs| {
            if !addrs.contains(&address) {
                result = addrs.push(address);
            }
        });
        result.map_err(|_| Error::Other("too many addresses".into()))
    }

    /// Inject received data into the stack
    pub fn receive(&self, frame: Vec<u8>) {
        self.inner.borrow_mut().device.rx_queue.push_back(frame);
    }

    /// Polls the stack on smoltcp's own timers (retransmission, delayed ACK,
    /// keep-alive, timeout) instead of a fixed interval. Never resolves.
    pub async fn run(self) {
        loop {
            let next_poll = self.inner.borrow().next_poll;
            let polled = self.polled.notified();
            match next_poll {
                Some(at) => {
                    if tokio::time::timeout_at(at, polled).await.is_err() {
                        self.poll();
                    }
                }
                None => polled.await,
            }
        }
    }

    /// Polls the inner network stack
    pub fn poll(&self) {
        let mut inner = self.inner.borrow_mut();
        let inner = &mut *inner;
        let now = Instant::now();
        let smol_now = SmolInstant::from_micros((now - inner.started).as_micros() as i64);
        inner
            .iface
            .poll(smol_now, &mut inner.device, &mut inner.sockets);

        let sockets = &mut inner.sockets;
        inner.connections.retain(|_, (handle, disconnected)| {
            if !*disconnected {
                return true;
            }
            let socket = sockets.get_mut::<tcp::Socket>(*handle);
            // Nobody reads it any more: the VM may still finish sending and close its side.
            while socket.can_recv() {
                let _ = socket.recv(|data| (data.len(), ()));
            }
            if socket.state() != State::Closed {
                return true;
            }
            sockets.remove(*handle);
            false
        });

        let delay = inner.iface.poll_delay(smol_now, &inner.sockets);
        inner.next_poll = delay.map(|d| now + MIN_POLL_DELAY.max(d.into()));
        self.polled.notify_one();
    }

    /// Initiate a TCP connection from the first address of the interface.
    /// A connection refused or not established in time leaves no socket behind.
    pub async fn connect(&self, remote: IpEndpoint, timeout: Duration) -> Result<Connection> {
        let connection = {
            let mut inner = self.inner.borrow_mut();
            let inner = &mut *inner;
            let ip = inner.iface.ip_addrs().first().ok_or(Error::NetEmpty)?;
            let local = IpEndpoint::new(ip.address(), inner.free_port()?);

            let mut socket = inner.tcp_socket();
            socket
                .connect(inner.iface.context(), remote, local)
                .map_err(|e| Error::ConnectionError(e.to_string()))?;
            inner.add_connection(socket, ConnectionMeta { local, remote })
        };
        self.poll();

        let connected = poll_fn(|cx| {
            self.with_socket(connection, |socket| {
                if !socket.is_open() {
                    Poll::Ready(Err(Error::SocketClosed))
                } else if socket.may_send() {
                    Poll::Ready(Ok(connection))
                } else {
                    socket.register_send_waker(cx.waker());
                    Poll::Pending
                }
            })
            .unwrap_or(Poll::Ready(Err(Error::SocketClosed)))
        });
        let result = match tokio::time::timeout(timeout, connected).await {
            Ok(result) => result,
            Err(_) => Err(Error::ConnectionTimeout),
        };
        if result.is_err() {
            self.disconnect(connection);
        }
        result
    }

    /// Closes the connection: a FIN follows the data in its send buffer.
    /// The socket is removed once the VM has closed its side too.
    // Open: a VM that never closes its side keeps the socket and its buffers,
    // as with ya-relay-stack; a time limit for the close is not part of this change.
    pub fn disconnect(&self, connection: Connection) {
        {
            let mut inner = self.inner.borrow_mut();
            let inner = &mut *inner;
            let Some((handle, disconnected)) = inner.connections.get_mut(&connection.id) else {
                return;
            };
            *disconnected = true;
            inner.sockets.get_mut::<tcp::Socket>(*handle).close();
        }
        self.poll();
    }

    /// Inject send data into the stack: resolves once all of it is in the
    /// connection's send buffer. The connections to one provider share the
    /// send budget, so a connection over its share waits for its ACKs.
    /// One write at a time per connection (the VPN keeps a writer for each):
    /// the socket wakes a single task.
    pub fn send(&self, data: Vec<u8>, connection: Connection) -> impl Future<Output = Result<()>> {
        let stack = self.clone();
        let mut sent = 0;
        poll_fn(move |cx| {
            let written = {
                let mut inner = stack.inner.borrow_mut();
                let inner = &mut *inner;
                let (handle, _) = inner
                    .connections
                    .get(&connection.id)
                    .ok_or(Error::SocketClosed)?;
                let provider = connection.meta.remote.addr;
                // This connection and the others with data on the way to the provider.
                let active = 1 + inner
                    .sockets
                    .iter()
                    .filter(|(other, _)| other != handle)
                    .filter_map(|(_, socket)| tcp::Socket::downcast(socket))
                    .filter(|socket| socket.send_queue() > 0)
                    .filter(|socket| socket.remote_endpoint().map(|e| e.addr) == Some(provider))
                    .count();

                let socket = inner.sockets.get_mut::<tcp::Socket>(*handle);
                let share = send_share(inner.send_budget, active);
                let room = share.saturating_sub(socket.send_queue());
                let end = data.len().min(sent + room);
                let written = socket
                    .send_slice(&data[sent..end])
                    .map_err(|e| Error::Other(e.to_string()))?;
                sent += written;
                if sent < data.len() {
                    socket.register_send_waker(cx.waker());
                }
                written
            };
            if written > 0 {
                stack.poll();
            }
            if sent < data.len() {
                Poll::Pending
            } else {
                Poll::Ready(Ok(()))
            }
        })
    }

    /// Resolves with the data the connection has received, or with `None` once
    /// its socket is closed. What is not taken yet stays in the socket's
    /// receive buffer, and the TCP window the VM sees closes.
    pub async fn recv(&self, connection: Connection) -> Option<Vec<u8>> {
        let payload = poll_fn(|cx| {
            self.with_socket(connection, |socket| {
                if socket.can_recv() {
                    Poll::Ready(socket.recv(|data| (data.len(), data.to_vec())).ok())
                } else if socket.state() == State::Closed {
                    Poll::Ready(None)
                } else {
                    socket.register_recv_waker(cx.waker());
                    Poll::Pending
                }
            })
            .unwrap_or(Poll::Ready(None))
        })
        .await?;
        // The VM learns of the room made.
        self.poll();
        Some(payload)
    }

    fn with_socket<T>(
        &self,
        connection: Connection,
        f: impl FnOnce(&mut tcp::Socket<'static>) -> T,
    ) -> Option<T> {
        let mut inner = self.inner.borrow_mut();
        let inner = &mut *inner;
        let (handle, _) = inner.connections.get(&connection.id)?;
        Some(f(inner.sockets.get_mut(*handle)))
    }
}

impl Inner {
    /// A connection may fill the whole send budget while it is the only one sending.
    /// smoltcp's congestion control stays off, which is its default as built here:
    /// the send budget paces the peers.
    fn tcp_socket(&self) -> tcp::Socket<'static> {
        let mut socket = tcp::Socket::new(
            tcp::SocketBuffer::new(vec![0; self.receive_buffer]),
            tcp::SocketBuffer::new(vec![0; self.send_budget]),
        );
        socket.set_nagle_enabled(false);
        socket.set_timeout(Some(TCP_TIMEOUT.into()));
        socket.set_keep_alive(Some(TCP_KEEP_ALIVE.into()));
        socket.set_ack_delay(Some(TCP_ACK_DELAY.into()));
        socket
    }

    fn add_connection(&mut self, socket: tcp::Socket<'static>, meta: ConnectionMeta) -> Connection {
        self.last_id += 1;
        let handle = self.sockets.add(socket);
        self.connections.insert(self.last_id, (handle, false));
        Connection {
            id: self.last_id,
            meta,
        }
    }

    fn free_port(&self) -> Result<u16> {
        let taken = |port| {
            self.sockets
                .iter()
                .filter_map(|(_, socket)| tcp::Socket::downcast(socket))
                .any(|socket| socket.local_endpoint().map(|e| e.port) == Some(port))
        };
        let first = rand::thread_rng().gen_range(FIRST_PORT, u16::MAX);
        (first..=u16::MAX)
            .chain(FIRST_PORT..first)
            .find(|port| !taken(*port))
            .ok_or_else(|| Error::Other("no ports available".into()))
    }
}

/// Frames from the network wait in a queue for the next poll;
/// frames the stack sends go to the egress channel.
struct Device {
    rx_queue: VecDeque<Vec<u8>>,
    tx: UnboundedSender<EgressEvent>,
}

impl phy::Device for Device {
    type RxToken<'a> = RxToken;
    type TxToken<'a> = TxToken<'a>;

    fn receive(&mut self, _: SmolInstant) -> Option<(RxToken, TxToken<'_>)> {
        let frame = self.rx_queue.pop_front()?;
        Some((RxToken(frame), TxToken(&self.tx)))
    }

    fn transmit(&mut self, _: SmolInstant) -> Option<TxToken<'_>> {
        Some(TxToken(&self.tx))
    }

    fn capabilities(&self) -> DeviceCapabilities {
        let mut caps = DeviceCapabilities::default();
        caps.max_transmission_unit = MAX_TRANSMISSION_UNIT;
        caps.medium = Medium::Ethernet;
        caps
    }
}

struct RxToken(Vec<u8>);

impl phy::RxToken for RxToken {
    fn consume<R, F: FnOnce(&[u8]) -> R>(self, f: F) -> R {
        f(&self.0)
    }
}

struct TxToken<'a>(&'a UnboundedSender<EgressEvent>);

impl phy::TxToken for TxToken<'_> {
    fn consume<R, F: FnOnce(&mut [u8]) -> R>(self, len: usize, f: F) -> R {
        let mut frame = vec![0; len];
        let result = f(&mut frame);
        match EgressEvent::from_eth_frame(frame) {
            Ok(event) => {
                // Fails only when the VPN is gone, and the receiver with it.
                let _ = self.0.send(event);
            }
            Err(err) => log::trace!("vpn: egress packet error: {}", err),
        }
        result
    }
}

#[cfg(test)]
impl Stack {
    /// A socket listening on `port`, as an application in a VM has.
    pub(crate) fn listen(&self, port: u16) -> Connection {
        let mut inner = self.inner.borrow_mut();
        let local = IpEndpoint::new(inner.iface.ip_addrs()[0].address(), port);
        let mut socket = inner.tcp_socket();
        socket.listen(local).unwrap();
        // The remote endpoint is not known yet; the provider's address is the stack's own.
        let remote = local;
        inner.add_connection(socket, ConnectionMeta { local, remote })
    }
}

#[cfg(test)]
mod tests {
    use smoltcp::wire::IpAddress;

    use super::*;

    /// A stack at 10.0.0.`host`, with its timer running.
    fn stack(host: u8) -> Stack {
        let address = IpCidr::new(IpAddress::v4(10, 0, 0, host), 24);
        let route = Route {
            cidr: IpCidr::new(IpAddress::v4(10, 0, 0, 0), 24),
            via_router: IpAddress::v4(10, 0, 0, 1),
            preferred_until: None,
            expires_at: None,
        };
        let stack = Stack::new(
            EthernetAddress([0xA0, 0x13, 10, 0, 0, host]),
            address,
            route,
        );
        tokio::task::spawn_local(stack.clone().run());
        stack
    }

    /// Carries the frames `from` sends to `to`.
    fn wire(from: &Stack, to: &Stack) {
        let mut frames = from.egress_receiver().unwrap();
        let to = to.clone();
        tokio::task::spawn_local(async move {
            while let Some(event) = frames.recv().await {
                to.receive(event.payload.into_vec());
                to.poll();
            }
        });
    }

    /// Waits for the connection's socket to be in `state`, or removed (`None`).
    async fn wait_for(stack: &Stack, connection: Connection, state: Option<State>) {
        let reached = async {
            while stack.with_socket(connection, |socket| socket.state()) != state {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        };
        tokio::time::timeout(TCP_CONN_TIMEOUT, reached)
            .await
            .unwrap();
    }

    #[test]
    fn send_budget_is_shared() {
        assert_eq!(send_share(DEFAULT_SEND_BUDGET, 1), 400 * 1024);
        assert_eq!(send_share(DEFAULT_SEND_BUDGET, 8), 50 * 1024);
        assert_eq!(send_share(DEFAULT_SEND_BUDGET, 1000), MIN_SEND_SHARE);
    }

    #[actix_rt::test]
    async fn connect_echo_close() {
        let (requestor, vm) = (stack(1), stack(2));
        wire(&requestor, &vm);
        wire(&vm, &requestor);

        let served = vm.listen(22);
        let echo = vm.clone();
        tokio::task::spawn_local(async move {
            while let Some(data) = echo.recv(served).await {
                echo.send(data, served).await.unwrap();
            }
        });

        let remote = IpEndpoint::new(IpAddress::v4(10, 0, 0, 2), 22);
        let connection = requestor.connect(remote, TCP_CONN_TIMEOUT).await.unwrap();

        // More than the buffers hold: the sender waits for its share, the receiver's window closes.
        let data: Vec<u8> = (0..2_000_000u32).map(|i| i as u8).collect();
        let echoed = async {
            let mut echoed = Vec::new();
            while echoed.len() < data.len() {
                echoed.extend(requestor.recv(connection).await.unwrap());
            }
            echoed
        };
        let (sent, echoed) = futures::join!(requestor.send(data.clone(), connection), echoed);
        sent.unwrap();
        assert!(echoed == data);

        // The side that closes last loses its socket at once; the other one waits in TIME-WAIT.
        requestor.disconnect(connection);
        wait_for(&vm, served, Some(State::CloseWait)).await;
        vm.disconnect(served);
        wait_for(&vm, served, None).await;
        wait_for(&requestor, connection, Some(State::TimeWait)).await;
    }
}
