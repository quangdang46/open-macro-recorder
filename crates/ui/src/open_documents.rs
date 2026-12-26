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
use std::sync::{Mutex, OnceLock};

/// One open-documents delivery: the local paths it resolved to, plus
/// a notice for every entry that did not resolve (non-local URL,
/// unresolvable alias). Skipped entries must reach
/// the user as notices — silently dropping them would read as the
/// double-click doing nothing.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct OpenDocumentsBatch {
    pub paths: Vec<PathBuf>,
    pub skipped: Vec<String>,
}

impl OpenDocumentsBatch {
    fn is_empty(&self) -> bool {
        self.paths.is_empty() && self.skipped.is_empty()
    }
}

/// Bound the queue so repeated Apple Events arriving while a modal
/// dialog (or the startup Trial gate) defers draining cannot grow
/// it without limit. Excess batches merge into the last queued one
/// (order preserved; the drop planner opens the first macro and
/// names the rest), and paths past the total cap become one
/// counted notice instead of vanishing. Skipped notices are
/// retained state too, so they are capped the same way: notices
/// past the cap collapse into the counted summary rather than
/// accumulating for as long as draining stays deferred.
const MAX_QUEUED_BATCHES: usize = 16;
const MAX_QUEUED_PATHS: usize = 256;
const MAX_QUEUED_SKIPPED: usize = 256;
/// Longest decoded document path retained. A real local path is
/// far shorter (macOS `PATH_MAX` is 1024 bytes), so this only
/// refuses crafted deliveries whose path text would otherwise sit
/// in the deferred queue unbounded (256 paths x arbitrary length);
/// such an entry is skipped with a notice like any other
/// unresolvable one instead of being queued verbatim.
const MAX_DOCUMENT_PATH_BYTES: usize = 4096;

/// The counted summary for documents that were not opened (and, past
/// the notice cap, not named individually either).
fn overflow_notice(count: usize) -> String {
    format!("…and {count} more document(s) were not opened.")
}

/// The count in a notice written by [`overflow_notice`], if it is
/// one. Notices from `classify_open_document_urls` always carry a
/// different suffix, so they never parse as a summary.
fn overflow_notice_count(notice: &str) -> Option<usize> {
    notice
        .strip_prefix("…and ")?
        .strip_suffix(" more document(s) were not opened.")?
        .parse()
        .ok()
}

/// How many documents a dropped notice stands for: a summary stands
/// for its whole count, any other notice for the one it names.
fn notice_document_count(notice: &str) -> usize {
    overflow_notice_count(notice).unwrap_or(1)
}

/// Batches delivered by the OS "open documents" event, oldest first.
/// One batch per Apple Event, in event order.
fn queue() -> &'static Mutex<Vec<OpenDocumentsBatch>> {
    static QUEUE: OnceLock<Mutex<Vec<OpenDocumentsBatch>>> = OnceLock::new();
    QUEUE.get_or_init(|| Mutex::new(Vec::new()))
}

/// Append `batch` to `queue` under the caps above. Pure so the
/// bounding/coalescing rules are unit-testable without the global.
fn push_batch(queue: &mut Vec<OpenDocumentsBatch>, mut batch: OpenDocumentsBatch) {
    if batch.is_empty() {
        return;
    }
    let queued_paths: usize = queue.iter().map(|b| b.paths.len()).sum();
    let room = MAX_QUEUED_PATHS.saturating_sub(queued_paths);
    if batch.paths.len() > room {
        let overflow = batch.paths.len() - room;
        batch.paths.truncate(room);
        batch.skipped.push(overflow_notice(overflow));
    }
    // Cap the retained notices as well as the paths. The first
    // notices keep naming their documents; the rest collapse into
    // one counted summary, so nothing is silently dropped.
    let queued_skipped: usize = queue.iter().map(|b| b.skipped.len()).sum();
    let notice_room = MAX_QUEUED_SKIPPED.saturating_sub(queued_skipped);
    if batch.skipped.len() > notice_room {
        if notice_room == 0 {
            // The queue is already at the cap: fold every new
            // notice into the summary already queued, or — when the
            // cap was reached with named notices only — replace the
            // last named notice with a summary counting it too.
            let overflow: usize = batch.skipped.iter().map(|s| notice_document_count(s)).sum();
            batch.skipped.clear();
            let mut folded = false;
            for notice in queue.iter_mut().flat_map(|b| b.skipped.iter_mut()).rev() {
                if let Some(count) = overflow_notice_count(notice) {
                    *notice = overflow_notice(count.saturating_add(overflow));
                    folded = true;
                    break;
                }
            }
            if !folded {
                if let Some(last) = queue.iter_mut().rev().find_map(|b| b.skipped.last_mut()) {
                    *last = overflow_notice(overflow.saturating_add(1));
                }
            }
        } else {
            // Keep as many named notices as fit beside one summary
            // slot; a dropped summary contributes its whole count.
            let dropped = batch.skipped.split_off(notice_room - 1);
            let overflow: usize = dropped.iter().map(|s| notice_document_count(s)).sum();
            batch.skipped.push(overflow_notice(overflow));
        }
    }
    if batch.is_empty() {
        // Everything in this batch folded into the queued summary.
        return;
    }
    if queue.len() >= MAX_QUEUED_BATCHES {
        if let Some(last) = queue.last_mut() {
            last.paths.extend(batch.paths);
            last.skipped.extend(batch.skipped);
            return;
        }
    }
    queue.push(batch);
}

/// Queue one open-documents batch. Empty batches are dropped so the
/// tick never plans a no-op open.
pub fn queue_open_documents(batch: OpenDocumentsBatch) {
    let mut q = queue().lock().unwrap_or_else(|e| e.into_inner());
    push_batch(&mut q, batch);
}

/// True while an open-documents batch is waiting. The shell tick
/// peeks before draining so a batch arriving under a modal dialog
/// stays queued (and is retried next tick) instead of being refused.
/// The startup Welcome dialog also checks this: a Finder open is
/// already on its way, so Welcome (and its Record/recent choices,
/// which would race the queued open) must not appear.
pub fn has_pending_open_documents() -> bool {
    !queue().lock().unwrap_or_else(|e| e.into_inner()).is_empty()
}

/// Take every queued open-documents batch (oldest first).
pub fn drain_open_documents() -> Vec<OpenDocumentsBatch> {
    let mut q = queue().lock().unwrap_or_else(|e| e.into_inner());
    std::mem::take(&mut *q)
}

/// Whether the shell tick may drain queued batches now. A Finder
/// open is deferred — never refused — while a counted modal dialog
/// (startup Trial gate, edit dialog, Welcome), the Welcome flag
/// (set before its counted slot lands), or playback/recording is
/// live: opening behind Welcome
/// would let its Record/recent choices overwrite the file the user
/// just double-clicked, and a dirty-gate prompt under its sheet
/// could be unreachable.
pub fn should_drain_open_documents(
    modal_dialog_blocks: bool,
    welcome_open: bool,
    transport_live: bool,
) -> bool {
    !modal_dialog_blocks && !welcome_open && !transport_live
}

/// Apple Event descriptor types (AEDataModel.h) that carry no
/// document when they hold no items: an empty list or record is
/// an event naming zero documents, and a null descriptor is no
/// value at all. All must stay a no-op — `numberOfItems` is also
/// 0 for a bare single-document descriptor, so without the type
/// check an empty event fell into the bare-descriptor path,
/// resolved to nothing, and queued a spurious "could not be
/// resolved" notice for a document nobody tried to open.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
const TYPE_AE_LIST: u32 = 0x6c69_7374; // 'list'
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
const TYPE_AE_RECORD: u32 = 0x7265_636f; // 'reco'
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
const TYPE_NULL: u32 = 0x6e75_6c6c; // 'null'

/// Whether a descriptor with `item_count` items names no document
/// at all rather than one bare document. A bare descriptor (file
/// URL, alias, …) also reports 0 items and must still be
/// classified, so an unresolvable one keeps its notice; likewise
/// a list/record holding items is content, however malformed for
/// an open-documents event, and keeps its notice(s).
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn is_empty_descriptor(descriptor_type: u32, item_count: isize) -> bool {
    item_count <= 0 && matches!(descriptor_type, TYPE_AE_LIST | TYPE_AE_RECORD | TYPE_NULL)
}

/// Classify the URL strings extracted from one open-documents
/// event. `None` is an entry that did not resolve to a URL at all
/// (broken alias, non-file descriptor); a URL that is not a local
/// file path is likewise skipped — both with a notice naming what
/// was not opened, in event order. An empty or whitespace-only
/// string names no document at all, so it is ignored rather than
/// noticed: an event carrying only such entries is empty and
/// queues nothing.
///
/// Takes an iterator so a huge event is classified entry by entry
/// instead of being materialised first: retained state is capped
/// here, at the same limits [`push_batch`] enforces on the queue,
/// and every entry past a cap is counted in one overflow summary
/// (which `push_batch` folds further when the queue already holds
/// earlier batches) instead of allocating a path or notice per
/// excess entry. Skipped notices are bounded escaped lines from
/// birth — the raw URL is untrusted text that may sit in the
/// deferred queue, so it must not retain control/bidi characters
/// or unbounded length until render time.
pub fn classify_open_document_urls(
    urls: impl IntoIterator<Item = Option<String>>,
) -> OpenDocumentsBatch {
    let mut batch = OpenDocumentsBatch::default();
    let mut overflow = 0usize;
    for url in urls {
        // No document was named; not a skipped document either.
        if matches!(&url, Some(url) if url.trim().is_empty()) {
            continue;
        }
        let skipped = match url {
            Some(url) => match file_url_to_path(&url) {
                Some(path) => {
                    if batch.paths.len() < MAX_QUEUED_PATHS {
                        batch.paths.push(path);
                    } else {
                        overflow = overflow.saturating_add(1);
                    }
                    continue;
                }
                None => format!("{url} could not be opened as a local file."),
            },
            None => "A document sent by the Finder could not be resolved to a local file \
                     and was not opened."
                .to_string(),
        };
        if batch.skipped.len() < MAX_QUEUED_SKIPPED {
            batch
                .skipped
                .push(crate::dialog_text::bounded_display_line(&skipped));
        } else {
            overflow = overflow.saturating_add(1);
        }
    }
    if overflow > 0 {
        batch.skipped.push(overflow_notice(overflow));
    }
    batch
}

/// Convert a `file:` URL string (as `NSURL.absoluteString` spells it)
/// to a filesystem path. Percent-escapes decode to raw bytes, kept
/// verbatim on Unix (a non-UTF-8 name is legal there and the document
/// layer takes `&Path`); anything that is not a local `file:` URL —
/// another scheme, a non-localhost host, a relative URL, or an
/// embedded NUL — yields `None` so the caller can skip that entry
/// instead of opening a mangled path. Off Unix the decoded bytes
/// must additionally be valid UTF-8, as there is no byte-path form
/// to keep them in. A trailing-separator (or trailing `/.`)
/// spelling heals to the named file/folder itself, as launcher
/// entry paths already do: verbatim, `a.mcr/` fails the drop
/// planner's metadata probe on a regular file and the opened
/// document is turned away as not found.
pub fn file_url_to_path(url: &str) -> Option<PathBuf> {
    // URL schemes and host names are case-insensitive; `NSURL`
    // normally lower-cases both, but do not depend on it.
    let rest = url.get(7..).filter(|_| {
        url.get(..7)
            .is_some_and(|scheme| scheme.eq_ignore_ascii_case("file://"))
    })?;
    // `file:///path` and `file://localhost/path` are the local forms
    // LaunchServices produces; `file://host/path` names another
    // machine and must not be opened as a local path.
    let path = if rest
        .get(..10)
        .is_some_and(|host| host.eq_ignore_ascii_case("localhost/"))
    {
        format!("/{}", &rest[10..])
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
    // Cap the allocation as well as the result: a crafted URL must
    // not size the decode buffer before the length check below.
    let mut decoded = Vec::with_capacity(bytes.len().min(MAX_DOCUMENT_PATH_BYTES + 1));
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = path.get(i + 1..i + 3)?;
            // `u8::from_str_radix` accepts a leading `+`, so `%+f`
            // would decode to a control byte and open a mangled
            // path instead of being skipped as malformed; a percent
            // escape is exactly two hex digits.
            if !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
                return None;
            }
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
        if decoded.len() > MAX_DOCUMENT_PATH_BYTES {
            return None;
        }
    }
    if decoded.is_empty() || decoded.contains(&0) {
        return None;
    }
    #[cfg(unix)]
    let path = {
        use std::os::unix::ffi::OsStringExt;
        PathBuf::from(std::ffi::OsString::from_vec(decoded))
    };
    #[cfg(not(unix))]
    let path = PathBuf::from(String::from_utf8(decoded).ok()?);
    Some(crate::launcher::heal_trailing_separator_path(&path))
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
    use objc2::{define_class, msg_send, sel, MainThreadMarker, MainThreadOnly};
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
                    let batch = batch_from_event(event);
                    super::queue_open_documents(batch);
                }));
            }
        }
    );

    /// Extract the batch from a `kAEOpenDocuments` descriptor: the
    /// direct object is a list of file-URL (or alias) descriptors.
    /// Entries that do not resolve to a local file URL become
    /// skipped notices (see `classify_open_document_urls`) instead
    /// of vanishing — the drop planner downstream only names paths
    /// it actually receives.
    fn batch_from_event(event: &NSAppleEventDescriptor) -> super::OpenDocumentsBatch {
        let Some(direct) = event.paramDescriptorForKeyword(KEY_DIRECT_OBJECT) else {
            return super::OpenDocumentsBatch::default();
        };
        // A single document may arrive as a bare descriptor rather
        // than a one-item list. A list entry that cannot even be
        // read back counts as one unresolved document. An empty
        // list/record (or a null direct object) names no document
        // at all: it must not fall through to the bare-descriptor
        // path and queue a notice for nothing.
        let count = direct.numberOfItems();
        if super::is_empty_descriptor(direct.descriptorType(), count) {
            super::OpenDocumentsBatch::default()
        } else if count > 0 {
            // Classify lazily entry by entry: collecting the URLs
            // first would materialise the whole event before the
            // retained-state caps in `classify_open_document_urls`
            // get a chance to bound it. An entry that is itself an
            // empty list/record (or null) names no document, so it
            // maps to the blank entry the classifier ignores; a
            // non-empty record entry is malformed content and
            // still resolves to nothing, keeping its notice.
            super::classify_open_document_urls((1..=count).map(|index| {
                let item = direct.descriptorAtIndex(index)?;
                if super::is_empty_descriptor(item.descriptorType(), item.numberOfItems()) {
                    return Some(String::new());
                }
                item.fileURLValue()
                    .and_then(|url| url.absoluteString())
                    .map(|text| text.to_string())
            }))
        } else {
            super::classify_open_document_urls(std::iter::once(
                direct
                    .fileURLValue()
                    .and_then(|url| url.absoluteString())
                    .map(|text| text.to_string()),
            ))
        }
    }

    pub fn install() {
        // Apple Events are delivered on the main thread; startup
        // calls this from there. If somehow not, skip WITHOUT
        // consuming the Once, so a later call from the main thread
        // can still register — a consumed Once would drop every
        // Finder open for the life of the process.
        let Some(mtm) = MainThreadMarker::new() else {
            return;
        };
        static INSTALL: Once = Once::new();
        INSTALL.call_once(|| {
            // The handler must outlive the process: NSAppleEventManager
            // does not retain it. Leak one instance deliberately —
            // it is a few dozen bytes with no Drop, registered once.
            // define_class! types have no `new`; allocate, set the
            // (empty) ivars, then call NSObject's `init`.
            let handler: Retained<OpenDocumentsHandler> =
                unsafe { msg_send![super(OpenDocumentsHandler::alloc(mtm).set_ivars(())), init] };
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
            file_url_to_path("file:///Users/a/My%20Macro%20%C4%91%E1%BA%B9p.mcr"),
            Some(PathBuf::from("/Users/a/My Macro đẹp.mcr"))
        );
        // An escaped percent sign stays a percent sign.
        assert_eq!(
            file_url_to_path("file:///tmp/100%25.mcr"),
            Some(PathBuf::from("/tmp/100%.mcr"))
        );
    }

    #[test]
    fn file_url_scheme_and_localhost_are_case_insensitive() {
        assert_eq!(
            file_url_to_path("FILE://LOCALHOST/Users/a/macro.mcr"),
            Some(PathBuf::from("/Users/a/macro.mcr"))
        );
        assert_eq!(
            file_url_to_path("File:///Users/a/macro.mcr"),
            Some(PathBuf::from("/Users/a/macro.mcr"))
        );
        // A host that merely starts with "localhost" is not local.
        assert_eq!(file_url_to_path("file://localhost.evil/x.mcr"), None);
    }

    #[test]
    fn classify_names_every_unresolved_entry() {
        let batch = classify_open_document_urls([
            Some("file:///tmp/a.mcr".to_string()),
            Some("file://otherhost/share/b.mcr".to_string()),
            None,
            Some("file:///tmp/bad%zz.mcr".to_string()),
        ]);
        assert_eq!(batch.paths, vec![PathBuf::from("/tmp/a.mcr")]);
        assert_eq!(batch.skipped.len(), 3, "{:?}", batch.skipped);
        assert!(
            batch.skipped[0].contains("otherhost"),
            "{:?}",
            batch.skipped
        );
        assert!(batch.skipped[1].contains("could not be resolved"));
        assert!(batch.skipped[2].contains("bad%zz"), "{:?}", batch.skipped);
    }

    /// An event naming no document is a no-op, never a notice:
    /// no entries at all, and entries that are empty or
    /// whitespace-only, classify to an empty batch that the queue
    /// drops. Blank entries beside a real document add nothing,
    /// while a genuinely unresolved entry (`None`, a non-local
    /// URL) keeps its notice.
    #[test]
    fn classify_empty_event_is_noop() {
        assert_eq!(
            classify_open_document_urls([]),
            OpenDocumentsBatch::default()
        );
        assert_eq!(
            classify_open_document_urls([
                Some(String::new()),
                Some("   ".to_string()),
                Some("\t\n".to_string()),
            ]),
            OpenDocumentsBatch::default()
        );
        let batch = classify_open_document_urls([
            Some("  ".to_string()),
            Some("file:///tmp/a.mcr".to_string()),
            Some(String::new()),
            None,
        ]);
        assert_eq!(batch.paths, vec![PathBuf::from("/tmp/a.mcr")]);
        assert_eq!(batch.skipped.len(), 1, "{:?}", batch.skipped);
        assert!(batch.skipped[0].contains("could not be resolved"));
        // And the empty batch queues nothing.
        let mut queue = Vec::new();
        push_batch(&mut queue, classify_open_document_urls([Some(" ".into())]));
        assert!(queue.is_empty());
    }

    /// `numberOfItems` is 0 both for an empty list/record and for
    /// a bare single-document descriptor; only the former (and a
    /// null descriptor) names no document. A bare descriptor must
    /// still be classified so a broken alias keeps its notice,
    /// and a list/record holding items is content — however
    /// malformed for this event — so it is never empty and its
    /// entries keep their notices.
    #[test]
    fn empty_descriptor_is_list_record_or_null_with_no_items() {
        assert!(is_empty_descriptor(TYPE_AE_LIST, 0));
        assert!(is_empty_descriptor(TYPE_AE_RECORD, 0));
        assert!(is_empty_descriptor(TYPE_NULL, 0));
        // 'furl' / 'alis': bare documents, 0 items by definition.
        assert!(!is_empty_descriptor(0x6675_726c, 0));
        assert!(!is_empty_descriptor(0x616c_6973, 0));
        assert!(!is_empty_descriptor(TYPE_AE_LIST, 1));
        assert!(!is_empty_descriptor(TYPE_AE_RECORD, 1));
        assert!(!is_empty_descriptor(TYPE_AE_RECORD, 2));
        assert!(!is_empty_descriptor(TYPE_NULL, 2));
    }

    /// Percent-escapes that decode to non-UTF-8 bytes stay verbatim
    /// on Unix: the name is legal there and the document layer takes
    /// `&Path`, so the Finder open must not be refused (or mangled).
    #[cfg(unix)]
    #[test]
    fn file_url_percent_decodes_non_utf8_verbatim() {
        use std::os::unix::ffi::OsStringExt;
        let expected = PathBuf::from(std::ffi::OsString::from_vec(
            b"/tmp/bad-\xff-name.mcr".to_vec(),
        ));
        assert_eq!(
            file_url_to_path("file:///tmp/bad-%ff-name.mcr"),
            Some(expected)
        );
    }

    #[test]
    fn drain_is_deferred_by_modal_welcome_or_transport() {
        assert!(should_drain_open_documents(false, false, false));
        assert!(!should_drain_open_documents(true, false, false));
        // The Welcome flag alone (pre-count window) must defer
        // on its own or the Finder file opens behind it.
        assert!(!should_drain_open_documents(false, true, false));
        assert!(!should_drain_open_documents(false, false, true));
    }

    #[test]
    fn queue_caps_merge_batches_and_count_overflow_paths() {
        let mut queue = Vec::new();
        for i in 0..MAX_QUEUED_BATCHES + 2 {
            push_batch(
                &mut queue,
                OpenDocumentsBatch {
                    paths: vec![PathBuf::from(format!("/tmp/{i}.mcr"))],
                    skipped: Vec::new(),
                },
            );
        }
        assert_eq!(queue.len(), MAX_QUEUED_BATCHES);
        // The two excess batches merged into the last, in order.
        let last = queue.last().unwrap();
        assert_eq!(last.paths.len(), 3);
        assert_eq!(last.paths[2], PathBuf::from("/tmp/17.mcr"));

        let mut queue = Vec::new();
        push_batch(
            &mut queue,
            OpenDocumentsBatch {
                paths: (0..MAX_QUEUED_PATHS + 3)
                    .map(|i| PathBuf::from(format!("/tmp/{i}.mcr")))
                    .collect(),
                skipped: Vec::new(),
            },
        );
        assert_eq!(queue[0].paths.len(), MAX_QUEUED_PATHS);
        assert!(
            queue[0].skipped[0].contains("3 more"),
            "{:?}",
            queue[0].skipped
        );
        // Empty batches never queue.
        push_batch(&mut queue, OpenDocumentsBatch::default());
        assert_eq!(queue.len(), 1);
    }

    /// Skipped notices are retained queue state just like paths:
    /// repeated events arriving while draining is deferred must not
    /// grow them without limit. Excess notices collapse into one
    /// counted summary instead of vanishing or accumulating.
    #[test]
    fn queue_caps_skipped_notices_and_counts_overflow() {
        let skipped_batch = |range: std::ops::Range<usize>| OpenDocumentsBatch {
            paths: Vec::new(),
            skipped: range.map(|i| format!("doc{i} was not opened.")).collect(),
        };
        let total_skipped =
            |queue: &[OpenDocumentsBatch]| queue.iter().map(|b| b.skipped.len()).sum::<usize>();

        let mut queue = Vec::new();
        push_batch(&mut queue, skipped_batch(0..200));
        push_batch(&mut queue, skipped_batch(200..400));
        assert_eq!(total_skipped(&queue), MAX_QUEUED_SKIPPED);
        assert_eq!(queue[0].skipped[0], "doc0 was not opened.");
        let summary = queue.last().unwrap().skipped.last().unwrap();
        assert!(summary.contains("145 more"), "{summary}");

        // Further events while still deferred only grow the count.
        push_batch(&mut queue, skipped_batch(400..410));
        assert_eq!(total_skipped(&queue), MAX_QUEUED_SKIPPED);
        let summary = queue
            .iter()
            .flat_map(|b| &b.skipped)
            .find(|s| s.contains("more document(s)"))
            .unwrap();
        assert!(summary.contains("155 more"), "{summary}");

        // A queue filled exactly to the cap with named notices has
        // no summary slot yet: the next overflow replaces the last
        // named notice, counting it too, and later overflow only
        // grows that summary.
        let mut queue = Vec::new();
        push_batch(&mut queue, skipped_batch(0..MAX_QUEUED_SKIPPED));
        push_batch(
            &mut queue,
            skipped_batch(MAX_QUEUED_SKIPPED..MAX_QUEUED_SKIPPED + 3),
        );
        assert_eq!(total_skipped(&queue), MAX_QUEUED_SKIPPED);
        let summary = queue.last().unwrap().skipped.last().unwrap();
        assert!(summary.contains("4 more"), "{summary}");
        push_batch(
            &mut queue,
            skipped_batch(MAX_QUEUED_SKIPPED + 3..MAX_QUEUED_SKIPPED + 5),
        );
        assert_eq!(total_skipped(&queue), MAX_QUEUED_SKIPPED);
        let summary = queue.last().unwrap().skipped.last().unwrap();
        assert!(summary.contains("6 more"), "{summary}");
    }


    /// Retained state is capped at classify time, not only once
    /// the batch reaches the queue: a huge event must not allocate
    /// a path/notice per excess entry, and the excess is counted
    /// exactly (paths and skipped alike) in one summary that
    /// `push_batch` can fold further.
    #[test]
    fn classify_caps_retained_entries_and_counts_overflow() {
        let urls = (0..MAX_QUEUED_PATHS + 10)
            .map(|i| Some(format!("file:///tmp/{i}.mcr")))
            .chain((0..MAX_QUEUED_SKIPPED + 7).map(|_| None));
        let batch = classify_open_document_urls(urls);
        assert_eq!(batch.paths.len(), MAX_QUEUED_PATHS);
        assert_eq!(batch.paths[0], PathBuf::from("/tmp/0.mcr"));
        // Named notices cap at the queue limit; the summary after
        // them stands for every excess entry of both kinds.
        assert_eq!(batch.skipped.len(), MAX_QUEUED_SKIPPED + 1);
        let summary = batch.skipped.last().unwrap();
        assert!(summary.contains("17 more"), "{summary}");
        // Queueing the batch enforces the exact cap, count intact.
        let mut queue = Vec::new();
        push_batch(&mut queue, batch);
        let total: usize = queue.iter().map(|b| b.skipped.len()).sum();
        assert_eq!(total, MAX_QUEUED_SKIPPED);
        let accounted: usize = queue
            .iter()
            .flat_map(|b| &b.skipped)
            .map(|s| notice_document_count(s))
            .sum();
        assert_eq!(accounted, MAX_QUEUED_SKIPPED + 17);
    }

    /// A skipped notice is a bounded escaped line from birth: the
    /// raw URL is untrusted text retained in the deferred queue,
    /// so controls/bidi must not survive verbatim and an extreme
    /// URL must not retain unbounded length.
    #[test]
    fn classify_bounds_and_escapes_skipped_notices() {
        let evil = format!(
            "file://otherhost/{}\nforged\u{202e}line.mcr",
            "a".repeat(5000)
        );
        let batch = classify_open_document_urls([Some(evil)]);
        assert_eq!(batch.skipped.len(), 1);
        let notice = &batch.skipped[0];
        assert!(notice.chars().count() <= 384, "{}", notice.chars().count());
        assert!(!notice.contains('\n'), "{notice}");
        assert!(!notice.contains('\u{202e}'), "{notice}");
        assert!(
            notice.ends_with("could not be opened as a local file."),
            "{notice}"
        );
    }

    /// A decoded path past the retained-length cap is skipped
    /// (with the usual notice) instead of queued verbatim; a path
    /// at the cap still converts.
    #[test]
    fn file_url_rejects_overlong_path() {
        let at_cap = format!("file:///{}", "a".repeat(MAX_DOCUMENT_PATH_BYTES - 1));
        assert!(file_url_to_path(&at_cap).is_some());
        let over_cap = format!("file:///{}", "a".repeat(MAX_DOCUMENT_PATH_BYTES));
        assert_eq!(file_url_to_path(&over_cap), None);
        // Percent-escapes count decoded, not spelled: an encoded
        // path at the cap converts even though its URL is longer.
        let encoded = format!("file:///{}", "%61".repeat(MAX_DOCUMENT_PATH_BYTES - 1));
        assert!(file_url_to_path(&encoded).is_some());
    }

    /// A trailing-separator (or trailing `/.`) spelling of a macro
    /// file must heal to the file itself, as launcher entry paths
    /// already do: verbatim, the drop planner's metadata probe
    /// fails on a regular file spelled `a.mcr/` and the document
    /// the user opened is turned away as "could not be found".
    /// The root keeps its separator (there it is the path), and a
    /// folder spelling heals to the folder, which the planner
    /// still names as a folder.
    #[test]
    fn file_url_heals_trailing_separator_spelling() {
        for url in [
            "file:///tmp/a.mcr/",
            "file:///tmp/a.mcr//",
            "file:///tmp/a.mcr/.",
            "file:///tmp/a.mcr%2F",
            "file://localhost/tmp/a.mcr/",
        ] {
            // Compare the verbatim spelling, not `Path` equality:
            // component-wise equality already ignores the trailing
            // separator, but the stored spelling is what the
            // metadata probe (and the recent list) sees.
            let path = file_url_to_path(url).unwrap();
            assert_eq!(path.as_os_str(), "/tmp/a.mcr", "{url}");
        }
        assert_eq!(file_url_to_path("file:///").unwrap().as_os_str(), "/");
        assert_eq!(
            file_url_to_path("file:///tmp/folder/").unwrap().as_os_str(),
            "/tmp/folder"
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
            // A leading `+` is not a hex digit: `%+f` must be
            // skipped as malformed, not decoded to a control byte.
            "file:///tmp/bad%+f.mcr",
            "file:///tmp/bad%f+.mcr",
            "file:///tmp/nul%00.mcr",
            "",
        ] {
            assert_eq!(file_url_to_path(url), None, "{url}");
        }
    }

    /// Filename identity through the URL spelling: a literal `+`
    /// is a plus (file URLs are not form-encoded), and encoded
    /// `?`/`#` are filename characters, not a query/fragment —
    /// only the literal delimiters rejected above are. Getting
    /// either wrong opens a different file than the one named.
    #[test]
    fn file_url_keeps_plus_and_encoded_delimiters_verbatim() {
        assert_eq!(
            file_url_to_path("file:///tmp/a+b.mcr"),
            Some(PathBuf::from("/tmp/a+b.mcr"))
        );
        assert_eq!(
            file_url_to_path("file://localhost/tmp/what%3F%23.mcr"),
            Some(PathBuf::from("/tmp/what?#.mcr"))
        );
    }

    /// The global queue the shell tick drains: empty batches
    /// never pend (Welcome must not be suppressed by a no-op
    /// event), batches drain oldest first, and draining empties
    /// the queue so a later tick does not reopen the same files.
    /// No other test touches the global queue.
    #[test]
    fn global_queue_pends_and_drains_oldest_first() {
        let _ = drain_open_documents();
        queue_open_documents(OpenDocumentsBatch::default());
        assert!(!has_pending_open_documents());
        let make_first = || OpenDocumentsBatch {
            paths: vec![PathBuf::from("/tmp/first.mcr")],
            skipped: Vec::new(),
        };
        let make_second = || OpenDocumentsBatch {
            paths: vec![PathBuf::from("/tmp/second.mcr")],
            skipped: vec!["third was not opened.".to_string()],
        };
        queue_open_documents(make_first());
        queue_open_documents(make_second());
        assert!(has_pending_open_documents());
        assert_eq!(
            drain_open_documents(),
            vec![make_first(), make_second()]
        );
        assert!(!has_pending_open_documents());
        assert!(drain_open_documents().is_empty());
    }

    /// The path cap is queue-wide, not per batch: paths already
    /// queued behind a modal count against the room a later
    /// batch gets, and the excess is counted in that batch's
    /// summary rather than displacing the earlier documents.
    #[test]
    fn queue_path_cap_counts_paths_already_queued() {
        let mut queue = Vec::new();
        push_batch(
            &mut queue,
            OpenDocumentsBatch {
                paths: (0..200)
                    .map(|i| PathBuf::from(format!("/tmp/early{i}.mcr")))
                    .collect(),
                skipped: Vec::new(),
            },
        );
        push_batch(
            &mut queue,
            OpenDocumentsBatch {
                paths: (0..100)
                    .map(|i| PathBuf::from(format!("/tmp/late{i}.mcr")))
                    .collect(),
                skipped: Vec::new(),
            },
        );
        let total: usize = queue.iter().map(|b| b.paths.len()).sum();
        assert_eq!(total, MAX_QUEUED_PATHS);
        assert_eq!(queue[0].paths.len(), 200);
        assert_eq!(queue[1].paths.len(), MAX_QUEUED_PATHS - 200);
        assert_eq!(
            queue[1].paths[0],
            PathBuf::from("/tmp/late0.mcr"),
            "the later batch keeps its earliest paths, in order"
        );
        let summary = queue[1].skipped.last().unwrap();
        assert!(summary.contains("44 more"), "{summary}");
    }

    /// Duplicate deliveries are kept, not de-duplicated here:
    /// the drop planner opens the first macro and names every
    /// other path, so collapsing a repeated path in the queue
    /// would silently swallow a document the user was promised
    /// a notice for.
    #[test]
    fn classify_keeps_duplicate_paths_for_the_planner_notice() {
        let batch = classify_open_document_urls([
            Some("file:///tmp/a.mcr".to_string()),
            Some("file:///tmp/a.mcr".to_string()),
            Some("file://localhost/tmp/a.mcr".to_string()),
        ]);
        assert_eq!(
            batch.paths,
            vec![
                PathBuf::from("/tmp/a.mcr"),
                PathBuf::from("/tmp/a.mcr"),
                PathBuf::from("/tmp/a.mcr"),
            ]
        );
        assert!(batch.skipped.is_empty(), "{:?}", batch.skipped);
    }
}
