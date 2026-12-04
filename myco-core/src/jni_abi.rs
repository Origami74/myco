//! Android JNI surface — `Java_app_myco_core_NativeCore_*`.
//!
//! Modeled on nostr-vpn's `c_abi.rs` Android path: an opaque `jlong` wraps a
//! `Box<AppHandle>`; Kotlin calls `dispatch(actionJson) -> stateJson`. Only
//! compiled when targeting Android (host builds drive `AppRuntime` directly).
//!
//! NOTE: this module is not compiled on the host toolchain, so it is verified by
//! the Android (cargo-ndk) build, not by host `cargo test`.

use std::sync::Mutex;

use jni::objects::{JClass, JObject, JString};
use jni::sys::{jboolean, jbyteArray, jlong, jobjectArray, jstring};
use jni::JNIEnv;

use crate::runtime::AppRuntime;

/// What the opaque handle points at.
struct AppHandle {
    rt: Mutex<AppRuntime>,
}

fn jstr(env: &mut JNIEnv, s: String) -> jstring {
    env.new_string(s)
        .map(|o| o.into_raw())
        .unwrap_or(std::ptr::null_mut())
}

/// A Java `String[]`, one element per string; null if the JVM refused.
fn jstr_array(env: &mut JNIEnv, items: Vec<String>) -> jobjectArray {
    let Ok(array) = env.new_object_array(items.len() as i32, "java/lang/String", JObject::null())
    else {
        return std::ptr::null_mut();
    };
    for (i, item) in items.into_iter().enumerate() {
        let Ok(s) = env.new_string(item) else {
            return std::ptr::null_mut();
        };
        if env.set_object_array_element(&array, i as i32, &s).is_err() {
            return std::ptr::null_mut();
        }
        // Local references are few per frame; free each as we go so a burst
        // of hundreds does not exhaust the local reference table.
        let _ = env.delete_local_ref(s);
    }
    array.into_raw()
}

fn get_string(env: &mut JNIEnv, s: &JString) -> String {
    env.get_string(s).map(|js| js.into()).unwrap_or_default()
}

/// SAFETY: `handle` must be a pointer returned by `appNew` and not yet freed.
unsafe fn handle_ref<'a>(handle: jlong) -> Option<&'a AppHandle> {
    if handle == 0 {
        None
    } else {
        Some(&*(handle as *const AppHandle))
    }
}

fn locked_state<F: FnOnce(&mut AppRuntime) -> String>(handle: jlong, f: F) -> String {
    match unsafe { handle_ref(handle) } {
        Some(h) => {
            let mut guard = h.rt.lock().unwrap_or_else(|p| p.into_inner());
            f(&mut guard)
        }
        None => r#"{"error":"null native handle"}"#.to_string(),
    }
}

#[no_mangle]
pub extern "system" fn Java_app_myco_core_NativeCore_initializeAndroidContext(
    env: JNIEnv,
    _class: JClass,
    _context: JObject,
) {
    // Capture the JavaVM so the BLE byte-bridge can attach tokio worker threads
    // before issuing control upcalls into the Kotlin radio.
    crate::ble_bridge_jni::capture_java_vm(&env);
}

#[no_mangle]
pub extern "system" fn Java_app_myco_core_NativeCore_appNew(
    mut env: JNIEnv,
    _class: JClass,
    data_dir: JString,
    app_version: JString,
) -> jlong {
    init_android_logging();
    let data_dir = get_string(&mut env, &data_dir);
    let app_version = get_string(&mut env, &app_version);
    let rt = AppRuntime::new(&data_dir, &app_version);
    Box::into_raw(Box::new(AppHandle { rt: Mutex::new(rt) })) as jlong
}

/// Android system property holding an `EnvFilter` directive string that
/// overrides [`DEFAULT_LOG_FILTER`], e.g. `debug` or
/// `info,fips=debug,myco_core::neighbor=debug`. Read once, when the native
/// core is created, so a change takes effect on the next app start.
const LOG_FILTER_PROPERTY: &std::ffi::CStr = c"debug.myco.log";

/// Default log filter. fips alone has hundreds of per-packet / per-peer
/// `debug!` sites; formatting and writing them to logd costs real CPU on weak
/// devices and battery on phones, so DEBUG is opt-in via [`LOG_FILTER_PROPERTY`].
const DEFAULT_LOG_FILTER: &str = "info";

/// Read an Android system property; `None` when unset or empty.
fn system_property(name: &std::ffi::CStr) -> Option<String> {
    // PROP_VALUE_MAX (92) bytes, including the NUL terminator.
    let mut buf = [0 as libc::c_char; 92];
    // SAFETY: `name` is NUL-terminated and `buf` is PROP_VALUE_MAX bytes, the
    // most `__system_property_get` ever writes.
    let len = unsafe { libc::__system_property_get(name.as_ptr(), buf.as_mut_ptr()) };
    if len <= 0 {
        return None;
    }
    // SAFETY: on success the value in `buf` is NUL-terminated.
    let value = unsafe { std::ffi::CStr::from_ptr(buf.as_ptr()) };
    let value = value.to_string_lossy().trim().to_owned();
    (!value.is_empty()).then_some(value)
}

/// Route `tracing` (myco-core + fips) to Android logcat under the tag `myco`, so
/// the sync engine / FSP / BLE internals are visible (`adb logcat -s myco`).
/// Idempotent. Level INFO unless the `debug.myco.log` system property supplies
/// an `EnvFilter` directive (`adb shell setprop debug.myco.log debug`).
fn init_android_logging() {
    use std::sync::Once;
    static INIT: Once = Once::new();
    INIT.call_once(|| {
        use tracing_subscriber::layer::SubscriberExt;
        use tracing_subscriber::util::SubscriberInitExt;
        use tracing_subscriber::EnvFilter;
        let requested = system_property(LOG_FILTER_PROPERTY);
        let (filter, directive, bad) = match requested {
            Some(d) => match EnvFilter::try_new(&d) {
                Ok(f) => (f, d, None),
                Err(e) => (
                    EnvFilter::new(DEFAULT_LOG_FILTER),
                    DEFAULT_LOG_FILTER.to_owned(),
                    Some((d, e)),
                ),
            },
            None => (
                EnvFilter::new(DEFAULT_LOG_FILTER),
                DEFAULT_LOG_FILTER.to_owned(),
                None,
            ),
        };
        let writer = paranoid_android::AndroidLogMakeWriter::new("myco".to_owned());
        let _ = tracing_subscriber::registry()
            .with(
                tracing_subscriber::fmt::layer()
                    .with_ansi(false)
                    .with_writer(writer),
            )
            .with(filter)
            .try_init();
        if let Some((d, e)) = bad {
            tracing::warn!("ignoring invalid debug.myco.log filter {d:?}: {e}");
        }
        tracing::info!("myco-core logcat bridge active (tag=myco, filter={directive})");
    });
}

#[no_mangle]
pub extern "system" fn Java_app_myco_core_NativeCore_appFree(
    _env: JNIEnv,
    _class: JClass,
    handle: jlong,
) {
    if handle != 0 {
        // SAFETY: reclaims the Box allocated in `appNew`; Kotlin guards against
        // double-free by zeroing its stored handle.
        unsafe { drop(Box::from_raw(handle as *mut AppHandle)) };
    }
}

#[no_mangle]
pub extern "system" fn Java_app_myco_core_NativeCore_stateJson(
    mut env: JNIEnv,
    _class: JClass,
    handle: jlong,
) -> jstring {
    let json = locked_state(handle, |rt| rt.state_json());
    jstr(&mut env, json)
}

#[no_mangle]
pub extern "system" fn Java_app_myco_core_NativeCore_refreshJson(
    mut env: JNIEnv,
    _class: JClass,
    handle: jlong,
) -> jstring {
    let json = locked_state(handle, |rt| rt.dispatch_json(r#"{"type":"tick"}"#));
    jstr(&mut env, json)
}

#[no_mangle]
pub extern "system" fn Java_app_myco_core_NativeCore_dispatchJson(
    mut env: JNIEnv,
    _class: JClass,
    handle: jlong,
    action_json: JString,
) -> jstring {
    let action = get_string(&mut env, &action_json);
    let json = locked_state(handle, |rt| rt.dispatch_json(&action));
    jstr(&mut env, json)
}

/// Serve one nsite request for the in-app WebView's `shouldInterceptRequest`.
///
/// Returns a framed byte array `[u32 BE header-len][header JSON][body]` (see
/// `content::frame_response`). This is the **TUN-independent** in-app serve path:
/// the WebView loads `http://<host>.nsite/…`, its interceptor calls here, and the
/// gateway serves direct from the in-process relay + Blossom. The runtime mutex is
/// only held long enough to clone out an `Arc<Content>` + Tokio handle, so
/// concurrent subresource requests don't serialize on it.
#[no_mangle]
pub extern "system" fn Java_app_myco_core_NativeCore_gatewayGet(
    mut env: JNIEnv,
    _class: JClass,
    handle: jlong,
    host: JString,
    path: JString,
    range: JString,
    allow_sync: jboolean,
) -> jbyteArray {
    let host = get_string(&mut env, &host);
    let path = get_string(&mut env, &path);
    let range = get_string(&mut env, &range);
    let range_opt = (!range.is_empty()).then_some(range.as_str());

    let ctx = match unsafe { handle_ref(handle) } {
        Some(h) => {
            let guard = h.rt.lock().unwrap_or_else(|p| p.into_inner());
            guard.gateway_context()
        }
        None => None,
    };

    // `allow_sync == 0` is a passive probe (a favicon behind a grid tile):
    // serve what is local, never start a sync. Otherwise a grid of tiles pulls
    // and pins every site merely rendered on screen.
    let framed = match ctx {
        Some((content, rt_handle)) => {
            if allow_sync == 0 {
                rt_handle.block_on(content.gateway_get_framed_no_sync(&host, &path, range_opt))
            } else {
                rt_handle.block_on(content.gateway_get_framed(&host, &path, range_opt))
            }
        }
        None => Vec::new(),
    };

    env.byte_array_from_slice(&framed)
        .map(|a| a.into_raw())
        .unwrap_or(std::ptr::null_mut())
}

// --- account ------------------------------------------------------------
//
// Out of the reducer on purpose: the secret must not ride in every state
// snapshot, and the avatar is bytes, not JSON.

/// The logged-in `nsec1…`, for the Account page's reveal (after its warning).
/// Empty while logged out.
#[no_mangle]
pub extern "system" fn Java_app_myco_core_NativeCore_accountRevealNsec(
    mut env: JNIEnv,
    _class: JClass,
    handle: jlong,
) -> jstring {
    let nsec = match unsafe { handle_ref(handle) } {
        Some(h) => {
            let guard = h.rt.lock().unwrap_or_else(|p| p.into_inner());
            guard.reveal_nsec().unwrap_or_default()
        }
        None => String::new(),
    };
    jstr(&mut env, nsec)
}

/// The nearby secret to advertise (8 hex chars), or empty while Nearby is
/// off. Outside the reducer so the 2 s beacon poll builds no state.
#[no_mangle]
pub extern "system" fn Java_app_myco_core_NativeCore_nearbySecret(
    mut env: JNIEnv,
    _class: JClass,
    handle: jlong,
) -> jstring {
    let secret = match unsafe { handle_ref(handle) } {
        Some(h) => {
            let guard = h.rt.lock().unwrap_or_else(|p| p.into_inner());
            guard.nearby_secret()
        }
        None => String::new(),
    };
    jstr(&mut env, secret)
}

/// The account's avatar bytes; empty while there is none. Re-fetch when
/// `account.avatarRev` changes.
#[no_mangle]
pub extern "system" fn Java_app_myco_core_NativeCore_accountAvatar(
    env: JNIEnv,
    _class: JClass,
    handle: jlong,
) -> jbyteArray {
    let bytes = match unsafe { handle_ref(handle) } {
        Some(h) => {
            let guard = h.rt.lock().unwrap_or_else(|p| p.into_inner());
            guard.account_avatar()
        }
        None => None,
    };
    env.byte_array_from_slice(bytes.as_deref().map(|b| b.as_slice()).unwrap_or(&[]))
        .map(|a| a.into_raw())
        .unwrap_or(std::ptr::null_mut())
}

/// An installed napplet's icon bytes, or `null` for generic artwork: no icon
/// on the served manifest, not downloaded, or not the bytes it signed. Read
/// from this phone's store only — never a fetch. The caller still decodes
/// them as the declared image type before showing anything (NIP-5D §Icon).
/// Background thread only.
#[no_mangle]
pub extern "system" fn Java_app_myco_core_NativeCore_nappletIcon(
    mut env: JNIEnv,
    _class: JClass,
    handle: jlong,
    pointer: JString,
) -> jbyteArray {
    let pointer = get_string(&mut env, &pointer);
    let ctx = match unsafe { handle_ref(handle) } {
        Some(h) => {
            let guard = h.rt.lock().unwrap_or_else(|p| p.into_inner());
            guard.gateway_context()
        }
        None => None,
    };
    let icon = match (ctx, crate::napplet::NappletAddr::parse(&pointer)) {
        (Some((content, rt_handle)), Ok(addr)) => {
            rt_handle.block_on(content.napplet_icon(&addr.author, addr.d_tag.as_deref()))
        }
        _ => None,
    };
    match icon.and_then(|(bytes, _mime)| env.byte_array_from_slice(&bytes).ok()) {
        Some(array) => array.into_raw(),
        None => std::ptr::null_mut(),
    }
}

/// A napplet icon by hash for an install sheet: the review's `icon`, read
/// from this phone's stores and checked against `sha256` and `mime`. `null`
/// for generic artwork. Background thread only.
#[no_mangle]
pub extern "system" fn Java_app_myco_core_NativeCore_iconBlob(
    mut env: JNIEnv,
    _class: JClass,
    handle: jlong,
    sha256: JString,
    mime: JString,
) -> jbyteArray {
    let sha256 = get_string(&mut env, &sha256);
    let mime = get_string(&mut env, &mime);
    let ctx = match unsafe { handle_ref(handle) } {
        Some(h) => {
            let guard = h.rt.lock().unwrap_or_else(|p| p.into_inner());
            guard.gateway_context()
        }
        None => None,
    };
    let bytes = match ctx {
        Some((content, rt_handle)) => rt_handle.block_on(content.icon_blob(&sha256, &mime)),
        None => None,
    };
    match bytes.and_then(|b| env.byte_array_from_slice(&b).ok()) {
        Some(array) => array.into_raw(),
        None => std::ptr::null_mut(),
    }
}

// --- external signer (NIP-55) ------------------------------------------------
//
// Kotlin long-polls the queue, carries each request to the signer app, and
// answers. The lock is held only to clone the queue out.

/// The next signer request as JSON (`{id, type, payload, currentUser,
/// package}`), waiting up to `timeoutMs`; `""` when the wait expired.
/// **Blocks** — call from a background thread.
#[no_mangle]
pub extern "system" fn Java_app_myco_core_NativeCore_signerNextRequest(
    mut env: JNIEnv,
    _class: JClass,
    handle: jlong,
    timeout_ms: jlong,
) -> jstring {
    let ctx = match unsafe { handle_ref(handle) } {
        Some(h) => {
            let guard = h.rt.lock().unwrap_or_else(|p| p.into_inner());
            guard.signer_context()
        }
        None => None,
    };
    let timeout = std::time::Duration::from_millis(timeout_ms.max(0) as u64);
    let json = match ctx {
        Some((bridge, rt)) => rt
            .block_on(bridge.next_request(timeout))
            .and_then(|req| serde_json::to_string(&req).ok())
            .unwrap_or_default(),
        // No account (the core failed to start): wait out the poll anyway,
        // or the caller's loop spins.
        None => {
            std::thread::sleep(timeout);
            String::new()
        }
    };
    jstr(&mut env, json)
}

/// Answer signer request `id`: `result` (the signed event JSON, or the
/// signer's result) when `error` is empty, else the error.
#[no_mangle]
pub extern "system" fn Java_app_myco_core_NativeCore_signerRespond(
    mut env: JNIEnv,
    _class: JClass,
    handle: jlong,
    id: JString,
    result: JString,
    error: JString,
) {
    let id = get_string(&mut env, &id);
    let result = get_string(&mut env, &result);
    let error = get_string(&mut env, &error);
    let ctx = match unsafe { handle_ref(handle) } {
        Some(h) => {
            let guard = h.rt.lock().unwrap_or_else(|p| p.into_inner());
            guard.signer_context()
        }
        None => None,
    };
    if let Some((bridge, _)) = ctx {
        bridge.respond(
            &id,
            if error.is_empty() {
                Ok(result)
            } else {
                Err(error)
            },
        );
    }
}

// --- napplets ------------------------------------------------------------
//
// Every call mirrors `gatewayGet`'s shape: the lock is held only long enough
// to clone out the host and a Tokio handle (or, for `nappletOpen`, the
// prepared request), so a slow resolve does not block the rest of the FFI.
//
// The shell page is static, so it needs no handle at all.

/// The napplet shell page — trusted HTML compiled into the runtime.
#[no_mangle]
pub extern "system" fn Java_app_myco_core_NativeCore_nappletShellPage(
    mut env: JNIEnv,
    _class: JClass,
) -> jstring {
    jstr(&mut env, myco_napplet_runtime::shell_page().to_string())
}

/// The name the capability channel must be injected under, so Kotlin and the
/// shell page cannot disagree about it.
#[no_mangle]
pub extern "system" fn Java_app_myco_core_NativeCore_nappletRuntimeObject(
    mut env: JNIEnv,
    _class: JClass,
) -> jstring {
    jstr(&mut env, myco_napplet_runtime::RUNTIME_OBJECT.to_string())
}

/// Resolve a napplet and open a session for one window.
///
/// Returns `{"ok":true,"sessionId":…,"shellHost":…,"title":…,"updateReview":…}`
/// (`updateReview` a `NappletReview`, or `null` unless the served version
/// declares more than was reviewed), or `{"ok":false,"error":…}`. A
/// verification failure lands in `error` and opens
/// no session — there is no partial success to render.
///
/// Takes no grant list. Grants are read from the Library on the Rust side,
/// because the caller is an Activity and an Activity can be started by an
/// intent — accepting them here would let an inbound intent hand a napplet
/// capabilities nobody approved.
///
/// `token` is a NAP-INTENT delivery (`""` for none): once the session is
/// open it is bound to it, and the payload another napplet sent is handed
/// over when this one listens. A token grants nothing — it names a pending
/// delivery, is refused for any napplet but the one it was resolved to, and
/// an open that fails answers the caller with "invoke failed".
#[no_mangle]
pub extern "system" fn Java_app_myco_core_NativeCore_nappletOpen(
    mut env: JNIEnv,
    _class: JClass,
    handle: jlong,
    pointer: JString,
    token: JString,
) -> jstring {
    let pointer = get_string(&mut env, &pointer);
    let token = get_string(&mut env, &token);
    let fail_intent = |why: &str| {
        if token.is_empty() {
            return;
        }
        if let Some(h) = unsafe { handle_ref(handle) } {
            let mut guard = h.rt.lock().unwrap_or_else(|p| p.into_inner());
            if let Some((host, _)) = guard.napplet_context() {
                host.fail_intent(&token, why);
            }
        }
    };

    // The lock is held only to gather the handles; the resolve — a relay read
    // and a blob read, a network round trip with a custom relay configured —
    // runs with it released, so a slow open never queues the reducer.
    let prepared = match unsafe { handle_ref(handle) } {
        Some(h) => {
            let mut guard = h.rt.lock().unwrap_or_else(|p| p.into_inner());
            Some(guard.prepare_open_napplet(&pointer))
        }
        None => None,
    };

    let invoke_failed = myco_napplet_runtime::nap::intent::INVOKE_FAILED;
    let result = match prepared {
        None => serde_json::json!({"ok": false, "error": "native core is closed"}),
        Some(Err(e)) => {
            fail_intent(invoke_failed);
            serde_json::json!({"ok": false, "error": e.to_string()})
        }
        Some(Ok(request)) => {
            let (host, rt) = request.intent_context();
            match request.run() {
                Ok((opened, widened, update_review)) => {
                    if !token.is_empty() {
                        rt.block_on(host.bind_intent(&opened.session_id, &token));
                    }
                    if widened {
                        if let Some(h) = unsafe { handle_ref(handle) } {
                            let mut guard = h.rt.lock().unwrap_or_else(|p| p.into_inner());
                            guard.note_library_changed();
                        }
                    }
                    // The served version declares more than was reviewed: the
                    // window draws this review over the napplet it just opened.
                    serde_json::json!({
                        "ok": true,
                        "sessionId": opened.session_id,
                        "shellHost": opened.shell_host,
                        "title": opened.title,
                        "updateReview": update_review,
                    })
                }
                Err(e) => {
                    if !token.is_empty() {
                        host.fail_intent(&token, invoke_failed);
                    }
                    serde_json::json!({"ok": false, "error": e.to_string()})
                }
            }
        }
    };

    jstr(&mut env, result.to_string())
}

/// Bind a NAP-INTENT delivery `token` to a window already open — the
/// handler's window brought forward (`onNewIntent`) rather than created.
/// Returns whether it was bound; see `NappletHost::bind_intent` for the
/// refusals. Blocks briefly (a session lock); call it off the main thread.
#[no_mangle]
pub extern "system" fn Java_app_myco_core_NativeCore_nappletBindIntent(
    mut env: JNIEnv,
    _class: JClass,
    handle: jlong,
    session_id: JString,
    token: JString,
) -> jboolean {
    let session_id = get_string(&mut env, &session_id);
    let token = get_string(&mut env, &token);
    let ctx = match unsafe { handle_ref(handle) } {
        Some(h) => {
            let mut guard = h.rt.lock().unwrap_or_else(|p| p.into_inner());
            guard.napplet_context()
        }
        None => None,
    };
    let bound = match ctx {
        Some((host, rt_handle)) => rt_handle.block_on(host.bind_intent(&session_id, &token)),
        None => false,
    };
    bound as jboolean
}

/// Open a `napplet.link` from outside the app — `https://napplet.link/…` or
/// `napplet:<archetype>/<intent>?…` by VIEW intent. Returns one command as
/// JSON: `open-napplet`, `open-nsite`, `choose-intent-handler` (show the
/// chooser, then call again with the picked key as `pick`; `""` for none), or
/// `link-refused` with `error`, `archetype` and `webUrl`. See
/// `NappletHost::open_link`.
/// Blocks on a catalog read; call it off the main thread.
#[no_mangle]
pub extern "system" fn Java_app_myco_core_NativeCore_nappletLink(
    mut env: JNIEnv,
    _class: JClass,
    handle: jlong,
    url: JString,
    pick: JString,
) -> jstring {
    let url = get_string(&mut env, &url);
    let pick = get_string(&mut env, &pick);
    let ctx = match unsafe { handle_ref(handle) } {
        Some(h) => {
            let mut guard = h.rt.lock().unwrap_or_else(|p| p.into_inner());
            guard.napplet_context()
        }
        None => None,
    };
    let answer = match ctx {
        Some((host, rt_handle)) => rt_handle.block_on(host.open_link(&url, Some(&pick))),
        None => {
            let link = myco_napplet_runtime::NappletLink::parse(&url).ok();
            serde_json::json!({
                "channel": "link-refused",
                "error": "napplets are not available",
                "archetype": link.as_ref().map(|l| l.archetype.clone()).unwrap_or_default(),
                "webUrl": link.map(|l| l.web_url()).unwrap_or_default(),
            })
        }
    };
    jstr(&mut env, answer.to_string())
}

/// A napplet frame answered without waiting, or null: see
/// `NappletHost::frame_now`. Called from the window's main thread, so every
/// lock here is tried, never waited for.
#[no_mangle]
pub extern "system" fn Java_app_myco_core_NativeCore_nappletFrameNow(
    mut env: JNIEnv,
    _class: JClass,
    handle: jlong,
    session_id: JString,
    frame_json: JString,
) -> jobjectArray {
    let session_id = get_string(&mut env, &session_id);
    let frame_json = get_string(&mut env, &frame_json);
    let out = unsafe { handle_ref(handle) }.and_then(|h| {
        let host = h.rt.try_lock().ok()?.napplet_host()?;
        host.frame_now(&session_id, &frame_json)
    });
    match out {
        // Handled: the send already went out. Null would tell Kotlin to queue
        // the frame and send it again, so a reply array the JVM refused is
        // answered with no replies instead.
        Some(out) => {
            let array = jstr_array(&mut env, crate::napplet::frames_as_json(&out));
            if !array.is_null() {
                return array;
            }
            let _ = env.exception_clear();
            jstr_array(&mut env, Vec::new())
        }
        None => std::ptr::null_mut(),
    }
}

/// Carry one frame from a window's shell; returns the frames to send back,
/// one JSON object each (possibly none). See
/// [`crate::napplet::frames_as_json`].
#[no_mangle]
pub extern "system" fn Java_app_myco_core_NativeCore_nappletFrame(
    mut env: JNIEnv,
    _class: JClass,
    handle: jlong,
    session_id: JString,
    frame_json: JString,
) -> jobjectArray {
    let session_id = get_string(&mut env, &session_id);
    let frame_json = get_string(&mut env, &frame_json);

    let ctx = match unsafe { handle_ref(handle) } {
        Some(h) => {
            let mut guard = h.rt.lock().unwrap_or_else(|p| p.into_inner());
            guard.napplet_context()
        }
        None => None,
    };

    // Capability calls are async (a relay read now, a publish later), so the
    // frame is driven on the Tokio runtime. The lock is already released.
    let out = match ctx {
        Some((host, rt_handle)) => rt_handle.block_on(host.frame(&session_id, &frame_json)),
        None => Vec::new(),
    };

    jstr_array(&mut env, crate::napplet::frames_as_json(&out))
}

/// The bytes of a blob this window's napplet was delivered, or `null`. The
/// window host serves them at `/_blob/<token>/<sha256>` on the shell origin.
/// See [`crate::napplet::NappletHost::blob`]. Background thread only.
#[no_mangle]
pub extern "system" fn Java_app_myco_core_NativeCore_nappletBlob<'local>(
    mut env: JNIEnv<'local>,
    _class: JClass,
    handle: jlong,
    session_id: JString,
    token: JString,
    sha256: JString,
) -> jni::sys::jbyteArray {
    let session_id = get_string(&mut env, &session_id);
    let token = get_string(&mut env, &token);
    let sha256 = get_string(&mut env, &sha256);

    let ctx = match unsafe { handle_ref(handle) } {
        Some(h) => {
            let mut guard = h.rt.lock().unwrap_or_else(|p| p.into_inner());
            guard.napplet_context()
        }
        None => None,
    };
    let bytes = match ctx {
        Some((host, rt_handle)) => rt_handle.block_on(host.blob(&session_id, &token, &sha256)),
        None => None,
    };
    match bytes.and_then(|b| env.byte_array_from_slice(&b).ok()) {
        Some(array) => array.into_raw(),
        None => std::ptr::null_mut(),
    }
}

/// Wait for frames the runtime wants to send this window unprompted, up to
/// `timeout_ms`; returns them one per line, nothing when the wait expired.
///
/// A long poll rather than a callback, matching the BLE and TUN bridges: the
/// FFI runs when Kotlin calls it, so a subscription delivery has to be waited
/// for from that side. Call it from a background thread — it blocks.
#[no_mangle]
pub extern "system" fn Java_app_myco_core_NativeCore_nappletNextFrames(
    mut env: JNIEnv,
    _class: JClass,
    handle: jlong,
    session_id: JString,
    timeout_ms: jlong,
) -> jobjectArray {
    let session_id = get_string(&mut env, &session_id);

    let ctx = match unsafe { handle_ref(handle) } {
        Some(h) => {
            let mut guard = h.rt.lock().unwrap_or_else(|p| p.into_inner());
            guard.napplet_context()
        }
        None => None,
    };

    let out = match ctx {
        Some((host, rt_handle)) => rt_handle.block_on(host.next_frames(
            &session_id,
            std::time::Duration::from_millis(timeout_ms.max(0) as u64),
        )),
        None => Vec::new(),
    };

    jstr_array(&mut env, crate::napplet::frames_as_json(&out))
}

/// Tell a window's session whether the app is drawing light or dark, so
/// NAP-THEME answers with the matching theme — and pushes `theme.changed` to
/// an established napplet when it changed. Called after open and on every
/// configuration change.
#[no_mangle]
pub extern "system" fn Java_app_myco_core_NativeCore_nappletSetAppearance(
    mut env: JNIEnv,
    _class: JClass,
    handle: jlong,
    session_id: JString,
    dark: jboolean,
) {
    let session_id = get_string(&mut env, &session_id);
    let ctx = match unsafe { handle_ref(handle) } {
        Some(h) => {
            let mut guard = h.rt.lock().unwrap_or_else(|p| p.into_inner());
            guard.napplet_context()
        }
        None => None,
    };
    if let Some((host, rt_handle)) = ctx {
        let appearance = if dark != 0 {
            myco_napplet_runtime::Appearance::Dark
        } else {
            myco_napplet_runtime::Appearance::Light
        };
        rt_handle.block_on(host.set_appearance(&session_id, appearance));
    }
}

/// The aggregate of the version now served for a window's napplet when it is
/// newer than the one the window opened, else `""` — also for a session that
/// is not open. Asked when the window returns to the foreground, to offer a
/// restart. A relay read: call it off the main thread.
#[no_mangle]
pub extern "system" fn Java_app_myco_core_NativeCore_nappletNewerVersion(
    mut env: JNIEnv,
    _class: JClass,
    handle: jlong,
    session_id: JString,
) -> jstring {
    let session_id = get_string(&mut env, &session_id);
    let ctx = match unsafe { handle_ref(handle) } {
        Some(h) => {
            let mut guard = h.rt.lock().unwrap_or_else(|p| p.into_inner());
            guard.napplet_context()
        }
        None => None,
    };
    let newer = match ctx {
        Some((host, rt_handle)) => rt_handle.block_on(host.newer_version(&session_id)),
        None => None,
    };
    jstr(&mut env, newer.unwrap_or_default())
}

/// The window host's answer to a NAP-FS pick (`pick-file` with `token`):
/// `fds` the file descriptors it opened for the chosen documents
/// (`ParcelFileDescriptor.detachFd`), and `meta_json` what it knows of each,
/// in the same order — see [`crate::fs_pick::pick_answer`].
///
/// **Takes ownership of every descriptor in `fds`**, first and whatever
/// else happens: they are closed here if the answer goes nowhere (a closed
/// window, a stale token), and otherwise when the window's session goes.
/// The result reaches the napplet through the window's drain.
#[no_mangle]
pub extern "system" fn Java_app_myco_core_NativeCore_nappletFsPicked(
    mut env: JNIEnv,
    _class: JClass,
    handle: jlong,
    session_id: JString,
    token: JString,
    fds: jni::objects::JIntArray,
    meta_json: JString,
) {
    use std::os::fd::FromRawFd as _;
    let count = env.get_array_length(&fds).unwrap_or(0).max(0) as usize;
    let mut raw = vec![0i32; count];
    if count > 0 && env.get_int_array_region(&fds, 0, &mut raw).is_err() {
        raw.clear();
    }
    // SAFETY: the window host detached these descriptors for us and keeps no
    // copy; from here each is owned by exactly one `File`.
    let files: Vec<std::fs::File> = raw
        .into_iter()
        .filter(|fd| *fd >= 0)
        .map(|fd| unsafe { std::fs::File::from_raw_fd(fd) })
        .collect();
    let session_id = get_string(&mut env, &session_id);
    let token = get_string(&mut env, &token);
    let meta_json = get_string(&mut env, &meta_json);
    let answer = crate::fs_pick::pick_answer(files, &meta_json);
    let ctx = match unsafe { handle_ref(handle) } {
        Some(h) => {
            let mut guard = h.rt.lock().unwrap_or_else(|p| p.into_inner());
            guard.napplet_context()
        }
        None => None,
    };
    if let Some((host, rt_handle)) = ctx {
        rt_handle.block_on(host.fs_picked(&session_id, &token, answer));
    }
}

/// Drop a window's session. Every later frame for it is ignored.
#[no_mangle]
pub extern "system" fn Java_app_myco_core_NativeCore_nappletClose(
    mut env: JNIEnv,
    _class: JClass,
    handle: jlong,
    session_id: JString,
) {
    let session_id = get_string(&mut env, &session_id);
    if let Some(h) = unsafe { handle_ref(handle) } {
        let mut guard = h.rt.lock().unwrap_or_else(|p| p.into_inner());
        if let Some((host, _)) = guard.napplet_context() {
            host.close(&session_id);
        }
    }
}

/// Make this phone hold the newest signed release APK for its neighborhoods
/// (see `release_apk`): kept already, its own installed APK, a neighbor, or —
/// with `internet` — the release's own URLs. Returns the release as JSON
/// (`version`, `version_code`, `sha256`, `size`, `source`); throws
/// `IOException` with the reason it isn't held. Needs a running core.
#[no_mangle]
pub extern "system" fn Java_app_myco_core_NativeCore_prepareSoftwareRelease(
    mut env: JNIEnv,
    _class: JClass,
    handle: jlong,
    internet: jboolean,
    installed_apk: JString,
    abi: JString,
) -> jstring {
    let installed = get_string(&mut env, &installed_apk);
    let installed = (!installed.is_empty()).then(|| std::path::PathBuf::from(installed));
    let abi = get_string(&mut env, &abi);
    let context = unsafe { handle_ref(handle) }.and_then(|h| {
        let guard = h.rt.lock().unwrap_or_else(|p| p.into_inner());
        guard.gateway_context()
    });
    let result = match context {
        Some((content, rt)) => rt
            .block_on(crate::release_apk::prepare(
                content,
                internet != 0,
                installed,
                &abi,
            ))
            .and_then(|prepared| Ok(serde_json::to_string(&prepared)?)),
        None => Err(anyhow::anyhow!("Start the mesh to carry updates")),
    };
    match result {
        Ok(json) => jstr(&mut env, json),
        Err(error) => {
            let _ = env.throw_new("java/io/IOException", error.to_string());
            std::ptr::null_mut()
        }
    }
}

/// The SHA-256 of Myco's release signing certificate (lowercase hex): the one
/// pin, which Android checks an update APK and its own signature against.
#[no_mangle]
pub extern "system" fn Java_app_myco_core_NativeCore_releaseCertSha256(
    mut env: JNIEnv,
    _class: JClass,
) -> jstring {
    jstr(
        &mut env,
        crate::release_apk::RELEASE_CERT_SHA256.to_string(),
    )
}

/// Write the kept release APK `sha256` to `dest`, checked against its name,
/// for Android's installer. Throws `IOException` when it can't.
#[no_mangle]
pub extern "system" fn Java_app_myco_core_NativeCore_exportSoftwareRelease(
    mut env: JNIEnv,
    _class: JClass,
    handle: jlong,
    sha256: JString,
    dest: JString,
) {
    let sha256 = get_string(&mut env, &sha256);
    let dest = std::path::PathBuf::from(get_string(&mut env, &dest));
    let context = unsafe { handle_ref(handle) }.and_then(|h| {
        let guard = h.rt.lock().unwrap_or_else(|p| p.into_inner());
        guard.gateway_context()
    });
    let result = match context {
        Some((content, rt)) => rt.block_on(crate::release_apk::export(&content, &sha256, &dest)),
        None => Err(anyhow::anyhow!("Start the mesh to install the update")),
    };
    if let Err(error) = result {
        let _ = env.throw_new("java/io/IOException", error.to_string());
    }
}

#[no_mangle]
pub extern "system" fn Java_app_myco_core_NativeCore_fetchSoftwareRelease(
    mut env: JNIEnv,
    _class: JClass,
    handle: jlong,
    online: jboolean,
) -> jstring {
    let online = online != 0;
    // With a running core the check also reads what is kept here, on the
    // core's runtime.
    let context = unsafe { handle_ref(handle) }.and_then(|h| {
        let guard = h.rt.lock().unwrap_or_else(|p| p.into_inner());
        guard.gateway_context()
    });
    // Without one, keep a runtime alive: the shared relay pool owns background
    // tasks. One worker is plenty for a daily query and keeps idle threads off
    // the process.
    static RUNTIME: std::sync::OnceLock<Result<tokio::runtime::Runtime, String>> =
        std::sync::OnceLock::new();
    let result = match context {
        Some((content, rt)) => rt.block_on(crate::software_release::check(Some(content), online)),
        None => match RUNTIME.get_or_init(|| {
            tokio::runtime::Builder::new_multi_thread()
                .worker_threads(1)
                .enable_all()
                .build()
                .map_err(|error| error.to_string())
        }) {
            Ok(runtime) => runtime.block_on(crate::software_release::check(None, online)),
            Err(error) => Err(anyhow::anyhow!("Release runtime: {error}")),
        },
    };
    match result {
        Ok(tag) => jstr(&mut env, tag),
        Err(error) => {
            let _ = env.throw_new("java/io/IOException", error.to_string());
            std::ptr::null_mut()
        }
    }
}

// --- Nearby's file share --------------------------------------------------
// Outside the reducer: each takes the app lock only to clone the
// neighborhoods, then reads, fetches or writes with it released.

fn nearby_context(
    handle: jlong,
) -> Option<(
    std::sync::Arc<crate::neighbor::Neighbors>,
    tokio::runtime::Handle,
)> {
    let h = unsafe { handle_ref(handle) }?;
    let mut guard = h.rt.lock().unwrap_or_else(|p| p.into_inner());
    guard.neighbors_context()
}

/// Share a file with the people in Nearby: `fd` a descriptor the activity
/// opened for it (detached; **owned from here**), `meta_json`
/// `{name, mime}`. Sealed under a new key and kept for Nearby; nobody is
/// told. Answers `{"ok":true,"link":"https://napplet.link/file/download?…#k=…",
/// "name","size"}` or `{"ok":false,"error":"…"}`. See
/// `Neighbors::share_file_nearby`.
#[no_mangle]
pub extern "system" fn Java_app_myco_core_NativeCore_nearbyShare(
    mut env: JNIEnv,
    _class: JClass,
    handle: jlong,
    fd: jni::sys::jint,
    meta_json: JString,
) -> jstring {
    use std::io::Read as _;
    use std::os::fd::FromRawFd as _;
    // SAFETY: the activity detached this descriptor for us and keeps no copy.
    let file = (fd >= 0).then(|| unsafe { std::fs::File::from_raw_fd(fd) });
    let meta: serde_json::Value =
        serde_json::from_str(&get_string(&mut env, &meta_json)).unwrap_or_default();
    let failed = |error: &str| serde_json::json!({ "ok": false, "error": error });
    let answer = match (nearby_context(handle), file) {
        (Some((neighbors, rt)), Some(file)) => {
            let limit = crate::neighbor::files::MAX_FILE_BYTES as u64 + 1;
            let mut bytes = Vec::new();
            match file.take(limit).read_to_end(&mut bytes) {
                Err(_) => failed("the file could not be read"),
                Ok(_) => {
                    let name = meta["name"].as_str().unwrap_or("file");
                    let mime = meta["mime"].as_str().unwrap_or("");
                    match rt.block_on(neighbors.share_file_nearby(bytes, name, mime)) {
                        Ok(link) => serde_json::json!({
                            "ok": true,
                            "link": link.to_url(),
                            "name": link.name,
                            "size": link.size,
                        }),
                        Err(e) => failed(e.as_str()),
                    }
                }
            }
        }
        _ => failed("Myco isn't ready yet"),
    };
    jstr(&mut env, answer.to_string())
}

/// Whether `text` is a shared file's link this phone can open: its
/// `{x, name, mime, size, encrypted}` as JSON, or `""` when it isn't one.
#[no_mangle]
pub extern "system" fn Java_app_myco_core_NativeCore_nearbyLink(
    mut env: JNIEnv,
    _class: JClass,
    text: JString,
) -> jstring {
    let text = get_string(&mut env, &text);
    let out = crate::neighbor::files::link::FileLink::parse(&text)
        .and_then(|l| serde_json::to_string(&l).ok())
        .unwrap_or_default();
    jstr(&mut env, out)
}

/// Whether Nearby can serve the file a link names: `"yes"`, `"no"` or
/// `"unknown"` (a phone in reach could not be asked). Bounded: a `HEAD` to
/// each nearby link, a few seconds at most. Off the main thread.
#[no_mangle]
pub extern "system" fn Java_app_myco_core_NativeCore_nearbyHas(
    mut env: JNIEnv,
    _class: JClass,
    handle: jlong,
    link: JString,
) -> jstring {
    let link = crate::neighbor::files::link::FileLink::parse(&get_string(&mut env, &link));
    let answer = match (nearby_context(handle), link) {
        (Some((neighbors, rt)), Some(link)) => match rt.block_on(neighbors.nearby_has(&link.x)) {
            Some(true) => "yes",
            Some(false) => "no",
            None => "unknown",
        },
        _ => "no",
    };
    jstr(&mut env, answer.to_string())
}

/// Save the file a link names into `fd`, a document the user chose
/// (detached; **owned from here**): fetched from a phone in reach if it
/// isn't here, checked against the hash and opened with the link's key.
/// Answers `{"ok":true}` or `{"ok":false,"error":"…"}`.
#[no_mangle]
pub extern "system" fn Java_app_myco_core_NativeCore_nearbySave(
    mut env: JNIEnv,
    _class: JClass,
    handle: jlong,
    link: JString,
    fd: jni::sys::jint,
) -> jstring {
    use std::io::Write as _;
    use std::os::fd::FromRawFd as _;
    // SAFETY: as above.
    let file = (fd >= 0).then(|| unsafe { std::fs::File::from_raw_fd(fd) });
    let link = crate::neighbor::files::link::FileLink::parse(&get_string(&mut env, &link));
    let failed = |error: &str| serde_json::json!({ "ok": false, "error": error });
    let answer = match (nearby_context(handle), file, link) {
        (_, _, None) => failed("that isn't a file's link"),
        (Some((neighbors, rt)), Some(mut file), Some(link)) => {
            match rt.block_on(neighbors.fetch_nearby_file(&link)) {
                Ok(bytes) => match file.write_all(&bytes).and_then(|_| file.sync_all()) {
                    Ok(()) => serde_json::json!({ "ok": true }),
                    Err(_) => failed("the file couldn't be written there"),
                },
                Err(e) => failed(e.as_str()),
            }
        }
        _ => failed("Myco isn't ready yet"),
    };
    jstr(&mut env, answer.to_string())
}

// ---- Other FIPS apps on this node (`org.fips.NODE`, see `node_share`) ----

/// Kotlin → Rust: the user's "Let other FIPS apps use this node" switch. Off
/// lets every attached app go.
#[no_mangle]
pub extern "system" fn Java_app_myco_core_NativeCore_nodeShareSetEnabled(
    _env: JNIEnv,
    _class: JClass,
    enabled: jboolean,
) {
    crate::node_share::set_enabled(enabled != 0);
}

/// Kotlin → Rust: attach the app with `uid` (Binder's calling uid). Returns
/// `{"fd": <pipe>, "grant": {npub, addr, block, listen}}`, the fd now
/// Kotlin's to wrap (`ParcelFileDescriptor.adoptFd`) and hand over, or
/// `{"error": "…"}`.
#[no_mangle]
pub extern "system" fn Java_app_myco_core_NativeCore_nodeShareAttach(
    mut env: JNIEnv,
    _class: JClass,
    uid: jni::sys::jint,
) -> jstring {
    use std::os::fd::IntoRawFd as _;
    let answer = match crate::node_share::attach(uid as u32) {
        Ok((grant, fd)) => {
            let grant: serde_json::Value = serde_json::from_str(&grant).unwrap_or_default();
            serde_json::json!({ "fd": fd.into_raw_fd(), "grant": grant })
        }
        Err(e) => serde_json::json!({ "error": e }),
    };
    jstr(&mut env, answer.to_string())
}

/// Kotlin → Rust: one request from the app with `uid`, a
/// `fips_host::share::Request` as JSON; the `Response` as JSON. Blocks the
/// Binder thread it is called on, never the main thread.
#[no_mangle]
pub extern "system" fn Java_app_myco_core_NativeCore_nodeShareRequest(
    mut env: JNIEnv,
    _class: JClass,
    uid: jni::sys::jint,
    request: JString,
) -> jstring {
    let request = get_string(&mut env, &request);
    let answer = crate::node_share::request(uid as u32, &request);
    jstr(&mut env, answer)
}

/// Kotlin → Rust: let the app with `uid` go (it unbound, or died).
#[no_mangle]
pub extern "system" fn Java_app_myco_core_NativeCore_nodeShareDetach(
    _env: JNIEnv,
    _class: JClass,
    uid: jni::sys::jint,
) {
    crate::node_share::detach(uid as u32);
}
