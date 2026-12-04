# fips-host: open questions

Design notes for fips-host as it heads into fips as the baseline for apps
that embed a node. Started 2026-12-04 from fips2go's review of
`feat/fips-host-node` at 18b3d15 (fips2go: https://github.com/fr34aky/fips2go),
and kept up to date as the questions are settled.

## Where things stand

| Topic | State |
| --- | --- |
| §1 MSS on narrow paths | Open. Measure on devices first. |
| §2 Status from memory | Built: `fips_host::control::StatusCache` (polling). Upstream `subscribe` on fips branch `feat/control-subscribe`; the cache moves onto it once merged. |
| §3 System TUN | Built: `fips_host::tun` with the stateful firewall, the fd swap and the IPv6 route rules. The per-destination clamp waits on §1. |
| §4 Sharing one node | First version built: `fips_host::share` (hub, client, control messages) and Myco's `org.fips.NODE` service. One identity for all apps. Untested on devices; no client app yet. |
| §5 UDP lanes and mDNS | Not a Myco problem; an upstream fix for fips2go. |

## 1. MSS on narrow paths

### The issue

Every TCP SYN is clamped to one number, `effective_ipv6_mtu - 60`
(`myco-core/src/tun_bridge.rs`). The netstack (`fips_host::netstack`) also
advertises a fixed MSS of 1220, the IPv6 minimum.

The ceiling that is actually right is the path MTU the node has learned for
that destination. One number gets it wrong when a path is narrower than 1280.
Below the IPv6 minimum, no ICMPv6 Packet Too Big brings a sender's TCP down,
so large transfers stall.

### Where a narrow path comes from

BLE. Each L2CAP channel reports the size Android negotiated:

- `BleRadio.kt` `sendMtu` / `recvMtu` report `maxTransmitPacketSize` /
  `maxReceivePacketSize`, clamped to `20..MESH_MTU_CAP`.
- A channel under about 1357 bytes (1280 plus FIPS's 77 of overhead) carries
  less than the IPv6 minimum.

Not measured on devices, by us or by fips2go.

### What blocks the fix

fips learns path MTU per destination, but keeps the table to itself:
`path_mtu_lookup_get` and the rest are `pub(crate)` (`fips/src/node/mod.rs`).
Upstream master now clamps a SYN held for session setup when it is released.
Any other SYN is still the embedder's to clamp, without the per-destination
number.

fips2go carries a fork hook, `Node::tun_packet_processor()`: the system-TUN
reader's outbound pipeline, with the per-destination clamp, hairpin and
ICMPv6 replies.

### Options

1. **Upstream exposes the lookup.** Something like
   `Node::path_mtu(&Ipv6Addr) -> Option<u16>`, readable after the rx loop owns
   the node (a shared snapshot, like `effective_ipv6_mtu`). fips-host clamps
   per destination in its TUN pump and caps the netstack's MSS per connection.
   Smallest upstream change.
2. **Upstream takes fips2go's `tun_packet_processor()`.** The whole outbound
   pipeline moves into fips; embedders feed it packets. More upstream surface.
   It solves the system TUN only, not the netstack's own connections.
3. **fips clamps every SYN itself** on the app-owned TUN path, per
   destination, the way it now does for held SYNs. Nothing for embedders to
   get wrong. The netstack still needs the number for its own SYNs.
4. **Measure first.** Two phones on a BLE-only link, a transfer of a few MB,
   and the L2CAP sizes logged. If Android never negotiates under about 1357 in
   practice, this is theory.

Leaning: 4, then 1. fips-host keeps the clamp behind one function
(`fips_host::tun::Bridge::mss_ceiling`), so a per-destination number can
replace it without touching callers.

## 2. Status: read from memory or over the control socket

fips2go polls status and five `show_*` queries every 2 s on Android's main
thread, and reads them from `ControlReadHandle` snapshots in process. That
needs the handle public; upstream has it `pub(crate)`. Myco polled the control
socket from a background task every second and the UI read a cached snapshot.

### Options

1. **Control socket, polled in the background, cached (Myco today).** No
   upstream change. Works the same when the node runs in another process,
   which a shared node needs. Costs a socket round trip per poll; the figures
   are as old as the poll interval.
2. **Public `ControlReadHandle` upstream (fips2go).** Lock-free and fresh. In
   process only, so a dead end for a shared node. It also makes an internal
   type part of fips's API.
3. **fips-host owns the cache.** `fips_host::control::Status`: a background
   task polls the socket and publishes a snapshot behind a `watch` channel or
   an `ArcSwap`; the UI reads it from memory. The same API whether the node is
   in process or shared. fips2go's UI-thread reads become memory reads with no
   upstream change.
4. **Upstream pushes over the control socket.** A subscribe command streams
   changes, so a cache is fresh without polling. Pairs with 3.

**Decided: 3, then 4.**

- 3 is built: `fips_host::control::StatusCache`. `snapshot()` never blocks;
  `changed()` wakes on a real change. Myco reads it.
- 4 is on fips branch `feat/control-subscribe`: a `subscribe` command that
  streams a topic's `show_*` data when it changes, with a heartbeat. Being
  extended so fields that change by themselves (uptime, counters) don't count
  as a change, a client can pick fields per topic, and the node wakes
  subscriptions when it publishes instead of on a timer.
- A public `ControlReadHandle` is not needed.

## 3. The system TUN: best of both

| | Myco | fips2go |
| --- | --- | --- |
| Node runs without a VPN | Yes. The VpnService is opt-in, for other apps only. | No. The node starts only inside an established VpnService (`FipsVpnService.kt`, `engine::start` needs the TUN fd). The VPN slot is taken whenever fips2go is on. |
| App's own traffic | In-process smoltcp: clients **and** servers (`fips_host::netstack`) | In-process smoltcp: clients only, inside the VPN engine |
| `.fips` DNS for other apps | Sentinel `fd00::53`, forwarded to the node's responder | Sentinel `fd00::53`, answered in process |
| Inbound firewall | None | Stateful (`shim/src/filter.rs`) |
| Route or app change | Restarted the pump and the tunnel (not the node) | Moves the pump onto the new fd, keeps the node |
| IPv6 routes on v4-only networks | Claimed `::/0`, which captured every app's IPv6 (Myco's own too) and dropped it | Claims `::/0` only with IPv6 internet; else host routes to `2000::/128` and `2001:4860:4860::8888/128` |
| MSS | One clamp (§1) | Per destination (fork hook) |

The Myco column is how it was before `fips_host::tun`. All three rows are
now done fips2go's way in fips-host (below).

### Take from fips2go (done in `fips_host::tun`)

- **The stateful inbound firewall.** New inbound flows are denied unless the
  port is allowlisted (empty by default). Replies to flows the phone opened
  pass. Flows are keyed by 4-tuple, idle out after 600 s (TCP) or 180 s (UDP),
  and are capped at 4096. ICMPv6 passes; IPv6 extension headers and fragments
  are dropped inbound. Fits "Allow other apps to use mesh" directly.
- **Swapping the tunnel fd without a node restart** (`Pump::swap_fd`). Kotlin
  establishes the new tunnel, hands over the fd, then closes the old one.
- **The IPv6 route rules** and their reasons (fips2go `docs/how-it-works.md`).
- **The per-destination clamp**, once §1 settles how. (Not yet.)

What `fips_host::tun` does now:

- **Firewall:** new inbound TCP/UDP is denied unless its port is on the
  allowlist (empty by default). Replies to flows an app opened pass, keyed by
  protocol, local and remote address and port. Flows idle out after 600 s
  (TCP) or 180 s (UDP, pings); the table holds 4096, then evicts the stalest.
  ICMPv6 echo requests pass; echo replies only for pings an app sent; errors
  only if they quote a tracked flow. Neighbour discovery, extension headers,
  fragments and non-IPv6 are dropped. It applies only to the VPN path, after
  the netstack has taken its own flows.
- **fd swap:** Kotlin establishes the new tunnel, hands over its fd
  (`Pump::swap`), then closes the old one. Bridge, queue and firewall state
  survive. If the old threads don't stop within 2 s, it falls back to a stop
  and start.
- **Routes:** `fd00::/8` always. On a network without IPv6 internet, only the
  two host routes (`2000::/128` for netd, `2001:4860:4860::8888/128` for
  Chromium). `::/0` only for the SOCKS exit. DNS stays at the `fd00::53`
  sentinel.
- **Decided (2026-12-04): no allowlist setting in Myco yet.** The allowlist
  stays empty, so apps on the VPN that run servers are not reachable from the
  mesh. Add a setting when someone needs it; `Firewall::set_allowed_ports` is
  there for it.

### Keep from Myco

- **The node runs without the VPN.** The VPN only exposes the mesh to other
  apps. This is the one design point to hold in the baseline.
- **The netstack with servers**, its per-peer limits and the dial reserve.

## 4. Sharing one node between apps

Two FIPS apps on a phone should share one node, not run two identities on the
same radios. Decided in outline below; the VPN-free path is built (see
[What is built](#what-is-built-2026-12-04)). fips2go would want to speak it.

### What is built (2026-12-04)

- **`fips_host::share::Hub`** (owner). `attach()` gives a client a
  `SOCK_SEQPACKET` socketpair (`SOCK_DGRAM` on macOS, which lacks it), a
  `Grant` (identity, port block) and a `ClientHandle` for its requests.
  `tun::Bridge::set_share` puts it after the owner's netstack and before the
  system TUN.
- **`fips_host::share::Client`** (client). A netstack on the pipe, dialling
  from its block; `connect(npub, port)`, `listen`, `bind_udp`, `resolve`,
  `status`, over a `Control` trait. `JsonControl` carries it over anything
  that moves strings.
- **Control messages:** `Request` (`Resolve`, `Listen`, `Unlisten`,
  `Status`) and `Response` (`Resolved`, `Listening`, `Unlistened`,
  `Status(control::Status)`, `Error`), each with a JSON form.
- **Ports:** dial blocks of 256 from 16384–32767; listen ports by request
  from 1024–16383, 8 per client; at most 16 clients. Never a reserved port or
  one the owner's stack holds. Freed when the pipe closes or the owner
  disconnects the client.
- **Checks:** outbound, source address and port must be the client's (else
  dropped and counted); TCP, UDP and echo requests only, to `fd00::/8`.
  Inbound, a `tun::Firewall` per client, its listen ports allowlisted.
  Per-client queues are bounded (512).
- **Myco** (`myco-core/src/node_share.rs`, `fipsnode/FipsNodeService.kt`):
  action `org.fips.NODE`, AIDL `org.fips.IFipsNode`, permission
  `org.fips.permission.USE_NODE` (`dangerous`), off behind "Let other FIPS
  apps use this node". Clients keyed by uid.
- **Proved in host tests** (`fips-host/src/share/tests.rs`): two clients and
  the owner dialling one remote; inbound to a listen port reaching its client
  only; spoofed sources dropped; a client that stops reading not blocking
  another; ports freed on leaving; names resolved through the owner; the
  bridge's order.

### Still open

- **Device test.** Nothing has run on a phone. Needs a client app (fips2go,
  or a small test app) binding `org.fips.NODE`.
- **A client SDK on Android.** The Rust `Client` is there; the Kotlin side
  that binds the service, adopts the fd and carries `Control` over Binder
  (as `JsonControl`) is not.
- **Who owns the node** when two FIPS apps are installed: still open. Myco
  only offers; it never looks for another app's node.
- **Per-app identity.** Waits on fips giving a node extra identities. Then
  the grant names the app's own identity and the hub matches its address.
- **The system TUN's apps share the address too.** A kernel socket can bind
  any port, including a client's block; the firewall keeps the TUN closed to
  new inbound flows, but an outbound flow from such a port would be
  misrouted to the client. Rare (the kernel dials from 32768 up).
- **Path MTU** (§1) applies to clients as to the owner.
- **Binder death.** Ports free when the pipe closes, which a client's death
  does. A client that dies holding a dup of its pipe elsewhere would hold
  them; `linkToDeath` on a client token would close that gap.

### What is shared, and what is not

- **One node, one node identity, one set of radios.** The app that owns the
  node owns the transports.
- **Each app still needs its own identity above the node** (app keys, per the
  neighbourhood identity principle), and its own ports.
- **Who owns the node** when both apps are installed: first one running, a
  user setting, or whichever has the radios' permissions.

### Native API (an app talks to another app's node)

Discovery:

- **Intent-based.** The owning app exports a service with a well-known action
  (say `org.fips.NODE`); others find it with `PackageManager` and a manifest
  `<queries>` entry. Standard on Android, and visible to the user.
- **A loopback probe** (a well-known port, plus a token handshake). Works
  anywhere, but any app can find it, so authentication carries the security.

Transport for control and data:

- **Binder (AIDL bound service) for control**, guarded by a custom permission.
  Data through `ParcelFileDescriptor`s: a socketpair per stream, or one packet
  fd per client that the owner feeds into its stack. The Android-native
  option.
- **A Unix socket in the abstract namespace.** No shared filesystem needed,
  but whether SELinux lets one app's socket accept another app's connect on
  current Android is unverified. Check before designing around it.
- **Loopback TCP with a secret** (Myco's SOCKS bridge already does this).
  Portable and simple, but the secret has to be handed over somehow, and a
  port on loopback is open to every app on the phone.

The API surface: `connect(npub, port)`, `listen(port)`, status, peers, and
`connect_peer` for platform-found peers. That is `fips_host::connect`,
`netstack::bind` and `control` today, so a "remote node" backend behind the
same calls is the seam (`mesh_net` in Myco).

### The app-owned TUN, no VPN (decided: must be supported)

Apps must be able to share a node over Myco's VPN-free path, the app-owned
TUN plus `fips_host::netstack`, not only through the system VPN.

- **The owner hands each client app a packet pipe.** A `SOCK_SEQPACKET`
  socketpair, passed as a `ParcelFileDescriptor` over the bound service
  (Binder). One IPv6 packet per message, both ways.
- **The client runs its own `fips_host::netstack`** on that pipe, exactly as
  Myco runs one on the node's app-owned TUN today. Its sockets reach the mesh
  with no VPN in either app, and the VPN slot stays free.
- **The owner multiplexes:** packets from each client go into the node's TUN
  channel; packets from the node go to the client that owns the flow. That is
  the netstack's claim-by-flow, one level up.
- **Address and ports (decided 2026-12-04).**
  - **For now: one npub for all apps.** Every client shares the node's npub
    and mesh address. The owner hands each client its ports (a range, or ports
    on request) and claims inbound flows by destination port.
  - **Later: one identity per app.** fips will be able to give a node extra
    identities, each with its own npub and mesh address.
  - **Build for that now.** Every call that dials, listens or resolves takes
    an identity handle, which today always names the node's own identity.
    Flows are keyed by (local address, local port), not port alone.
    Moving an app onto its own identity then changes the handle, not the API
    or the packet path.
- **`.fips` names** from a client go through the owner's API
  (resolve-then-register, `fips_host::names`), not through any system resolver.
- **Trust.** The owner sees every client's packets, and decides which ports a
  client may listen on. The firewall from §3 applies per client.

This is the native API above with a packet-level data plane, so one SDK (fips-host in
the client) covers both "dial and listen" and "a whole IP stack".

### IPv6 TUN (apps use the system's tunnel)

- **The owner runs the VpnService**, and other apps just use kernel sockets to
  `fd00::/8` and `.fips` names through the sentinel. Zero integration for the
  other app and no SDK. Costs the VPN slot, and every app on the tunnel shares
  the node's address and port space.
- **Detection:** an app sees a VPN network with a route to `fd00::/8` (or
  resolves its own `<npub>.fips`). It then uses kernel sockets instead of
  starting a node.
- **Inbound:** another app can listen on the tunnel's address, but ports
  collide between apps, and the stateful firewall (§3) has to allow them.
- **Identity:** all apps appear as the one node. Fine for clients, wrong for
  anything that authenticates an app.

### Trade-off

The TUN works for any app, including ones that know nothing about FIPS, at
the cost of the VPN slot and one shared identity. The native API needs an SDK
but keeps the VPN slot free and leaves room for per-app identity. They are not
exclusive: an owner can offer both.

## 5. UDP lanes and fips's mDNS

fips2go would replace its `share_port` and `dial_prefixes` hooks with UDP
lanes (one instance per network, peers addressed as `udp/<instance>`). The
catch: on master, a peer fips's own mDNS sees for the first time is dialled
through the lowest-id UDP transport of its family; the interface-matched
`mdns_lane` only applies to extra paths of a peer already linked.

**Myco's LAN discovery is its own, and it is fine.** Myco's LAN lane is on
whenever the phone is on Wi-Fi, but the discovery is Kotlin's: `ApRadio`
browses *and* advertises `_fips._udp` with Android `NsdManager`, and pushes
each peer through the control socket on `udp/lan`. That always dials the LAN
lane's own socket and never falls back to another instance. fips's built-in
mDNS (`node.rendezvous.lan.enabled`) stays off: it defaults to false and Myco
never sets it.

**The wrong-lane dial hits fips's built-in mDNS**, which fips2go uses. It
would hit Myco too if Myco ever moved from `ApRadio` to it.

**Noted (2026-12-04): Myco keeps its own LAN discovery.** `ApRadio` owns both
the advert and the browse, and fips's built-in mDNS stays off in Myco. If
fips-host takes LAN discovery over for every embedder, it has to carry
`ApRadio`'s behaviour: explicit `udp/<instance>` dials, the Android
`NsdManager` route (multicast needs it), link-local addresses first. The
upstream lane fix is for fips2go's sake, and for that future.

- Myco's UDP instances sit in a `HashMap`, so transport ids follow its random
  per-process order. The lowest could be an `aware*` instance (pinned to a
  Wi-Fi Aware network) or the public one (pinned to the internet).
- A first-contact LAN dial would then leave on the wrong network.
- The node's advert would also name that socket's port.

**Fix upstream**, which also unblocks fips2go:

- use `mdns_lane` for first contact too; or
- add a `node.rendezvous.lan.instance` setting that names the UDP instance
  used for both the advert and the dial.
