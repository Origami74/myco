//! `soy-rtc/1`: the other signaling format in use, spoken by napplet.soy and
//! kernl (and paja's "multiplayer" profile). Myco speaks it next to the
//! NIP-100 shape, so a napplet in Myco meets people on those shells too.
//!
//! The wire, as kernl implements it (`kernlize/web`,
//! `packages/modules/src/multiplayer/direct-signaling.ts`):
//!
//! - Kind 25050, tagged `d` = the session's [`wire`] and `expiration` = now +
//!   60 s; addressed signals also carry `p`.
//! - Content is JSON `{v: "soy-rtc/1", wire, nonce, type, to?, sdp?,
//!   realtime?}`. `nonce` names one run of a session; a new nonce from a
//!   known key is that peer reloading.
//! - `hello` is plaintext and unaddressed: "I'm in this room". A peer that
//!   hears a new one says hello back once.
//! - `offer` and `answer` are NIP-44 to the one peer, addressed to its nonce
//!   (`to`). The lower key offers, again until answered.
//! - Only reliable, ordered delivery: the data channel is labelled with the
//!   channel name, has no protocol, and carries JSON text. A `realtime`
//!   block, if any, must say so.
//!
//! Which peer speaks which format is learned from what it sends: one heard
//! saying `hello` (and no Myco `connect`) is answered in this format.

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use myco_napplet_runtime::nap::webrtc::{OpenSpec, Scope};

/// The format's name, in every signal.
pub(super) const PROFILE: &str = "soy-rtc/1";
/// How long a signal lives, and how old one may be to count.
pub(super) const SIGNAL_LIFETIME_S: u64 = 60;
/// The channel name such a shell uses when the napplet names none.
const DEFAULT_CHANNEL: &str = "napplet";
/// Longest nonce taken from a peer.
const MAX_NONCE: usize = 64;
/// Longest SDP taken from a peer.
pub(super) const MAX_SDP: usize = 32_000;
/// Prefix of the signal id Myco keeps for a `soy-rtc/1` connection; the rest
/// is the peer's nonce. One id per exchange, like the NIP-100 `signalId`.
pub(super) const SIGNAL_ID_PREFIX: &str = "soy:";

/// One signal's content.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct Body {
    pub v: String,
    pub wire: String,
    pub nonce: String,
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sdp: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub realtime: Option<serde_json::Value>,
}

impl Body {
    /// Whether this is a signal of `wire`'s session, well formed.
    pub fn shaped(&self, wire: &str) -> bool {
        self.v == PROFILE
            && self.wire == wire
            && !self.nonce.is_empty()
            && self.nonce.len() <= MAX_NONCE
    }

    /// Whether the peer asks for reliable, ordered delivery: the only kind
    /// this format carries. No `realtime` block means just that.
    pub fn reliable(&self) -> bool {
        match &self.realtime {
            None => true,
            Some(rt) => {
                rt.get("profile").and_then(|p| p.as_str()) == Some("soy-rtc/realtime-1")
                    && rt.get("ordered").and_then(|o| o.as_bool()) == Some(true)
                    && rt.get("maxRetransmits").is_some_and(|m| m.is_null())
            }
        }
    }
}

/// The napplet's stable address as these shells name it:
/// `<author>:<kind>:<d>` (kernl's `directNamespace`; napplet.soy's identity
/// without the artifact hash). `None` without a known author.
pub(super) fn namespace(spec: &OpenSpec) -> Option<String> {
    let napplet = &spec.napplet;
    if napplet.author.is_empty() {
        return None;
    }
    // A named napplet is kind 35129; a root napplet (no `d`) is 15129.
    let kind = if napplet.d_tag.is_empty() {
        15129
    } else {
        35129
    };
    Some(format!("{}:{}:{}", napplet.author, kind, napplet.d_tag))
}

/// The channel label a `soy-rtc/1` peer opens: the napplet's, or this
/// format's default when it named none (Myco's own default is `default`).
pub(super) fn channel(spec: &OpenSpec) -> String {
    if spec.channel == "default" {
        DEFAULT_CHANNEL.to_string()
    } else {
        spec.channel.clone()
    }
}

/// Whether a session can be carried in this format at all: over relays,
/// reliable and ordered.
pub(super) fn carries(spec: &OpenSpec) -> bool {
    spec.ordered && spec.max_retransmits.is_none()
}

/// The session's address: SHA-256 of JSON `["soy-rtc/1", namespace, where,
/// channel, protocol]`, where `where` is `["room", room]` or
/// `["direct", <the two keys, sorted>]`. Every shell computes the same one
/// for the same napplet, room and channel, so they meet.
pub(super) fn wire(
    namespace: &str,
    me: &str,
    scope: &Scope,
    channel: &str,
    protocol: Option<&str>,
) -> String {
    let place = match scope {
        Scope::Room { room, .. } => serde_json::json!(["room", room]),
        Scope::Direct { pubkey } => {
            let mut keys = [me.to_string(), pubkey.clone()];
            keys.sort();
            serde_json::json!(["direct", keys[0], keys[1]])
        }
    };
    let identity = serde_json::json!([PROFILE, namespace, place, channel, protocol.unwrap_or("")]);
    hex::encode(Sha256::digest(identity.to_string().as_bytes()))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The same address kernl computes (`wireOf`), checked against its
    /// algorithm run in Node: `JSON.stringify(["soy-rtc/1", ns, ["room",
    /// "r1"], "game", "g/1"])`, SHA-256, hex.
    #[test]
    fn wire_matches_kernl() {
        let ns = "bbb5dda0e15567979f0543407bdc2033d6f0bbb30f72512a981cfdb2f09e2747:35129:doodleduo";
        let scope = Scope::Room {
            room: "r1".into(),
            peers: None,
        };
        assert_eq!(
            wire(ns, "aa", &scope, "game", Some("g/1")),
            "c55fd1a9648de7459d4a936d47843df50d7241d7999c46da912265c5b7adbc72"
        );
        let direct = Scope::Direct {
            pubkey: "bb".into(),
        };
        assert_eq!(
            wire(ns, "cc", &direct, "napplet", None),
            "24049c51e67cfeced2814ee3cd76b0c10bd0348a1917f82c8099a3e82253ca06"
        );
    }

    #[test]
    fn realtime_must_be_reliable_and_ordered() {
        let mut body = Body {
            v: PROFILE.into(),
            wire: "w".into(),
            nonce: "n".into(),
            kind: "hello".into(),
            to: None,
            sdp: None,
            realtime: None,
        };
        assert!(body.reliable());
        body.realtime = Some(
            serde_json::json!({"profile": "soy-rtc/realtime-1", "bytes": true, "ordered": true, "maxRetransmits": null, "maxPayloadBytes": 16384}),
        );
        assert!(body.reliable());
        body.realtime = Some(
            serde_json::json!({"profile": "soy-rtc/realtime-1", "ordered": false, "maxRetransmits": 0}),
        );
        assert!(!body.reliable());
        assert!(body.shaped("w"));
        assert!(!body.shaped("other"));
    }
}
