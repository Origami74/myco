//! The shell page: trusted HTML shipped with the runtime.
//!
//! Served by `NappletActivity`'s own request interception at the per-napplet
//! shell origin, and by nothing else. It is deliberately not updatable over the
//! mesh — it is code, not content, and a napplet that could replace it would be
//! replacing the thing that contains it.
//!
//! It is embedded in the binary rather than shipped as an Android asset so the
//! page and the runtime that speaks to it cannot drift apart: the framing in
//! [`crate::shell_link`] and the JavaScript that writes it are compiled from
//! the same commit.

/// The name the capability channel is injected under, matching the shell page.
///
/// Registered with `addWebMessageListener` against **this window's shell origin
/// alone** — never a wildcard. The napplet's iframe has an opaque origin, so it
/// matches no rule and never receives the object.
pub const RUNTIME_OBJECT: &str = "mycoNappletRuntime";

/// The shell page's HTML.
pub fn shell_page() -> &'static str {
    include_str!("../assets/shell.html")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::artifact::SrcdocArtifact;

    #[test]
    fn the_page_and_the_runtime_agree_on_the_object_name() {
        assert!(
            shell_page().contains(RUNTIME_OBJECT),
            "the shell page reads a different injected object than the runtime registers"
        );
    }

    /// The napplet's iframe must never be created with `allow-same-origin`. The
    /// page takes the sandbox from the runtime's load command rather than
    /// hardcoding one, so what it must not contain is a literal grant.
    #[test]
    fn the_page_never_writes_allow_same_origin() {
        assert!(!shell_page().contains("allow-same-origin"));
        assert_eq!(SrcdocArtifact::SANDBOX, "allow-scripts");
    }

    /// A napplet's "Copy" works: the cross-origin frame is delegated clipboard
    /// *write*, and nothing else — reading the clipboard stays denied, and
    /// controllers stay with the shell.
    #[test]
    fn the_page_delegates_clipboard_write_only() {
        let page = shell_page();
        assert!(page.contains("frame.setAttribute('allow', \"clipboard-write; gamepad 'none'\")"));
        assert!(!page.contains("clipboard-read"));
    }

    /// Every inbound message is bound to the frame the shell created. Without
    /// this check any window that can reach the page could speak as the napplet.
    #[test]
    fn the_page_verifies_the_message_source() {
        assert!(shell_page().contains("event.source !== frame.contentWindow"));
    }

    /// The shell wraps what it relays. Forwarding raw would let a napplet
    /// choose its own channel tag.
    #[test]
    fn the_page_wraps_relayed_messages() {
        assert!(shell_page().contains("channel: 'napplet'"));
    }

    /// The shell holds no key and opens no connection of its own. Its one
    /// `fetch` reads a delivered blob from its own origin, which the window
    /// host answers itself and never hands to the network.
    #[test]
    fn the_page_opens_nothing() {
        let page = shell_page();
        assert_eq!(page.matches("fetch(").count(), 1);
        assert!(page.contains("fetch(blobBase + sha"));
        for forbidden in ["XMLHttpRequest", "WebSocket", "EventSource", "import("] {
            assert!(
                !shell_page().contains(forbidden),
                "the shell page reaches the network with {forbidden}"
            );
        }
    }

    /// Back arrives as an Escape keydown, and only a focused napplet frame
    /// hears it: with focus left in the shell, back always closes the window.
    #[test]
    fn the_page_focuses_the_napplet_frame() {
        assert!(shell_page().contains("frame.focus()"));
    }

    /// NAP-RESOURCE bytes never cross the JSON channel: the page fetches a
    /// result's `blobRef` from its own origin and hands the napplet a `Blob`,
    /// typed by the runtime's sniffed mime, with the reference removed.
    #[test]
    fn the_page_materializes_resource_blobs() {
        let page = shell_page();
        assert!(page.contains("'resource.bytes.result'"));
        assert!(page.contains("'resource.bytesMany.result'"));
        // The response body becomes the Blob directly, retyped by slice().
        assert!(page.contains("response.blob()"));
        assert!(page.contains("blob.slice(0, blob.size, type)"));
        assert!(page.contains("blobRef"));
        assert!(!page.contains("atob("));
    }

    /// NAP-UPLOAD bytes do cross the JSON channel, the other way: a Blob would
    /// arrive as `{}`, so the page reads it into `request.dataBase64`. The
    /// field names are the page's — whatever the napplet put there is dropped
    /// before the page writes its own — and the wrapped message still goes
    /// out under the page's channel tag.
    #[test]
    fn the_page_carries_upload_bytes_as_base64() {
        let page = shell_page();
        assert!(page.contains("message.type === 'upload.upload'"));
        for field in ["data", "dataBase64", "dataType", "dataSize"] {
            assert!(
                page.contains(&format!("delete request.{field};")),
                "the page keeps a napplet-supplied {field}"
            );
        }
        assert!(page.contains("request.dataBase64 = toBase64("));
        assert!(page.contains("btoa("));
        assert!(page.contains("toRuntime({ channel: 'napplet', message: carried })"));
    }
}
