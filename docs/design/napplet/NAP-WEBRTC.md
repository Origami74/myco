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
  - `identity`: `account` (the user's key) or `ephemeral` (a fresh key per
    session)
  - `admission: "napplet"` and `admit`: a peer arrives as a `request` and
    joins only once the napplet says yes
  - `signaling`: the napplet names relays, or a neighborhood (Myco's)

Not built: media tracks. Data channels only.

## Signaling

Signals are NIP-100 kind 25050, in the shape paja (Kehto) uses, so a Myco
phone and a browser running paja can reach each other:

- `connect` and `disconnect`: plain, with `p` tags and `r` = sha256 of the
  room
- `offer` and `answer`: NIP-44 to the peer,
  `{version, signalId, channel, protocol, description: {type, sdp}}`
- The lower public key offers. No trickle: the description carries every
  candidate.

Myco adds `ordered` and `maxRetransmits` to an offer when the channel is
not ordered and reliable. Other runtimes ignore them.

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
- an internet address from STUN, for games online

**FIPS goes first.** The mesh candidate keeps the top host priority; every
other host candidate goes out at half. ICE waits 500 ms before picking a
path, so a mesh path over BLE can still answer. When the mesh does not
reach the peer, the next path is taken.

The mesh socket gives a host candidate only. It never asks a STUN server:
the mesh address is already the one to dial.

What goes out is tidied: each candidate once, none on an unspecified
address (`::`, `0.0.0.0`).

## Timing

- A description goes out once gathering is done, or after **300 ms** in a
  neighborhood (its peers are on the mesh or the local network, so a STUN
  answer adds nothing) and **2 s** online.
- A `send` is answered on the window's main thread, without queueing,
  whenever Rust can take it at once. Otherwise it waits in the window's
  queue like any other call. Sends never overtake each other.
- While a WebRTC game is on screen, Myco asks Android for low-latency Wi-Fi.

## Limits

- 4 sessions per window, 8 peers per session
- 64 KiB per message
- Sessions end with the window

## Grants

`webrtc` is shown as **Direct connections** on the app's permission sheet.

## Not covered by host tests

Two phones are needed for anything over the mesh or the local network.
Host tests cover the wire, two runtimes over loopback, two runtimes over two
mesh stacks wired back to back, and the candidate tidying.
