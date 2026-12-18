# Roadmap

What **Myco** works on next. What has shipped is in the
[CHANGELOG](../CHANGELOG.md) and the [release notes](../RELEASE-NOTES.md).
Each item under Next has a one-line goal and an **exit criterion** — the
observable condition that says it is done. Detail lives in the linked design
docs.

For orientation see [getting-started.md](./getting-started.md); for the doc
map, the [index](./README.md).

**Done**, for references elsewhere: N1 accounts · N2 Amber login · N3 nsites
stay local · N5 AppStore napplet · N6 the napplet runtime · N7 NAP-INTENT ·
N8 shared relay pool · N9 permission onboarding · N10 public mesh nodes ·
N11 sharing Myco.

---

## Next

### N12 — Permissions held against the manifest

**Goal.** One permission model, worked out from what the installed version
declares. Today a napplet's grants are four hand-kept lists (`granted`,
`denied`, `reviewed`, `unreviewed`); the Permissions sheet lists every domain
Myco implements rather than what the app asked for, and can't say which ones
the app requires. Keeping "never decided" apart from "said no" by hand is
what let switches turned off at install come back on at the next open.

**Shape.**

- Store only the person's **decisions** (domain → allowed or denied). Work out
  everything else from the installed version's **manifest** (`R` / `O`) and
  Myco's **policy** (implemented domains, Basics, the sensitivity table).
- One core function, `permission_view(manifest, decisions, policy)`, gives
  each domain its group, level, required / optional / not declared, decision
  and whether it is granted. The install sheet, the Permissions sheet, the
  open-time check and the update review all use it; Kotlin only draws it.
- A declared domain with no decision is not granted: it is up for review,
  which is the "this update asks for more" case. A decision for a domain the
  current version no longer declares is kept and shown as unused.
- Settle first: a manifest that declares nothing (the toolchain dropped its
  `R` tags), which today gets the default set. Migration: `granted` →
  allowed, `denied` → denied.

**Exit criterion.** The Permissions sheet lists what the installed version
declares, marks what it requires, and warns on switching one off; a switch
turned off at install or later stays off across opens and updates; an update
declaring more puts only the new domains up for review.

### N13 — File sharing as a napplet

**Goal.** Sharing a file between phones moves out of Myco into a napplet,
filedrop, and Myco keeps only what a napplet can't do itself. Until then
Myco shares files natively with the people in Nearby (the interim share,
built on NAP-NEIGHBOR's `nearby`); this replaces it.

**Shape.** Built on the `feat/share-target-notify` branch, not merged:

- **Share menu into a napplet.** A file shared from another app goes to
  the napplet filling NAP-INTENT's `file` role (`napplet:file/share`), and
  joins its NAP-FS picked files read-only (design in the branch's
  `docs/design/nap-fs/`).
- **Raw uploads.** NAP-UPLOAD bytes reach Rust as raw bytes, not base64,
  up to 64 MiB, as the spec wants: the napplet hands over a Blob and the
  shell never turns it into text
  ([NAP-UPLOAD.md](design/napplet/NAP-UPLOAD.md)).
- **NAP-NOTIFY** ([N4](#n4--notifications)), and delivery while the app is
  closed, so "a file arrived" reaches the user.
- **Filedrop itself:** pick or share a file, send it to chosen
  neighborhoods and/or public Blossom servers, encrypted by default with a
  per-file key that travels only in the link's fragment, and a
  `napplet:file/download` link to fetch it.

**Open first.** Upstream: the `file/share` convention and handing a shared
file into NAP-FS, NAP-UPLOAD's `destination` (napplet/naps#33), delete and
expiry, and saving a fetched file straight to a picked file (raw SVG may
not be delivered to a napplet). Neighborhood blob fetches beyond one hop.

**Exit criterion.** A photo shared from the gallery reaches a phone in a
neighborhood through filedrop, encrypted, with a notification while the
receiver's filedrop is closed; the interim native share is removed.

### N4 — Notifications

**Goal.** NAP-NOTIFY for napplets — `notify.show` from a napplet becomes an
Android notification in Myco's channel, tapping it deep-links back into the
napplet — with the grant on the review screen and the permissions sheet. The
Kotlin half that notified of file offers (`FileOfferNotifier`) went with file
transfer; its channel setup and deep link are in git history to start from.
A closed napplet cannot notify (no background execution); a doorbell that
should ring while the app is closed needs a Myco-side subscription. Built,
while the window is open, on the `feat/share-target-notify` branch (design
in its `docs/design/nap-notify/`), for
[N13](#n13--file-sharing-as-a-napplet).

**Exit criterion.** A napplet with `notify` granted posts a notification while
its window is open; without the grant the call is refused; the notification
opens the napplet.

**Design docs.** [napplet-runtime.md](./design/napplet/napplet-runtime.md) S3 ·
[NAP-NOTIFY](https://github.com/napplet/naps/pull/11) (registry draft).

### N14 — nsites off the local relay

**Goal.** An nsite no longer reaches the phone's local relay, or reaches it
only with an explicit, narrow grant. Myco started with nsites: plain web apps
served from the phone, handed the loopback relay at `ws://localhost:4870` so
they work offline. Napplets came later and solved most of the security
concerns that came with that: they declare what they need in a manifest, the
person grants it at install, and they reach the relay only through NAP
`relay`, scoped per napplet and capped per filter. An nsite has none of
that. Any site the person opens can read everything the local relay holds
(profiles, lists, neighborhood posts, what other apps pulled from the
internet) and publish into it, and from there onto the mesh.

**Shape.**

- Default: the loopback relay refuses nsites. The WebSocket upgrade's
  `Origin` says which site is connecting; Myco's own WebViews and napplets
  are unaffected.
- If some sites must keep it: a per-site grant, asked the first time the
  site connects, read-only by default, with writing as a separate grant.
- Settle first: which nsites in use rely on the relay today, and whether
  they should become napplets instead.

**Exit criterion.** A site opened for the first time that connects to
`ws://localhost:4870` is refused (or asked, if the grant is built); a site
that was granted access reads, and writes only if writing was granted;
napplets keep working through NAP `relay`.

### Still to check

- **N11, sharing Myco, on two phones.** In airplane mode, a phone without
  Myco installs it from one nearby and joins a neighborhood; a linked phone
  on an older version updates from a newer one with no internet —
  [software-updates.md](./design/core/software-updates.md).

---

## Later

Each its own milestone with its own design pass. Roughly in order of pull.

- **Build on fips-android.** Myco will depend on
  [fips-android](https://github.com/Origami74/fips-android) (one FIPS node on
  the phone, shared with other apps; its node code started in Myco), in two
  steps:
  1. **Core features first.** Myco takes the core of hosting FIPS from it,
     starting with `fips-host`, which is copied in both repos today.
  2. **Then its native API, directly.** Once Myco can use that API, it uses
     fips-android's node instead of embedding its own: one node and one set
     of radios per phone. Settle first: every app shares that node's npub
     today, and both apps define `org.fips.permission.USE_NODE`, so they
     can't be installed side by side.
- **Reclaiming event-cache disk sooner.** The shell cache evicts to its
  budget, but LMDB never shrinks its file in place: space freed by eviction
  is reused, and after "Clear cache" the file shrinks only at the next start.
- **Pruning of kept events (profiles, relay lists, manifests).** The local
  relay keeps these kinds when a lookup sees them, and only "Clear local database"
  removes them. Bounded in practice by small, replaceable kinds, but not by a
  limit — [nsite-layer.md](./design/nsite/nsite-layer.md) §2.1, "Events kept
  as they pass".
- **Set reconciliation (NIP-77 negentropy)** between links in a
  neighborhood, so backlog catch-up is a sync rather than a replay —
  [propagation.md](./design/nsite/propagation.md) §5.
- **Larger files in Nearby.** A shared file is capped at 64 MB, as the
  old file transfer was: it is held whole in memory on the way in, out and
  back, a link fetch takes at most 64 MiB, and a neighborhood keeps 256 MiB
  of files. Larger needs streaming end to end (copy into the store while
  hashing, serve from the file, fetch to a temp file checked against the
  hash), Nearby's quota bounded by free disk, progress on the sheet, and
  saying which lane a file goes over: on Bluetooth a few hundred MB is over
  an hour — [proximity.md](design/nap-neighbor/proximity.md#files).
- **Neighborhood follow-ups.** Pushing blobs by the per-neighborhood blob
  hops, history from further than one hop (backlog hops), reading one peer's
  view, `neighbor.invite` for napplets, and Tor or public endpoints in
  offers — [nap-neighbor/](design/nap-neighbor/README.md).
- **Cheaper neighborhood stores.** Each neighborhood has its own LMDB store,
  so replaceable and deletion rules stay inside it. Open ones are never
  closed, an event kept in two neighborhoods is stored twice, and each
  reserves its own map (256 MiB, 32 MiB on 32-bit). Ideas: close stores
  idle for a while, size the map from the quota, share event bodies by id
  with a per-neighborhood index, and one store for `nearby` that is simply
  wiped — [data-plane.md](design/nap-neighbor/data-plane.md#scoped-store).
- **Your own profile from your own relays.** The Settings profile is fetched
  from the default relays and the indexers, not the user's NIP-65 write
  relays — a leftover of
  [#67](https://github.com/Origami74/myco/issues/67).
- **Sensitive kinds in the permission model.** Today a napplet can't publish
  a profile (0), contacts (3), a deletion (5) or anything in 10000–19999, as
  there is no prompt to ask with. They want a separate grant or a per-event
  confirmation; a napplet naming its own relays (`options.relay`) may want
  an allowlist or a grant of its own —
  [napplet-runtime.md](./design/napplet/napplet-runtime.md) S2.
- **Neighborhood rate limits.** A napplet granted a neighborhood can
  publish or pull as often as it likes; each publish travels up to the
  neighborhood's hops, and one misbehaving app can saturate the BLE lane for
  the room. A per-session or per-link token bucket is the cheap fix
  ([napplet-runtime.md](./design/napplet/napplet-runtime.md) S3).
- **Open nsite windows and updates.** A napplet window keeps the version it
  opened and offers a restart when the served version moves on (v0.8.0); an
  open nsite window can mix old and new files when an update is applied — the
  §5.2 open-window gate was never built —
  [#71](https://github.com/Origami74/myco/issues/71).
- **Private data with a signer app.** With Amber not set to "always allow",
  reading private data asks for approval per event, and a window waits on
  it: a plaintext cache, and no approval screens from background frames —
  [#161](https://github.com/Origami74/myco/issues/161).
- **`blossom-local` upstream.** Propose the rail for NAP-UPLOAD in
  napplet/naps, so other shells can offer the same mesh-only upload.
- **"Recently updated" on the Apps screen.** Needs a local "activated at" time
  recorded when an app's served version moves —
  [#69](https://github.com/Origami74/myco/issues/69).
- **More NAPs.** `storage` (per-napplet key-value), `config`; `resource`
  beyond `blossom:` and `https:` (`nostr:`, SVG rasterization — and HTML with
  inline SVG, which the sniffer misreads as SVG today) —
  [napplet-runtime.md](./design/napplet/napplet-runtime.md) S2b–S4.
- **Background subscriptions.** A Myco-side subscription that survives the
  napplet's window closing, so a doorbell can ring with the app closed. Needs
  the notification path (N4) and a battery story.
- **External browsers (NAT46 / `.nsite`).** Let system Chrome reach a site;
  the in-process gateway serves only Myco's own WebViews —
  [ports.md](./reference/ports.md) §3.
- **Linux interop.** An Android phone and a Linux `BluerIo` node as a tested
  BLE pair; the per-peer PSM patch already makes it possible —
  [ble-interop.md](./design/fips/ble-interop.md).
- **Multi-persona.** More than one device key per phone —
  [identity.md](./design/core/identity.md) §3.
