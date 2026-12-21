# Network CLI for hybrid Yagna

## Available now

Run `yagna net status --details` to inspect the hybrid daemon's
[Iroh relay selection](iroh-transport.md#relay-selection-in-the-first-stage).
The command reads local state without querying DNS or probing a server.
The existing `yagna net status` output stays unchanged. With
`yagna --json net status --details`, the status object includes this
additional field when the example SRV record is present.

```json
{
  "iroh": {
    "relaySource": "golem-dns",
    "relayUrls": ["https://iroh.dev.golem.network/"]
  }
}
```

The source is `golem-dns` for usable SRV records or `public` for the
production fallback. The list is empty for `pending`, `disabled` and
`not-built`. This field reports configuration only. It gives no evidence
of a successful connection or ticket publication. An older daemon can
still serve plain `net status`.

The rest of this document proposes the interface for the complete
[Iroh transport](iroh-transport.md). Examples use illustrative values.

## What an operator should be able to tell

With the standard hybrid daemon, Iroh starts automatically. The node
keeps its UDP registration and advertises a signed additional address.
For each eligible Reliable call, the daemon prefers authenticated Iroh
and falls back to ya-relay before submission if necessary. No CLI command
is needed to activate this behavior.

| Question | Command | Network activity |
| --- | --- | --- |
| Did this daemon start Iroh and did ya-relay acknowledge its ticket? | `yagna net status` | Local snapshot |
| Does a peer advertise a usable ticket? | `yagna net find <node-id>` | Discovery only |
| Which route did our calls use, and why? | `yagna net routes [<node-id>]` | Local snapshot |
| What connections are open? | `yagna net sessions` | Local snapshot |
| Does an actual GSB round trip work? | `yagna net ping <node-id>` | Reliable and UDP diagnostics |
| Does Iroh itself work? | `yagna net ping <node-id> --transport iroh` | One Iroh GSB probe, no data fallback |
| Can we establish a route before a call? | `yagna net connect <node-id>` | Establish or reuse a route |
| Can we close this peer's connections? | `yagna net disconnect <node-id>` | Close peer connections and cancel dials |
| What virtual sockets exist? | `yagna net sockets` | Existing smoltcp snapshot |
| Which nodes are in the relay neighbourhood? | `yagna net list-neighbors <size>` | Existing ya-relay lookup or cache |

Keep the commands under `net`. Add one read-only command, `routes`.
Use `--details` on `status`, `sessions`, `find` and `connect` for the
extended projection. Keep `--json` global. Identify which commands send
traffic in their help text. No command changes persistent daemon settings.

## Keep transport, path and evidence separate

Use the same terminology in tables, help, JSON and metrics.

| Transport | Path | Meaning |
| --- | --- | --- |
| `iroh` | `direct` | Authenticated QUIC over a selected IP path |
| `iroh` | `relay` | Authenticated QUIC through an Iroh relay |
| `ya-relay` | `direct` | Existing peer-to-peer route with virtual TCP for Reliable |
| `ya-relay` | `relay` | Existing route forwarded through ya-relay-server |

Use `unknown` when path evidence is missing. Identify a local bus
short-circuit as `local` and never count it as a network success.
The Iroh and ya-relay servers are different services. A change from an
Iroh relay to a direct IP path leaves the authenticated connection and
its RPC streams intact.

Record the selected transport in the router at submission. For Iroh,
sample the selected path with [`Connection::paths()`](https://docs.rs/iroh/latest/iroh/endpoint/struct.Connection.html#method.paths)
and follow [`paths_stream()`](https://docs.rs/iroh/latest/iroh/endpoint/struct.Connection.html#method.paths_stream).
Use `is_selected()`, then `is_ip()` or `is_relay()`. For ya-relay, check
that a route exists before using `Client::is_p2p`. A false result can
also mean no route. A path is a snapshot. During migration, preserve the
path at submission and report the current path separately.

## Status and discovery

### `net status`

Keep the existing node, UDP addresses, session count and bandwidth fields.
Label their scope in human output. Add a compact Iroh section by default.
For example, the following node has a working endpoint and two authenticated
connections. It has received confirmation of publication from ya-relay.

```text
ya-relay    connected    sessions 3
Iroh        ready        ticket acknowledged    advertised 1 direct, 1 relay
            connections 2    active RPC streams 7
```

Read three independent facts from the daemon.

- **Endpoint** — `not-built`, `disabled`, `starting`, `ready`, `degraded`
  or `not-applicable` for central mode. Include a bounded reason for a
  degraded state. The CLI's own environment has no effect on this value.
- **Publication** — `none`, `pending`, `acknowledged`, `unsupported`,
  `failed` or `withdrawn`. Only a successful acknowledgement for the
  current ticket and relay session qualifies as `acknowledged`. A local
  signed entry can still be pending. Invalidate the acknowledgement on
  session change and show its age. A timeout does not prove withdrawal.
- **Traffic** — Count authenticated QUIC connections separately from
  active RPC streams. Exclude the control stream. Show counts of advertised
  path types separately from actual traffic. Do not mix GSB payload bytes
  with relay wire counters.

`--details` adds the local public endpoint ID, the filtered advertised
paths, last acknowledgement time, last failure reason and retry delay.
Never print private candidates, unfiltered tickets, secrets or proofs.
An unsupported ya-relay server leaves the daemon operational.

### `net find <node-id>`

Keep `endpoints` for ordinary UDP addresses and `encryption` for the
existing relay capabilities. Perform a bounded verified alternative lookup
for exactly the requested identity, including an alias. Reuse the discovery
cache. Show `usable`, `absent`, `rejected`, `unavailable` or `disabled`
beside the ordinary result. A usable ticket means it passed validation
and has a permitted path. It says nothing about reachability or a live
Golem proof. Never dial, authenticate or probe a peer from `find`.

An empty result for a known node cannot distinguish an old relay from a
peer without a ticket. Report `absent` unless the daemon has independent
evidence. Preserve the ordinary lookup result when the optional lookup
fails. Keep unknown-node errors distinct. Only display verified, filtered
public path details on explicit request. Only an authenticated connection
can establish an alias association for route reuse.

## Inspect live traffic

### `net routes [<node-id>]`

Show a bounded snapshot of local route decisions. Never trigger discovery,
dial a peer, refresh caches or send a ping. This command explains a fallback
even after the failed Iroh candidate has disappeared from `sessions`.

```text
Peer       Channel     Transport  Path    Active RPCs  Last decision
0x34…fa    reliable    iroh       direct            7  reused
0x34…fa    transfer    ya-relay   relay             1  channel policy
0xb1…08    reliable    ya-relay   direct            0  Iroh dial timeout
0x81…22    reliable    iroh       relay             2  authenticated
```

Group by local acting ID, requested remote ID and GSB channel. Keep aliases
distinct. Include direction for incoming traffic. Store the last decision
time, whether it came from an application or a diagnostic, and a bounded
reason such as `ticket-absent`, `ticket-rejected`, `dial-timeout`,
`auth-failed`, `backoff` or `channel-policy`. Preserve the original failure
through backoff. Distinguish an idle historical decision from a live route.
A forced probe must not overwrite the last automatic application decision.
An empty result means no recorded traffic. To test reachability, use `ping`.

### `net sessions`, `net sockets` and `net list-neighbors`

Show ya-relay sessions and authenticated Iroh connections in separate
sections of the human session view. One Iroh row represents a connection,
even when it carries many RPCs. Include the peer, current path, age, active
RPC streams and selected-path RTT if available. A connection RTT is distinct
from a GSB round trip. Do not invent a socket address for a relay URL.
Retain the server row for ya-relay and distinguish it from a peer route.
The existing session renderer puts `tx_total` in the inbound column and
`rx_total` in the outbound column. Do not copy this mapping into new
fields. Define `sentBytes` and `receivedBytes` from the daemon's perspective
and test them with asymmetric traffic. Handle any legacy correction
separately so historical counters do not silently change meaning.

Keep `sockets` specific to virtual sockets and explain this in its help.
QUIC streams have no corresponding virtual TCP port. Keep `list-neighbors`
specific to ya-relay. Do not fan out into per-neighbour address lookups.

## Probe and manage connections

### `net ping [<node-id>]` and `net connect <node-id>`

Accept `--transport auto|iroh|ya-relay` on these two commands. The default
is `auto`. An explicit transport applies to that operation only. It never
changes daemon policy, bypasses authentication or creates a persistent
route preference. A forced Iroh operation can still use ya-relay for
discovery and an Iroh relay for QUIC. It must fail if the data operation
cannot use Iroh.

- **Ping** uses the existing remote `GsbRemotePing`. Run one Reliable
  probe through the same router as normal calls. In auto mode also keep
  the independent legacy UDP probe. Explicit transport probes measure only
  the selected Reliable transport. Do not send duplicate Reliable probes.
  Keep the current ten-second per-probe ceiling including setup. Report
  end-to-end time, setup time, transport, path and fallback reason. A reused
  connection has zero setup time. A timeout has no latency value.
- **Without a node ID**, take a snapshot of connected peer identities from
  both transports. Exclude the server, aliases duplicated under the same
  acting identity and the local node. Use bounded concurrency. A forced
  transport without a target only probes peers already on that transport.
- **Connect** prepares and verifies the selected Reliable route. Reuse
  the daemon's connection pool. Require the complete Golem handshake for
  Iroh. For ya-relay, confirm the sender is connected rather than treating
  a cached sender handle as evidence. Do not create a second virtual TCP
  connection just to populate the output. Label the outcome `new` or
  `reused`. Keep discovery metadata and route preparation results separate.
  If metadata is missing, report that explicitly in the extended projection.
  A legacy projection that cannot provide the requested node object must
  return a metadata error. Keep any successfully established connection.
- **Keep-alive** remains accepted with its current neighbourhood meaning.
  The current hybrid handler ignores `Connect.keep`. Until neighbourhood
  retention is implemented, warn explicitly on stderr when it is requested.
  Do not reinterpret it as a QUIC timer, an unlimited pin or an automatic
  redial after disconnect.

For example, these two commands answer different questions.

```sh
yagna net ping "$PEER"
yagna net ping "$PEER" --transport iroh
```

The first can succeed over ya-relay and report the reason. The second
returns a nonzero status if Iroh cannot complete the probe. The following
rows illustrate separate invocations.

```text
Peer       Reliable    Transport  Path     UDP      Fallback
0x34…fa       8.4ms    iroh       direct   7.9ms    —
0x19…b4      31.7ms    iroh       relay   29.1ms    —
0xb1…08      82.4ms    ya-relay   direct  12.3ms    Iroh dial timeout
```

In auto mode retain the existing ping convention of returning the table
even when a measurement fails. Show the Reliable error independently of
UDP success. In batch mode report failures per peer. Invalid arguments,
daemon errors and a failed forced single-peer probe return nonzero.
For a forced local target, report that local delivery cannot exercise
the requested transport. Keep diagnostics on stderr in JSON mode.

### `net disconnect <node-id>`

By default, cancel pending dials and close the peer's Iroh connections
and ya-relay sessions, including known authenticated aliases. Never close
the shared endpoint, other peers or the relay server session. Resolve the
scope from live verified bindings. A ticket alone cannot authorize closing
other identities' connections.

Increment the peer generation before cancellation. Discard late dial
results, release affected stream permits and fail submitted calls without
replay. Reset cached route choices for that peer. Make repeated disconnects
idempotent. Return an error if either requested teardown fails. A future
new RPC may reconnect. Disconnect does not block the peer permanently.

## Compatibility and implementation

The [CLI](../../core/net/src/cli.rs) and [daemon handlers](../../core/net/src/hybrid/cli.rs)
communicate over [local GSB messages](../../core/model/src/net.rs).
Use new message IDs under `/local/net` for transport-aware operations.
Keep existing payloads and the [REST status projection](../../core/net/src/hybrid/rest_api.rs)
stable. Keep the remote diagnostic message and public GSB addresses unchanged.

- Bind the CLI handlers to the same router and a read-only snapshot of its
  state. In [`start_network`](../../core/net/src/hybrid/service.rs) move
  `cli::bind_service` after router construction. Carry observation
  and forced selection as local per-call state. Do not put an override in a
  remotely supplied address, a process-wide variable or a peer's message.
- Preserve the old `GsbPing.tcp_ping` and `Connect.reliable_channel`
  semantics for old clients with an explicit legacy path. The current
  `cli_ping` uses `.service()`, which would otherwise silently become QUIC.
  The existing disconnect handler must also close Iroh sessions.
- An older daemon can serve legacy commands. Detect missing support with
  a read-only capability check before an operation. Never retry a mutation
  on a timeout. Use the old handler only on a definite missing capability,
  never after an uncertain command result. Reject unsupported transport
  overrides and new diagnostics clearly. In central mode report transport
  diagnostics as unavailable.

### JSON output

The global `--json` flag only changes rendering. The daemon must perform
the same actions with or without it. Preserve scripts by keeping existing
object fields, types and units. The [table formatter](../../utils/cli/src/table.rs)
uses column headings as JSON keys. Render new JSON explicitly with
[`CommandOutput::object`](../../utils/cli/src/cmd.rs) so human labels can
change independently. Each successful invocation emits one JSON value.

| Command | Existing JSON projection | Extended output |
| --- | --- | --- |
| `status` | Keep `listenAddress`, `publicAddress`, `sessions` and `bandwidth` scoped to ya-relay. | `--details` adds `iroh` with endpoint state, publication and separate counts. |
| `sessions` | Preserve the array of legacy session rows. | `--details` returns one object with `yaRelaySessions` and `irohConnections` arrays. |
| `find`, `connect` | Retain the existing node object. | `--details` adds `iroh` discovery metadata or an observed `route`. An explicit transport on `connect` includes the route. |
| `ping` | Keep `nodeId`, `alias`, `p2p`, `ping (tcp)` and `ping (udp)` with their existing types. Keep `p2p` scoped to ya-relay. Only report an actual virtual TCP measurement in `ping (tcp)`. | Add a `reliable` object to each row. A successful Iroh ping has a null legacy TCP value. |
| `routes` | New command. | Return an array of typed route snapshots, including full node IDs. |
| `disconnect`, `sockets`, `list-neighbors` | Preserve existing output, including JSON `null` on successful disconnect. | No change. |

Example of the new `reliable` field for an automatic ping that fell back
before sending the diagnostic request.

```json
{
  "transport": "ya-relay",
  "path": "direct",
  "elapsedMs": 82.4,
  "setupMs": 60.1,
  "reused": false,
  "fallbackReason": "dial-timeout",
  "error": null
}
```

The new fields use numeric milliseconds, JSON booleans and `null` for a
missing measurement. Existing ping times remain formatted strings or
`null`. Announce the additive ping change in the release notes. Scripts
that use `ping (tcp)` to check general reachability should use
`reliable.elapsedMs`. A script testing virtual TCP specifically can request
`--transport ya-relay`.

## CI checks

1. Snapshot all eight existing commands in plain and JSON modes against
   old and new daemons. Verify exact legacy key spelling, types and units.
   Parse each JSON response as one value. Test `--details`, invalid flags,
   an empty list and an unknown node.
2. With no environment override, verify startup, acknowledgement and a
   successful automatic Iroh call. Test opt-out, feature absence, offline
   startup and an old server. Ensure passive commands cause no peer dials.
3. Distinguish direct Iroh, relayed Iroh, direct ya-relay and forwarded
   ya-relay. Migrate paths during a call. Verify the current path changes,
   while the recorded decision and connection count remain stable.
4. Force each transport. Simulate a missing ticket, timeout and wrong
   identity. Check that a forced Iroh failure never reports a successful
   ya-relay ping. Run concurrent auto and forced probes to isolate overrides.
5. Hold multiple RPCs open and verify one connection with multiple active
   streams. Disconnect through an alias during a dial. Verify no late
   resurrection, interrupted RPC replay or impact on unrelated peers.
