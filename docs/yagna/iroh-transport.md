# Iroh as the preferred Reliable transport for Yagna

**Implementation status** — The hybrid daemon supports relay selection,
signed endpoint tickets, mutual Golem authentication and one bidirectional
QUIC stream per Reliable GSB call. It uses Iroh relays exclusively for QUIC.
UDP, Transfer and broadcast stay on ya-relay. For a two-node check, see
[Test discovery and delivery](iroh-cli.md#test-discovery-and-delivery).

The sections below describe the protocol and its review criteria. Direct
Iroh paths, production rollout and the full integration matrix remain
separate work.

## Relay selection

The [hybrid daemon](../../core/net/src/hybrid/service.rs) starts one
[background lookup](../../core/net/src/hybrid/iroh.rs) by default. It queries
`_iroh_relay._tcp.dev.golem.network` using the [Yagna resolver](../../utils/networking/src/resolver.rs).
This is independent of `YA_NET_RELAY_HOST` and the existing UDP SRV record.
Set `YA_NET_IROH_ENABLED=false` before starting the daemon to skip this lookup.

- Use all distinct, valid HTTPS targets under `golem.network` with a nonzero
  port. Preserve the hostname for TLS. For example, the record
  `10 1 443 iroh.dev.golem.network.` gives `https://iroh.dev.golem.network/`.
  The [RelayMap](https://docs.rs/iroh/1.7.0/iroh/struct.RelayMap.html) holds
  the entire pool. Iroh will choose the home relay. SRV priority and weight
  do not restrict the pool.
- Configure each TCP target with `RelayConfig::new(url, None)`. The SRV
  record advertises the HTTPS relay. It does not specify a UDP port for
  QUIC address discovery.
- When no usable targets exist, select [Iroh's production relays](https://docs.rs/iroh/1.7.0/iroh/defaults/prod/fn.default_relay_map.html).
  Keep the two pools separate. An unsuccessful dial does not switch pools.
- Limit each lookup to three seconds. On the first lookup error, select
  public relays. Refresh after 300 seconds. A transient refresh error keeps
  the last pool. A successful empty answer or a missing record selects the
  public pool again.

Use [`yagna net status --details`](iroh-cli.md) to inspect the selection.
The [endpoint supervisor](../../core/net/src/hybrid/iroh/runtime.rs)
binds the endpoint with this map and publishes one filtered home relay
alongside its public endpoint ID. A changed map restarts the endpoint.

### Development relay check

The opt-in `dev_relay_round_trip` test exercises the selected map with
two disposable endpoints on a CI runner. Run it on CI with the command
below. Regular unit tests use synthetic DNS records.

```sh
cargo test --locked -p ya-net --lib --features iroh,encryption-strict \
  hybrid::iroh::tests::dev_relay_round_trip -- --exact --ignored
```

The probe requires the single expected development relay before binding.
It disables direct IP paths and uses a separate `golem/relay-probe/1` ALPN.
It checks both endpoint IDs, opens two bidirectional streams on one
connection and completes the second exchange while the first is pending.
It does not load a Golem key or send a GSB message.

### Authenticated GSB check

The standard unit suite runs
[`authenticated_aliases_share_independent_gsb_streams`](../../core/net/src/hybrid/iroh/rpc.rs)
when the `iroh` feature is enabled. Two loopback endpoints use disposable
Golem keys, authenticate their default IDs and aliases, and dispatch
`GsbRemotePing` calls through the local bus. The test holds one reply
while a second call and a reverse call finish on the same connection.
This test does not exercise publication on a live ya-relay server.

## Transport decisions

1. Enable Iroh by default in hybrid mode. Advertise a signed Iroh ticket
   alongside the existing UDP endpoints and prefer authenticated Iroh for
   `Reliable` calls. Keep ya-relay connected for discovery, compatibility
   and fallback. Keep GSB addresses, packets and errors stable.
2. Authenticate both Golem identities on each completed QUIC connection. Bind
   the proofs to the TLS session, both Iroh endpoints and the exact caller
   and destination. Prove only the aliases needed for that route.
3. Share an authenticated QUIC connection in both directions. Open a new
   bidirectional stream for every GSB call. Send all replies on that call's
   stream. Allow fallback only while the request is provably unsent.
4. Generate an independent Iroh key in memory for each endpoint lifetime.
   Enable direct IP paths only where address exchange and egress enforce
   the same privacy policy as the ticket. Provide a constrained Iroh relay
   mode for environments without these controls.

The [network CLI guide](iroh-cli.md) specifies how operators can check
publication, identify the transport actually used and diagnose fallback.

## Daemon behavior

| Daemon state | Publication and routing |
| --- | --- |
| Standard hybrid build, no override | Start both transports. Publish the additional ticket when the authenticated receiver is ready and a safe path exists. Prefer Iroh for each eligible peer. |
| `YA_NET_IROH_ENABLED=false` or `0` | Disable both inbound and outbound Iroh. Do not bind the endpoint, contact Iroh relays, advertise, discover or dial. Keep ordinary ya-relay registration. |
| Build without Iroh, or central mode | Skip all Iroh work. Report the reason locally. An environment setting cannot add missing build support. |
| Legacy relay, missing ticket, startup failure or peer without Iroh | Keep ordinary networking available. Report the relevant condition. Retry optional work in the background without delaying every call. |

Read the setting at daemon startup. Accept `true` and `1` to enable it
explicitly. An invalid value disables Iroh with a warning. A CLI process
reports the daemon's effective state even when its own environment differs.

## Integration with the current code

| Component | Responsibility |
| --- | --- |
| [Hybrid startup and shutdown](../../core/net/src/hybrid/service.rs) | Keep `build_client` and `FailFast::No`. Start an optional endpoint supervisor after the relay client is available. Own it on the existing Actix network thread. |
| [Network configuration](../../core/net/src/config.rs) | Parse the startup switch `YA_NET_IROH_ENABLED` separately from mandatory relay settings. Default to enabled in hybrid mode. |
| [Identity provider](../../core/net/src/hybrid/crypto.rs) | Reuse the same provider for local Golem signatures. Keep its `Rc`, `RefCell` and local futures on the network thread. Pass bounded messages to any tasks that require `Send`. |
| [GSB codec](../../core/net/src/hybrid/codec.rs) | Pass complete GSB packets to common dispatch. Keep the extra ya-relay framing in its adapter. |
| [Local identities](../../core/net/src/service.rs) | Startup collects all IDs. Require a live unlocked identity for Iroh. Refresh the allowed local IDs and public service prefixes on identity changes. |

The [router](../../core/net/src/hybrid/transport.rs) selects the transport
for each outgoing call before submission. The local acting ID, requested
peer and channel identify the queue. The relay adapter still owns
`State::forward_sink` and the relay reply map. Incoming Iroh requests
use a separate [stream handler](../../core/net/src/hybrid/iroh/rpc.rs)
with the existing GSB codec and public-service mapping. A reply always
uses the transport that delivered its request.

## Threat model

Trust the local identity service, the operator's network policy and the
cryptographic implementations. A remote peer can own valid keys, control its
ticket and traffic, or disconnect at any byte. Either relay can observe
metadata, delay or drop traffic. A discovery relay can replay a signed record.
Local host compromise and a peer deliberately executing an operation twice
are outside the delivery guarantee.

| Threat | Required property |
| --- | --- |
| Stale record, substituted endpoint or forwarding a proof between connections | Compare the dialled endpoint with the authenticated Iroh ID. Require fresh connection-bound Golem proofs for the original destination. |
| Forged caller, alias, reply or service address | Verify each acting ID separately. Restrict calls to the negotiated route and local public service. Bind pending replies to the selected path. |
| Cross-protocol signing, role reflection or replay | Use one versioned transcript, locally derived channel binding, explicit roles and fresh nonces. Disable early data. |
| Downgrade or missing relay support | Preserve the configured relay encryption and identity checks. Never convert a failed Iroh proof into a trusted relay identity. |
| Unwanted publication or outbound traffic to a local service | Filter tickets and control subsequent path discovery, DNS resolution and actual egress. |
| Resource exhaustion | Bound unauthenticated work, signatures, active connections, streams, buffered bytes, pending RPCs and cache entries. |
| Connection failure after submission | Report uncertain delivery through the existing error path. Never silently resubmit the RPC. |

## Mutual authentication

The [signed alternative address](https://github.com/golemfactory/ya-relay/blob/029360c95792d32ad9f70948fbd1a25453c0a40f/docs/alternative-addresses.md)
lets the client look up a default ID or alias. The lookup returns bytes.
It gives the application neither a fresh proof from the connected endpoint
nor a verified list of identities for incoming calls.

Use ALPN `golem/gsb/1`. Wait for the full TLS handshake on both sides, check
the negotiated ALPN and get the peer's [authenticated endpoint ID](https://docs.rs/iroh/latest/iroh/endpoint/struct.Connection.html#method.remote_id).
The dialler requires the ticket's exact ID. Reject self-connections. Do not
accept [0-RTT data](https://www.rfc-editor.org/rfc/rfc8446.html#section-8).

Reserve the first client-initiated bidirectional stream for authentication
and connection control. Keep it open for the connection lifetime. The client
sends the first bytes immediately. Let `C` and `S` denote the QUIC initiator
and acceptor. Each acting ID can be the default ID. Start with one incoming
bidirectional stream allowed per peer. S uses that allowance for the control
stream from C. Refuse any server-initiated stream before authentication.

| Step | Message | Receiver action |
| --- | --- | --- |
| 1. C to S | Hello with client nonce, client default, caller and requested target | S checks that it serves the requested target and that the identity is unlocked. |
| 2. S to C | Challenge with server nonce and server default | C constructs the transcript with the original target and caller from its local request. |
| 3. C to S | Proofs for the client default and, if distinct, caller | S verifies both before asking its identity service to sign. |
| 4. S to C | Proofs for the server default and, if distinct, target | C checks both proofs against its original request and opens its incoming RPC stream budget. |
| 5. C to S | Ready with an empty payload | S opens its incoming RPC stream budget. Either peer can now initiate independent calls on this connection. |

Use a bounded, fixed-format preface. Encode each message as a type byte,
a big-endian `u16` payload length and exactly the expected fields. Assign
types 1 through 5 in table order. Generate two independent 32-byte nonces
with the OS random source. Use raw 32-byte endpoint IDs and raw 20-byte
Golem IDs. Reject missing, extra, repeated or out-of-order fields and frames.
An identity equal to its default requires exactly one signature. Never
dispatch data on the control stream. Gate RPC acceptance on authentication
state because QUIC does not order data across streams. Abort the connection
if the control stream fails or a second authentication exchange starts.

Derive the 32-byte `tls-exporter` channel binding locally with
[`Connection::export_keying_material`](https://docs.rs/iroh/latest/iroh/endpoint/struct.Connection.html#method.export_keying_material),
label `EXPORTER-Channel-Binding` and empty context per
[RFC 9266 §2](https://www.rfc-editor.org/rfc/rfc9266.html#section-2).
Use it only for this single authentication exchange. Fail closed if export
fails. Reconnect for a new authentication context.

Concatenate the canonical bytes in the order below. Use raw
identifiers and a single zero byte after the domain string.

```text
T = ASCII("golem/iroh/gsb/auth/v1") || 0x00
    || u8(len(ALPN)) || ALPN || tls_exporter
    || C_endpoint || S_endpoint || C_nonce || S_nonce
    || C_default || C_caller || S_default || S_target

digest = SHA-256(T || role_u8 || signer_id)
role_u8 = 1 for C, 2 for S
```

Construct the digest locally. Sign only for the selected local identities
through `IdentityCryptoProvider::get` and `Crypto::sign`. The
[identity service](../../core/identity/src/id_key.rs) signs a 32-byte digest.
Check the 65-byte length before splitting the result into `v || r || s`.
For each expected signer, recover the secp256k1 public key with `ethsign` and
compare its derived `NodeId` to that exact ID. Send proofs in default-first
order. A peer cannot add aliases by listing them. The initiator discloses its
acting identity to the ticket endpoint during login. Avoid sending any other
aliases or GSB content during this phase.

After verification, the [authentication module](../../core/net/src/hybrid/iroh/auth.rs)
retains the proved default and acting IDs for each party. For
calls initiated by C, require caller `C_caller` and target `S_target`.
For calls initiated by S, require caller `S_target` and target `C_caller`.
Use a separate authenticated connection for a different pair of acting IDs.
Apply existing public-service checks. Reject mismatched transport prefixes,
broadcasts and unexpected message directions on each stream. On replies,
require the original requested identity in the remote proof and the same
connection generation. Apply these checks even in a non-strict build.
Never use `find_node` or the published-identity cache to complete an Iroh
proof. Keep the existing relay authorization path and `encryption-strict`
semantics intact.

On account lock or unlock, advance a local identity generation, invalidate
affected routes and in-flight handshakes, refresh aliases and reconnect the
relay as today. Check the generation again after asynchronous signing and
before dispatch. Close affected sessions on lock. If the event subscription
fails, suspend Iroh until the identity state is reliable. A remote lock
cannot be observed instantly. Limit authenticated session lifetime and
require new proofs on reconnect.

## Endpoint and address policy

Start one [endpoint](https://docs.rs/iroh/latest/iroh/endpoint/struct.Endpoint.html)
for the hybrid network process. Use a fresh Iroh Ed25519 secret generated
by the endpoint. Keep it in memory, disable TLS key logging and release
all endpoint handles on shutdown. Do not derive it from an Ethereum key
or persist it in the Yagna database. A restart rotates the endpoint ID.
Republish on startup and invalidate stale tickets on dial failure. If a
stable ID becomes necessary, review OS credential storage separately.

Use [`presets::Minimal`](https://docs.rs/iroh/latest/iroh/endpoint/presets/struct.Minimal.html)
with an explicit trusted relay map and no address lookup services. Avoid
automatic DNS publication, local discovery and port mapping. Keep normal
certificate verification for Iroh relays. Endpoint bind, discovery or
publication failure must leave ya-relay usable. Retry transient startup
failures in the background with capped exponential backoff and jitter.

Use the daemon's selected relay map. Apply changes to the endpoint and
republish the ticket if its approved paths change. Review operator capacity
before release. When the endpoint connects through public relays, their
operators can observe the source IP and endpoint ID. Document this and
the opt-out. Never accept arbitrary relay hosts from a peer. Tests and
private networks must be able to supply their own trusted map.

### Direct path controls

The daemon calls `clear_ip_transports()` and accepts relay connections
from its selected map. The [ticket filter](../../core/net/src/hybrid/iroh/tickets.rs)
reconstructs each address with the endpoint ID and one approved relay URL.
It discards every IP candidate. Before enabling direct paths, apply the
following additional policy to publication, candidate exchange and dialing.

- Use only canonical, global unicast IP addresses and valid nonzero ports.
  Exclude local interfaces as dial targets, private, loopback, link-local,
  shared, multicast, reserved and special-use ranges, and scoped IPv6.
  Normalize IPv4-mapped IPv6 before checking. Reject unsupported transports.
- Accept only exact preconfigured HTTPS relay URLs. Reject user information,
  arbitrary ports, paths, query strings, fragments and redirects outside the
  approved set. Resolve trusted hosts under operator policy. Enforce address
  restrictions at connection time, including after DNS changes. Follow the
  [OWASP SSRF guidance](https://cheatsheetseries.owasp.org/cheatsheets/Server_Side_Request_Forgery_Prevention_Cheat_Sheet.html).
- Build a fresh `EndpointAddr` from accepted paths. Never pass an unfiltered
  address or an ID with no usable path to the endpoint.

**Direct IP needs a separate check.** In [Iroh 1.7.0](https://docs.rs/crate/iroh/1.7.0/source/src/socket/remote_map/remote_state.rs),
`local_candidates` and `update_qnt_candidates` exchange addresses during NAT
traversal. The [publication filter](https://docs.rs/iroh/latest/iroh/endpoint/struct.Builder.html#method.addr_filter)
does not govern that exchange. The [QUIC configuration](https://docs.rs/iroh/latest/iroh/endpoint/struct.QuicTransportConfigBuilder.html#method.max_remote_nat_traversal_addresses)
ignores a zero candidate limit. Filtering the ticket alone cannot establish
privacy or constrain later probes.

For direct P2P, enforce candidate filtering before advertisement and outbound
probes, including path changes. Verify this in isolated networks by inspecting
the peer's candidates and actual packet destinations. Use a reviewed Iroh
integration that enforces both controls, or an isolated network with only
approved public interfaces and enforced egress. Where these controls are
unavailable, use [`clear_ip_transports()`](https://docs.rs/iroh/latest/iroh/endpoint/struct.Builder.html#method.clear_ip_transports)
and publish only the approved Iroh relay path with the endpoint ID.
If no safe path remains, withdraw the ticket and use ya-relay. An Iroh
connection via an Iroh relay still uses QUIC and the same Golem proofs.

### Publication and shutdown

1. Create a [`watch_addr()`](https://docs.rs/iroh/latest/iroh/endpoint/struct.Endpoint.html#method.watch_addr)
   watcher, read its initial value, then consume updates from the same
   watcher. Keep only the most recent pending value.
   Include the endpoint ID, one approved home relay when available and
   selected public direct paths when permitted. Prefer diversity across
   address families, then use a stable order.
2. Encode a binary [`EndpointTicket`](https://docs.rs/iroh-tickets/latest/src/iroh_tickets/endpoint.rs.html)
   with `EndpointTicket::new(addr).encode_bytes()`. Drop the lowest-priority
   path and re-encode until it fits. The shared budgets are 8 entries,
   256 bytes per address, 512 bytes for the encoded list and 590 bytes for
   the signed record. Account for other networks and protobuf overhead.
   Let the client enforce final limits. Never truncate a ticket or replace
   other networks' entries.
3. Serialize updates through one worker. Deduplicate encoded bytes, debounce
   changes and rate-limit updates. Publish with
   `set_alternative_address(IROH_TICKET_V1, bytes)`.
   Track desired state separately from acknowledgements. A legacy
   `false` suppresses rapid retries. An error can leave the new signed record
   in the client's local state. Retry with backoff and reconcile periodically
   with jitter even when the address is unchanged. This covers a restored
   relay session whose in-memory record was lost. The client handles signing,
   revisions and registration on reconnect.
4. On loss of all publishable paths, withdraw only the Iroh ticket.
   Keep watching for recovery. On disable or shutdown, stop new Iroh
   work and serialize `remove_alternative_address(IROH_TICKET_V1)` after
   pending updates while the signer and relay are available. Drain or
   cancel work and close the endpoint. Shut down the relay client last
   and only when stopping the network. Fit cleanup inside the current
   30-second shutdown budget. Withdrawal is best effort after key lock,
   a crash or network loss.

## Discovery, ordering and delivery

On a new eligible route, reuse a live authenticated connection first.
Otherwise share one pending `find_alternative_address(target, IROH_TICKET_V1)`
lookup per requested ID, including aliases. Bound the cache by size and
expiry. Cache positive results briefly, negative results for a shorter
interval and failures with capped exponential backoff and jitter. Invalidate
on identity or network changes. A failed dial evicts the stale address
without clearing the failure backoff.

Do not let a cached ya-relay sender permanently suppress Iroh. After a
negative cache entry or backoff expires, one new call can trigger a shared
background probe. Keep using the established route until the new one is
authenticated. Switch at a safe admission boundary without replaying prior
work. Do not probe all neighbours on startup. A legacy registration result
applies to that relay session. Re-evaluate after reconnect or a bounded
refresh so an upgraded server can restore Iroh without a Yagna restart.

Decode with `EndpointTicket::decode_bytes` after the byte limit check. Require
a canonical round trip and apply the path policy. Use one deadline for lookup,
dial, stream creation and authentication within the caller's remaining
budget. A missing or malformed ticket, older relay, timeout or failed proof
closes the candidate. A still-unsent call may independently use ya-relay
under its own identity checks. Discard all failed proof state.

### One bidirectional stream per Reliable call

The following calls overlap on a single authenticated connection. C and S
can both initiate calls. Stream numbers illustrate QUIC's allocation rules.

```text
Stream    Initiator    Request half                 Response half
0         C            Authentication and control in both directions
4         C            CallRequest A, FIN           Part A1, Part A2, Full A, FIN
8         C            CallRequest B, FIN           Full B, FIN
1         S            CallRequest C, FIN           Full C, FIN
12        C            CallRequest D (push), FIN    FIN
```

Call B can complete while A is still streaming. Cancelling B resets only
its stream. No application-level response multiplexer is needed for Iroh.

1. Coalesce concurrent dials for the same pair of acting IDs. Reuse an
   authenticated incoming connection for reverse calls. On simultaneous
   dials, prefer the connection initiated by the smaller endpoint ID when
   both are ready. Keep a live route until its streams drain. Never move or
   replay an in-flight call. Retire a spare connection only when idle.
2. Admit calls through a bounded FIFO per direction. Serialize **only**
   route choice and [`open_bi()`](https://docs.rs/iroh/latest/iroh/endpoint/struct.Connection.html#method.open_bi)
   in submission order. Give each call its own stream, decoder, reply
   channel and cancellation state. Wait for stream credit with a deadline.
   Never shift a queued call to another transport merely to bypass congestion.
3. Write exactly one existing GSB `CallRequest` and finish the request half.
   No separate RPC preface is needed. Each frame is the existing
   `u32be(length) || protobuf Packet` from `codec::encode_message`. The
   extra ya-relay prefix from `.framed()` stays in the relay adapter.
   Check frame length and byte credits before allocation. Reject trailing
   requests, malformed frames and incomplete bodies. Require request FIN
   before dispatch to avoid executing a partial or ambiguous request.
4. Accept streams in one loop and read them concurrently under bounded
   permits. Iroh
   [accepts in stream ID order](https://docs.rs/iroh/latest/iroh/endpoint/struct.RecvStream.html),
   but [QUIC does not order data across streams](https://www.rfc-editor.org/rfc/rfc9000.html#section-2).
   Preserve GSB admission order per direction by handing complete requests
   to the local bus in stream ID order. Advance the queue on dispatch,
   cancellation, reset or read deadline. Never wait for the previous RPC
   to finish. Reserve read capacity for the oldest pending request. A slow
   request body can delay admission up to its deadline. Responses run
   independently and can complete in any order.
5. On the reverse half, preserve the GSB request ID and return zero or
   more `Part` frames followed by a single terminal `Full` and FIN. Preserve
   existing error replies and the empty terminal marker from `reply_eos`.
   A `no_reply` push receives only FIN. Deliver chunks in order with
   backpressure. Premature EOF, a wrong request ID or extra frames fail
   that stream. Hold the terminal response until FIN and enforce a deadline.
   Do not interpret FIN alone as a successful GSB reply.
6. Bind the response channel directly to the stream and connection
   generation. Keep `State.requests` for relay replies only. Register a relay
   request before its first send and reject collisions. Share chunk conversion
   with `handle_reply`. A peer cannot resolve another stream's pending call
   by supplying its request ID. Release resources on completion, timeout,
   cancellation, reset and disconnect.

### Failure boundary

Mark a call submitted **before** handing it to a writer that can emit its
first request byte. Before this point the router can select ya-relay once
if Iroh is unavailable. After submission, a write failure, lost reply, reset
or cancellation never triggers replay. Explicitly reset incomplete sends and
stop reading cancelled streams. Report uncertain delivery through the GSB
service error and count failed pushes. Keep unrelated streams alive.
On connection loss, fail all submitted calls on that generation. Reconnect
only for unsent or new calls. Drain active work before planned route changes.
Execution order across an ambiguous failure and exactly-once execution are
outside this guarantee.

### Connection budgets

The [connection pool](../../core/net/src/hybrid/iroh/pool.rs) charges
each connection to its initiator for its entire life. An inbound session
can carry outbound calls without consuming an outbound connection slot.
The daemon reserves slots before authentication and releases them on
failure, cancellation or removal. It reserves capacity separately for
inbound and outbound handshakes. The outgoing setup deadline of five
seconds includes waiting for a handshake slot.

Set these variables on the daemon and restart it. All settings take
integer values. Invalid values produce a warning and use the default
for that setting. The default high water mark is 75% of the configured
maximum, rounded down. Default concurrency and per-peer limits are
capped at the corresponding connection maximum.

| Environment variable | Default | Range |
| --- | ---: | --- |
| `YA_NET_IROH_INBOUND_MAX_CONNECTIONS` | 64 | 1–65536 |
| `YA_NET_IROH_OUTBOUND_MAX_CONNECTIONS` | 4096 | 1–65536 |
| `YA_NET_IROH_INBOUND_HIGH_WATER_MARK` | 48 | 0 to inbound maximum minus one |
| `YA_NET_IROH_OUTBOUND_HIGH_WATER_MARK` | 3072 | 0 to outbound maximum minus one |
| `YA_NET_IROH_INBOUND_MAX_HANDSHAKES` | 8 | 1 to the smaller of 1024 and the inbound maximum |
| `YA_NET_IROH_OUTBOUND_MAX_HANDSHAKES` | 32 | 1 to the smaller of 1024 and the outbound maximum |
| `YA_NET_IROH_INBOUND_PER_PEER` | 4 | 1 to the inbound maximum |
| `YA_NET_IROH_POOL_SWEEP_SECS` | 5 | 1–300 |
| `YA_NET_IROH_POOL_MIN_IDLE_SECS` | 10 | 0–3600 |
| `YA_NET_IROH_SESSION_LIFETIME_SECS` | 1800 | 1–86400 |

Each sweep considers the two directions separately. Above the high water
mark it closes up to one eighth of the excess, rounded up, starting with
the least recently used idle sessions. An eligible session has no RPC
streams and has been idle for at least the configured minimum. At 64
inbound sessions with the default settings the first sweep can close
two idle connections. It leaves the outbound pool alone.

At the hard limit, a new arrival cannot displace an existing connection.
A full inbound pool with no idle candidates starts draining the oldest
session once it is at least one sweep interval older than the minimum
idle duration. This prevents short repeated calls from keeping all slots.
The daemon waits for that slot to clear before forcing another such
rotation. It checks the per-peer limit independently for a verified Golem
default ID and an Iroh endpoint ID. Aliases share the default ID's budget.
Separate identities on separate endpoints can still compete for slots.

The lifetime check runs on each sweep. A draining session takes no new
calls. Existing calls can finish. The daemon closes the session on a later
sweep when it has no active streams and has been idle for at least one
second. Explicit disconnect, identity changes and connection failures can
still interrupt calls. The hard limit counts sessions that are draining.
A local `connection-limit` does not trigger a peer failure backoff. An
unsent automatic request can fall back to ya-relay.

The limits describe capacity. Actual throughput and memory use depend on
the workload. The RPC limits remain 16 streams per connection per direction
and 32 inbound plus 32 outbound RPC streams across the daemon. The router
allows up to the larger of 256 and the outbound connection maximum in
pending route queues, with a shared 64 MiB limit on queued frame bytes.
See [CLI diagnostics](iroh-cli.md#inspect-connection-budgets).

### Resource limits and observability

Check the 4 MiB frame limit and queue budgets against GSB payload fixtures
and CI memory measurements before rollout. Route oversized outbound requests
through ya-relay before submission when possible. A reply that exceeds
the protocol limit fails on the original path. Validate large streaming
replies before enabling the transport for their callers.

Use the existing metrics facade. Count route choices, cache outcomes,
publication results, dial and proof outcomes, fallbacks by reason, rejected
frames and uncertain deliveries. Record setup latency by phase and end to
end. Track active sessions, handshakes and queued bytes. Use bounded labels
only. Keep peer IDs, URLs, tickets, signatures and channel bindings out of
metrics and diagnostic logs.

## Validation plan

Use the existing pull request CI. The table groups review scenarios by
component. It describes the evidence to collect before rollout.

| Stage | Change | CI evidence required |
| --- | --- | --- |
| 1a | Update the ya-relay client and lockfile. Enable Iroh relay selection and local status by default. | Verify the separate VPN stack pin, SRV parsing, map selection, refresh failures and public fallback. |
| 1b | Add the optional endpoint, key lifecycle, address policy, publisher and metrics. Keep advertisement in controlled tests until the receiver is ready. | Verify disabled mode, bind failure, ticket size boundaries, path selection, change deduplication, withdrawal, relay restart with restored sessions, Yagna restart and key rotation. Inspect actual network traffic for forbidden paths. |
| 2a | Add bounded discovery, ticket validation and connection pooling. | Test absent, invalid, oversized, stale and disallowed tickets, negative caching, timeouts, concurrent lookups and old relay behavior. |
| 2b | Check proofs on the control stream before GSB dispatch. | Connect two real endpoints through a test Iroh relay and over controlled direct IP. Check matching exporters, different exporters on reconnect, known transcript vectors, replay rejection, role reversal, wrong endpoint, wrong Golem ID, alias lock and simultaneous dials. |
| 3a | Extract transport selection, reply paths and common dispatch. Keep the relay path active. | Compare GSB frame bytes, caller validation, errors, pushes and streaming replies against the baseline. Verify strict and compatibility builds. |
| 3b | Support `golem/gsb/1` for Reliable calls. Open one stream per RPC. | Verify concurrent forward and reverse calls, ordered dispatch, independent completion, cancellation, bounded memory and fallback with real Yagna processes. |
| 3c | Add local diagnostics and the [network CLI](iroh-cli.md). | Snapshot existing contracts and test route selection, forced probes, mixed versions and disconnect races. |
| 3d | Publish automatically and prefer authenticated Iroh. | Test fresh installations with no environment settings, explicit opt-out, legacy peers, relay upgrades and rollback. Verify release builds include support. |
| 4 | Evaluate Transfer on dedicated per-call streams with separate quotas and priorities. | Measure tail latency, throughput and peak memory under concurrent transfers and short calls. Keep Transfer on ya-relay until both peers explicitly support it. |

### Dependency and build checks

- At review time [ya-relay #383](https://github.com/golemfactory/ya-relay/pull/383)
  targets `main` and [#386](https://github.com/golemfactory/ya-relay/pull/386)
  targets its branch. The [workspace](../../Cargo.toml) pins the client at
  `029360c95792d32ad9f70948fbd1a25453c0a40f` for development. Prefer a
  verified mainline commit containing both changes once available.
  Keep the independent `ya-relay-stack` revision
  `c92a75b0cf062fcc9dbb3ea2a034d913e5fad8e5` used by
  [VPN networking](../../utils/networking/Cargo.toml). The client's
  transitive stack tracks the client revision. Regenerate and review
  [Cargo.lock](../../Cargo.lock) on CI.
- The root feature `iroh = ["ya-net/iroh"]` is in Yagna's
  `default` list alongside `encryption-strict`. Keep the library's
  default feature set empty. In [ya-net](../../core/net/Cargo.toml)
  make Iroh and its supporting dependencies optional. Update the documented
  no-mimalloc build to retain Iroh. Use the reviewed
  baseline [iroh 1.7.0](https://docs.rs/crate/iroh/1.7.0/source/Cargo.toml),
  [iroh-base 1.7.0](https://docs.rs/crate/iroh-base/1.7.0/source/Cargo.toml)
  and [iroh-tickets 1.0.0](https://docs.rs/crate/iroh-tickets/1.0.0/source/Cargo.toml).
  All three declare Rust 1.91. Disable the dependency's automatic Cargo
  features and select `tls-ring` explicitly. Verify one compatible `iroh-base` type across both
  crates. Check Rustls provider selection under workspace feature unification.
  Declared minimum versions alone do not prove compatibility with the
  [Rust 1.97.0 toolchain](../../mise.toml).
- The [HTTP certificate check](../../.github/scripts/check_reqwest_tls.py)
  keeps the existing Reqwest 0.12 WebPKI requirement. Reqwest 0.13 uses
  `rustls-no-provider` for the reviewed Iroh dependencies. They supply
  their own Rustls configuration with embedded WebPKI roots. Inspect the
  constructors again before allowing a different consumer or version.
- The existing [CI workflow](../../.github/workflows/ci.yml)
  gates Windows, macOS and integration jobs separately. All-feature Clippy
  does not run the optional transport tests. Require actual Linux, Windows
  and macOS results and check supported cross-builds. Test two default
  binaries with no override, explicit runtime opt-out and a build without
  the feature. Isolate the [test daemon](../../test-utils/test-framework/src/yagna.rs)
  and Goth fixtures from public Iroh infrastructure.

### Integration scenarios that decide readiness

1. Run isolated fixtures for a Yagna binary predating this change and a new
   binary, in both directions. Use a legacy ya-relay server built from
   `5f3919b0` and a discovery-capable one from `029360c9`. Both manifests
   report 0.3.1, so pin the source or image digest. Verify legacy publication
   returns `false`, a known node without a record returns `None` and calls
   still complete over ya-relay. Keep the Iroh relay fixture separate.
2. With two new nodes, assert multiple distinct RPC stream IDs on the same
   authenticated connection and a single discovery operation for a cold
   burst. Stall a streaming reply and complete a later short call first.
   Cancel one call, then verify the other calls and the connection survive.
   Delay the first request body and verify ordered admission. Reset the
   oldest incomplete stream and verify that the next request can proceed.
   Split frame headers across reads and interleave replies on many streams.
3. Use a test service that counts executions per operation. Cut connectivity
   before submission, during upload, after dispatch and before the final
   reply. Assert one execution after successful fallback, zero or one after
   an ambiguous failure, and no second transport submission. Repeat for
   pushes, wrong-stream replies and an expired connection generation.
4. Reject unauthorized callers and unproved aliases before bus dispatch.
   Repeat with strict mode enabled and with the compatibility build. Verify
   a rejected Iroh proof cannot authorize a relay request. In strict mode
   a peer without relay encryption must still fail on the relay path.
5. Saturate stream, handshake and byte budgets with slow readers and
   incomplete requests. Verify bounded queues, admission deadlines, cleanup,
   independent progress of other peers and orderly shutdown.

Production deployment of ya-relay-server and Yagna is separate. Set `YA_NET_IROH_ENABLED=false` on the daemon and restart to
return to the existing data path.
