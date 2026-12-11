# Settings and persisted state

What Myco keeps on disk, where, and who owns it. There is no `config.toml`
and no settings framework: a handful of plain files in the app's private data
dir (Rust), and one `SharedPreferences` file (Kotlin). Source of truth is the
code linked from each row.

---

## Rust — the app data dir

Everything the core persists lives under Android's private files dir for
`app.myco`. A missing or corrupt file means "defaults", never "refuse to
start".

| File | What | Owner |
| --- | --- | --- |
| `identity.nsec` | the **device key** — mesh identity, link auth, `<npub>.fips`; generated on first launch | `identity_store.rs` |
| `user.nsec`, `user-guest.json`, `user-logged-out` | the **user key** (the account): guest name, where the key came from, whether the guest profile is still to be published; the marker a logout leaves. A guest is generated on first launch | `user_key.rs` |
| `user-signer.json` | a signer-app login (NIP-55): the user's pubkey and the signer's package — no secret | `user_key.rs` |
| `settings.json` | the persisted settings below | `settings_store.rs` |
| `library.json` | the Apps grid: every installed nsite and napplet, with `kind`, `pinned`, a napplet's `granted` capabilities and the `pointer` it was added by | `content.rs` (`LibraryItem`) |
| `neighborhoods.json` | the neighborhoods this device carries: id, local name, policy (publish / backlog hops, pass on, blob push hops, extensions not got / not shared), offer, muted authors, napplet grants, and each napplet's address tokens | `neighbor/store.rs` |
| `links.json` | links: this side's link key, the peer's link key, the neighborhoods carried, the peer's last offer and name, pending additions; plus open invitations | `neighbor/link.rs` |
| `neighborhood-relay/<id>/`, `neighborhood-blobs/`, `neighborhood-scopes.json` | neighborhood events (one store per neighborhood) and blobs, kept apart from the user's own relay, and which neighborhoods each belongs to | `neighbor/data.rs` |
| `active.json` | which version of each nsite is active (staged updates) | `content.rs`, [nsite-updates.md](../design/nsite/nsite-updates.md) |
| `relay/lmdb/` | the embedded relay's events — what this phone keeps (manifests, relay lists, profiles, its own notes, private messages) — an LMDB database. Expiring events (chat) are stored too and swept once expired. A pre-LMDB `relay/events.json` is migrated in on first open and left as `events.json.migrated` | `myco-relay` |
| `relay/expiring.log` | the ids and expiries of stored expiring events, one `"<expiry> <hex id>"` per line, for the sweep | `myco-relay` |
| `cache/events/` | the shell event cache: an LMDB database (`lmdb/`), its index snapshot (`index.bin`), and a `compact-on-open` marker after "Clear cache" | `myco-cache` |
| `cache/blobs/` | the shell blob cache: content-addressed blobs (`blobs/`) and its index snapshot (`index.bin`) | `myco-cache` |
| `blossom/` | content-addressed blobs, named by sha256 | `myco-blossom` |
| `ble-attempts.jsonl` | the BLE connect-attempt log the Dev tab shows | `attempt_store.rs` |
| `fips-control.sock` | the node's control socket (runtime, not state) | `control_client.rs` |
| `profileInstalled` | one-shot marker | `user_key.rs` |
| `seeded-defaults` | left by builds that seeded the myco-bitchat nsite; no longer read | — |
| `seeded-napplets` | the default napplets already pinned on this install, one `<npub>:<d>` key per line, so a default added later still arrives and one the user removed stays gone. A legacy `1` means DingDong | `runtime.rs` |

### `settings.json`

[`settings_store.rs`](../../myco-core/src/settings_store.rs). Persisted because
each decides how something is *constructed*, so it must be on disk before the
thing is built.

| Key | Type | Default | Meaning | Set by |
| --- | --- | --- | --- | --- |
| `customRelayUrl` | string? | built-in | a NIP-01 relay to use as the event store instead of the embedded one. Applied at the next launch. | `SetCustomRelay` (Settings › Storage) |
| `customBlossomUrl` | string? | built-in | a Blossom server to use as the blob store instead of the embedded one. Applied at the next launch. | `SetCustomBlossom` |
| `awareDataPaths` | u8? | unknown | how many concurrent Wi-Fi Aware data paths the chipset reports; sizes the Aware UDP socket pool at node start | Kotlin, whenever it can read it |
| `eventCacheBytes` | u64? | 500 MiB | the shell event cache budget (estimated database size); 16 MiB..=64 GiB | `SetCacheLimits` (Settings › Storage › Cache size) |
| `blobCacheBytes` | u64? | 1.5 GiB | the shell blob cache budget; 16 MiB..=64 GiB | `SetCacheLimits` |

### Per neighborhood

Kept in `neighborhoods.json`, edited on each Neighborhood page. Defaults:

| Setting | Default | Set by |
| --- | --- | --- |
| Publish hops / backlog hops / pass on | 3 / 2 / on (**Wide**) | `SetNeighborhoodPolicy` (Posts reach) |
| Blob push hops | 0 | `SetNeighborhoodBlobHops` (Files) |
| Extensions: Get / Share | all on | `SetNeighborhoodExtension` |

The old global **App reach** setting (`nappletMeshPublishTtl`,
`nappletMeshSubscribeTtl`) is gone with NAP-MESH. See
[nap-neighbor/](../design/nap-neighbor/README.md).

### Held in memory only

- **Offline only** (`SetOfflineOnly`): never use the internet fallback. Kotlin
  persists the switch and re-sends it on launch.
- **Device name**: Kotlin owns and persists it, and passes it as the name in
  invitations and joins (`create_link_invite`, `join_link`). It is never
  advertised over Bluetooth.
- **Internet breaker**: after a round in which every public relay failed,
  napplet internet lanes are skipped for 30 s. Not persisted.

---

## Kotlin — `myco_prefs`

One `SharedPreferences` file. Radios and switches the UI owns; the core is told
on every launch.

| Key | Default | Meaning |
| --- | --- | --- |
| `mesh_enabled` | on | the master switch: the node and its radios |
| `mesh_beside_fips_app` | off | the user turned the mesh on although the FIPS app (`org.fips.node`) is installed. Without it, the FIPS app keeps the mesh off whatever `mesh_enabled` says. Cleared when the mesh is turned off with the FIPS app installed, and when the FIPS app goes |
| `vpn_free_notice` | — | the one-time "mesh no longer needs the VPN" notice has been given |
| `share_mesh` | off | "Allow other apps to use mesh": runs the `VpnService` TUN so other apps reach `fd00::/8` and `.fips` names. Myco's own traffic never needs it |
| `ble_enabled` | on | the BLE lane |
| `wifi_aware_enabled` | on | the Wi-Fi Aware lane |
| `lan_discovery_enabled` | on | same-network peer discovery (mDNS browse and advert) |
| `offline_only` | off | mesh only, no internet fallback (Dev) |
| `device_name` | the phone's own name | the memorable name peers see |
| `name_chosen` | — | the user has confirmed a name once |
| `intro_seen` | — | the first-run intro has been shown; radios wait for it |
| `home_screen_offered` | — | the home-screen pin has been offered once |
| `developer_mode` | debug builds | the Dev tab |
| `exit_proxy` | — | the experimental exit-node proxy (Dev) |

Pending deep links (`PendingDeepLinks.kt`) also live here, keyed per link.

A second file, `neighbors`, holds the Neighbors tab's own bits: the last
neighborhoods picked for an invitation (`last_invite`) and whether the "The
Circle is gone" notice was dismissed (`circle_removed_seen`).

---

## Not persisted, on purpose

- **Grants are never widened by anything but the user.** Install review and the
  Manage permissions sheet are the only writers of `granted`; an open window
  learns of a change by relaunching.
- **Ports** are fixed: relay `4870` (loopback only), link service `4873` (the
  only port open to other phones); Blossom is not served on a port. See
  [ports.md](./ports.md).
