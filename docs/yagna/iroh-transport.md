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

Set `YA_NET_IROH_RELAY_URLS` to a comma-separated list of trusted HTTPS
origins to override discovery. The daemon uses only those relays, even
if all of them are unreachable. An empty list or an invalid entry disables
Iroh. The daemon rejects credentials, queries, fragments and non-root paths.
TLS certificate checks still apply. The setting affects only the Iroh pool.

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
2. Verify a separate delegation from each unlocked Golem identity to the
   authenticated Iroh endpoint. Share one connection across all verified
   aliases. Check the caller and destination on every request.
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
| Stale record, substituted endpoint or forwarding a proof between connections | Check the ticket and every signed delegation against the authenticated Iroh ID. Reject expired and superseded credentials. |
| Forged caller, alias, reply or service address | Verify each acting ID separately. Restrict calls to the negotiated route and local public service. Bind pending replies to the selected path. |
| Cross-protocol signing, role reflection or replay | Use a versioned signing domain and a bounded lifetime. Require possession of the delegated key through TLS. Disable early data. |
| Downgrade or missing relay support | Preserve the configured relay encryption and identity checks. Never convert a failed Iroh proof into a trusted relay identity. |
| Unwanted publication or outbound traffic to a local service | Filter tickets and control subsequent path discovery, DNS resolution and actual egress. |
| Resource exhaustion | Bound unauthenticated work, signatures, active connections, streams, buffered bytes, pending RPCs and cache entries. |
| Connection failure after submission | Report uncertain delivery through the existing error path. Never silently resubmit the RPC. |

## Mutual authentication

Use ALPN `golem/gsb/1`. Wait for the full TLS handshake and check
[Connection::remote_id()](https://docs.rs/iroh/latest/iroh/endpoint/struct.Connection.html#method.remote_id).
Reject a self-connection or a mismatch with the dialled endpoint. Do not
accept early data. Automatic routing can use ya-relay before submission.

### Endpoint delegations

At endpoint startup the [supervisor](../../core/net/src/hybrid/iroh/runtime.rs)
asks the default Golem key and every other unlocked key to sign separately.
All signatures in the set use the same issue time. The
[delegation module](../../core/net/src/hybrid/iroh/delegation.rs) computes

```text
SHA-256(ASCII("golem/iroh/gsb/delegation/v1") || 0x00
        || endpoint_id_32 || default_id_20 || signer_id_20 || issued_at_ms_u64be)
```

A batch contains the unsigned big-endian Unix timestamp in milliseconds,
then one or more entries of `signer_id[20] || v[1] || r[32] || s[32]`, default
first. The timestamp is part of every signed digest. Recover each secp256k1
public key and compare its Golem address to the claimed signer. Use the
endpoint from TLS when checking a peer or from the ticket when checking
a publication. Reject duplicate IDs, partial entries and the entire batch
on any invalid proof. A node supports up to 128 identities including the
default. A larger local set disables Iroh until the set fits.

Delegations expire after 48 hours. Allow at most one minute of clock lead.
Start renewal after 24 hours, check once a minute and retry failed renewals
while the old set is valid. Only the supervisor needs access to a signer.
Local lock and unlock events invalidate sessions, refresh the unlocked set
and rotate the endpoint key. Suspend Iroh if identity events are unavailable.

Keep active bindings and up to 262144 inactive bindings in RAM. Reject older issue
times and conflicting bindings at the same time. Permit reuse of an identical
binding. A new default delegation invalidates its old alias set. Remove the
least recently recorded inactive bindings under pressure. Use a monotonic
sequence to order entries even within one batch. Keep all bindings used by
live sessions until their last session ends. A disconnect evicts
ticket hints and retains the latest timestamps. Eviction or a restart loses
that history. A relay or an incoming peer can present a still-valid older
delegation until the receiver
learns about a newer one. A signature alone does not prove freshness.
Using that delegation also requires control of the corresponding Iroh key.

### First bidirectional stream

The dialler C verifies the [signed alternative address](https://github.com/golemfactory/ya-relay/blob/029360c95792d32ad9f70948fbd1a25453c0a40f/docs/alternative-addresses.md)
for the requested ID. Require a delegation signed by that ID for a default
lookup. For a previously unknown alias, also request the relay's node record.
Use the relay library to verify signatures by both the requested alias and
the delegated default on the same relay session key. Check that the default
matches the first authenticated identity. Reject discrepancies before updating
history. The two relay responses are independent. Require the target's own
Iroh proof before disclosing the dialler's aliases.
The acceptor S looks up C by its authenticated endpoint ID. An incoming
peer can supply its credentials directly without a reverse relay lookup.

| Sender | Frame | Action |
| --- | --- | --- |
| C | 1 · Hello | Send an empty payload. |
| S | 2 · Authorize | Request credentials only if S has no current binding for C. The payload is empty. |
| C | 5 · Target, optional | After Authorize, request the 20-byte target ID if the dialler lacks its current signed alias delegation. |
| S | 6 · Target proof | Send only the default and requested alias proofs. C verifies both for this endpoint before it can disclose its identities. |
| C | 3 · Delegations | On Authorize, send all unlocked identities with their proofs. S verifies the batch and applies the peer limit. |
| S | 4 · Ready | Echo C's known issue time, identity count and IDs, then append S's full signed batch. A known C receives this immediately after Hello. |
| C | 3 · Delegations, optional | If Ready omitted identities, send the default proof and missing proofs. On renewal send the full new batch. |
| S | 4 · Ready, optional | Verify the single update and confirm the resulting set. |

Frame each message with a type byte and a big-endian `u16` payload length.
The Ready echo uses a big-endian `u64` timestamp, a big-endian `u16` count
and 20 bytes per ID, default first. The echo reports what S knows about C.
It grants no authority. C checks S's signed batch against the published
default and its requested target. Both parties learn all unlocked aliases
of the other party. Only the default delegation is public in discovery.

C finishes its send half after a valid Ready confirms its full set. That
FIN can travel with the first RPC. S waits for FIN before dispatch. End
the control stream after authentication. A known complete set takes one
application round trip. A cold or incomplete set takes two. A cold call to an
alias without a cached proof needs one more round trip to prove the target.

### Per-call authorization

Either endpoint can send a Reliable call on the same connection. Read
the caller from `CallRequest.caller` and the target from
`/net/<target>/<service>`. Check the caller against current remote proofs
and the target against the unlocked local set. Apply the existing local
public-service check and bind replies to that stream. A newly superseded
or expired delegation cannot authorize another request. Let calls already
dispatched finish. Keep the existing ya-relay authorization path and
`encryption-strict` semantics.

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
   changes and rate-limit updates. Publish the canonical `iroh-ticket.v1`
   and the 93-byte default batch `iroh-delegation.v1` together with
   `set_alternative_addresses`. Preserve all unrelated entries.
   Track desired state separately from acknowledgements. A legacy
   `false` suppresses rapid retries. An error can leave the new signed record
   in the client's local state. Retry with backoff and reconcile periodically
   with jitter even when the address is unchanged. This covers a restored
   relay session whose in-memory record was lost. The client handles signing,
   revisions and registration on reconnect.
4. On loss of all publishable paths, withdraw both Iroh entries.
   Keep watching for recovery. On disable or shutdown, stop new Iroh
   work and serialize the updated list after
   pending updates while the signer and relay are available. Drain or
   cancel work and close the endpoint. Shut down the relay client last
   and only when stopping the network. Fit cleanup inside the current
   30-second shutdown budget. Withdrawal is best effort after key lock,
   a crash or network loss.

## Discovery, ordering and delivery

On a new eligible route, reuse a live authenticated connection first.
Otherwise share one pending `find_alternative_addresses(target)`
lookup per requested ID, including aliases. The lookup and failure caches
each hold up to the larger of 1024 and the outbound connection limit.
Evict expired retries first under pressure. Cache valid addresses for
30 seconds and absent tickets for five seconds. Apply capped exponential
backoff and jitter to failed dials. Invalidate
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
0         C            Authentication, FIN          Ready, FIN
4         C            CallRequest A, FIN           Part A1, Part A2, Full A, FIN
8         C            CallRequest B, FIN           Full B, FIN
1         S            CallRequest C, FIN           Full C, FIN
12        C            CallRequest D (push), FIN    FIN
```

Call B can complete while A is still streaming. Cancelling B resets only
its stream. No application-level response multiplexer is needed for Iroh.

1. Coalesce concurrent dials to the same endpoint across aliases. Reuse an
   authenticated incoming connection for reverse calls. On simultaneous
   dials, prefer the connection initiated by the smaller endpoint ID when
   both are ready. For two connections in the same direction, keep the newer
   one. Run the receiver on both connections until the spare drains. Never move or
   replay an in-flight call. Retire a spare connection only when idle.
2. Admit calls through a bounded FIFO per direction. Serialize **only**
   route choice and [`open_bi()`](https://docs.rs/iroh/latest/iroh/endpoint/struct.Connection.html#method.open_bi)
   in submission order. Give each call its own stream, decoder, reply
   channel and cancellation state. Wait for stream credit with a deadline.
   After FIFO admission, allow two seconds for Iroh setup in auto mode
   and five seconds for forced Iroh. This includes discovery, handshake
   capacity, transmit bytes and QUIC stream credit. The overall route
   preparation deadline is ten seconds. An application can time out sooner.
   Market discovery allows five seconds for `RetrieveOffers` after a
   broadcast. Set `MARKET_RETRIEVE_OFFERS_TIMEOUT` to a duration such as
   `7500ms` to change this deadline. Longer waits also delay the next
   broadcast in the sequential receiver.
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
   A `no_reply` push receives only FIN. Both ends use a ten-second push
   deadline. Return `CallReplyBadRequest` for an unmapped public service.
   A stream stop cancels the reply pump. Restart the five-minute idle
   timeout on each response chunk. Deliver chunks in order with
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
failure, cancellation or removal. It tracks inbound and outbound handshakes
separately. Only the dialler that holds the endpoint lock takes an outbound
handshake slot. When capacity is exhausted, actively refuse connections
through approved relays so that the sender can fall back promptly.

Set these variables on the daemon and restart it. All settings take
integer values. Invalid values produce a warning and use the default
for that setting. The default high water mark is 75% of the configured
maximum, rounded down. Default concurrency and per-peer limits are
capped at the corresponding connection maximum.

| Environment variable | Default | Range |
| --- | ---: | --- |
| `YA_NET_IROH_INBOUND_MAX_CONNECTIONS` | 256 | 1–65536 |
| `YA_NET_IROH_OUTBOUND_MAX_CONNECTIONS` | 4096 | 1–65536 |
| `YA_NET_IROH_INBOUND_HIGH_WATER_MARK` | 192 | 0 to inbound maximum minus one |
| `YA_NET_IROH_OUTBOUND_HIGH_WATER_MARK` | 3072 | 0 to outbound maximum minus one |
| `YA_NET_IROH_INBOUND_MAX_HANDSHAKES` | 32 | 1 to the smaller of 1024 and the inbound maximum |
| `YA_NET_IROH_OUTBOUND_MAX_HANDSHAKES` | 32 | 1 to the smaller of 1024 and the outbound maximum |
| `YA_NET_IROH_INBOUND_PER_PEER` | 4 | 1 to the inbound maximum |
| `YA_NET_IROH_POOL_SWEEP_SECS` | 5 | 1–300 |
| `YA_NET_IROH_POOL_MIN_IDLE_SECS` | 10 | 0–3600 |
| `YA_NET_IROH_POOL_MAX_IDLE_SECS` | 900 | 1–86400 |
| `YA_NET_IROH_SESSION_LIFETIME_SECS` | 10800 | 1–86400 |

Each sweep considers the two directions separately. Above the high water
mark it starts draining up to one eighth of the excess, rounded up, starting with
the least recently used idle sessions. An eligible session has no RPC
streams and has been idle for at least the configured minimum. With 256
inbound sessions and the default settings, the first sweep can select
eight idle connections. The outbound pool is independent. Even below the
high water mark, drain any session that reaches the maximum idle duration.
The default idle limit is 15 minutes. QUIC keep-alives and Market
broadcasts over ya-relay do not reset this timer.

At the hard limit, a new arrival cannot displace an existing connection.
A full inbound pool with no idle candidates starts draining the oldest
session once it is at least one sweep interval older than the minimum
idle duration. This prevents short repeated calls from keeping all slots.
The daemon waits for that slot to clear before forcing another such
rotation. It checks the per-peer limit independently for a verified Golem
default ID and an Iroh endpoint ID. Aliases share the default ID's budget.
Separate identities on separate endpoints can still compete for slots.

The default session lifetime is three hours. At the next sweep, the daemon
starts draining the session even if calls are active. Each side reserves
one unidirectional stream for GOAWAY. The retiring side stops opening RPCs and sends byte 1
followed by the first unused bidirectional stream index as a big-endian
`u64`. Its peer stops opening RPCs and sends its own cutoff. Continue to
accept requests reserved below the peer's cutoff, including requests that
arrive after GOAWAY. Each endpoint sends FIN once its active calls finish.
After receiving the peer's FIN and the transport acknowledgement for
the local FIN, release the idle session without waiting for the next sweep.
Limit the wait for a reciprocal header to ten seconds. If the exchange fails or times out,
stop accepting new RPC streams. Finish admitted calls, including any stream
waiting for a read permit. Retire the unresponsive session after twenty
idle seconds. Explicit disconnect, identity changes and connection failures
can still interrupt calls. The hard limit counts draining sessions. A failed handshake puts only that endpoint on
cooldown. When that list fills, discard the oldest cooldown.
A local `connection-limit` does not trigger a peer failure backoff. An
unsent automatic request can fall back to ya-relay.

Each connection allows 16 RPC streams per direction. The QUIC receive
windows are 1 MiB per stream and 4 MiB per connection. The send window
is 4 MiB per connection. A ten-second body read deadline restarts after
each successful read.

Iroh budgets 64 MiB each for receiving and sending framed data across
the daemon. Each connection has an 8 MiB limit in each direction. Read the
four-byte length before reserving receive capacity. Reserve requests in
stream order and read their bodies concurrently. Release receive bytes at
dispatch and transmit bytes after the write. Before reading the next reply,
reserve space in the local channel. A slow consumer then waits without
holding frame credits. Closing the channel cancels the RPC stream.

Each of Reliable, Transfer and UDP has an independent 64 MiB send queue
and its own route table. Each table allows the larger of 256 and the
outbound connection limit in pending routes. Reliable allows 64 pending
sends per route. UDP and Transfer charge at least 1 KiB per queued packet
and have no 64-packet cutoff. UDP skips the FIFO. Full queues reject new
sends. These budgets exclude QUIC windows, task overhead and data already
delivered to the service bus.
See [CLI diagnostics](iroh-cli.md#inspect-connection-budgets).

### Resource limits and observability

Check the 4 MiB frame limit and queue budgets against GSB payload fixtures
and CI memory measurements before rollout. Route oversized outbound requests
through ya-relay before submission when possible. If the encoded reply would
exceed the limit, return a terminal GSB `ServiceFailure` on the same
stream with the original request ID. Never replay it on another path. Validate large streaming
replies before enabling the transport for their callers.

Use the existing metrics facade. Count route choices, cache outcomes,
publication results, dial and proof outcomes, fallbacks by reason, rejected
frames and uncertain deliveries. Record setup latency by phase and end to
end. Track active sessions, handshakes and queued bytes. Use bounded labels
only. Keep peer IDs, URLs, tickets, signatures and delegations out of
metrics and diagnostic logs.

## Validation plan

Use the existing pull request CI. The table groups review scenarios by
component. It describes the evidence to collect before rollout.

| Stage | Change | CI evidence required |
| --- | --- | --- |
| 1a | Update the ya-relay client and lockfile. Enable Iroh relay selection and local status by default. | Verify the separate VPN stack pin, SRV parsing, map selection, refresh failures and public fallback. |
| 1b | Add the optional endpoint, key lifecycle, address policy, publisher and metrics. Keep advertisement in controlled tests until the receiver is ready. | Verify disabled mode, bind failure, ticket size boundaries, path selection, change deduplication, withdrawal, relay restart with restored sessions, Yagna restart and key rotation. Inspect actual network traffic for forbidden paths. |
| 2a | Add bounded discovery, ticket validation and connection pooling. | Test absent, invalid, oversized, stale and disallowed tickets, negative caching, timeouts, concurrent lookups and old relay behavior. |
| 2b | Check proofs on the control stream before GSB dispatch. | Connect two real endpoints through a test Iroh relay and over controlled direct IP. Check cold and known peers, renewal, expiry, key rotation, forged aliases, wrong endpoint, alias lock and simultaneous dials. |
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
