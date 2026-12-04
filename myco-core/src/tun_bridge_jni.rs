//! JNI side of the Android `VpnService`'s TUN: the service hands the native
//! pump ([`fips_host::tun::Pump`]) a duplicate of the TUN fd once, and the pump
//! moves every packet without crossing into the JVM again.
//!
//! Android-only; verified by the cargo-ndk build, not host `cargo test`.

use std::os::fd::{FromRawFd, OwnedFd};

use jni::objects::{JClass, JString};
use jni::sys::{jboolean, jint, JNI_FALSE, JNI_TRUE};
use jni::JNIEnv;

/// Kotlin → Rust: pump the TUN `fd` (from `ParcelFileDescriptor.detachFd()` on
/// a `dup()` of the tunnel's descriptor). Ownership passes here; any pump
/// already running is stopped first. False when `fd` is not a descriptor.
#[no_mangle]
pub extern "system" fn Java_app_myco_core_NativeCore_tunStartPump(
    _env: JNIEnv,
    _class: JClass,
    fd: jint,
) -> jboolean {
    if fd < 0 {
        return JNI_FALSE;
    }
    // SAFETY: Kotlin detached this descriptor and hands over sole ownership.
    crate::tun_bridge::pump().start(unsafe { OwnedFd::from_raw_fd(fd) });
    JNI_TRUE
}

/// Kotlin → Rust: move the pump onto the TUN `fd` of a tunnel just
/// re-established to change its routes, keeping the bridge, its queue and the
/// firewall's flows (see [`fips_host::tun::Pump::swap`]). Ownership passes
/// here, as with `tunStartPump`. True once the old fd is no longer used, so
/// Kotlin may close the old tunnel; false when the old pump did not stop in
/// time, and is now stopped, or `fd` is not a descriptor: Kotlin then starts
/// the pump afresh. Blocks for at most two seconds.
#[no_mangle]
pub extern "system" fn Java_app_myco_core_NativeCore_tunSwapPump(
    _env: JNIEnv,
    _class: JClass,
    fd: jint,
) -> jboolean {
    if fd < 0 {
        return JNI_FALSE;
    }
    // SAFETY: Kotlin detached this descriptor and hands over sole ownership.
    match crate::tun_bridge::pump().swap(unsafe { OwnedFd::from_raw_fd(fd) }) {
        Ok(()) => JNI_TRUE,
        Err(e) => {
            tracing::warn!(error = %e, "TUN swap failed; Kotlin restarts the pump");
            JNI_FALSE
        }
    }
}

/// Kotlin → Rust: stop the TUN pump. Returns at once; the pump closes its
/// descriptor within a quarter second.
#[no_mangle]
pub extern "system" fn Java_app_myco_core_NativeCore_tunStopPump(_env: JNIEnv, _class: JClass) {
    crate::tun_bridge::pump().stop();
}

/// Kotlin → Rust: turn the SOCKS exit on (`"host:port"` of a SOCKS5 proxy on a
/// mesh exit node) or off (`""`). See [`crate::socks_exit`].
#[no_mangle]
pub extern "system" fn Java_app_myco_core_NativeCore_setSocksExit(
    mut env: JNIEnv,
    _class: JClass,
    proxy: JString,
) {
    let proxy: Option<String> = env.get_string(&proxy).ok().map(Into::into);
    crate::socks_exit::set_proxy(proxy);
}
