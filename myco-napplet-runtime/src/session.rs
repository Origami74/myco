//! One napplet's live session: who it is, what it may use, and whether the
//! handshake has happened yet.
//!
//! The session is the enforcement point. NAP-SHELL puts it plainly: by
//! withholding `shell.init`, a runtime denies a napplet every capability at
//! once. So everything a napplet is allowed to do is decided here, from two
//! inputs it does not control — the identity assigned at creation from verified
//! bytes, and the grants recorded on its library entry at install review.
//!
//! Nothing the napplet says over the wire feeds either one. `shell.ready`
//! carries no payload by design, precisely so there is nothing in it for a
//! runtime to be tricked into trusting.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use nostr::{Event, Filter};

use crate::delivered::Ledger;
use crate::seams::Envelope;
use crate::seams::{ScopeOwner, WorkScope};

/// NAP domains this build actually implements.
///
/// Grows a stage at a time. What a napplet is *offered* is the intersection of
/// this with what the user granted — a grant for a domain that does not exist
/// yet must not be advertised, or `shell.supports()` lies and the napplet takes
/// a branch that cannot work.
pub const IMPLEMENTED_DOMAINS: &[&str] = &[
    "shell", "identity", "relay", "neighbor", "outbox", "local", "resource", "link", "theme",
    "inc", "intent", "upload", "fs", "gamepad", "cvm", "webrtc",
];

/// Domains every napplet gets, grant or no grant.
///
/// NAP-SHELL is mandatory for a conformant runtime and is not a user decision:
/// it is the handshake itself, and a napplet may assume it is present.
pub const MANDATORY_DOMAINS: &[&str] = &["shell"];

/// Domains a napplet is granted by default when it is installed.
///
/// A napplet is only useful if it can do something, and the manifest's
/// `requires` tags cannot be relied on to say what: they are a statement of
/// intent, and a real napplet published with a toolchain that dropped them
/// arrives declaring nothing at all. Waiting for a napplet to ask for a
/// capability it never declared meant it could never be granted one.
///
/// These are **defaults, not secrets**. The install screen lists every one of
/// them in words before anything is agreed to — a `relay` grant lets a napplet
/// post as you without asking again, and a default that was not shown would be
/// a grant nobody made. `resource` is here because a napplet that shows a
/// feed shows pictures, and a content-addressed fetch is the least a napplet
/// can be allowed while still working.
///
/// `link` and `theme` cost the user nothing to grant. `theme` is read-only
/// and says no more than the napplet's own `prefers-color-scheme` does.
/// `link` never acts on its own: every link ends at something the user
/// answers — the system browser, or Myco's install review, where nothing is
/// installed until the user says so — and the host rate-limits the asking.
///
/// `local` keeps on this device what the napplet was shown (`local.publish`
/// of a delivered event, `resource.keep`). It signs nothing on its own — a
/// note-to-self template also needs `relay` — and publishes nowhere; but kept
/// is not private: the local relay and Blossom are read by the device's own
/// nsites and napplets, and with a custom backend they are that server.
/// Keeps are permanent and unquota'd, which is why it can be switched off.
///
/// `neighbor` is a default **for now**, not by design. The upstream napplet
/// tooling (the Vite plugin and `napplet deploy`) keeps only the upstream NAP
/// domains in a manifest's `requires` and drops Myco-only ones, so no napplet
/// published with it can *ask* for `neighbor` — and a grant that can only
/// come from `requires` could never be given. It is not small: neighborhoods
/// are not tied to napplets, so a napplet holding it sees and posts into
/// every neighborhood on the device, as the user, and can mute an author in
/// one for every napplet (`docs/design/nap-neighbor/napplet-api.md`,
/// "Grants"). What it can't do is learn who is in one, or use another
/// napplet's ids or addresses.
///
/// `inc` and `intent` cost nothing to grant either. `intent` asks the shell to
/// open another napplet by role, and where it goes is the user's decision: a
/// default the user set, the only app installed for the role, or the chooser
/// the user answers — never the calling napplet's. `inc` is how that payload
/// reaches the napplet that was opened: a napplet can listen for a topic, and
/// hears only what the shell routes to it. Napplets cannot message each other
/// with it yet (`inc.emit` goes nowhere; see `nap::inc`).
///
/// A domain this build no longer implements (NAP-MESH's `mesh`, which
/// napplets opened before it was removed still have in their stored
/// `granted` list) is never offered: a session serves only what is in both
/// [`IMPLEMENTED_DOMAINS`] and the grant.
pub const DEFAULT_GRANTS: &[&str] = &[
    "identity", "inc", "intent", "link", "local", "neighbor", "relay", "resource", "theme",
];

/// The most live subscriptions one session may hold, across `relay` and
/// `outbox`. See [`Session::subscribe_in`].
pub const MAX_SUBSCRIPTIONS: usize = 64;

/// The most NAP-UPLOAD results one session remembers for `upload.status`.
/// Older ones are forgotten and answer "unknown upload".
pub const MAX_UPLOAD_RECORDS: usize = 32;

/// The most NAP-INC topics one session may listen on. See
/// [`Session::subscribe_topic`].
pub const MAX_INC_TOPICS: usize = 64;

/// Whether the app is drawing light or dark — which NAP-THEME theme applies.
///
/// Reported by the window host (it follows the phone's dark mode), never by
/// the napplet.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Appearance {
    #[default]
    Light,
    Dark,
}

/// A napplet's identity: the `(dTag, artifactHash)` tuple NIP-5D defines (the
/// aggregate in its place for a legacy manifest), computed by the runtime from
/// verified bytes — plus the author who signed
/// the manifest, so a host can tell two authors' napplets apart when they
/// chose the same `d`.
///
/// Assigned at creation and never negotiated. `d_tag` is empty for root and
/// snapshot manifests, which have none.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct NappletIdentity {
    pub d_tag: String,
    /// The artifact hash, or a legacy manifest's aggregate.
    pub identity_hash: String,
    /// The manifest author's public key, lowercase hex. Empty for a session
    /// built without a manifest (tests).
    pub author: String,
}

impl NappletIdentity {
    pub fn new(d_tag: impl Into<String>, identity_hash: impl Into<String>) -> Self {
        Self {
            d_tag: d_tag.into(),
            identity_hash: identity_hash.into(),
            author: String::new(),
        }
    }

    pub fn with_author(mut self, author: &nostr::PublicKey) -> Self {
        self.author = author.to_hex();
        self
    }
}

impl From<&crate::resolve::ResolvedNapplet> for NappletIdentity {
    fn from(resolved: &crate::resolve::ResolvedNapplet) -> Self {
        Self::new(resolved.d_tag.clone(), resolved.identity_hash.clone())
            .with_author(&resolved.manifest.author)
    }
}

/// How a host streams a subscription's backlog instead of answering it in
/// the call's reply. The runtime never runs a task itself (it has no
/// runtime); the host hands it these two.
///
/// Nostr is a stream: a subscription delivers each stored event the moment
/// it is read, then whatever arrives live, deduplicated per subscription. It
/// never waits for a batch to fill or a time to pass.
#[derive(Clone)]
pub struct Streamer {
    /// Hand a frame to the napplet now, the way a live delivery is handed.
    pub push: Arc<dyn Fn(Envelope) + Send + Sync>,
    /// Run `work` elsewhere — a task on the host's runtime — and return at
    /// once.
    #[allow(clippy::type_complexity)]
    pub spawn: Arc<dyn Fn(Pin<Box<dyn Future<Output = ()> + Send>>) + Send + Sync>,
}

impl std::fmt::Debug for Streamer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Streamer")
    }
}

/// The most event ids a subscription remembers for deduplication. Past
/// this, an event may reach it twice — Nostr subscriptions are
/// at-least-once, and a napplet's store deduplicates anyway — rather than
/// the set growing without bound on a long-lived feed. 4096 ids is about
/// 300 KB at most per subscription.
pub const SEEN_PER_SUBSCRIPTION: usize = 4096;

/// One generation of a subscription: the ids it was handed, and whether it
/// is over (closed, replaced, or its backlog read failed).
///
/// Each `subscribe` makes a new generation; a backlog task holds its own and
/// never the map's key, so a subscription replaced under the same `subId`, or
/// closed, cannot be written into by the task it outlived — even while a
/// snapshot of the session keeps the old work scope alive.
#[derive(Debug)]
struct Generation {
    ids: HashSet<[u8; 32]>,
    closed: bool,
    /// Weak so a backlog handle cannot keep the session's work alive.
    work: std::sync::Weak<ScopeOwner>,
    /// Flips to `true` when it ends, waking every task waiting in
    /// [`SubscriptionHandle::closed`]: one per address an `outbox`
    /// subscription follows. Shared so the flip can happen outside the lock.
    ended: Arc<tokio::sync::watch::Sender<bool>>,
}

impl Default for Generation {
    fn default() -> Self {
        Self {
            ids: HashSet::new(),
            closed: false,
            work: std::sync::Weak::new(),
            ended: Arc::new(tokio::sync::watch::Sender::new(false)),
        }
    }
}

type GenerationRef = Arc<Mutex<Generation>>;

/// Mark the generation closed before stopping work. Callbacks and wakeups
/// run outside the subscription locks: they may re-enter the session.
fn end_generation(generation: &GenerationRef) {
    let (work, ended) = {
        let mut generation = generation.lock().unwrap();
        generation.closed = true;
        (generation.work.upgrade(), generation.ended.clone())
    };
    if let Some(work) = work {
        work.cancel();
    }
    // `send_replace`, not `send`: the value must change even while no task
    // is waiting, so one that starts waiting later sees it ended.
    ended.send_replace(true);
}

/// Per live subscription, its current generation. Shared by every clone of
/// the session, so the backlog task and the live path see one set.
type SeenSets = Arc<Mutex<HashMap<(String, String), GenerationRef>>>;

fn sight(generation: &mut Generation, id: &nostr::EventId) -> bool {
    if generation.closed {
        return false;
    }
    if generation.ids.len() >= SEEN_PER_SUBSCRIPTION {
        return true;
    }
    generation.ids.insert(id.to_bytes())
}

/// One subscription generation's delivery state, detached from the session
/// so a backlog task can deliver without holding it.
#[derive(Clone)]
pub struct SubscriptionHandle {
    generation: GenerationRef,
    ledger: Ledger,
}

impl SubscriptionHandle {
    /// Hand `id` to the napplet through `push`, if it is new to this
    /// subscription and the subscription is still this one. The check, the
    /// record and the push happen under one lock: a close or replace either
    /// comes before (nothing is pushed) or after (the push was in time).
    pub fn deliver(&self, id: &nostr::EventId, push: impl FnOnce()) -> bool {
        let mut generation = self.generation.lock().unwrap();
        if !sight(&mut generation, id) {
            return false;
        }
        self.ledger.lock().unwrap().record_event(&id.to_bytes());
        push();
        true
    }

    /// Run `push` (an `eose`, a `.closed`) only while the subscription is
    /// still this one, under the same lock as [`SubscriptionHandle::deliver`].
    pub fn while_open(&self, push: impl FnOnce()) -> bool {
        let generation = self.generation.lock().unwrap();
        if generation.closed {
            return false;
        }
        push();
        true
    }

    /// End this generation: nothing more is delivered for it, by the backlog
    /// or the live path. Its registration is dropped at the next subscribe.
    pub fn close(&self) {
        end_generation(&self.generation);
    }

    /// Resolves once the subscription is over: closed, replaced, or failed.
    /// Any number of tasks may wait on one subscription; all are woken.
    pub fn closed(&self) -> impl std::future::Future<Output = ()> + Send + 'static {
        let mut ended = self.generation.lock().unwrap().ended.subscribe();
        // Boxed so it is `Unpin`, as `take_until` on a feed needs.
        Box::pin(async move {
            // An error means the generation itself is gone: nothing can
            // deliver for it any more, which is over too.
            let _ = ended.wait_for(|over| *over).await;
        })
    }

    /// Whether the subscription is over.
    pub fn is_closed(&self) -> bool {
        self.generation.lock().unwrap().closed
    }
}

/// A napplet's live session.
#[derive(Debug, Clone)]
pub struct Session {
    /// Controller subscription policy; native snapshots remain in the shell.
    pub(crate) gamepad: crate::nap::gamepad::GamepadSubscription,
    // Metadata is shared by call snapshots; grants are replaced and topics
    // are copy-on-write so changes never alter an earlier snapshot.
    identity: Arc<NappletIdentity>,
    /// Domains the user granted at install review. Kept separate from what is
    /// offered so a grant survives a build that has not implemented it yet.
    granted: Arc<BTreeSet<String>>,
    /// Domains this runtime implements. Held per session rather than read from
    /// a global so the refusal paths can be exercised for domains that are not
    /// wired up yet — and so a harness can stand up a runtime offering a
    /// deliberately narrow set.
    implemented: Arc<BTreeSet<String>>,
    established: bool,
    /// Live subscriptions: `(domain, subId)` to the filters it asked for.
    ///
    /// Without this a subscription is a query wearing a subscription's name —
    /// it answers with what is already stored and then nothing arriving later
    /// has anywhere to be delivered, however well the rest of the system
    /// carries it.
    ///
    /// Keyed by domain as well as id because `relay` and `outbox` subscriptions
    /// are delivered as different message types and gated on different grants,
    /// and a napplet may reuse a `subId` across the two — the spec scopes ids
    /// per domain, not per session.
    ///
    /// Behind an `Arc`, shared copy-on-write: a read runs against a snapshot
    /// of the session, and copying every live subscription's filters (a
    /// follow list of hundreds of authors each) into every snapshot cost a
    /// copy per capability call.
    subscriptions: Arc<BTreeMap<(String, String), Vec<Filter>>>,
    /// Light or dark, as the window host last reported. See [`Appearance`].
    appearance: Appearance,
    /// The work this session started that outlives a call — cancelled when
    /// the session (every clone of it) is gone, which is the window closing.
    /// Shared by the snapshots a read runs against, so their work is the
    /// session's.
    work: Arc<ScopeOwner>,
    /// Per live subscription, the same: closing or replacing a subscription
    /// drops its owner and stops its remote pull.
    sub_work: Arc<BTreeMap<(String, String), Arc<ScopeOwner>>>,
    /// NAP-INC topics the napplet listens on (`inc.subscribe`). Exact strings:
    /// NAP-INC routes by equality and never parses a topic. What NAP-INTENT
    /// waits for before it hands a napplet the payload it was opened with.
    inc_topics: Arc<BTreeSet<String>>,
    /// What has been delivered to this napplet, so a signed publish or a
    /// `resource.keep` is honoured only for what it was shown. Shared by every
    /// clone — the snapshots a read runs against record into the same one —
    /// and, through [`Session::with_ledger`], by the napplet's other windows.
    delivered: Ledger,
    /// The ids each live subscription was handed. See [`SubscriptionHandle`].
    seen: SeenSets,
    /// Set by a host that streams backlogs. See [`Streamer`].
    streamer: Option<Streamer>,
    /// The last NAP-UPLOAD results, by `uploadId`, for `upload.status`.
    /// Shared by every clone: an upload runs against a snapshot.
    uploads: Arc<Mutex<std::collections::VecDeque<(String, serde_json::Value)>>>,
    /// The files the user picked for this window (NAP-FS): the only paths
    /// `fs.*` resolves. Shared by every clone, and gone with the last one —
    /// the window closing — which drops the platform handles.
    picked: Arc<crate::nap::fs::PickedStore>,
}

impl Session {
    /// Open a session for a napplet, with the grants recorded on its library
    /// entry. Not yet established — that happens on the first `shell.ready`.
    pub fn new(
        identity: NappletIdentity,
        granted: impl IntoIterator<Item = impl Into<String>>,
    ) -> Self {
        Self::with_implemented(identity, granted, IMPLEMENTED_DOMAINS.iter().copied())
    }

    /// As [`Session::new`], over an explicit set of implemented domains.
    pub fn with_implemented(
        identity: NappletIdentity,
        granted: impl IntoIterator<Item = impl Into<String>>,
        implemented: impl IntoIterator<Item = impl Into<String>>,
    ) -> Self {
        Self {
            gamepad: Default::default(),
            identity: Arc::new(identity),
            granted: Arc::new(granted.into_iter().map(Into::into).collect()),
            implemented: Arc::new(implemented.into_iter().map(Into::into).collect()),
            established: false,
            subscriptions: Arc::new(BTreeMap::new()),
            appearance: Appearance::default(),
            work: Arc::new(ScopeOwner::new()),
            sub_work: Arc::new(BTreeMap::new()),
            inc_topics: Arc::default(),
            delivered: Ledger::default(),
            seen: Arc::new(Mutex::new(HashMap::new())),
            streamer: None,
            uploads: Arc::default(),
            picked: Arc::default(),
        }
    }

    /// Stream subscriptions' backlogs through `streamer` instead of
    /// answering them in the call's reply.
    pub fn with_streamer(mut self, streamer: Streamer) -> Self {
        self.streamer = Some(streamer);
        self
    }

    /// Remember an upload's last status under `upload_id`, replacing any
    /// earlier one; past [`MAX_UPLOAD_RECORDS`] the oldest is forgotten.
    pub fn record_upload(&self, upload_id: &str, status: serde_json::Value) {
        let mut uploads = self.uploads.lock().unwrap();
        uploads.retain(|(id, _)| id != upload_id);
        if uploads.len() >= MAX_UPLOAD_RECORDS {
            uploads.pop_front();
        }
        uploads.push_back((upload_id.to_string(), status));
    }

    /// The last status recorded for `upload_id`, if it is still remembered.
    pub fn upload_status(&self, upload_id: &str) -> Option<serde_json::Value> {
        self.uploads
            .lock()
            .unwrap()
            .iter()
            .find(|(id, _)| id == upload_id)
            .map(|(_, status)| status.clone())
    }

    /// The files picked for this window. See [`crate::nap::fs::PickedStore`].
    pub fn picked(&self) -> &Arc<crate::nap::fs::PickedStore> {
        &self.picked
    }

    /// The host's streamer, if it streams.
    pub fn streamer(&self) -> Option<&Streamer> {
        self.streamer.as_ref()
    }

    /// The delivery state of the live subscription `(domain, sub_id)`.
    /// The delivery state of the live subscription `(domain, sub_id)`'s
    /// current generation. One that is not live gets a closed handle.
    pub fn subscription_handle(&self, domain: &str, sub_id: &str) -> SubscriptionHandle {
        let generation = self
            .seen
            .lock()
            .unwrap()
            .get(&(domain.to_string(), sub_id.to_string()))
            .cloned()
            .unwrap_or_else(|| {
                let ended = Arc::new(Mutex::new(Generation::default()));
                end_generation(&ended);
                ended
            });
        SubscriptionHandle {
            generation,
            ledger: self.delivered.clone(),
        }
    }

    /// Whether `id` is new to the subscription `(domain, sub_id)` — recorded
    /// if it is. Live deliveries and the backlog share this, so a subscription
    /// is handed each event once. `false` for one that is not live.
    pub fn first_sight(&self, domain: &str, sub_id: &str, id: &nostr::EventId) -> bool {
        self.first_sight_for(&(domain.to_string(), sub_id.to_string()), id)
    }

    /// Check a borrowed registration key without allocating a lookup key.
    pub(crate) fn first_sight_for(&self, key: &(String, String), id: &nostr::EventId) -> bool {
        let generation = self.seen.lock().unwrap().get(key).cloned();
        match generation {
            Some(generation) => sight(&mut generation.lock().unwrap(), id),
            None => false,
        }
    }

    /// Drop the registrations of subscriptions that ended on their own (a
    /// streamed backlog read that failed): they no longer count against the
    /// cap, match events, or keep their pulls going.
    fn prune_ended(&mut self) {
        let ended: Vec<(String, String)> = self
            .seen
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, generation)| generation.lock().unwrap().closed)
            .map(|(key, _)| key.clone())
            .collect();
        for (domain, sub_id) in ended {
            self.unsubscribe_in(&domain, &sub_id);
        }
    }

    /// Share `ledger` — the one the napplet's other open windows record into —
    /// instead of this session's own.
    pub fn with_ledger(mut self, ledger: Ledger) -> Self {
        self.delivered = ledger;
        self
    }

    /// The ledger of what was delivered to this napplet.
    pub fn ledger(&self) -> &Ledger {
        &self.delivered
    }

    /// Record every event in outgoing `envelopes` as delivered.
    pub fn record_delivered(&self, envelopes: &[crate::seams::Envelope]) {
        let mut ledger = self.delivered.lock().unwrap();
        for envelope in envelopes {
            for value in envelope.fields.values() {
                crate::delivered::record_events_in(&mut ledger, value);
            }
        }
    }

    /// Whether the event `id` was delivered to this napplet.
    pub fn was_delivered(&self, id: &nostr::EventId) -> bool {
        self.delivered.lock().unwrap().has_event(&id.to_bytes())
    }

    /// Whether the blob `sha256` was delivered to this napplet.
    pub fn was_delivered_blob(&self, sha256: &[u8; 32]) -> bool {
        self.delivered.lock().unwrap().has_blob(sha256)
    }

    /// Record the blob `sha256` as delivered.
    pub fn record_delivered_blob(&self, sha256: &[u8; 32]) {
        self.delivered.lock().unwrap().record_blob(sha256);
    }

    /// The scope for work this session starts outside any subscription —
    /// what a query leaves running behind its answer.
    pub fn work(&self) -> WorkScope {
        self.work.scope()
    }

    /// The scope for a subscription's work: stopped when the subscription
    /// closes or the session does. The session's own scope if `sub_id` is
    /// not live.
    pub fn sub_work(&self, domain: &str, sub_id: &str) -> WorkScope {
        let session = self.work.scope();
        match self.sub_work.get(&(domain.to_string(), sub_id.to_string())) {
            Some(sub) => session.with(sub),
            None => session,
        }
    }

    /// The appearance NAP-THEME answers with.
    pub fn appearance(&self) -> Appearance {
        self.appearance
    }

    /// Record the app's appearance. Returns whether it changed — the host
    /// pushes `theme.changed` only then.
    pub fn set_appearance(&mut self, appearance: Appearance) -> bool {
        let changed = self.appearance != appearance;
        self.appearance = appearance;
        changed
    }

    /// Whether this runtime implements `domain` at all — regardless of grants.
    pub fn implements(&self, domain: &str) -> bool {
        self.implemented.contains(domain)
    }

    pub fn identity(&self) -> &NappletIdentity {
        &self.identity
    }

    /// Whether the handshake has completed. Until it has, no capability call is
    /// serviceable — NAP-SHELL requires the runtime refuse them.
    pub fn is_established(&self) -> bool {
        self.established
    }

    /// The domains available to this napplet: everything this build implements.
    ///
    /// **Not** filtered by what the user granted. Every API is injected and
    /// every API answers `shell.supports()` truthfully, because `supports` asks
    /// *"does this runtime do relay?"* — a fact about Myco — and not *"am I
    /// allowed?"*, which is a fact about this napplet and this user, and which
    /// can change while the napplet is running.
    ///
    /// Gating injection on grants looked safer and was worse. A napplet that
    /// finds no `window.napplet.relay` concludes the runtime cannot do relay at
    /// all and takes its permanent fallback path — the DingDong napplet
    /// answered exactly that way, printing "this shell did not grant NAP-RELAY"
    /// and giving up, when what had happened was that nobody had been asked
    /// yet. The permission belongs behind the call, where a refusal is one
    /// failed action the napplet can react to, rather than in the namespace,
    /// where absence is indistinguishable from a runtime that will never
    /// support it.
    pub fn available_domains(&self) -> Vec<String> {
        let mut out: BTreeSet<String> = MANDATORY_DOMAINS.iter().map(|d| d.to_string()).collect();
        out.extend(self.implemented.iter().cloned());
        out.into_iter().collect()
    }

    /// Whether this runtime exposes `domain` at all.
    pub fn offers(&self, domain: &str) -> bool {
        MANDATORY_DOMAINS.contains(&domain) || self.implemented.contains(domain)
    }

    /// Replace the grants of a live session — the user changed them on the
    /// app's sheet. Takes effect on the next call and the next delivery,
    /// because both check the grant then rather than at handshake.
    pub fn set_granted(&mut self, granted: impl IntoIterator<Item = impl Into<String>>) {
        self.granted = Arc::new(granted.into_iter().map(Into::into).collect());
        if !self.is_granted("gamepad") {
            self.gamepad.active = false;
        }
    }

    /// The grants as they stand, sorted.
    pub fn granted(&self) -> Vec<String> {
        self.granted.iter().cloned().collect()
    }

    /// Whether the user granted `domain` to this napplet.
    ///
    /// This is the permission, and [`Session::may_service`] is where it is
    /// enforced — on the call, not on the namespace.
    pub fn is_granted(&self, domain: &str) -> bool {
        MANDATORY_DOMAINS.contains(&domain) || self.granted.contains(domain)
    }

    /// Whether this window currently owns a controller subscription.
    pub fn gamepad_subscribed(&self) -> bool {
        self.gamepad.active
    }

    /// Whether a call in `domain` may be serviced right now: the handshake has
    /// happened, the runtime implements it, and the user granted it.
    pub fn may_service(&self, domain: &str) -> bool {
        self.established && self.offers(domain) && self.is_granted(domain)
    }

    /// Register a live `relay` subscription, replacing any with the same
    /// `subId`. See [`Session::subscribe_in`] for the cap.
    pub fn subscribe(
        &mut self,
        sub_id: impl Into<String>,
        filters: Vec<Filter>,
    ) -> Result<(), String> {
        self.subscribe_in("relay", sub_id, filters)
    }

    /// Register a live subscription in `domain`, replacing any with the same
    /// `subId` in that domain.
    ///
    /// Capped at [`MAX_SUBSCRIPTIONS`] across domains: every live filter set
    /// is evaluated against every event this device accepts, and each new
    /// one starts a pull to every lane. A napplet looping over fresh ids
    /// would otherwise grow both without bound. Replacing an id already
    /// registered is always allowed — the count does not change.
    pub fn subscribe_in(
        &mut self,
        domain: impl Into<String>,
        sub_id: impl Into<String>,
        filters: Vec<Filter>,
    ) -> Result<(), String> {
        let key = (domain.into(), sub_id.into());
        self.prune_ended();
        if self.subscriptions.len() >= MAX_SUBSCRIPTIONS && !self.subscriptions.contains_key(&key) {
            return Err(format!(
                "too many live subscriptions ({MAX_SUBSCRIPTIONS}); close one first"
            ));
        }
        // A new owner: replacing a subscription stops the old one's pull.
        let work = Arc::new(ScopeOwner::new());
        Arc::make_mut(&mut self.sub_work).insert(key.clone(), work.clone());
        // And a fresh generation: a replaced subscription starts over, and
        // the old one's backlog task can no longer deliver.
        let fresh = Arc::new(Mutex::new(Generation {
            work: Arc::downgrade(&work),
            ..Default::default()
        }));
        let old = self.seen.lock().unwrap().insert(key.clone(), fresh);
        if let Some(old) = old {
            end_generation(&old);
        }
        Arc::make_mut(&mut self.subscriptions).insert(key, filters);
        Ok(())
    }

    /// Drop a `relay` subscription. Unknown ids are ignored: a napplet closing
    /// twice, or closing after teardown, is not an error worth reporting.
    pub fn unsubscribe(&mut self, sub_id: &str) {
        self.unsubscribe_in("relay", sub_id);
    }

    /// Drop a subscription in `domain`. Unknown ids are ignored.
    pub fn unsubscribe_in(&mut self, domain: &str, sub_id: &str) {
        let key = (domain.to_string(), sub_id.to_string());
        if self.subscriptions.contains_key(&key) {
            Arc::make_mut(&mut self.subscriptions).remove(&key);
        }
        if self.sub_work.contains_key(&key) {
            Arc::make_mut(&mut self.sub_work).remove(&key);
        }
        let old = self.seen.lock().unwrap().remove(&key);
        if let Some(old) = old {
            end_generation(&old);
        }
    }

    /// End every subscription: the window is gone. Live deliveries stop and
    /// whatever they hold (peers followed for a neighborhood) is let go.
    pub fn end_subscriptions(&self) {
        let ended: Vec<_> = self.seen.lock().unwrap().drain().map(|(_, g)| g).collect();
        for generation in ended {
            end_generation(&generation);
        }
    }

    /// How many subscriptions are live — for state reporting and tests.
    pub fn subscription_count(&self) -> usize {
        self.subscriptions.len()
    }

    /// Listen on a NAP-INC topic. Idempotent: a topic twice is one topic — the
    /// shim keeps its own handler count and unsubscribes only when the last
    /// one closes. Capped at [`MAX_INC_TOPICS`].
    pub fn subscribe_topic(&mut self, topic: impl Into<String>) -> Result<(), String> {
        let topic = topic.into();
        if self.inc_topics.len() >= MAX_INC_TOPICS && !self.inc_topics.contains(&topic) {
            return Err(format!(
                "too many topics ({MAX_INC_TOPICS}); unsubscribe from one first"
            ));
        }
        Arc::make_mut(&mut self.inc_topics).insert(topic);
        Ok(())
    }

    /// Stop listening on a NAP-INC topic. An unknown topic is ignored.
    pub fn unsubscribe_topic(&mut self, topic: &str) {
        Arc::make_mut(&mut self.inc_topics).remove(topic);
    }

    /// Whether this napplet is listening on `topic` **and may be delivered
    /// to**: established and still granted `inc`. A listener registered
    /// before the grant was switched off hears nothing.
    pub fn listens_on(&self, topic: &str) -> bool {
        self.may_service("inc") && self.inc_topics.contains(topic)
    }

    /// The NAP-INC topics this napplet subscribed to, sorted.
    pub fn inc_topics(&self) -> Vec<String> {
        self.inc_topics.iter().cloned().collect()
    }

    /// The `relay` `subId`s whose filters match `event`.
    ///
    /// Returns nothing unless the session is established and still granted
    /// `relay`: a subscription registered before a grant was revoked must stop
    /// delivering, and the check belongs here rather than at each caller, where
    /// forgetting it would leak events to a napplet that may no longer read.
    pub fn matching_subscriptions(&self, event: &Event) -> Vec<String> {
        self.matching_subscriptions_in("relay", event)
    }

    /// The `subId`s in `domain` whose filters match `event`, subject to the
    /// same grant check as [`Session::matching_subscriptions`] — for `domain`.
    pub fn matching_subscriptions_in(&self, domain: &str, event: &Event) -> Vec<String> {
        self.matching_subscription_keys_in(domain, event)
            .map(|(_, sub_id)| sub_id.clone())
            .collect()
    }

    /// Borrow matching registration keys so duplicate live deliveries need no
    /// owned ids or temporary lookup keys. Keep grant gating shared with the
    /// public, owned-id API.
    pub(crate) fn matching_subscription_keys_in<'a>(
        &'a self,
        domain: &'a str,
        event: &'a Event,
    ) -> impl Iterator<Item = &'a (String, String)> {
        let allowed = self.may_service(domain);
        self.subscriptions
            .iter()
            .take_while(move |_| allowed)
            .filter(move |((d, _), _)| d == domain)
            .filter(move |(_, filters)| {
                filters
                    .iter()
                    .any(|f| f.match_event(event, nostr::filter::MatchEventOptions::new()))
            })
            .map(|(key, _)| key)
    }

    /// Record the napplet's readiness signal.
    ///
    /// Returns `true` the first time, meaning `shell.init` should be sent.
    /// Every later call returns `false`: NAP-SHELL requires a duplicate
    /// `shell.ready` be idempotent — no second session, no overwrite of the
    /// first, no resent environment. That is what stops a napplet replaying the
    /// signal to escalate, re-key, or re-scope itself.
    pub fn on_ready(&mut self) -> bool {
        if self.established {
            return false;
        }
        self.established = true;
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn session(granted: &[&str]) -> Session {
        Session::new(
            NappletIdentity::new("chat", "aggregate-hex"),
            granted.to_vec(),
        )
    }

    #[test]
    fn closing_a_failed_generation_cancels_work_with_a_retained_snapshot() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let mut s = session(&["relay"]);
        s.subscribe("feed", vec![]).unwrap();
        let snapshot = s.clone();
        let scope = s.sub_work("relay", "feed");
        let stopped = Arc::new(AtomicUsize::new(0));
        let count = stopped.clone();
        scope.on_cancel(move || {
            count.fetch_add(1, Ordering::SeqCst);
        });
        let failed = s.subscription_handle("relay", "feed");

        failed.close();

        assert!(scope.is_cancelled(), "failed generation retained its work");
        assert!(snapshot.sub_work("relay", "feed").is_cancelled());
        assert_eq!(stopped.load(Ordering::SeqCst), 1);
        failed.close();
        assert_eq!(stopped.load(Ordering::SeqCst), 1);
        assert!(!s.work().is_cancelled(), "failure cancelled the session");
    }

    #[test]
    fn ending_generations_cancels_only_their_own_work_across_snapshots() {
        let mut s = session(&["relay", "outbox"]);
        s.subscribe("feed", vec![]).unwrap();
        s.subscribe_in("outbox", "feed", vec![]).unwrap();
        s.subscribe("other", vec![]).unwrap();
        let snapshot = s.clone();
        let old = s.sub_work("relay", "feed");
        let stale = s.subscription_handle("relay", "feed");
        let outbox = s.sub_work("outbox", "feed");
        let other = s.sub_work("relay", "other");

        s.subscribe("feed", vec![]).unwrap();
        assert!(
            old.is_cancelled(),
            "replacement retained the old generation"
        );
        let replacement_snapshot = s.clone();
        let replacement = s.sub_work("relay", "feed");
        stale.close();
        assert!(
            !replacement.is_cancelled(),
            "old failure stopped its replacement"
        );
        assert!(
            !outbox.is_cancelled(),
            "same id in another domain was stopped"
        );
        assert!(!other.is_cancelled());

        s.unsubscribe("feed");
        assert!(
            replacement.is_cancelled(),
            "unsubscribe retained snapshot work"
        );
        assert!(replacement_snapshot
            .sub_work("relay", "feed")
            .is_cancelled());
        assert!(!outbox.is_cancelled());
        assert!(!other.is_cancelled());
        s.end_subscriptions();
        assert!(outbox.is_cancelled() && other.is_cancelled());
        assert!(snapshot.sub_work("outbox", "feed").is_cancelled());
        assert!(!s.work().is_cancelled());
    }

    #[test]
    fn a_backlog_handle_does_not_keep_work_alive_after_session_drop() {
        let mut s = session(&["relay"]);
        s.subscribe("feed", vec![]).unwrap();
        let work = s.sub_work("relay", "feed");
        let handle = s.subscription_handle("relay", "feed");
        drop(s);
        assert!(work.is_cancelled());
        handle.close();
    }

    #[test]
    fn generation_cancellation_callbacks_run_outside_subscription_locks() {
        use std::sync::atomic::{AtomicBool, Ordering};
        for operation in ["failure", "replace", "unsubscribe", "end-all"] {
            let mut s = session(&["relay"]);
            s.subscribe("feed", vec![]).unwrap();
            let snapshot = s.clone();
            let handle = s.subscription_handle("relay", "feed");
            let generation = handle.generation.clone();
            let seen = s.seen.clone();
            let unlocked = Arc::new(AtomicBool::new(false));
            let flag = unlocked.clone();
            s.sub_work("relay", "feed").on_cancel(move || {
                flag.store(
                    generation.try_lock().is_ok() && seen.try_lock().is_ok(),
                    Ordering::SeqCst,
                );
            });
            match operation {
                "failure" => handle.close(),
                "replace" => s.subscribe("feed", vec![]).unwrap(),
                "unsubscribe" => s.unsubscribe("feed"),
                _ => s.end_subscriptions(),
            }
            assert!(
                unlocked.load(Ordering::SeqCst),
                "{operation} cancelled under subscription locks"
            );
            drop(snapshot);
        }
    }

    #[test]
    fn no_capability_is_serviceable_before_the_handshake() {
        let s = session(&["shell"]);
        assert!(!s.is_established());
        assert!(!s.may_service("shell"));
    }

    #[test]
    fn the_first_ready_establishes_the_session_and_asks_for_init() {
        let mut s = session(&[]);
        assert!(s.on_ready(), "the first ready must trigger shell.init");
        assert!(s.is_established());
        assert!(s.may_service("shell"));
    }

    /// A replayed `shell.ready` must not re-establish anything, or a napplet
    /// could use it to re-scope its own session.
    #[test]
    fn a_replayed_ready_changes_nothing_and_resends_nothing() {
        let mut s = session(&[]);
        assert!(s.on_ready());
        for _ in 0..5 {
            assert!(!s.on_ready(), "shell.init must be sent exactly once");
        }
        assert!(s.is_established());
    }

    /// `supports()` describes the runtime, not the permission. A domain this
    /// build does not implement is genuinely absent, grant or no grant —
    /// otherwise `supports()` promises something that cannot be delivered.
    #[test]
    fn an_unimplemented_domain_is_absent_even_when_granted() {
        let s = session(&["storage", "notify"]);
        assert!(!s.offers("storage"), "storage is not implemented yet");
        assert!(!s.offers("notify"));
        // Exactly what this build implements — no more, whatever was granted.
        let mut expected: Vec<String> = IMPLEMENTED_DOMAINS.iter().map(|d| d.to_string()).collect();
        expected.sort();
        assert_eq!(s.available_domains(), expected);
    }

    /// The model this whole module turns on: the API is available to every
    /// napplet, and the grant decides whether a *call* goes through.
    ///
    /// Hiding an implemented API from an ungranted napplet tells it the runtime
    /// cannot do the thing at all, and it takes its permanent fallback path
    /// rather than asking.
    #[test]
    fn an_implemented_domain_is_available_before_it_is_granted() {
        let mut s = Session::with_implemented(
            NappletIdentity::new("chat", "aggregate"),
            Vec::<String>::new(),
            ["shell", "relay"],
        );
        s.on_ready();

        // Present in the namespace and truthfully reported...
        assert!(s.offers("relay"));
        assert!(s.available_domains().contains(&"relay".to_string()));
        // ...but the call is refused, which is where the permission lives.
        assert!(!s.is_granted("relay"));
        assert!(!s.may_service("relay"));

        // Granted, the same API starts working — no reload, no re-injection.
        let mut granted = Session::with_implemented(
            NappletIdentity::new("chat", "aggregate"),
            ["relay"],
            ["shell", "relay"],
        );
        granted.on_ready();
        assert!(granted.may_service("relay"));
    }

    /// NAP-SHELL is mandatory, not a user decision — a napplet granted nothing
    /// still gets the handshake.
    #[test]
    fn shell_is_offered_without_a_grant() {
        let s = session(&[]);
        assert!(s.offers("shell"));
        assert!(s.is_granted("shell"));
        assert!(s.available_domains().contains(&"shell".to_string()));
    }

    #[test]
    fn a_domain_this_build_does_not_implement_is_never_offered() {
        let s = session(&[]);
        assert!(!s.offers("storage"));
        assert!(!s.offers("nonsense"));
        assert!(!s.offers(""));
    }

    /// Identity comes from the verified bytes and nothing else touches it.
    #[test]
    fn the_handshake_does_not_change_identity() {
        let mut s = session(&[]);
        let before = s.identity().clone();
        s.on_ready();
        assert_eq!(s.identity(), &before);
    }

    /// Background work is tied to what started it: closing a subscription,
    /// or replacing it, stops its work; the session's own scope lives as
    /// long as any copy of the session and stops when the last goes.
    #[test]
    fn work_scopes_end_with_their_subscription_and_their_session() {
        let mut s = Session::new(NappletIdentity::new("chat", "aggregate"), ["relay"]);
        s.subscribe("sub-1", Vec::new()).unwrap();
        let replaced = s.sub_work("relay", "sub-1");
        let session = s.work();
        assert!(replaced.id().is_some() && replaced.id() == session.id());

        s.subscribe("sub-1", Vec::new()).unwrap();
        assert!(replaced.is_cancelled(), "replacing kept the old pull");
        let sub = s.sub_work("relay", "sub-1");
        s.unsubscribe("sub-1");
        assert!(sub.is_cancelled(), "closing kept the pull");
        assert!(!session.is_cancelled());

        let fired = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = fired.clone();
        session.on_cancel(move || flag.store(true, std::sync::atomic::Ordering::SeqCst));
        let snapshot = s.clone();
        drop(s);
        assert!(
            !session.is_cancelled(),
            "a snapshot still holds the session"
        );
        drop(snapshot);
        assert!(session.is_cancelled());
        assert!(fired.load(std::sync::atomic::Ordering::SeqCst));
    }

    #[tokio::test]
    async fn closing_a_subscription_wakes_every_waiter() {
        let mut s = session(&[]);
        s.subscribe_in("neighbor", "s", vec![]).unwrap();
        let handle = s.subscription_handle("neighbor", "s");
        let waiters: Vec<_> = (0..2).map(|_| tokio::spawn(handle.closed())).collect();
        tokio::task::yield_now().await;
        s.unsubscribe_in("neighbor", "s");
        for waiter in waiters {
            tokio::time::timeout(std::time::Duration::from_secs(1), waiter)
                .await
                .expect("every waiter wakes")
                .unwrap();
        }
    }

    #[tokio::test]
    async fn waiting_after_the_close_ends_at_once() {
        let mut s = session(&[]);
        s.subscribe_in("neighbor", "s", vec![]).unwrap();
        let handle = s.subscription_handle("neighbor", "s");
        s.unsubscribe_in("neighbor", "s");
        let not_live = s.subscription_handle("neighbor", "gone");
        for wait in [handle.closed(), not_live.closed()] {
            tokio::time::timeout(std::time::Duration::from_secs(1), wait)
                .await
                .expect("already over");
        }
    }

    #[tokio::test]
    async fn replacing_or_ending_a_subscription_wakes_every_waiter() {
        let mut s = session(&[]);
        for end in [
            |s: &mut Session| s.subscribe_in("neighbor", "s", vec![]).unwrap(),
            |s: &mut Session| s.end_subscriptions(),
        ] {
            s.subscribe_in("neighbor", "s", vec![]).unwrap();
            let handle = s.subscription_handle("neighbor", "s");
            let waiters: Vec<_> = (0..3).map(|_| tokio::spawn(handle.closed())).collect();
            tokio::task::yield_now().await;
            end(&mut s);
            for waiter in waiters {
                tokio::time::timeout(std::time::Duration::from_secs(1), waiter)
                    .await
                    .expect("every waiter wakes")
                    .unwrap();
            }
        }
    }
}
