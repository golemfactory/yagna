# Network CLI for hybrid Yagna

## Test discovery and delivery

Use two hybrid daemons built with the transport changes. The default Yagna
build includes Iroh. The daemon keeps its UDP registration and attempts to
publish an Iroh ticket and a signed default delegation together. The ya-relay server
must support signed alternative addresses for discovery. A server that
does not support them can still carry ordinary GSB traffic.

1. On **each** node, check the local state. Get the remote node ID from
   the other daemon's `nodeId` field.

   ```sh
   yagna --json net status --details | jq '{nodeId, iroh}'
   ```

   Look for `endpoint: "ready"`, `publication: "acknowledged"` and at least
   one entry in `advertisedRelays`. The current daemon uses an Iroh relay
   for QUIC. The older discovery-only build, including `v0.18.3-rc1`,
   reports only `relaySource` and `relayUrls`. That output confirms relay
   selection alone. Use daemons with `golem/gsb/1` on both ends.

2. Set `PEER` to the other node's Golem ID. Look up its signed ticket.

   ```sh
   yagna --json net find "$PEER" --details | jq '.iroh'
   ```

   A `usable` result includes the endpoint ID and an approved relay URL.
   Check the endpoint ID against the other daemon's status. This lookup
   does not connect to the peer. Allow five seconds for a cached `absent`
   result to expire after publication.

3. Force an authenticated Reliable round trip. Then check automatic routing.

   ```sh
   yagna --json net ping "$PEER" --transport iroh | jq '.[].reliable'
   yagna --json net ping "$PEER" | jq '.[].reliable'
   yagna --json net sessions --details | jq '.irohConnections'
   yagna --json net routes "$PEER"
   ```

   A successful forced probe reports `transport: "iroh"` and a numeric
   `elapsedMs`. It cannot fall back to ya-relay. On a healthy connection
   the automatic probe can reuse the same session. Use `--transport ya-relay`
   for a separate virtual TCP measurement. The CLI returns nonzero on a
   failed forced single-peer probe. Use `set -o pipefail` when checking its
   exit status through a shell pipeline.

4. To check fallback, restart one daemon with `YA_NET_IROH_ENABLED=false`.
   Repeat the automatic and forced probes from the other node. The
   automatic probe can use ya-relay and report a `fallbackReason`. The
   forced Iroh probe must fail. Remove the setting and restart to re-enable
   Iroh. A restart rotates the public Iroh endpoint ID.

## Command reference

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

Use the global `--json` flag before `net`. Add `--details` to `status`,
`sessions`, `find` or `connect` for the extended projection. No command
changes persistent daemon settings.

## Transport and path

| Transport | Path | Meaning |
| --- | --- | --- |
| `iroh` | `relay` | Authenticated QUIC through an Iroh relay |
| `ya-relay` | `direct` | Existing peer-to-peer route with virtual TCP for Reliable |
| `ya-relay` | `relay` | Existing route forwarded through ya-relay-server |

The path can be `unknown` before a route is confirmed. A local
short-circuit reports `local`. Direct Iroh IP paths are disabled in
the daemon. See the [transport policy](iroh-transport.md#direct-path-controls).

## Status and discovery

### `net status`

The node, UDP addresses, session count and bandwidth fields describe
ya-relay. Human output adds a compact Iroh section. In JSON, use
`--details` for the additional `iroh` object.

- **Endpoint** can be `not-built`, `disabled`, `starting`, `ready` or
  `degraded`. Check `lastError` and `retryAfterMs` when startup fails.
  The setting belongs to the daemon. Central mode has no Iroh diagnostics.
- **Relay selection** reports `golem-dns` for usable SRV records or
  `public` for the production fallback. The `custom` source uses only the
  HTTPS origins from `YA_NET_IROH_RELAY_URLS`. The list is empty for `pending`,
  `disabled` and `not-built`. Compare the configured `relayUrls` with
  the filtered `advertisedRelays` for the local endpoint.
- **Publication** can be `none`, `pending`, `acknowledged`, `unsupported`,
  `failed` or `withdrawn`. The acknowledgement refers to the current
  ticket and ya-relay session. Check `acknowledgedAt` and
  `acknowledgementAgeMs` for its timestamp and age.
- **Traffic** counts authenticated QUIC connections and active RPC streams
  separately. Each connection also has a control stream that is excluded
  from the count. Zero active streams is normal after a ping finishes.

### Use a private Iroh relay

Set the same trusted relay pool on both daemons and restart them. For example,

```sh
export YA_NET_IROH_RELAY_URLS=https://relay.example.org,https://backup.example.org:8443
```

This disables SRV discovery and public fallback for Iroh. Use valid HTTPS
certificates and root URLs. An invalid list disables Iroh. Unset the variable
to restore discovery.

### Inspect connection budgets

```sh
yagna --json net status --details | jq '.iroh | {connections, activeStreams, inbound, outbound}'
yagna --json net sessions --details | jq '.irohConnections[] | {nodeId, direction, draining, activeStreams}'
```

Each direction reports `connections`, `draining`, `highWaterMark`,
`maxConnections`, `handshakes` and `maxHandshakes`. The direction identifies
who opened the connection. Either side can start an RPC. A draining
connection counts towards the maximum while both peers exchange GOAWAY
and finish previously reserved calls. Pending setup can reserve slots before
the connections appear in the authenticated session counts.

A requestor that needs a larger pool can set these variables before starting
the daemon. Check available memory and relay capacity under a representative
load. See the [connection budgets](iroh-transport.md#connection-budgets)
for all settings and the rotation policy. By default, a session starts
draining after 15 minutes of inactivity or three hours of total lifetime.
Pool pressure can trigger earlier rotation. Admitted calls can finish.
Set `YA_NET_IROH_POOL_MAX_IDLE_SECS` and `YA_NET_IROH_SESSION_LIFETIME_SECS`
in seconds to change these thresholds.

```sh
export YA_NET_IROH_OUTBOUND_MAX_CONNECTIONS=8192
export YA_NET_IROH_OUTBOUND_HIGH_WATER_MARK=6144
export YA_NET_IROH_OUTBOUND_MAX_HANDSHAKES=64
```

### `net find <node-id>`

The `endpoints` and `encryption` fields describe ya-relay. The optional
lookup verifies the signed address for the requested ID. A new alias can
require a second relay query for the default and alias session proofs. An
Iroh connection also checks the target's own delegation before sending
the caller's identities.
The CLI preserves the UDP result if the additional lookup fails. An unknown
node still fails the ordinary lookup.

| `iroh.status` | Meaning |
| --- | --- |
| `usable` | The ticket has an approved path and a valid default delegation. A ping checks reachability. |
| `absent` | The peer has no published ticket or the server lacks support. |
| `rejected` | The ticket or default delegation failed validation, or the delegation is missing. |
| `unavailable` | The optional lookup could not complete or verify the record. |
| `disabled` | This daemon has no active Iroh runtime. |

## Inspect live traffic

### `net routes [<node-id>]`

The daemon retains up to 512 local decisions. It samples UDP pushes at
most once per second per identity pair and direction. Their recorded path
is `unknown`. Check `currentPath` for the current ya-relay path. It groups them by local and
remote acting ID, channel, direction and whether the local operation was a
diagnostic. A forced probe has a separate row from application traffic.
The JSON field `decidedAt` records when the daemon selected the route.
Compare `decision.path` with `currentPath`, which is null when there is no
matching connection. A fallback reason can remain visible during retry
backoff. An empty table means the daemon has no matching observations.
Use `ping` to test reachability.

### `net sessions`, `net sockets` and `net list-neighbors`

The human view has a ya-relay table and an Iroh table. One Iroh row
represents one authenticated connection shared by all verified aliases.
In detailed JSON, `localId` and `nodeId` identify the defaults. The lists
`localIds` and `remoteIds` include the defaults and aliases. Each unlocked
identity supplies its own signed delegation. An authenticated peer learns
the full unlocked set. Use `net routes` to see the IDs used by each call.
The selected-path RTT differs from a GSB round trip. Iroh byte counters
cover framed GSB data in each direction and exclude control traffic.
The extended JSON view uses `sentBytes` and `receivedBytes` from the daemon's
perspective. Legacy JSON retains its historical inbound and outbound mapping.

`sockets` shows virtual sockets. QUIC streams have no corresponding virtual
TCP port. `list-neighbors` uses ya-relay and does no per-peer ticket lookup.

## Probe and manage connections

### `net ping [<node-id>]` and `net connect <node-id>`

Both commands accept `--transport auto|iroh|ya-relay`. The default
is `auto`. An explicit transport applies to that operation only. It never
changes daemon policy, bypasses authentication or creates a persistent
route preference. A forced Iroh operation can still use ya-relay for
discovery and an Iroh relay for QUIC. It must fail if the data operation
cannot use Iroh.

- **Ping** sends one Reliable `GsbRemotePing` through the same router as
  normal calls. Auto mode also sends an independent UDP probe. Each
  probe has ten seconds, including setup. A timeout has no latency value.
  Automatic routing allows up to two seconds for Iroh setup before
  switching to ya-relay. A forced Iroh probe allows five seconds for setup.
- **Without a node ID**, ping takes a snapshot of connected peer identities
  and runs up to eight probes concurrently. A forced transport limits this
  list to peers on that transport.
- **Connect** completes the Golem handshake for Iroh or connects a ya-relay
  sender. It reports `new` or `reused`. The latter refers to the peer
  session. The extended output can return `metadata: null` if the ordinary
  node lookup fails after setup. The legacy output reports a metadata error
  and leaves the new connection open.
- **Keep-alive** remains accepted for compatibility. The hybrid daemon
  ignores `--keep-alive` and the CLI prints a warning on stderr.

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
0x34…fa       8.4ms    ya-relay   direct   7.9ms    ticket-absent
0x19…b4      31.7ms    iroh       relay   29.1ms    —
0xb1…08      82.4ms    ya-relay   direct  12.3ms    Iroh dial timeout
```

In auto mode a failed measurement still produces a table. Check the
Reliable and UDP results separately. Batch mode reports failures per peer.
A forced single-peer probe returns nonzero on failure, including when
the target is local.

### `net disconnect <node-id>`

Disconnect closes the peer's Iroh and ya-relay sessions and cancels
pending dials. Only verified bindings can extend the scope to other
aliases. The shared endpoint and relay server connection stay open.
The router discards late dial results and clears cached decisions for
this peer. A submitted call can fail without replay. A new call can
reconnect. Repeating the command is safe.

## Compatibility and implementation

The [CLI](../../core/net/src/cli.rs) and [daemon](../../core/net/src/hybrid/cli.rs)
use [local GSB messages](../../core/model/src/net.rs) under `/local/net`.
Existing clients can still request the legacy ya-relay ping and connect
operations. The [REST status projection](../../core/net/src/hybrid/rest_api.rs)
and public GSB addresses are unchanged. A read-only capability check
precedes transport selection. An older daemon can serve legacy commands
but cannot accept a forced transport. The CLI does not retry mutations
after a timeout.

### JSON output

The global `--json` flag selects the output format. Each successful
invocation emits one JSON value.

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
`null`. Scripts that check general reachability should use
`reliable.elapsedMs`. A script testing virtual TCP specifically can request
`--transport ya-relay`.

## Validation checklist

1. Snapshot all eight existing commands in plain and JSON modes against
   old and new daemons. Verify exact legacy key spelling, types and units.
   Parse each JSON response as one value. Test `--details`, invalid flags,
   an empty list and an unknown node.
2. With no environment override, verify startup, acknowledgement and a
   successful automatic Iroh call. Test opt-out, feature absence, offline
   startup and an old server. Ensure passive commands cause no peer dials.
3. Distinguish relayed Iroh, direct ya-relay and forwarded ya-relay.
   Verify that the daemon does not advertise direct Iroh IP addresses.
4. Force each transport. Simulate a missing ticket, timeout and wrong
   identity. Check that a forced Iroh failure never reports a successful
   ya-relay ping. Run concurrent auto and forced probes to isolate overrides.
5. Hold multiple RPCs open and verify one connection with multiple active
   streams. Disconnect through an alias during a dial. Verify no late
   resurrection, interrupted RPC replay or impact on unrelated peers.
