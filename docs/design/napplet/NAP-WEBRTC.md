NAP-WEBRTC in Myco
==================

Peer Data Channels
------------------

`draft` · **implementation notes**

**NAP ID:** NAP-WEBRTC
**Domain:** `webrtc`
**Spec:** [napplet/naps PR #59](https://github.com/napplet/naps/pull/59)
(`naps/NAP-WEBRTC.md`), with the additions in
[napplet/naps discussion #149](https://github.com/napplet/naps/discussions/149)
**Web binding (NIP-5D):** `window.napplet.webrtc` · `shell.supports("webrtc")`

> How Myco implements the upstream NAP-WEBRTC. The spec is authoritative; this
> page records Myco's choices where the spec leaves room, and what is not
> built. The spec is a **draft in an open PR, not merged**: re-audit this page
> and the code whenever it changes.
> Implementation: `myco-napplet-runtime/src/nap/webrtc.rs` (the napplet side),
> `myco-core/src/webrtc.rs` (the connections), `assets/myco-prelude.js`.

## What it does

A napplet names a peer or a room and gets a data channel to the people in
it. Myco does the rest: signaling, keys, SDP, ICE.

Nothing about the network reaches the napplet. No SDP, no candidates, no
addresses, not even in `stats`.

API, schemas, wire and error strings: see the spec.

## What Myco implements

- `open`, `send`, `sendBytes`, `close`, `onEvent`
- Scopes: a peer, or a room (with an optional list of who may join)
- From #149:
  - `identity`: `account` or `ephemeral` (a fresh key per session)
  - `admission: "napplet"` and `admit`: a peer arrives as a `request` and
    joins only once the napplet says yes
  - `signaling`: the napplet names relays, or a neighborhood (Myco's)

## Whose key

- The user's key signs only for a napplet with the `identity` grant
  (Profile): one that may already know who the user is.
- No `identity`: with that grant, the identity the user presents to this
  napplet (NAP-IDENTITY), or a fresh key when there is none. Without it,
  always a fresh key.
- `account`: that identity, and `identity unavailable` without one. Without
  the grant, `policy denied`.
- `ephemeral`: a fresh key for the session. The signer is never asked
  anything, not even its key.

## Admission

- A peer that asks to join is a `request`. At most 16 wait at once; more
  are not asked about. A request unanswered for five minutes is forgotten,
  and the peer is asked about again if it knocks once more.
- Its offer is held encrypted until the napplet answers: nothing is
  decrypted, and no signer is asked, for a peer not let in. That holds
  for `soy-rtc/1` signals addressed to this session, and for a NIP-100
  `answer` from a peer this session made no offer to.
- A refused peer gets one `disconnect` with `reason: rejected` and nothing
  else, and is not asked about again in that session. Its napplet sees
  `failed: rejected`.
- An admission lasts while the peer is joined. A peer that leaves and comes
  back asks again.
- `admit(pubkey, false)` on a joined peer removes it at once: `left` now,
  and nothing more to or from it.
- The runtime checks admission too: a peer the napplet did not let in never
  joins, whatever the transport reports.

Not built: media tracks. Data channels only.

## Signaling

Two formats are in use on kind 25050, and a session over relays speaks
both, answering each peer in the one it used:

- **NIP-100's shape**, as paja (Kehto) speaks it by default.
- **`soy-rtc/1`**, as napplet.soy and kernl speak it (and paja's
  "multiplayer" profile). See below.

The NIP-100 shape:

- `connect` and `disconnect`: plain, with `p` tags and `r` = sha256 of the
  room
- `offer` and `answer`: NIP-44 to the peer,
  `{version, signalId, channel, protocol, description: {type, sdp}}`
- The lower public key offers. No trickle: the description carries every
  candidate.

Myco adds tags to `connect` and `disconnect`. Other runtimes ignore them,
and a signal without them is read as before:

- `c`: the channel and protocol, hashed. Presence for another channel
  between the same keys is not for this session.
- `n`: which session of ours this is. A joined peer that announces a new
  one has come back (a reload), and its old connection is replaced.
- `s` on `disconnect`: the signal ids of the connections it ends. Closing
  one session never ends another between the same keys.
- `reason: rejected` on the `disconnect` sent to a refused peer.

## Liveness

- An offer is sent again (2 s, 4 s, …) until it is answered. A repeated
  offer is answered again, so a lost answer heals too.
- A connection that has not joined after 30 s is given up:
  `failed: timeout`. Its place in the session is free again.
- A new offer from a peer we have replaces the old connection.
- A joined peer that is lost re-announces at once, so the two meet again.
- Offers, answers and disconnects older than the session are ignored: none
  from an earlier session can be replayed into this one.
- Strangers cost little: one `connect` reply per peer, at most 30 a minute;
  at most 32 signals handled at once; each signal verified once.

Myco adds `ordered` and `maxRetransmits` to an offer when the channel is
not ordered and reliable. Other runtimes ignore them.

Myco also adds `n` to an offer: the peer's session (its `n` tag) the offer
is for. Another session of the same key on that device ignores it, so one
offer is answered once. An offer without `n` (paja) is taken as before.

`soy-rtc/1` (from kernl's implementation, `kernlize/web`):

- The session's address is SHA-256 of JSON `["soy-rtc/1", namespace,
  ["room", room] or ["direct", <both keys, sorted>], channel, protocol]`.
  The namespace is the napplet's `<author>:<kind>:<d>`, so the same napplet
  meets itself in any shell. Events carry it as `d`, with a 60 s
  `expiration`.
- A plaintext `hello` with a nonce for this run of the session. A new
  nonce from a known key is that peer coming back.
- Offers and answers are NIP-44 to the peer and addressed to its nonce.
  The lower key offers, again until answered.
- Reliable, ordered delivery only: the channel has no protocol, and
  carries JSON text. A session that asks for anything else, or a
  neighborhood session, speaks only the NIP-100 shape.
- Where the napplet names no channel, the label is `napplet`, theirs, not
  Myco's `default`.

Where signals go:

- **Relays**, by default or as the napplet names them.
- **A neighborhood**, when the napplet names one (`signaling.neighborhood`).
  Signals are passed on live to the neighborhood's links and never stored.
  This is how two phones with no internet find each other.

## Paths

Each connection offers ICE every path it has:

- the phone's own interfaces (Wi-Fi, mobile data)
- **the FIPS mesh**: a UDP socket on Myco's own network stack, so no VPN.
  Its `fd…` address is one more host candidate.
- an internet address from STUN, for games online (never in a
  neighborhood: no STUN server is asked there)

**FIPS goes first.** The mesh candidate keeps the top host priority; every
other host candidate goes out at half. ICE waits 500 ms before picking a
path, so a mesh path over BLE can still answer. When the mesh does not
reach the peer, the next path is taken.

The mesh socket gives a host candidate only. It never asks a STUN server:
the mesh address is already the one to dial.

What goes out is tidied: each candidate once, none on an unspecified
address (`::`, `0.0.0.0`), and no `fd…` address but the mesh socket's (with
the VPN on, the phone's own sockets find the node's `fd…` address on the
TUN too: it is left out).

### What the addresses tell a peer

Candidates go only to admitted peers, but they are addresses:

- The mesh address comes from the node's key, so it names this device for
  good. It is offered in a neighborhood, and in a session signed with the
  account (which names the user anyway). An ephemeral session never offers
  it.
- The phone's own interface addresses go to every admitted peer, as in any
  WebRTC call. A napplet that meets strangers should use
  `admission: "napplet"` or a `peers` list.
- Room names are shared with every runtime (paja too): any napplet that
  knows a room's name can join it. A napplet scopes its rooms with a
  `channel`, a `peers` list or admission.

## Timing

- A signal is sent once one relay has taken it. The other relays are
  written in the background, each given up after 10 s. Waiting for all of
  them made each hello, offer and answer as slow as the slowest relay, and
  they go out one after another.
- A description goes out once gathering is done, or after **300 ms** in a
  neighborhood (its peers are on the mesh or the local network, so a STUN
  answer adds nothing) and **2 s** online.
- A `send` is answered on the window's main thread, without queueing,
  whenever Rust can take it at once: only locks that are free are taken.
  Otherwise it waits in the window's WebRTC lane, in order with `close` and
  `admit`. Nothing overtakes a call already in the lane.
- While a WebRTC session is open and its window is on screen, Myco asks
  Android for low-latency Wi-Fi.

## Limits

- 4 sessions per window, 8 peers per session
- 64 KiB per message
- 1 MiB waiting for one peer: past that, `send` skips it (and says
  `peer unavailable` when it reaches no one)
- 4 MiB of received payloads waiting for one window: past that, `message`
  and `bytes` are dropped until it catches up. Peer and session events
  never are.
- A `request` waits at most 5 minutes, and ends when its peer leaves
- Sessions end with the window, when `webrtc` is taken back, and (for a
  neighborhood session) when `neighbor` is
- An `open` the napplet stopped waiting for is closed when it completes

## Grants

`webrtc` is shown as **Direct connections** on the app's permission sheet.

## Not covered by host tests

Two phones are needed for anything over the mesh or the local network.
Host tests cover the wire, two runtimes over loopback, two runtimes over two
mesh stacks wired back to back, and the candidate tidying.
