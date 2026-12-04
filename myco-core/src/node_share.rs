//! **Other FIPS apps on Myco's node**, with no VPN: Myco as the owner of a
//! [`fips_host::share::Hub`].
//!
//! Another app (fips2go, say) binds Myco's `org.fips.NODE` service
//! (`android/.../fipsnode/FipsNodeService.kt`) instead of starting a node of
//! its own. The service hands it a packet pipe and its ports from here, and
//! passes its requests (resolve, listen, status) through as JSON. The client
//! runs its own `fips_host::netstack` on the pipe.
//!
//! Off unless the user turns on "Let other FIPS apps use this node": the
//! service component is disabled until then, and [`set_enabled`] lets every
//! client go when it is turned off. Clients are keyed by Android uid, one
//! attachment each; attaching again replaces the old one.

use std::collections::HashMap;
use std::os::fd::OwnedFd;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};

use fips_host::control::StatusCache;
use fips_host::share::{ClientHandle, Hub, ShareConfig};

/// Ports Myco serves or binds itself, never handed to a client: the link
/// service (4873) and its neighbours, kept as a block for Myco's own use.
const RESERVED: std::ops::RangeInclusive<u16> = 4870..=4879;

static HUB: OnceLock<(Hub, tokio::runtime::Handle)> = OnceLock::new();
static CLIENTS: Mutex<Option<HashMap<u32, ClientHandle>>> = Mutex::new(None);
static ENABLED: AtomicBool = AtomicBool::new(false);

/// Start the hub on Myco's mesh stack, once per process, and put it into the
/// TUN bridge's order: after Myco's own stack, before the system TUN. Needs
/// [`crate::mesh_net::init`] first; does nothing without it.
pub(crate) fn init(handle: &tokio::runtime::Handle, status: StatusCache) {
    if HUB.get().is_some() {
        return;
    }
    let Some((stack, me)) = crate::mesh_net::mesh() else {
        return;
    };
    let hub = Hub::new(
        me,
        ShareConfig {
            reserved: RESERVED.collect(),
            ..ShareConfig::default()
        },
        Box::new(|packet| {
            crate::tun_bridge::bridge().to_mesh(packet);
        }),
    );
    hub.set_owner_stack(stack);
    hub.set_status(status);
    if HUB.set((hub.clone(), handle.clone())).is_ok() {
        crate::tun_bridge::bridge().set_share(hub);
    }
}

/// Turn sharing on or off. Off lets every client go at once.
pub(crate) fn set_enabled(enabled: bool) {
    ENABLED.store(enabled, Ordering::SeqCst);
    if !enabled {
        let gone = CLIENTS.lock().unwrap().take();
        for (_, client) in gone.into_iter().flatten() {
            client.disconnect();
        }
    }
}

/// Attach the app with `uid`: its grant as JSON and its end of the pipe.
pub(crate) fn attach(uid: u32) -> Result<(String, OwnedFd), String> {
    if !ENABLED.load(Ordering::SeqCst) {
        return Err("sharing this node is turned off".into());
    }
    let (hub, _) = HUB.get().ok_or("the mesh node has not started")?;
    let attached = hub.attach().map_err(|e| e.to_string())?;
    let old = CLIENTS
        .lock()
        .unwrap()
        .get_or_insert_with(HashMap::new)
        .insert(uid, attached.handle);
    if let Some(old) = old {
        old.disconnect();
    }
    tracing::info!(uid, "a FIPS app attached to the node");
    Ok((attached.grant.to_json(), attached.fd))
}

/// Answer the `uid` app's request (a `fips_host::share::Request` as JSON),
/// as a `Response` in JSON. Blocks the calling (Binder) thread on the
/// runtime; a resolve takes at most the responder's timeout.
pub(crate) fn request(uid: u32, json: &str) -> String {
    let client = CLIENTS
        .lock()
        .unwrap()
        .as_ref()
        .and_then(|c| c.get(&uid).cloned());
    match (client, HUB.get()) {
        (Some(client), Some((_, rt))) => rt.block_on(client.handle_json(json)),
        _ => serde_json::json!({"error": "not_connected", "message": "attach first"}).to_string(),
    }
}

/// Let the `uid` app go, and free its ports.
pub(crate) fn detach(uid: u32) {
    let client = CLIENTS
        .lock()
        .unwrap()
        .as_mut()
        .and_then(|c| c.remove(&uid));
    if let Some(client) = client {
        client.disconnect();
        tracing::info!(uid, "a FIPS app detached from the node");
    }
}
