# Myco v0.14.2

**Released**: 2026-12-18

v0.14.2 is v0.14.1 with fixes, and one change for people who also run the
FIPS app. The main fix is for security: **a site can no longer read your
key**. Update.

v0.14.2 and earlier v0.14 phones work together, and v0.14 upgrades in place.

## Since v0.14.1

- **A site can't read your key.** An nsite's manifest could name a file like
  `../user.nsec` in place of a blob's hash, and Myco served it to the site's
  page.
- **Myco steps aside for the FIPS app.** Installing the FIPS app switches
  Myco's own mesh off, so the two don't fight over Bluetooth, Wi-Fi, USB and
  the VPN. You can turn it back on, past a warning that running both can
  cause problems in both. Remove the FIPS app and Myco's mesh comes back.
  Android may keep Bluetooth and Wi-Fi off until you next open Myco.
- **Apps can't see what other apps showed you from the web.** A picture one
  app fetched over `https:` could be found by any other app asking for its
  hash.
- **One read can't fill the phone's memory.** An app asking for events with
  no limit pulled in everything the phone holds. Each filter now brings at
  most 500 events from the phone's own store.
- **Rooms that ask before letting people in stay open.** After 16 people
  knocked and left unanswered, a WebRTC room turned everyone away for the
  rest of the session.
- **Switching the mesh off and on quickly no longer crashes Myco.**

## What v0.14.1 fixed

- **ContextVM messages are always encrypted.** Myco sent plaintext unless
  the server had announced encryption, and one that announces nothing, like
  a print server, never answered. Every message is now encrypted, and those
  servers work. A server that supports only plaintext can't be reached.
- **ContextVM servers connect the first time.** When a server refused
  Myco's payment setting, the first call failed and only a second attempt
  worked. Myco now retries by itself. It still never pays.
- **ContextVM answers come back with the internet.** After the internet
  went off and on, an open app's requests timed out until its window closed.
- **Another phone can't cut off your connections.** A phone on the mesh
  could end this phone's connection attempts with a forged "unreachable"
  message.
- **Posts keep spreading.** A post that arrived over two links at the same
  moment could lose its right to travel on.
- **The event cache keeps working when it's full.** It could stop caching
  until Myco restarted.

## What v0.14.0 brought

v0.14.0 **replaces the Circle with neighborhoods**, adds **Nearby** for the
people around you, and lets you **share a file** with someone in reach. Napplets
get **direct connections** (NAP-WEBRTC) and **ContextVM tools** (NAP-CVM). It
also uses **less battery**.

- Start a neighborhood ("Household", "Sports club") and invite people by QR
  code, share link or NFC tap. Apps, updates and posts travel through it.
- **Nearby** links phones that hear each other over Bluetooth, with no
  invitation and no names, and forgets them when they leave.
- Share a photo or any file into Myco; the person it's for scans a code to
  get it, from your phone, while you're in reach.
- Napplets can open a data channel to other people, over the mesh when it
  reaches them.
- Bluetooth comes back by itself after Android restarts it.

**v0.14 is a clean break from the Circle.** Pairing and the Circle are
gone and an existing Circle is not carried over: **invite people to a
neighborhood again** after updating from v0.13 or older. v0.13 and v0.14 phones still mesh, but
apps, updates and posts pass only between v0.14 phones in a shared
neighborhood. A v0.13 phone hears about this release from Zapstore.

## At a glance

- **Neighborhoods.** The **Neighbors** tab replaces the Circle tab.
  - Each invitation sets up a link with its own key, used once. The join
    sheet shows where it came from and a short code the inviter's sheet
    shows too. An invitation lasts as long as its sheet, unless you sent the
    link.
  - Posts travel as far as the neighborhood's **Posts reach** allows (Close,
    Friends of friends, Wide).
  - Two switches per neighborhood, both on: *Install updates from people
    here* and *Send my updates to people here*, for apps, sites and Myco.
  - Each neighborhood holds up to 10 000 posts and 256 MiB of files, oldest
    out first. Leaving deletes what only it held.
  - Napplets reach neighborhoods through NAP-NEIGHBOR
    ([napplet/naps#146](https://github.com/napplet/naps/pull/146)).
- **Nearby.** A neighborhood of whoever is in Bluetooth reach.
  - A phone links only by proving it heard the other's one-time Bluetooth
    secret. It never sees a name.
  - Everything Nearby knew is forgotten once nobody is in reach, or when
    Nearby or the mesh is switched.
  - On by default, with a switch on its card in the Neighbors tab.
- **Share a file with someone near you.** Pick Myco in any app's share
  menu. The file is encrypted and kept for Nearby; you show a code (QR, NFC
  or link) to the person it's for. Up to 64 MB.
- **Direct connections for apps (NAP-WEBRTC).** Data channels for games and
  calls. Works with Kehto, napplet.soy and kernl over relays, and between
  Myco phones through a neighborhood with no internet, including people
  you're linked to only through someone else, as far as its **Posts reach**
  allows.
- **ContextVM tools for apps (NAP-CVM).** A napplet granted `cvm` calls MCP
  tools on ContextVM servers, under a throwaway key per window. Needs the
  internet; Myco pays nothing.
- **NAP-INTENT, current draft.** Apps can recommend the app they want to
  open and Myco offers to install it. `intent.launch(naddr)` opens or
  installs one specific app. Apps are named by publisher (`<npub>:<d>`).
- **Three more apps out of the box.** New installs come with Doodle Duo,
  Minesweeper and the bitchat napplet, which replaces the myco-bitchat
  nsite. A phone set up with no internet gets its preinstalled apps from
  the phones around it.
- **Simpler screens.** Round Scan and Invite/Share buttons on Neighbors and
  Apps; one Scan sheet takes app shares and invitations alike. Setup no
  longer asks for a name.

## Privacy and security

- **One port open to other phones:** the link service on `:4873`. Myco's
  relay listens on this phone only, and Blossom on no port.
- **Bluetooth no longer advertises your device name.** Names travel only in
  invitations, to the person invited.
- **Invitation secrets stay off the web.** They ride after `#` in
  `https://napplet.link/neighborhood/join#invite=…`, and the code is kept out
  of screenshots, Recents and the clipboard preview.
- **The link service is hardened:** signed requests that can't be replayed,
  pacing and caps per source, and capped answers.
- **Opening a missing app asks only your neighborhoods**, then the internet.
  Nobody else is contacted, including the person in a share link.

## Battery and reliability

- **About a hundred energy and memory fixes.** Idle polling is gone from
  neighborhood subscriptions, update subscriptions, the VPN reader,
  permissions settings and invitation countdowns; many copies of events and
  files were removed.
- **Bluetooth survives Android restarting it.** Myco rebuilds Bluetooth after
  such a restart, and once more if its scanner hears nothing for two minutes.
- **The mesh is up however Myco starts:** from a home-screen app icon, a
  share, or after a reboot or update.
- **Large apps arrive over slow links.** A fetch from a linked phone no
  longer stops at 60 s; it gives up only when it stalls.
- **Wi-Fi Aware reconnects** after a phone restarts its mesh.
- **Updates reach phones that weren't around** when they were shared.
- **Posts pass through the phone in the middle.** With three phones in a
  chain, messages now reach both ends.

## Removed

- The Circle, pairing (`myco://pair/` and tap-to-pair) and NAP-MESH. Use
  neighborhoods and NAP-NEIGHBOR.
- The "App reach" setting (reach is per neighborhood), event gossip between
  all nearby phones, file transfer between phones, and the Dev speedtest.
- **Deprecated:** installing through `link.open("nostr:naddr…")`. Use
  `intent.launch(naddr)`.

## Known issues

- **A call can fail when a phone in the middle drops out.** The mesh takes
  about 15 s to route around a dead hop (a pulled USB cable, say), and a
  call setting up in that time gives up instead of trying again.
- **Installing from someone you share no neighborhood with needs the
  internet**, even when they're in reach.
- **The update check asks public relays only**; neighbors share updates
  through **Updates**.
- **NAP-CVM has no tool registry yet**, and servers asking for payment are
  refused.
- **Private data with Amber asks a lot.** Unless Amber is set to "always
  allow", reading private data asks per event, and the app waits:
  [#161](https://github.com/Origami74/myco/issues/161).
- **"Needs this" only at install.** An app's Permissions page doesn't yet
  mark what the app requires, or warn when you switch it off.
- **`blossom:` links are for Myco phones.** Few other Nostr clients open
  them, so a napplet should only post one when there is no `https:` link.
- **Uploads: no per-upload prompt, no progress.** The install-sheet grant is
  the consent; there is no progress bar and no cancel. Metadata such as EXIF
  is the napplet's to strip.
- **`https:` pictures aren't kept across restarts.** Myco remembers a web
  link for five minutes; after that, or a restart, it fetches it again.
- **USB and adb share the cable.** Use wireless debugging to install builds
  while the USB lane is in use.
- **A custom relay is read, not streamed**, and **big files are held in
  memory** while they load (up to 64 MB each).
- **Paid relays** (nostr.wine, for one) refuse Myco's reads, so apps
  published only there can't be found.
- **Open nsite windows and updates.** An update can mix old and new files in
  an open nsite window until it reloads:
  [#71](https://github.com/Origami74/myco/issues/71).
- **No "recently updated" mark on the Apps screen yet:**
  [#69](https://github.com/Origami74/myco/issues/69).

## Thanks

Thanks to **Sarthak** ([@0xEgao](https://github.com/0xEgao)) for twelve fixes
in v0.14. New in v0.14.2:

- A site can't read files outside the blob store, such as your key
  ([#208](https://github.com/Origami74/myco/pull/208)).
- A WebRTC room that asks first doesn't lock after 16 unanswered knocks
  ([#209](https://github.com/Origami74/myco/pull/209)).
- One read can't pull everything the phone holds into memory
  ([#213](https://github.com/Origami74/myco/pull/213)).
- Apps can't see what other apps fetched from the web
  ([#214](https://github.com/Origami74/myco/pull/214)).

In v0.14.1:

- Apps hear ContextVM servers again once the internet is back
  ([#201](https://github.com/Origami74/myco/pull/201)).
- A forged "unreachable" message can't end a connection attempt
  ([#200](https://github.com/Origami74/myco/pull/200)).
- An event two links bring at once keeps what both say about it
  ([#199](https://github.com/Origami74/myco/pull/199)).

And in v0.14.0:

- Closing a subscription to several neighborhoods lets go of all of them
  ([#188](https://github.com/Origami74/myco/pull/188)).
- A napplet can't grow memory with ContextVM request ids
  ([#187](https://github.com/Origami74/myco/pull/187)).
- Sending files to several neighbors at once can't run the phone out of
  memory ([#193](https://github.com/Origami74/myco/pull/193)).
- A neighborhood left and joined again keeps posts again
  ([#196](https://github.com/Origami74/myco/pull/196)).
- A post that arrives over two links at once is kept and counted once
  ([#197](https://github.com/Origami74/myco/pull/197)).
