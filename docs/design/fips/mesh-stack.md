# The mesh stack: Myco on the mesh without a VPN

How Myco's own sockets reach the FIPS mesh with no `VpnService`, and what the
VPN is still for.

---

## The problem

The fips node runs with an **app-owned TUN**: it hands IPv6 packets to Myco
over two channels and never opens a system TUN. Something has to turn those
packets into TCP connections.

That used to be the kernel. A `VpnService` took the packets, the kernel's TCP
terminated them, and ordinary sockets did the rest:

- the link service on `[::]:4873` (once beside a mesh relay and Blossom,
  which are no longer served to other phones)
- dials to `[fd00::peer]:…`

Android has **one** VPN slot. Myco took it for traffic that never leaves the
app, so a user with a VPN of their own had to pick one.

## The fix

The packets now end inside the app, on a userspace TCP/IP stack.

- **`fips-host::netstack`** — a [smoltcp] interface holding the node's own
  `fd00::` address. It exposes a TCP listener and TCP streams with tokio's
  `AsyncRead`/`AsyncWrite`. It has no Myco types in it.
- **`myco-core::mesh_net`** — the one seam between that stack and Myco. It
  starts the stack, hands servers a listener, dials, and runs a loopback
  SOCKS5 bridge for reqwest.

`socks_exit` already runs a userspace stack, `ipstack`. That one only
*terminates* flows other apps start, which is all an exit needs. Myco's own
services also have to *open* connections, which `ipstack` can't, so this stack
is smoltcp.

The wire doesn't change: still IPv6 over FSP port 256. A phone on this stack
and a phone on the old VPN path talk to each other as before.

[smoltcp]: https://github.com/smoltcp-rs/smoltcp

## Who gets which packet

Inbound packets from the node pass through `fips_host::tun::Bridge`:

1. **The stack** takes TCP to its own address on a port it listens on
   (`4873`), or from the peer one of its dials went to, on that dial's port
   (taken from `61001–65535`). It takes UDP to a port a `UdpSocket` holds,
   ICMPv6 echo requests to its address (it answers them) and echo replies to
   its own pings. It also takes ICMPv6 "destination unreachable" about one of
   its own dials or pings. A ping ends at once; a dial ends at the third,
   since the node can learn the route a moment after the first SYN.
2. **Another FIPS app sharing the node** (see
   [other FIPS apps on this node](#other-fips-apps-on-this-node)) takes TCP
   and UDP to a port the owner gave it, through its own firewall, and ICMPv6
   replies and errors about its own flows.
3. **The VPN's TUN** gets everything else, if it is attached and the
   [firewall](#the-firewall) lets it through.
4. **Nothing** gets it otherwise. It is dropped, not queued.

The ephemeral range sits above the kernel's `ip_local_port_range`
(32768–60999, or 32768–61000 on older kernels), so the kernel's own mesh
connections, made by other apps through the VPN, rarely land in it. When one
does, it still gets its packets: a dial claims only its own flow.

## The system TUN

Everything between the node and the VPN's TUN is `fips_host::tun`, with no
Myco types in it:

- **`Bridge`** — the node's channels, the stack and the TUN. Outbound, it
  answers DNS to the sentinel `fd00::53`, sends mesh packets to the node and
  hands anything else to the embedder (`Hooks::off_mesh`).
- **`Pump`** — two native threads on the TUN's fd.
- **`Firewall`** — what may reach the TUN.

Myco adds its policy through `tun::Hooks` (`myco-core/src/tun_bridge.rs`):
the SOCKS exit takes the non-mesh packets and, while it is on, non-`.fips`
DNS.

### The firewall

With "Allow other apps to use mesh" on, any mesh node could reach any port
an app on the phone listens on, as on a shared LAN. The firewall sits between
the bridge and the TUN, after the stack has taken its own flows, so it never
sees those.

| Inbound | Verdict |
| --- | --- |
| TCP/UDP of a flow an app opened | pass |
| TCP/UDP to an allowlisted port | pass (none allowlisted by default) |
| any other TCP/UDP | drop; the first per port is logged |
| ICMPv6 echo request | pass; the kernel answers |
| ICMPv6 echo reply | pass for a ping an app sent |
| ICMPv6 error (unreachable, too big, time exceeded, parameter problem) | pass when it quotes a packet of a tracked flow |
| other ICMPv6, extension headers, fragments, non-IPv6 | drop |

- Flows are tracked on the way out, keyed by protocol, local address and
  port, remote address and port. The local address is in the key so per-app
  identities can later keep their flows apart.
- A flow idles out after 600 s (TCP) or 180 s (UDP, pings). Traffic either
  way refreshes it; an ICMPv6 reply or error does not.
- At most 4096 flows. A full table drops its expired flows first, then the
  stalest live one.
- The allowlist is `Firewall::set_allowed_ports`. Myco sets none and has no
  setting for it yet.

The rules follow fips2go's `filter.rs`.

### Swapping the fd

Android fixes a VPN's routes when the tunnel is established. Changing them
(an exit set or cleared, IPv6 internet coming or going) means a new tunnel.

1. `MycoVpnService` establishes the new tunnel next to the live one.
2. It hands a duplicate of the new fd to `tunSwapPump` → `Pump::swap`. That
   stops the old reader and writer, waits for them (2 s at most), and starts a
   new pair on the new fd.
3. Only then does it close the old tunnel.

The node, the bridge, its queue and the firewall's flows are untouched, so
apps' connections survive. A packet the old writer took off the queue after it
was retired goes back to the bridge, and the new writer writes it first.

If the old threads don't stop in time, the swap fails with the pump stopped,
and Kotlin falls back: stop, close the old tunnel, start the pump on the new
one. If the new tunnel cannot be established, the live one is kept.

### Routes on Android

- **Always** `fd00::/8`, at MTU 1280 (or the node's MTU hint if larger).
- **On a network with no IPv6 internet**, `2000::/128` and
  `2001:4860:4860::8888/128` too. `.fips` names are AAAA-only, and an AAAA
  query is only made when two probes pass: netd's UDP connect() to `2000::`,
  and Chromium's to Google's DNS (WebView and most browsers; cached 60 s).
  connect() sends nothing, so the /128s pass the probes and capture nothing
  real. "IPv6 internet" means an IPv6 default route and a global address on a
  non-VPN network. When the answer flips, the tunnel is swapped.
- **With the SOCKS exit on**, all public IPv4 and `::/0`: a full tunnel.
- **Never `::/0` otherwise.** Myco used to claim it on IPv6-less networks,
  which captured every app's IPv6, Myco's own included, and dropped it.

DNS goes to the sentinel `fd00::53`, never to the tunnel's own address,
which the kernel would answer locally.

### Reader lifecycle

The reader waits for both the non-blocking TUN fd and a private Unix-stream
cancellation endpoint with no timeout. Stop, replacement or a swap sets that
generation's stop flag and closes the peer endpoint. Its hangup is persistent,
so cancellation is not lost if it precedes the next poll. Cancellation wins
over simultaneous TUN readiness, and the drain loop checks the flag between
packets: a continuously readable old tunnel cannot keep its reader alive.
Packets already queued are still drained without a poll per packet.

If creating the socket pair fails, startup logs a warning and keeps a 250 ms
timed reader wait rather than losing forwarding. The writer waits on the queue
with a 250 ms timeout; a swap wakes it at once with an empty packet, which
writers skip. Receiver-mutex contention, scheduling and writes can extend
retirement. `start` and `stop` never join threads or wait for packets on the
calling thread; only `swap` waits, bounded.

## Servers

The mesh server — the link service, the only one — listens on the stack,
where peers reach it. The stack claims
those ports whether the VPN runs or not, so peer traffic never reaches the
kernel.

It also keeps its old kernel socket on `[::]`. Peers don't use it; it only
serves this phone's other apps dialing its own address. Losing it to another
app is logged, not shown: peers are unaffected. A port peers can't reach — the
stack's listener failed, or, with no stack, the kernel socket — is shown as a
warning. `mesh_net::peer_listeners` binds the ports.

The stack hands axum the peer's `fd00::` address.

## Clients

- **Link relay WebSockets** dial the stack directly (`mesh_net::connect_ws`).
- **Mesh HTTP** (reqwest) can't be given a socket of ours. Mesh clients go
  through a SOCKS5 bridge on `127.0.0.1` that dials the stack. The bridge:
  - needs a per-process secret, compared in constant time, so no other app can
    use it to reach the mesh as this device;
  - takes resolved addresses only. Names stay with the guarded resolver in
    `http.rs`;
  - refuses anything outside `fd00::/8`;
  - gives up on a dial after 20 s, or as soon as the client hangs up.
  - is started again by the next request after a failure. Until then mesh
    requests fail; they never fall back to kernel sockets, which have no route
    to the mesh without the VPN.

## What the VPN is still for

"**Allow other apps to use mesh**" (`share_mesh`, off by default), and the exit
proxy. With it on, the `VpnService` TUN routes `fd00::/8` for every app and
answers `.fips` names system-wide. Apps reach the mesh; the mesh reaches them
only with replies (see [the firewall](#the-firewall)).

Refusing the VPN, or another app holding the slot, now costs only that. Myco's
own mesh keeps working.

## Other FIPS apps on this node

A FIPS app that knows it (fips2go, say) can use Myco's node instead of
starting its own, with no VPN in either app. "**Let other FIPS apps use this
node**" (`share_node`, off by default) enables a bound service:

- **Action** `org.fips.NODE`, AIDL `org.fips.IFipsNode`
  (`android/app/src/main/aidl/`), in `fipsnode/FipsNodeService.kt`.
- **Permission** `org.fips.permission.USE_NODE`, protection level
  `dangerous`: Android asks the user per app.
- **`attach()`** returns the app's end of a packet pipe (a
  `ParcelFileDescriptor`; `SOCK_SEQPACKET`, one IPv6 packet per message) and
  its grant: the npub and mesh address its sockets act for, and its block of
  ports. **`request`, `resolve`, `listen`, `status`** carry
  `fips_host::share`'s requests as JSON.

The app runs `fips_host::share::Client`: its own netstack on the pipe. The
core (`myco-core/src/node_share.rs`) runs `fips_host::share::Hub`, which sits
in the bridge after Myco's own stack.

Ports, while every app shares the node's one address:

| Range | Whose |
| --- | --- |
| `4870–4879` | Myco's, never handed out |
| `1024–16383` | listen ports, by request, at most 8 per app |
| `16384–32767` | dial blocks, 256 ports per app, at most 16 apps |
| `32768–60999` | the kernel's: apps on the VPN |
| `61001–65535` | Myco's own dials |

A packet from an app must come from the shared address and one of its own
ports, or it is dropped. An app's ports are freed when its pipe closes, it
detaches, or the switch goes off. Its queue is bounded: an app that stops
reading loses its own packets, nobody else's. Names it looks up go through
Myco (resolve-then-register), never a system resolver.

Later each app gets its own identity (own npub and address); the grant then
names it, and nothing else changes. Open questions:
[`fips-host/docs/open-questions.md`](../../../fips-host/docs/open-questions.md) §4.

## Holding up against peers

Any mesh node can send the stack packets, so a peer can't hold a socket
forever or take everyone's. The defaults (`fips_host::netstack::Config`):

| Limit | Default | What it stops |
| --- | --- | --- |
| Handshake timeout | 10 s | half-open handshakes filling a listener's backlog of 8 |
| Connect timeout | 15 s | dials to a peer that never answers |
| Keep-alive, then reset | every 30 s, reset after 120 s of silence | connections to peers that walked away |
| Sockets per peer | 32 | one peer taking the stack's 256 sockets |
| Reserved for dials | 64 of 256 | inbound connections leaving no socket to dial out |

## Known limits

- **Loss recovery is weaker than Linux's.** smoltcp has no SACK and a 1 s floor
  on its retransmission timeout. In host tests, 1 MB took about 60 ms with no
  loss, 3 s at 1% loss, and 70 s at 5%. BLE L2CAP is itself reliable, so
  losses at the IP level should be rare. Measure on devices.
- **TCP, UDP and ping only.** UDP datagrams must fit one packet. Of other
  ICMP, only "destination unreachable" for its own dials and pings.
- **A 1280-byte MTU.** The stack sends IPv6 packets of at most 1280 bytes and
  advertises an MSS of 1220: the IPv6 MTU FIPS carries on its default
  transports. A SYN arriving from a peer is still clamped to the node's ceiling
  (`effective_ipv6_mtu - 60`), so the stack never sends more than the node
  carries whole. Both this clamp and the one on the TUN path go through
  `fips_host::tun::Bridge::mss_ceiling(peer)`, one value for every peer
  today. The stack doesn't reassemble IPv6 fragments, so a node set
  below the FIPS default transport MTU, or a narrower path, still stalls
  large transfers from a peer. No path-MTU discovery.
  - The likely narrow path is BLE. Each L2CAP channel reports the size Android
    negotiated, and a link under about 1357 bytes (1280 plus FIPS's 77) carries
    less than the IPv6 minimum. No Packet Too Big brings a sender below 1280,
    so neither this stack nor an app on the VPN gets past it. Not measured on
    devices yet.
  - The fix is to clamp per destination, to the path MTU the node has learned.
    fips keeps that table to itself (`path_mtu_lookup_*` is `pub(crate)`).
    fips2go carries a fork hook for it (`Node::tun_packet_processor()`).
- **No TIME-WAIT.** A closed socket is freed once its close completes. Ports
  rotate through several thousand before one is reused.

## Where this goes

`fips-host` is the start of a library for hosting FIPS in any app. It already
runs the node's lifecycle (`fips_host::node`): the config every embedder
needs, start, a stop that drains without blocking, and never two nodes at
once. Myco plugs its platform bridges in through `Hooks`. It also holds:

- `fips_host::names`: `<npub>.fips` resolved the way a dial needs. The
  node's responder is asked first, which teaches the node the peer's key, so
  the first packet finds a route. `NodeHost` publishes the responder.
- `fips_host::LocalIdentity`: who an app is on the mesh, an npub and its
  mesh address. Every dial and listen takes one: `connect`, and the
  netstack's `bind`, `connect`, `bind_udp` and `ping`. Today it is always the
  node's own (`LocalIdentity::of_node`), and a stack refuses any other. Later
  a node can carry one identity per app; an app then passes its own, and the
  calls stay as they are. Name lookups take none: they teach the node a
  remote key, whoever asks.
- `fips_host::connect(stack, local, npub, port)`: a TCP connection to a
  peer, built on `names`.
- `fips_host::control`: the control-socket client (peer state, and peers the
  platform found).
- `fips_host::tun`: the system TUN for other apps (above): the bridge,
  the fd pump and its swap, the `.fips` DNS sentinel, and the firewall.
- `fips_host::control::StatusCache`: the node's status in memory, for
  readers that must not wait on the node (a UI or FFI thread). A background
  task polls `show_peers` and publishes an immutable snapshot: the peers,
  when they were read, and the last error, so "no peer feed" reads
  differently from "no peers". `snapshot()` reads it from any thread;
  `changed()` waits for the next change. It asks nothing while the node is
  down, and stops when the last cache is dropped. When fips can push its
  state over the control socket, a subscription replaces the poller behind
  the same readers.

Still to come:

- the transports;
- finding a FIPS node another app already runs, and using it;
- a per-destination MSS clamp, behind `mss_ceiling`, once fips exposes the
  path MTU it learns.

Everything Myco does on the mesh goes through `mesh_net`, so a shared node
would change that one file.
