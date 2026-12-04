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

Inbound packets from the node pass through `tun_bridge`:

1. **The stack** takes TCP to its own address on a port it listens on
   (`4873`), or from the peer one of its dials went to, on that dial's port
   (taken from `61001–65535`). It takes UDP to a port a `UdpSocket` holds,
   ICMPv6 echo requests to its address (it answers them) and echo replies to
   its own pings. It also takes ICMPv6 "destination unreachable" about one of
   its own dials or pings. A ping ends at once; a dial ends at the third,
   since the node can learn the route a moment after the first SYN.
2. **The VPN's TUN** gets everything else, if it is attached.
3. **Nothing** gets it otherwise. It is dropped, not queued.

The ephemeral range sits above the kernel's `ip_local_port_range`
(32768–60999, or 32768–61000 on older kernels), so the kernel's own mesh
connections, made by other apps through the VPN, rarely land in it. When one
does, it still gets its packets: a dial claims only its own flow.

## Native VPN reader lifecycle

The optional `tun_pump` reader waits for both the non-blocking TUN fd and a
private Unix-stream cancellation endpoint with no timeout. Stop or replacement
sets that generation's stop flag and closes the peer endpoint. Its hangup is
persistent, so cancellation is not lost if it precedes the next poll. Cancellation
wins over simultaneous TUN readiness, and the drain loop checks the flag between
packets: a continuously readable old tunnel cannot keep its reader alive.
Packets already queued are still drained without a poll per packet.

If creating the socket pair fails, startup logs a warning and retains the old
250 ms timed reader wait rather than changing the JNI startup contract or losing
forwarding. The writer and bridge are unchanged: the receive timeout is 250 ms,
but receiver-mutex contention, scheduling and writes can extend retirement beyond
that interval. A writer checks its stop flag before queue acquisition, not again
before delivering a received packet, so an obsolete writer can still consume a
packet after stop. There is no fixed full-descriptor-retirement bound.
Start/stop serialize generation publication but never join threads or
wait for packets on the calling thread. This does not alter the in-app mesh
stack, WebView path, routing, or wire format.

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
answers `.fips` names system-wide, as before.

Refusing the VPN, or another app holding the slot, now costs only that. Myco's
own mesh keeps working.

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
  carries whole. The stack doesn't reassemble IPv6 fragments, so a node set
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
- the system TUN.

Everything Myco does on the mesh goes through `mesh_net`, so a shared node
would change that one file.
