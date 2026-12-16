//! macOS "open documents" delivery for the bundled `.app`.
//!
//! The bundle's `Info.plist` (see `packaging/macos/Info.plist.in`)
//! declares the `.mcr` document type, so Finder / LaunchServices
//! deliver double-clicked macros to the running (or launching) app as
//! a `kAEOpenDocuments` Apple Event — *not* as argv, and Slint 1.18's
//! winit backend never forwards winit's `Event::Opened`, so without a
//! handler here the file would be silently dropped and only an empty
//! recorder would appear.
//!
//! [`install_open_documents_handler`] registers an
//! `NSAppleEventManager` handler for `kCoreEventClass` /
//! `kAEOpenDocuments` early in startup (before the Slint run loop, so
//! the launch-time event is captured too). The handler only extracts
//! the file paths and queues them; the shell tick drains the queue
//! through the same `handle_file_drop` path as an OS file drop
//! (dirty gate, notices for every path not opened), deferring while a
//! modal dialog (e.g. the startup Trial gate) or transport is live
//! instead of refusing the Finder open.
//!
//! On non-macOS platforms this module is just the queue + the pure
//! file-URL conversion, so the planning/conversion logic stays
//! unit-testable everywhere. Real Finder delivery still needs a real
//! Mac to verify (DOC-20); nothing here claims otherwise.

use std::path::PathBuf;
use std::sync::OnceLock;

use crate::file_drop::{new_drop_queue, DropQueue};

/// Batches of paths delivered by the OS "open documents" event,
/// oldest first. One batch per Apple Event, in event order.
fn queue() -> &'static DropQueue {
    static QUEUE: OnceLock<DropQueue> = OnceLock::new();
    QUEUE.get_or_init(new_drop_queue)
}

/// Queue one open-documents batch. Empty batches are dropped so the
/// tick never plans a no-op open.
pub fn queue_open_documents(paths: Vec<PathBuf>) {
    if paths.is_empty() {
        return;
    }
    let mut q = queue().lock().unwrap_or_else(|e| e.into_inner());
    q.push(paths);
}

/// True while an open-documents batch is waiting. The shell tick
/// peeks before draining so a batch arriving under a modal dialog
/// stays queued (and is retried next tick) instead of being refused.
pub fn has_pending_open_documents() -> bool {
    !queue().lock().unwrap_or_else(|e| e.into_inner()).is_empty()
}

/// Take every queued open-documents batch (oldest first).
pub fn drain_open_documents() -> Vec<Vec<PathBuf>> {
    crate::file_drop::drain_drops(queue())
}

/// Convert a `file:` URL string (as `NSURL.absoluteString` spells it)
/// to a filesystem path. Percent-escapes are decoded as UTF-8;
/// anything that is not a local `file:` URL — another scheme, a
/// non-localhost host, a relative URL, invalid UTF-8 after decoding,
/// or an embedded NUL — yields `None` so the caller can skip that
/// entry instead of opening a mangled path.
pub fn file_url_to_path(url: &str) -> Option<PathBuf> {
    let rest = url.strip_prefix("file://")?;
    // `file:///path` and `file://localhost/path` are the local forms
    // LaunchServices produces; `file://host/path` names another
    // machine and must not be opened as a local path.
    let path = if let Some(p) = rest.strip_prefix("localhost/") {
        format!("/{p}")
    } else if rest.starts_with('/') {
        rest.to_string()
    } else {
        return None;
    };
    // A query/fragment cannot name a plain file; `NSURL` file URLs
    // for on-disk files do not carry them.
    if path.contains(['?', '#']) {
        return None;
    }
    let bytes = path.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = path.get(i + 1..i + 3)?;
            let byte = u8::from_str_radix(hex, 16).ok()?;
            if byte == 0 {
                return None;
            }
            decoded.push(byte);
            i += 3;
        } else {
            decoded.push(bytes[i]);
            i += 1;
        }
    }
    let text = String::from_utf8(decoded).ok()?;
    if text.is_empty() || text.contains('\0') {
        return None;
    }
    Some(PathBuf::from(text))
}

/// Register the `kAEOpenDocuments` handler. Idempotent; call once,
/// early in GUI startup and before the event loop runs, so the
/// launch-time open event (double-clicking a `.mcr` when the app is
/// not yet running) is captured instead of delivered to nobody.
/// No-op off macOS.
pub fn install_open_documents_handler() {
    #[cfg(target_os = "macos")]
    macos::install();
}

#[cfg(target_os = "macos")]
mod macos {
    use std::sync::Once;

    use objc2::rc::Retained;
    use objc2::runtime::AnyObject;
    use objc2::{define_class, sel, MainThreadMarker, MainThreadOnly};
    use objc2_foundation::{NSAppleEventDescriptor, NSAppleEventManager, NSObject};

    // Carbon Apple Event constants (AEDataModel.h / AEEvents.h):
    // kCoreEventClass, kAEOpenDocuments, keyDirectObject.
    const K_CORE_EVENT_CLASS: u32 = 0x6165_7674; // 'aevt'
    const K_AE_OPEN_DOCUMENTS: u32 = 0x6f64_6f63; // 'odoc'
    const KEY_DIRECT_OBJECT: u32 = 0x2d2d_2d2d; // '----'

    define_class!(
        // SAFETY: NSObject has no subclassing requirements and the
        // handler does not implement Drop.
        #[unsafe(super = NSObject)]
        #[thread_kind = MainThreadOnly]
        struct OpenDocumentsHandler;

        impl OpenDocumentsHandler {
            #[unsafe(method(handleAppleEvent:withReplyEvent:))]
            fn handle_apple_event(
                &self,
                event: &NSAppleEventDescriptor,
                _reply: &NSAppleEventDescriptor,
            ) {
                // A panic unwinding into AppKit would abort the
                // process; the worst case here is a dropped open.
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    let paths = paths_from_event(event);
                    super::queue_open_documents(paths);
                }));
            }
        }
    );

    /// Extract the file paths from a `kAEOpenDocuments` descriptor:
    /// the direct object is a list of file-URL (or alias) descriptors.
    /// Entries that do not resolve to a local file URL are skipped;
    /// the drop planner downstream names anything it does not open.
    fn paths_from_event(event: &NSAppleEventDescriptor) -> Vec<std::path::PathBuf> {
        let Some(direct) = event.paramDescriptorForKeyword(KEY_DIRECT_OBJECT) else {
            return Vec::new();
        };
        // A single document may arrive as a bare descriptor rather
        // than a one-item list.
        let items: Vec<Retained<NSAppleEventDescriptor>> = if direct.numberOfItems() > 0 {
            (1..=direct.numberOfItems())
                .filter_map(|index| direct.descriptorAtIndex(index))
                .collect()
        } else {
            vec![direct]
        };
        items
            .iter()
            .filter_map(|item| item.fileURLValue())
            .filter_map(|url| url.absoluteString())
            .filter_map(|text| super::file_url_to_path(&text.to_string()))
            .collect()
    }

    pub fn install() {
        static INSTALL: Once = Once::new();
        INSTALL.call_once(|| {
            // Apple Events are delivered on the main thread; startup
            // calls this from there. If somehow not, skip rather
            // than register a handler AppKit cannot call safely.
            let Some(mtm) = MainThreadMarker::new() else {
                return;
            };
            // The handler must outlive the process: NSAppleEventManager
            // does not retain it. Leak one instance deliberately —
            // it is a few dozen bytes with no Drop, registered once.
            let handler: Retained<OpenDocumentsHandler> = OpenDocumentsHandler::new(mtm);
            let handler_ptr = Retained::into_raw(handler);
            let manager = NSAppleEventManager::sharedAppleEventManager();
            // SAFETY: `handler_ptr` is a live OpenDocumentsHandler
            // (leaked above) implementing
            // handleAppleEvent:withReplyEvent: with the exact
            // signature NSAppleEventManager expects.
            unsafe {
                manager.setEventHandler_andSelector_forEventClass_andEventID(
                    &*(handler_ptr as *const AnyObject),
                    sel!(handleAppleEvent:withReplyEvent:),
                    K_CORE_EVENT_CLASS,
                    K_AE_OPEN_DOCUMENTS,
                );
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_url_plain_and_localhost() {
        assert_eq!(
            file_url_to_path("file:///Users/a/macro.mcr"),
            Some(PathBuf::from("/Users/a/macro.mcr"))
        );
        assert_eq!(
            file_url_to_path("file://localhost/Users/a/macro.mcr"),
            Some(PathBuf::from("/Users/a/macro.mcr"))
        );
    }

    #[test]
    fn file_url_percent_decodes_utf8() {
        assert_eq!(
            file_url_to_path("file:///Users/a/My%20Macro%20%C4%91%C3%A9p.mcr"),
            Some(PathBuf::from("/Users/a/My Macro đẹp.mcr"))
        );
        // An escaped percent sign stays a percent sign.
        assert_eq!(
            file_url_to_path("file:///tmp/100%25.mcr"),
            Some(PathBuf::from("/tmp/100%.mcr"))
        );
    }

    #[test]
    fn file_url_rejects_non_local_and_malformed() {
        for url in [
            "https://example.com/macro.mcr",
            "file://otherhost/share/macro.mcr",
            "file:relative.mcr",
            "file:///tmp/macro.mcr?download=1",
            "file:///tmp/macro.mcr#frag",
            "file:///tmp/bad%zz.mcr",
            "file:///tmp/bad%2.mcr",
            "file:///tmp/nul%00.mcr",
            "file:///tmp/invalid%ff.mcr",
            "",
        ] {
            assert_eq!(file_url_to_path(url), None, "{url}");
        }
    }
}
