//! Compile-to-EXE (internal design notes E5, option (a)) — a Rust-built runner
//! template replaces the specified behaviour `extp.etl` .NET assembly.
//!
//! Layout of a compiled exe, appended after the `openrecorder-run` template
//! bytes (self-extracting, our own design — the specified behaviour patched a
//! `MacroRecorder.MacroText.txt` embedded resource with Mono.Cecil, which has
//! no Rust equivalent):
//!
//! ```text
//! <openrecorder-run executable bytes>
//! PAYLOAD_MAGIC
//! u64 LE payload length
//! <payload: serialize_with_trailer() output — command lines + trailer>
//! ```
//!
//! [`compile_macro`] is the the specification port (30-command trial cap
//! included — gated on the `licensed` flag like the specified `verifyResult`
//! check). [`play_payload`] is the
//! the specification port: split the trailer, parse the commands,
//! play through [`PlaybackEngine`] on the real OS backend (only the
//! playback-prompt role is headless).

use std::path::Path;

use anyhow::{bail, Context, Result};
use openrecorder_engine as eng;

pub mod cli;
pub(crate) mod config_dir;
/// Shared-directory creation with extreme-umask owner-access
/// heal, shared with the UI crate's autostart registration
/// (XDG autostart/icon dirs, macOS `LaunchAgents`) so the
/// semantics cannot drift between surfaces; see
/// `config_dir::ensure_shared_dir`.
pub use config_dir::ensure_shared_dir;
pub mod file_assoc;
mod playback_strip;
pub(crate) mod runner_prompt;
pub mod scheduler;
pub mod ui_scale;

/// Most chars one rendered display line may carry (see
/// [`bounded_display_line`]). Matches the UI notice-line and
/// engine warning-line caps.
pub(crate) const MAX_DISPLAY_LINE_CHARS: usize = eng::display_text::MAX_DISPLAY_LINE_CHARS;

/// Render untrusted display text (an argv value, a path from the
/// command line or a store, a scheduled macro's file name, or an
/// error string embedding one) as one bounded escaped line for
/// stderr, a prompt, or a dialog body, sharing the engine/UI
/// rendering ([`eng::display_text`]) so the invisible-character
/// set cannot drift between surfaces: verbatim, a newline could
/// forge extra log/dialog lines, a control/escape sequence
/// could drive the terminal, a bidi override could visually
/// reorder its own message, an invisible or blank-placeholder
/// char could hide inside it or impersonate a space, and an
/// extreme-length value would hand either surface an unbounded
/// body. Newline/CR/tab render as `\n`/`\r`/`\t`; other
/// controls, line/paragraph separators, bidi controls, the soft
/// hyphen, tag chars outside a flag sequence and blank
/// placeholders outside their script (Hangul fillers, the
/// braille blank, stray variation selectors) render as
/// `\u{...}`; an isolated zero-width char (the zero-width
/// space, the word joiner, a mid-string BOM, a joiner outside
/// joining context) escapes the same way instead of dropping,
/// so a name differing from a plain one only by such a char
/// cannot impersonate it in a log line, while a ZWNJ/ZWJ in
/// joining context renders as written (an emoji sequence or
/// complex-script word in a path must not decompose).
/// Script-context
/// spelling (a subdivision-flag tag sequence, braille/Hangul
/// blanks beside their script, a variation selector after a
/// base) renders as written. An over-long line is elided in the
/// middle — head and tail (where a path's file name sits)
/// survive, marked with an ellipsis — so the result is at most
/// [`MAX_DISPLAY_LINE_CHARS`] chars however long the input.
/// Ordinary short text renders exactly as before. Display only:
/// callers keep using the verbatim value, and text that is
/// deliberately multi-line or macro-authored (usage/help, prompt
/// and message-box bodies) is NOT routed through here.
pub fn bounded_display_line(text: &str) -> String {
    eng::display_text::bounded_display_line(text, eng::display_text::BoundedLineMode::KeepJoining)
}

/// [`bounded_display_line`] for a path: an ordinary path renders
/// exactly as `path.display()`.
pub(crate) fn bounded_path_line(path: &Path) -> String {
    bounded_display_line(&path.display().to_string())
}

/// [`bounded_display_line`] for an error value: OS/parser errors
/// can embed the untrusted path or source line verbatim, so the
/// error half needs the same bounding as a separately-named path.
pub(crate) fn bounded_error_line(error: &dyn std::fmt::Display) -> String {
    bounded_display_line(&error.to_string())
}

/// Context chars examined past a verbatim display cut so a
/// grapheme cluster straddling it is seen whole (or known to run
/// past the slack, which drops it whole just the same). Matches
/// the engine rendered-line cut slack.
const GRAPHEME_CUT_SLACK_CHARS: usize = 64;

/// Longest prefix of `text` within `max_chars` chars that does
/// not split a grapheme cluster, for the verbatim message /
/// prompt / label surfaces that cap macro-authored text but keep
/// it as written (unlike [`bounded_display_line`], nothing is
/// escaped or folded, and the caller keeps its own budget and
/// truncation marker). Text that fits returns whole. A cluster
/// straddling the budget — a combining sequence, a
/// regional-indicator pair, an emoji joiner sequence, a flag tag
/// sequence — drops whole instead of leaving half of itself
/// against the caller's marker; a head ending in a joiner drops
/// that cluster whole too (the joiner would dangle against the
/// marker), as does a flag base plus tag chars with no cancel
/// tag (an invisible partial flag). Only the head window plus
/// [`GRAPHEME_CUT_SLACK_CHARS`] context chars is segmented,
/// however long `text` is.
pub fn grapheme_safe_head(text: &str, max_chars: usize) -> &str {
    use unicode_segmentation::UnicodeSegmentation;
    if max_chars == 0 {
        return "";
    }
    // Whole text fits: verbatim, joiner-ending cluster included.
    if text.char_indices().nth(max_chars).is_none() {
        return text;
    }
    let window_end = text
        .char_indices()
        .nth(max_chars + GRAPHEME_CUT_SLACK_CHARS)
        .map(|(idx, _)| idx)
        .unwrap_or(text.len());
    // Cluster boundary byte offsets in the window, ascending.
    let mut boundaries = vec![0usize];
    let mut boundary_chars = vec![0usize];
    let mut chars = 0usize;
    for (byte, cluster) in text[..window_end].grapheme_indices(true) {
        chars += cluster.chars().count();
        boundaries.push(byte + cluster.len());
        boundary_chars.push(chars);
    }
    let mut cut = boundaries
        .iter()
        .zip(&boundary_chars)
        .filter(|&(_, &count)| count <= max_chars)
        .map(|(&byte, _)| byte)
        .last()
        .unwrap_or(0);
    loop {
        let head = &text[..cut];
        let Some(last) = head.chars().next_back() else {
            return head;
        };
        if matches!(last, '\u{200c}' | '\u{200d}') {
            // Back off to the start of the joiner's cluster, not
            // just past the joiner itself.
            cut = boundaries
                .iter()
                .copied()
                .filter(|&byte| byte < cut)
                .last()
                .unwrap_or(0);
            continue;
        }
        if ('\u{e0020}'..='\u{e007e}').contains(&last) {
            // Tag chars after a flag base with no cancel tag in
            // the head: a partial flag, dropped whole. (A
            // complete sequence ends in the cancel tag and
            // stays; stray tags with no flag base stay verbatim.)
            let mut i = cut;
            while let Some(c) = text[..i].chars().next_back() {
                if ('\u{e0020}'..='\u{e007e}').contains(&c) {
                    i -= c.len_utf8();
                } else {
                    break;
                }
            }
            if i < cut && text[..i].chars().next_back() == Some('\u{1f3f4}') {
                cut = i - '\u{1f3f4}'.len_utf8();
                continue;
            }
        }
        return head;
    }
}

/// Suffix of `text` starting at or after byte offset `start`
/// (a char boundary) that does not split a grapheme cluster:
/// when `start` lands inside a cluster, the suffix starts after
/// it, so a middle-elided tail never opens with an orphan
/// combining mark, half a regional-indicator pair, the remainder
/// of an emoji joiner sequence or stray flag tag chars. A
/// `start` already on a boundary returns `&text[start..]`
/// verbatim. Only [`GRAPHEME_CUT_SLACK_CHARS`] chars before
/// `start` are segmented for context (the caller passes an
/// already-bounded suffix); a regional-indicator run reaching
/// past that slack has unknown pairing parity, so the tail's
/// leading indicators drop rather than risk a boxed orphan.
pub fn grapheme_safe_tail(text: &str, start: usize) -> &str {
    use unicode_segmentation::UnicodeSegmentation;
    let mut start = start.min(text.len());
    while start > 0 && !text.is_char_boundary(start) {
        start -= 1;
    }
    if start == 0 {
        return text;
    }
    let slack_start = text[..start]
        .char_indices()
        .rev()
        .nth(GRAPHEME_CUT_SLACK_CHARS - 1)
        .map(|(idx, _)| idx)
        .unwrap_or(0);
    let offset = start - slack_start;
    let window = &text[slack_start..];
    // Smallest cluster boundary at or after the naive start.
    let mut cut = window.len();
    for (byte, cluster) in window.grapheme_indices(true) {
        if byte >= offset {
            cut = byte;
            break;
        }
        if byte + cluster.len() >= offset {
            cut = byte + cluster.len();
            break;
        }
    }
    let mut tail_start = slack_start + cut;
    let is_indicator = |c: char| ('\u{1f1e6}'..='\u{1f1ff}').contains(&c);
    if text[tail_start..].chars().next().is_some_and(is_indicator) {
        // Pairing parity is only known when the indicator run
        // before the naive start ends within the slack.
        let run_before = text[..start]
            .chars()
            .rev()
            .take_while(|&c| is_indicator(c))
            .take(GRAPHEME_CUT_SLACK_CHARS + 1)
            .count();
        if run_before > GRAPHEME_CUT_SLACK_CHARS {
            while let Some(c) = text[tail_start..].chars().next() {
                if !is_indicator(c) {
                    break;
                }
                tail_start += c.len_utf8();
            }
        }
    }
    &text[tail_start..]
}

/// Separator between the runner template bytes and the appended payload.
/// Chosen to be vanishingly unlikely inside a binary or `.mcr` text; the
/// extractor validates the length trailer and requires the payload to end
/// exactly at EOF (or at a recognized overlay boundary — see
/// [`extract_embedded_payload`]), so accidental in-file occurrences are
/// rejected.
pub const PAYLOAD_MAGIC: &[u8] = b"\n-- openrecorder-rs compiled macro payload v1 --\n";

/// Marker bytes every `openrecorder-run` build carries in its image so
/// [`compile_commands`] can verify a `--runner` template really IS the
/// runner — the analogue of the specified
/// `AssemblyDefinition.ReadAssembly` + `GetResByName` throwing when the
/// template is not the expected assembly. `openrecorder-run` keeps the
/// bytes alive via `black_box` in `main`; `compile_commands` itself also
/// references the constant, so the bytes land in the runner's `.rodata`
/// through the shared rlib object as well.
pub const RUNNER_TEMPLATE_MARKER: &[u8] = b"openrecorder-rs:openrecorder-run:runner-template:v1";

/// Byte length of the little-endian u64 payload length following the magic.
const PAYLOAD_LEN_SIZE: usize = 8;

/// Largest runner template [`compile_commands`] will load. The template
/// is the `openrecorder-run` binary (tens of MB in release, ~400 MB in
/// debug), so the bound sits well above any real build while still
/// stopping an endless stream from being read into RAM without limit
/// (a device such as `/dev/zero` is rejected before the read — see
/// [`open_capped_input`]).
pub const MAX_RUNNER_TEMPLATE_BYTES: u64 = 512 * 1024 * 1024;

/// Largest compiled exe [`compile_commands`] will emit: a runner
/// template (bounded above) plus a macro payload (bounded by the
/// engine's [`eng::mcr::MAX_MACRO_FILE_BYTES`], the same cap the
/// engine text reader applies to a plain `.mcr`), framed by
/// [`PAYLOAD_MAGIC`] and its length field. The framing counts:
/// without it the largest template plus the largest payload framed
/// into an exe 57 bytes over this cap, so compile could report
/// success for a file the runner then refused to read back.
/// Public so a caller that must ask before overwriting (the compile
/// CLI's prompt) can run [`ensure_compile_within_reader_cap`] with
/// the real bound before asking.
pub const MAX_COMPILED_EXE_BYTES: u64 = eng::mcr::MAX_MACRO_FILE_BYTES
    + MAX_RUNNER_TEMPLATE_BYTES
    + PAYLOAD_MAGIC.len() as u64
    + PAYLOAD_LEN_SIZE as u64;

/// Extra bytes past [`MAX_COMPILED_EXE_BYTES`] the payload readers
/// accept for a post-compile overlay: signing a compiled exe
/// (Authenticode certificate table, Mach-O code-signature blob) or
/// wrapping it appends data AFTER the embedded payload, which
/// [`extract_embedded_payload`] already tolerates — but an exe
/// compiled exactly at the cap grew past the reader cap the moment
/// it was signed, so the runner refused a file compile had
/// reported success for. The allowance is reader-side only:
/// compile still refuses to EMIT past [`MAX_COMPILED_EXE_BYTES`],
/// so the headroom cannot be spent on a larger template/payload
/// and then signed over the read cap again. 16 MiB sits far above
/// any real signature blob (kilobytes to tens of kilobytes) while
/// keeping the whole-file read bounded.
pub const COMPILED_EXE_OVERLAY_ALLOWANCE_BYTES: u64 = 16 * 1024 * 1024;

/// Largest compiled-exe file the payload readers will load: the
/// compile cap plus the post-compile overlay allowance above.
pub const MAX_COMPILED_EXE_READ_BYTES: u64 =
    MAX_COMPILED_EXE_BYTES + COMPILED_EXE_OVERLAY_ALLOWANCE_BYTES;

fn file_too_large(path: &Path, what: &str, cap: u64, known_len: Option<u64>) -> std::io::Error {
    let size = match known_len {
        Some(len) => format!("{len} bytes"),
        None => format!("more than {cap} bytes"),
    };
    std::io::Error::new(
        std::io::ErrorKind::InvalidData,
        format!(
            "{what} is too large: {} ({size}, limit {cap} bytes)",
            bounded_path_line(path)
        ),
    )
}

/// What a capped CLI input probed as before the open. The opened
/// file must still be the same kind (see [`open_capped_input`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CappedInputKind {
    Regular,
    Fifo,
}

fn not_regular_input(path: &Path, what: &str) -> std::io::Error {
    std::io::Error::new(
        std::io::ErrorKind::InvalidInput,
        format!("{what} is not a regular file: {}", bounded_path_line(path)),
    )
}

/// Probe a capped CLI input's kind, failing fast on a path that is
/// neither a regular file nor a FIFO: a device (`/dev/zero`, a
/// terminal, a symlink repointed at either), a socket or a directory
/// would otherwise stream without end, wait for terminal input, or
/// fail with a bare OS read error — after the cap-sized read in the
/// `/dev/zero` case. A missing path (or dangling symlink) probes as
/// `None` so its error stays the OS "not found" from the open.
///
/// FIFOs are the one deliberate exception, unlike the engine text
/// reader the GUI/launcher paths use: the CLI byte readers are how
/// `--play /dev/stdin` and a piped macro keep working (a FIFO there
/// blocks until its writer finishes, by design, and the byte cap
/// bounds the stream). `/dev/stdin` therefore keeps working when
/// stdin is a pipe or a redirected regular file, and fails fast when
/// it is a terminal. The metadata probe itself never blocks on a
/// FIFO/device/socket.
fn probe_capped_input_kind(path: &Path, what: &str) -> std::io::Result<Option<CappedInputKind>> {
    if let Ok(md) = std::fs::metadata(path) {
        if md.is_file() {
            return Ok(Some(CappedInputKind::Regular));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::FileTypeExt as _;
            if md.file_type().is_fifo() {
                return Ok(Some(CappedInputKind::Fifo));
            }
        }
        return Err(not_regular_input(path, what));
    }
    Ok(None)
}

/// Open a capped CLI input, judging the OPENED file against the
/// probed kind before any byte is read. The probe alone left a swap
/// window: a regular file replaced by a FIFO between probe and open
/// parked the plain blocking `open` until a writer appeared (the
/// byte cap never got to bound anything), and one replaced by a
/// character device parked the read on terminal input. So a probed
/// regular (or unprobeable) path opens `O_NONBLOCK` — a swapped-in
/// FIFO/device cannot park the open — and must still be a regular
/// file once opened; only a probed FIFO keeps the blocking open
/// that waits for its writer, and it too must still be a FIFO once
/// opened, so a device swapped in behind it is rejected before the
/// read. On Windows the opened handle is judged by `GetFileType`
/// instead (see [`ensure_opened_disk_or_pipe`]).
fn open_capped_input(path: &Path, what: &str) -> std::io::Result<std::fs::File> {
    let probed = probe_capped_input_kind(path, what)?;
    open_capped_input_judged(path, what, probed)
}

/// [`open_capped_input`] with the probed kind supplied — the seam
/// its swap test uses to model a path replaced after the probe.
fn open_capped_input_judged(
    path: &Path,
    what: &str,
    probed: Option<CappedInputKind>,
) -> std::io::Result<std::fs::File> {
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        // `O_NONBLOCK`: Linux/Android spell it 0o4000, the BSDs and
        // macOS 0x0004. A probed FIFO is exempt — its blocking open
        // is the wait-for-writer the piped-macro path relies on, and
        // clearing the flag after a non-blocking open would not
        // restore it (a read with no writer yet reports EOF).
        #[cfg(any(target_os = "linux", target_os = "android"))]
        const O_NONBLOCK: i32 = 0o4000;
        #[cfg(not(any(target_os = "linux", target_os = "android")))]
        const O_NONBLOCK: i32 = 0x0004;
        if probed != Some(CappedInputKind::Fifo) {
            opts.custom_flags(O_NONBLOCK);
        }
    }
    #[cfg(not(unix))]
    let _ = probed;
    let file = opts.open(path)?;
    ensure_opened_disk_or_pipe(&file, path, what)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileTypeExt as _;
        let md = file.metadata()?;
        let opened = if md.is_file() {
            Some(CappedInputKind::Regular)
        } else if md.file_type().is_fifo() {
            Some(CappedInputKind::Fifo)
        } else {
            None
        };
        // Same kind as probed, or a regular file that appeared
        // after an unprobeable path: anything else was swapped in
        // behind the probe and must not be read (or waited on).
        let accepted = match (probed, opened) {
            (Some(p), Some(o)) => p == o,
            (None, Some(CappedInputKind::Regular)) => true,
            _ => false,
        };
        if !accepted {
            return Err(not_regular_input(path, what));
        }
    }
    Ok(file)
}

/// Win32 `FILE_TYPE_*` classification for the CLI byte readers:
/// a disk file reads, and so does a named pipe — the Windows
/// twin of the FIFO allowance above, a piped macro bounded by
/// the same caps. A character device (`FILE_TYPE_CHAR`, 2:
/// `CON`, `COM1`, `NUL`, ...) would park the read on
/// terminal/serial input or stream without end, and
/// `FILE_TYPE_UNKNOWN` (0, also `GetFileType`'s failure report)
/// is not waved through. The `FILE_TYPE_REMOTE` bit (0x8000)
/// is masked off so a macro on a network share still loads.
/// Pure (raw `u32`, no Win32 types) so the table is testable
/// on any platform.
#[cfg(any(windows, test))]
fn windows_file_type_is_disk_or_pipe(file_type: u32) -> bool {
    const FILE_TYPE_DISK: u32 = 0x0001;
    const FILE_TYPE_PIPE: u32 = 0x0003;
    const FILE_TYPE_REMOTE: u32 = 0x8000;
    matches!(
        file_type & !FILE_TYPE_REMOTE,
        FILE_TYPE_DISK | FILE_TYPE_PIPE
    )
}

/// Fail fast when an opened CLI input is a Windows character
/// device or of unknown type (see
/// [`windows_file_type_is_disk_or_pipe`]): the path-metadata
/// probe in [`open_capped_input`] cannot see the
/// difference, since `std` calls devices `is_file()` there.
/// Opening a device/pipe itself does not park (a busy pipe
/// fails the open), so judging the handle before the first
/// read is in time. A no-op off Windows, where the probe plus
/// the opened-file metadata already judge the kind.
fn ensure_opened_disk_or_pipe(
    file: &std::fs::File,
    path: &Path,
    what: &str,
) -> std::io::Result<()> {
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle as _;
        // SAFETY: `file` owns a live handle for the call's
        // duration; `GetFileType` only queries it.
        let file_type = unsafe {
            windows_sys::Win32::Storage::FileSystem::GetFileType(
                file.as_raw_handle() as windows_sys::Win32::Foundation::HANDLE
            )
        };
        if !windows_file_type_is_disk_or_pipe(file_type) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("{what} is not a regular file: {}", bounded_path_line(path)),
            ));
        }
    }
    #[cfg(not(windows))]
    {
        let _ = (file, path, what);
    }
    Ok(())
}

/// Read `path` whole, but never more than `cap` bytes into RAM: a
/// regular file already known to exceed the cap fails from its
/// metadata without being read, and a FIFO or a file still growing
/// is cut off after `cap + 1` bytes and reported as too large.
/// On Windows the metadata probe cannot tell a character device
/// from a regular file (`std` calls both `is_file()`), so the
/// opened handle is judged by `GetFileType` before the read (see
/// [`ensure_opened_disk_or_pipe`]).
/// Oversize input is an error, never a silent truncation — playing or
/// compiling only the head of a macro would run the wrong commands.
/// Devices, sockets and directories fail fast before the open (see
/// [`open_capped_input`]).
fn read_bytes_capped(path: &Path, what: &str, cap: u64) -> std::io::Result<Vec<u8>> {
    use std::io::Read as _;
    let file = open_capped_input(path, what)?;
    if let Ok(meta) = file.metadata() {
        if meta.is_file() && meta.len() > cap {
            return Err(file_too_large(path, what, cap, Some(meta.len())));
        }
    }
    let mut bytes = Vec::new();
    file.take(cap.saturating_add(1)).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > cap {
        return Err(file_too_large(path, what, cap, None));
    }
    Ok(bytes)
}

/// Read a plain macro file's bytes under the engine's macro-size cap
/// ([`eng::mcr::MAX_MACRO_FILE_BYTES`]) — the compile-input twin of
/// the engine text reader's bound, for callers that need the raw
/// bytes (non-UTF-8 paths, BOM sniffing via `decode_csharp_bytes`).
pub fn read_macro_file_bytes(path: &Path) -> std::io::Result<Vec<u8>> {
    read_macro_bytes_capped(path, eng::mcr::MAX_MACRO_FILE_BYTES)
}

/// [`read_macro_file_bytes`] with an explicit cap (the seam its tests
/// use, so they need no huge file).
fn read_macro_bytes_capped(path: &Path, cap: u64) -> std::io::Result<Vec<u8>> {
    read_bytes_capped(path, "macro file", cap)
}

/// Read a runnable payload file's bytes (`--play <file>`,
/// `openrecorder-run <file>`): plain macro / `.mcrpack` text under
/// the engine macro cap, a compiled exe under
/// [`MAX_COMPILED_EXE_READ_BYTES`] (template + framing + payload,
/// plus the post-compile signing-overlay allowance). The executable
/// magic sniff is the same gate [`payload_from_bytes`] applies, so a
/// text file can never claim the larger exe allowance.
pub fn read_payload_file_bytes(path: &Path) -> std::io::Result<Vec<u8>> {
    read_payload_bytes_capped(
        path,
        eng::mcr::MAX_MACRO_FILE_BYTES,
        MAX_COMPILED_EXE_BYTES,
        COMPILED_EXE_OVERLAY_ALLOWANCE_BYTES,
    )
}

/// [`read_payload_file_bytes`] with explicit caps (test seam):
/// `exe_cap` is the compile-emit cap and `overlay_allowance` the
/// reader-side headroom past it, granted only to executable-magic
/// files — a text file never claims it.
fn read_payload_bytes_capped(
    path: &Path,
    text_cap: u64,
    exe_cap: u64,
    overlay_allowance: u64,
) -> std::io::Result<Vec<u8>> {
    use std::io::Read as _;
    // Same fail-fast as `read_bytes_capped`, before the sniff read:
    // a device/socket/directory must not be read (or waited on) at
    // all; a FIFO macro still streams under the caps below.
    let mut file = open_capped_input(path, "macro file")?;
    // Sniff the executable magic first so the applicable cap is known
    // before the body is read (a regular file over its cap then fails
    // from metadata, unread). A short read at EOF just means a file
    // under 4 bytes, which the magic gate treats as text anyway.
    let mut prefix = [0u8; 4];
    let mut prefix_len = 0;
    while prefix_len < prefix.len() {
        match file.read(&mut prefix[prefix_len..])? {
            0 => break,
            n => prefix_len += n,
        }
    }
    let is_exe = is_executable_image(&prefix[..prefix_len]);
    let (what, cap) = if is_exe {
        (
            "compiled macro file",
            exe_cap.saturating_add(overlay_allowance),
        )
    } else {
        ("macro file", text_cap)
    };
    if let Ok(meta) = file.metadata() {
        if meta.is_file() && meta.len() > cap {
            return Err(file_too_large(path, what, cap, Some(meta.len())));
        }
    }
    let mut bytes = prefix[..prefix_len].to_vec();
    let remaining = cap.saturating_add(1).saturating_sub(prefix_len as u64);
    file.take(remaining).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > cap {
        return Err(file_too_large(path, what, cap, None));
    }
    Ok(bytes)
}

/// Trial-build command cap — the specification truncates to the first
/// 30 commands when unlicensed. [`compile_commands`] applies it only when
/// `licensed == false` (the specified `verifyResult != OK` gate).
pub const TRIAL_COMMAND_LIMIT: usize = 30;

/// `MessageBox` text for the trial cap, surfaced on stderr instead.
pub const TRIAL_LIMIT_MESSAGE: &str =
    "Only the first 30 commands will be compiled in the trial version";

/// What [`compile_macro`] did — mirrors the information the specified `Compile`
/// method surfaces through dialogs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompileReport {
    /// Commands in the source `.mcr`.
    pub total_commands: usize,
    /// Commands actually embedded (after the trial cap).
    pub compiled_commands: usize,
    /// Whether the 30-command trial cap truncated the macro.
    pub truncated: bool,
}

/// `template_bytes + PAYLOAD_MAGIC + u64 LE len + payload`.
pub fn append_payload(template: &[u8], payload: &[u8]) -> Vec<u8> {
    let mut out =
        Vec::with_capacity(template.len() + PAYLOAD_MAGIC.len() + PAYLOAD_LEN_SIZE + payload.len());
    out.extend_from_slice(template);
    out.extend_from_slice(PAYLOAD_MAGIC);
    out.extend_from_slice(&(payload.len() as u64).to_le_bytes());
    out.extend_from_slice(payload);
    out
}

/// Recover the appended payload from compiled-exe bytes. Two passes over
/// the magic occurrences (each scanned right-to-left so the real appended
/// magic — which precedes the payload — is found before any magic the
/// payload text itself contains):
///
/// 1. **Strict**: accept the first occurrence whose length field lands
///    the payload end exactly on EOF or on the Authenticode
///    certificate-table start ([`pe_signed_payload_end`]). This is the
///    precise framing check and is tried first so payloads containing
///    magic-like bytes can't false-positive.
/// 2. **Overlay-tolerant**: accept the first (rightmost) occurrence
///    whose `payload_start + len <= EOF` — i.e. the payload ends where
///    its own length says and ANY trailing bytes are ignored. The
///    specified's Cecil resource-swap lives INSIDE the PE image, so it is
///    immune to arbitrary post-image overlays (concatenated files,
///    non-Authenticode signature schemes, installer wrappers, Mach-O
///    `codesign` blobs); this pass is this implementation's analogue. It only runs
///    when the strict pass found nothing, so a payload that already
///    validates exactly is never reinterpreted.
pub fn extract_embedded_payload(bytes: &[u8]) -> Option<&[u8]> {
    extract_payload_pass(bytes, false).or_else(|| extract_payload_pass(bytes, true))
}

fn extract_payload_pass(bytes: &[u8], allow_trailing_overlay: bool) -> Option<&[u8]> {
    // Authenticode signing (and other overlay tools) append data AFTER
    // the payload — the PKCS#7 certificate table lives at end-of-file,
    // pointed to by `IMAGE_DIRECTORY_ENTRY_SECURITY` (a file offset,
    // not an RVA). The specified behaviour is immune (Cecil patches a manifest
    // resource inside the PE); mirror that by also accepting the
    // payload when it ends where the certificate table begins.
    let signed_end = pe_signed_payload_end(bytes);
    let mut search_from = bytes.len();
    while let Some(pos) = find_magic(&bytes[..search_from]) {
        let len_off = pos + PAYLOAD_MAGIC.len();
        if len_off + PAYLOAD_LEN_SIZE <= bytes.len() {
            // `usize::try_from` instead of `as usize`: on 32-bit targets
            // an oversized u64 length must reject this occurrence
            // rather than truncate and land on a bogus end.
            let Ok(payload_len) = usize::try_from(u64::from_le_bytes(
                bytes[len_off..len_off + PAYLOAD_LEN_SIZE].try_into().ok()?,
            )) else {
                search_from = pos;
                continue;
            };
            let start = len_off + PAYLOAD_LEN_SIZE;
            let lands_at = |end: usize| start.checked_add(payload_len) == Some(end);
            let exact = lands_at(bytes.len());
            let signed = signed_end.is_some_and(lands_at);
            // Overlay pass: the payload need only fit before EOF —
            // trailing bytes (signature blobs, concatenated data) are
            // ignored like the specified in-PE resource read.
            let overlaid = allow_trailing_overlay
                && start
                    .checked_add(payload_len)
                    .is_some_and(|end| end <= bytes.len());
            if exact || signed || overlaid {
                return Some(&bytes[start..start + payload_len]);
            }
        }
        // This occurrence didn't validate — keep looking earlier ones.
        search_from = pos;
    }
    None
}

/// Offset where the embedded payload ends in a signed PE image — i.e.
/// where the certificate table begins. The security directory's
/// "VirtualAddress" field is a FILE offset; when the table reaches EOF
/// exactly (`file_offset + size == len`) that offset is authoritative.
/// Otherwise fall back to `len - size` (overlay-tolerant). Returns
/// `None` for non-PE input or an absent/empty entry.
fn pe_signed_payload_end(bytes: &[u8]) -> Option<usize> {
    // DOS header: e_lfanew at 0x3C.
    if bytes.len() < 0x40 || &bytes[..2] != b"MZ" {
        return None;
    }
    let pe_off = u32::from_le_bytes(bytes[0x3C..0x40].try_into().ok()?) as usize;
    // PE signature + COFF header (20 bytes) + optional header magic.
    if pe_off.checked_add(4 + 20 + 2)? > bytes.len() {
        return None;
    }
    if &bytes[pe_off..pe_off + 4] != b"PE\0\0" {
        return None;
    }
    let opt_off = pe_off + 4 + 20;
    let magic = u16::from_le_bytes(bytes[opt_off..opt_off + 2].try_into().ok()?);
    // Data directories start at optional-header offset 96 (PE32) / 112
    // (PE32+); security is index 4 -> +32 bytes into the directory array.
    let dd_base = match magic {
        0x10B => opt_off + 96,
        0x20B => opt_off + 112,
        _ => return None,
    };
    // NumberOfRvaAndSizes sits 4 bytes before the directory array;
    // index 4 requires >= 5 entries. The optional header may be
    // truncated before the directory array — bound every read.
    let num_dirs = u32::from_le_bytes(bytes.get(dd_base - 4..dd_base)?.try_into().ok()?);
    if num_dirs < 5 {
        return None;
    }
    let sec = dd_base.checked_add(4 * 8)?;
    if sec + 8 > bytes.len() {
        return None;
    }
    let file_offset = u32::from_le_bytes(bytes[sec..sec + 4].try_into().ok()?) as usize;
    let size = u32::from_le_bytes(bytes[sec + 4..sec + 8].try_into().ok()?) as usize;
    if size == 0 {
        return None;
    }
    // The security directory's file offset is authoritative whenever
    // the table is present — even when a (technically invalid)
    // trailing overlay follows the signature. `len - size` is only a
    // fallback for entries whose offset is unusable. The claimed table
    // must also fit inside the file — a crafted offset+size pair that
    // runs past EOF would otherwise bless a mid-file payload end.
    if file_offset > 0
        && file_offset < bytes.len()
        && file_offset
            .checked_add(size)
            .is_some_and(|end| end <= bytes.len())
    {
        Some(file_offset)
    } else {
        bytes.len().checked_sub(size).filter(|&e| e > 0)
    }
}

/// Last occurrence of `PAYLOAD_MAGIC` — the appended trailer always
/// wins over a magic-looking string inside an earlier payload.
///
/// `memchr::memmem::rfind` (SIMD) instead of
/// `slice::windows().rposition()`: the old scan compared a 47-byte
/// window at EVERY offset, which on a ~400MB debug `openrecorder-run`
/// binary with NO payload spun for 10s+ per pass in debug builds and
/// made `openrecorder-run` (bare or with a file arg) miss its 30s
/// test timeout (BUILD-2b). Same last-occurrence semantics, ~100ms
/// for the same input.
fn find_magic(haystack: &[u8]) -> Option<usize> {
    memchr::memmem::rfind(haystack, PAYLOAD_MAGIC)
}

/// Whether `bytes` start with a known executable-image magic — PE (`MZ`),
/// ELF, Mach-O (32/64-bit, both endians) or a FAT/universal binary.
/// Used to (a) gate payload extraction so plain text files can't be
/// mistaken for compiled exes, and (b) sanity-check the `--runner`
/// template before embedding (the specified
/// `AssemblyDefinition.ReadAssembly` threw on non-assemblies).
fn is_executable_image(bytes: &[u8]) -> bool {
    // The PE signature is only two bytes: a compiled exe truncated
    // to `MZ` / `MZ\x90` is still an executable image, not macro
    // text. The old blanket `len >= 4` gate let those through —
    // compile reported success with zero commands for the binary
    // input, and the runner decoded it as text and exited 0
    // silently. The other magics are four bytes and keep the
    // length requirement via `starts_with` itself.
    bytes.starts_with(b"MZ")
        || (bytes.len() >= 4
            && (bytes.starts_with(b"\x7fELF")
                || bytes.starts_with(&[0xfe, 0xed, 0xfa, 0xce])
                || bytes.starts_with(&[0xfe, 0xed, 0xfa, 0xcf])
                || bytes.starts_with(&[0xce, 0xfa, 0xed, 0xfe])
                || bytes.starts_with(&[0xcf, 0xfa, 0xed, 0xfe])
                || bytes.starts_with(&[0xca, 0xfe, 0xba, 0xbe])
                || bytes.starts_with(&[0xbe, 0xba, 0xfe, 0xca])
                || bytes.starts_with(&[0xca, 0xfe, 0xba, 0xbf])
                || bytes.starts_with(&[0xbf, 0xba, 0xfe, 0xca])))
}

/// Where a runnable payload's text came from — decides the parse mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PayloadSource {
    /// Lifted from a compiled exe's appended section (or the runner's own
    /// exe): tolerant per-line parse, `extp_etl`
    /// `ReadCommandsFromMultilineString` compatibility.
    CompiledExe,
    /// `.mcrpack` text passed as a file argument (`serialize_with_trailer`
    /// output): `abortkey=` trailer lines are consumed as playback
    /// settings, the remaining text gets the strict `ReadCommandsFromFile`
    /// parse — `<int> : ` delay prefixes honoured, first malformed line
    /// aborts.
    RawMcrPack,
    /// Plain `.mcr` text passed as a file argument: NO trailer extraction —
    /// every line goes through the strict parse, so a stray `abortkey=`
    /// line is an unknown-command error exactly like the specified
    /// file-open path (`ReadCommandsFromFile` has no trailer concept).
    RawMcr,
}

/// Interpret raw file bytes as a runnable payload: compiled exe -> extract
/// the appended section (an executable image with no embedded payload is
/// an error, never raw text); anything else -> the bytes ARE the payload text.
/// Non-exe bytes default to [`PayloadSource::RawMcrPack`]; callers that
/// know the file name should refine to [`PayloadSource::RawMcr`] for a
/// `.mcr` extension (see [`read_payload_file`]). The returned
/// [`PayloadSource`] tells the caller which parse mode applies.
pub fn payload_from_bytes(bytes: &[u8]) -> Result<(String, PayloadSource)> {
    // The specified behaviour `new StreamReader(stream)` decodes UTF-8 with U+FFFD
    // replacement and never fails on byte content — same for the
    // non-compiled file branch.
    //
    // Extraction is gated on executable-image magic: a compiled exe is
    // ALWAYS `openrecorder-run` bytes + overlay, so it starts with PE /
    // ELF / Mach-O magic. Without the gate, a crafted TEXT file
    // containing `PAYLOAD_MAGIC + u64len + text` at EOF would be
    // misclassified `CompiledExe` — tolerant per-line parse plus
    // `abortkey=` trailer extraction — bypassing the strict
    // `ReadCommandsFromFile` parse a `.mcr`/`.mcrpack` must get.
    if is_executable_image(bytes) {
        if let Some(payload) = extract_embedded_payload(bytes) {
            return Ok((
                eng::mcr::decode_csharp_bytes(payload),
                PayloadSource::CompiledExe,
            ));
        }
        // An executable image WITHOUT an embedded payload is not a
        // compiled macro (foreign exe, or a compiled exe whose payload
        // was truncated/corrupted). Falling through to the raw-text
        // path decoded the binary as macro text: unknown lines were
        // skipped, so `openrecorder-run /bin/true` exited 0 silently
        // having played nothing — and any command-looking string inside
        // the binary would actually have been played. Fail like the
        // bare runner does ("No embedded macro found.", exit 1).
        bail!("No embedded macro found.");
    }
    Ok((
        eng::mcr::decode_csharp_bytes(bytes),
        PayloadSource::RawMcrPack,
    ))
}

/// Outcome of the tolerant compiled-runner parse: the commands that
/// parsed, plus every malformed line (as `line {n}: {message} ({raw})`).
pub struct TolerantParseOutcome {
    pub commands: Vec<eng::SharedCommand>,
    /// Lines whose KNOWN keyword failed to parse (e.g. `DELAY : notanint`).
    /// Unknown lines are NOT listed here — they are skipped silently,
    /// exactly like the strict parser's `Ok(None)` handling.
    pub malformed: Vec<String>,
}

/// Tolerant per-line parse for the compiled-runner/self-payload path.
/// Unlike [`eng::mcr::parse_commands`] this does NOT apply the
/// `<int> : ` delay prefix and DOES trim each line — matching the
/// runner's per-line `CreateFromCommandString(line.Trim())` loop.
///
/// Unknown lines are dropped silently: the reference `extp_etl` would
/// crash here (`Add(null)` → NRE), but the strict `ReadCommandsFromFile`
/// path already skips them under the never-crash policy
/// (internal design notes E5/L-residuals), so the runner does the same.
///
/// A MALFORMED line is different (APP-4): a known keyword whose fields
/// fail to parse (e.g. `DELAY : notanint` — the specified `int.Parse`
/// throw). It is reported in [`TolerantParseOutcome::malformed`] instead
/// of being dropped: the caller must refuse to play the payload, so a
/// corrupt compiled exe fails loudly with exit 1 and plays NOTHING —
/// the specified observable outcome (crash, nothing played) minus the
/// crash. Reachable only via hand-edited or damaged payloads — compiled
/// exes emit well-formed lines.
pub fn parse_commands_tolerant(text: &str) -> TolerantParseOutcome {
    let mut commands = Vec::new();
    let mut malformed = Vec::new();
    // extp_etl the specification splits the payload on `"\n"` ONLY (not
    // `StreamReader.ReadLine`) — a lone `\r` stays inside the line and
    // is removed by the per-line `Trim()` below.
    for (i, line) in text.split('\n').enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        match eng::mcr::parse_command_string_default(trimmed) {
            Ok(Some(parsed)) => commands.push(parsed.command),
            // `Ok(None)` = unknown keyword — skipped, never-crash compatibility.
            Ok(None) => {}
            // `parse_command_string_default` always reports `line == 1`;
            // the real 1-based line number comes from the enumeration.
            // Truncated like `ParseError`'s Display: a corrupt payload
            // line can be arbitrarily long and this string lands on
            // stderr / in a dialog verbatim.
            Err(e) => malformed.push(bounded_display_line(&format!(
                "line {}: {} (`{}`)",
                i + 1,
                eng::mcr::truncate_error_text(&e.message),
                eng::mcr::truncate_error_text(&e.line_text)
            ))),
        }
    }
    TolerantParseOutcome {
        commands,
        malformed,
    }
}

/// Snapshot of the compile output taken when the overwrite
/// decision was made (the CLI prompt, a save dialog's confirm, or
/// the start of [`compile_commands`] when the caller made no
/// earlier decision).
///
/// The compile write is tmp+rename and the tmp write can take a
/// while (the runner template is large), so without a snapshot
/// the rename silently clobbered whatever occupied the output
/// path by then: a file created after a "no existing output"
/// check (a concurrent compile to the same `-o` was the common
/// case — last writer won with no prompt), or a different file
/// swapped in after the user confirmed overwriting the old one.
/// [`compile_commands_with_expectation`] re-verifies the snapshot
/// before writing and again immediately before the rename, and
/// fails instead of clobbering when the output appeared, was
/// replaced, or changed in place since the snapshot. The
/// application-binary and hard-link guards run regardless.
///
/// [`CompileOutputExpectation::any_for`] is the `--force` form:
/// the caller pre-authorized replacing whatever file is there
/// when the rename lands — appearing or changing after the
/// force decision is still replaced, by design — so no
/// identity check applies (the application-binary / hard-link
/// guards still do). The landing path is still pinned,
/// though: the rename goes to the path resolved when the
/// compile starts, final link and parent-directory links
/// alike, so a link retargeted during the tmp write would
/// otherwise report success for the output path while the exe
/// landed on the old target (or, for a parent link, silently
/// created the exe in the new directory, orphaning the tmp
/// written through the old spelling) and the link pointed at
/// an untouched different file.
///
/// Residual race, stated plainly: when the snapshot found no
/// file, the final rename is a no-replace rename
/// (`renameat2(RENAME_NOREPLACE)` on Linux, `renamex_np`
/// `RENAME_EXCL` on macOS, `MoveFileExW` without
/// `REPLACE_EXISTING` on Windows), so a file appearing at any
/// point up to the rename itself fails the compile instead of
/// being clobbered; on a platform/filesystem without that
/// primitive the code falls back to re-check + rename and a
/// narrow window remains. When the snapshot found a file, no
/// portable compare-and-replace exists, so a swap landing
/// between the final verification and the rename (a window of
/// a few syscalls, after the whole tmp write) can still be
/// clobbered — the application-binary and hard-link re-checks
/// in that same window still apply. The parent directory
/// itself is pinned by identity (unix) and, on Linux/macOS,
/// held open so the tmp creation, rename and cleanup are
/// fd-relative inside it: a parent renamed away and replaced
/// at its spelling is refused before the rename (tmp removed
/// where it lives, replacement untouched), and a swap in the
/// final window is caught by a post-rename identity check
/// and reported instead of success. Where the parent cannot
/// be opened or the platform has no fd-relative form, the
/// identity checks still apply on unix and the spelling
/// behaviour is otherwise unchanged.
#[derive(Debug, Clone)]
pub struct CompileOutputExpectation {
    state: CompileOutputState,
    /// Identity of the landing path's parent directory when
    /// the snapshot was taken ((device, inode) on unix,
    /// (volume serial, file index) on Windows). The
    /// landing spelling alone cannot see the parent directory
    /// itself being renamed away and replaced by a fresh
    /// directory at the same spelling: the spelling compares
    /// equal against itself, a confirmed file in the renamed
    /// directory read as "deleted since confirmation", and
    /// the exe silently landed in the replacement. Pinning
    /// the parent identity makes that a clean refusal like a
    /// retargeted link. `None` when no snapshot path was
    /// given ([`CompileOutputExpectation::any`]), the parent
    /// did not exist / could not be identified at capture,
    /// or the platform has no identity form; the
    /// compile-start landing check in `CompileLanding`
    /// still pins the parent from compile start where an
    /// identity can be read.
    parent_identity: Option<(u64, u64)>,
}

/// Identity of `effective`'s parent directory (see
/// [`CompileOutputExpectation::parent_identity`]): (device,
/// inode) on unix, (volume serial, file index) on Windows.
/// Windows previously pinned nothing, so a parent directory
/// renamed away and replaced mid-compile landed the exe in
/// the replacement under a success message (and a confirmed
/// file in the renamed directory could be silently
/// "replaced" in the new one); the identity checks in
/// `verify` / `CompileLanding` now run there too, even
/// though the tmp/rename themselves stay spelling-based.
fn compile_parent_identity(effective: &Path) -> Option<(u64, u64)> {
    let parent = match effective.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let md = std::fs::metadata(parent).ok()?;
        md.is_dir().then_some((md.dev(), md.ino()))
    }
    #[cfg(windows)]
    {
        // Zero desired access: identity needs no read right
        // on the directory (a write-only parent still pins),
        // and any failure yields `None` — the old spelling
        // behaviour — rather than a guess. A zero file index
        // (FAT) is likewise unknown, matching
        // `windows_same_file`.
        let (_handle, info) = windows_open_identity_access(parent, 0)?;
        use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_DIRECTORY;
        if info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY == 0 {
            return None;
        }
        let index = (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow);
        (index != 0).then_some((u64::from(info.dwVolumeSerialNumber), index))
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = parent;
        None
    }
}

#[derive(Debug, Clone)]
enum CompileOutputState {
    /// `--force`: replace whatever file occupies the output.
    /// `effective` pins the landing path (final link and
    /// parent-directory links resolved) the rename must land
    /// on when it could be resolved at capture time, so a
    /// retargeted link is refused instead of the exe landing
    /// on the old target under a success message for the link
    /// path; `None` (the path-less
    /// [`CompileOutputExpectation::any`]) pins nothing.
    Any {
        effective: Option<std::path::PathBuf>,
    },
    /// The output could not be stat'ed at capture time
    /// (permission error): no identity check is possible, and
    /// the compile's own guards / rename surface the real
    /// error. A resolved target is still pinned like `Any`;
    /// a symlink loop resolves to nothing and stays `None`
    /// (the verify-time resolve then errors cleanly).
    Unknown {
        effective: Option<std::path::PathBuf>,
    },
    /// No file at the landing path when captured.
    Missing { effective: std::path::PathBuf },
    /// A file existed when captured; only that exact file —
    /// same identity, length and modification time — may be
    /// replaced.
    Existing {
        effective: std::path::PathBuf,
        identity: Option<(u64, u64)>,
        len: u64,
        modified: Option<std::time::SystemTime>,
    },
}

/// The path a compile rename actually lands on: the final
/// link resolved, then parent-directory links resolved
/// through the deepest existing ancestor. Resolving only the
/// final component kept spellings like `linkdir/out.exe`, so
/// a parent link retargeted after the overwrite decision
/// compared equal against itself — the compile created the
/// exe in the new directory unasked, and retargeted
/// mid-write it orphaned the tmp in the old directory (the
/// guard's removal path resolved into the new one) while
/// reporting a generic write error. Pinning and writing
/// beside the landing path makes every retarget a clean
/// refusal with the tmp removable where it was created.
fn resolve_compile_landing(output: &Path) -> std::io::Result<std::path::PathBuf> {
    let target = eng::resolve_symlink_target(output)?;
    let landing = normalized_symlink_aware(&target);
    // Windows `canonicalize` (inside the ancestor resolution)
    // returns the verbatim `\\?\` form; strip it back to the
    // ordinary spelling so the tmp/rename paths stay the ones
    // the rest of the writer already handles.
    #[cfg(windows)]
    {
        let spelled = landing.to_string_lossy();
        if let Some(rest) = spelled.strip_prefix(r"\\?\UNC\") {
            return Ok(std::path::PathBuf::from(format!(r"\\{rest}")));
        }
        if let Some(rest) = spelled.strip_prefix(r"\\?\") {
            return Ok(std::path::PathBuf::from(rest));
        }
    }
    Ok(landing)
}

impl CompileOutputExpectation {
    /// Snapshot `output` as it is right now. Call this when the
    /// overwrite decision is made — before showing the prompt, so
    /// a swap while the user reads it is also caught — and pass
    /// the snapshot to [`compile_commands_with_expectation`].
    pub fn capture(output: &Path) -> Self {
        let mut parent_identity = None;
        let state = match resolve_compile_landing(output) {
            Ok(effective) => {
                parent_identity = compile_parent_identity(&effective);
                match std::fs::metadata(&effective) {
                    Ok(md) => CompileOutputState::Existing {
                        identity: file_identity(&effective, &md),
                        len: md.len(),
                        modified: md.modified().ok(),
                        effective,
                    },
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                        CompileOutputState::Missing { effective }
                    }
                    Err(_) => CompileOutputState::Unknown {
                        effective: Some(effective),
                    },
                }
            }
            Err(_) => CompileOutputState::Unknown { effective: None },
        };
        Self {
            state,
            parent_identity,
        }
    }

    /// No identity check: replace whatever occupies the output.
    /// Prefer [`CompileOutputExpectation::any_for`] when the
    /// output path is known, so a link retargeted before the
    /// compile starts is refused too; a retarget during the tmp
    /// write is refused for every form, against the target
    /// resolved when the compile started.
    pub fn any() -> Self {
        Self {
            state: CompileOutputState::Any { effective: None },
            parent_identity: None,
        }
    }

    /// The CLI `--force` form for a known `output`: replace
    /// whatever file occupies it, but pin the landing path as
    /// it is right now — a final or parent-directory link
    /// retargeted after this snapshot fails the compile
    /// instead of the rename landing on the old target while
    /// success is reported for the link.
    pub fn any_for(output: &Path) -> Self {
        let effective = resolve_compile_landing(output).ok();
        let parent_identity = effective.as_deref().and_then(compile_parent_identity);
        Self {
            state: CompileOutputState::Any { effective },
            parent_identity,
        }
    }

    /// Re-check the snapshot against the output as it is now.
    /// Returns the landing path the rename must land on
    /// and whether that rename must be no-replace (the snapshot
    /// was checked and no file is there now, so a file appearing
    /// before the rename must fail it, not be clobbered).
    ///
    /// A symlinked output stays a symlink: the exe lands on the
    /// resolved target (a dangling link creates it), like the
    /// specified `asm.Write` truncating through the link.
    /// Renaming over the link path would silently replace it
    /// with a regular file and leave the target stale. Errors
    /// name the user-facing output path.
    fn verify(&self, output: &Path) -> Result<(std::path::PathBuf, bool)> {
        let effective = resolve_compile_landing(output)
            .with_context(|| format!("cannot write {}", bounded_path_line(output)))?;
        // The parent directory itself was renamed away and
        // replaced at the same spelling since the snapshot:
        // the landing spelling is unchanged, so only the
        // pinned parent identity sees it. Refuse for every
        // form, `--force` included — force pre-authorizes
        // replacing the file, not landing in a different
        // directory than the one the decision named.
        if let Some(pinned_parent) = self.parent_identity {
            if compile_parent_identity(&effective) != Some(pinned_parent) {
                bail!(
                    "output changed since the overwrite check: {} — \
                     re-run to confirm overwriting the current file",
                    bounded_path_line(output)
                );
            }
        }
        let (captured_effective, captured) = match &self.state {
            CompileOutputState::Any { effective: pinned }
            | CompileOutputState::Unknown { effective: pinned } => {
                // No identity check, but a pinned resolved target
                // must still be where the rename would land: the
                // tmp exe is written next to the target resolved
                // at compile start, so a link retargeted since
                // the snapshot would leave the exe on the old
                // target and report success for a link that now
                // points elsewhere.
                if let Some(pinned) = pinned {
                    if !paths_eq(
                        &normalized_absolute(&effective),
                        &normalized_absolute(pinned),
                    ) {
                        bail!(
                            "output changed since the overwrite check: {} — \
                             re-run to confirm overwriting the current file",
                            bounded_path_line(output)
                        );
                    }
                }
                return Ok((effective, false));
            }
            CompileOutputState::Missing { effective } => (effective, None),
            CompileOutputState::Existing {
                effective,
                identity,
                len,
                modified,
            } => (effective, Some((*identity, *len, *modified))),
        };
        // The link (or a parent link) was retargeted since the
        // snapshot: the rename would land on a path the overwrite
        // decision never covered.
        if !paths_eq(
            &normalized_absolute(&effective),
            &normalized_absolute(captured_effective),
        ) {
            bail!(
                "output changed since the overwrite check: {} — \
                 re-run to confirm overwriting the current file",
                bounded_path_line(output)
            );
        }
        match std::fs::metadata(&effective) {
            Ok(md) => match captured {
                None => bail!(
                    "output already exists: {} — it appeared after \
                     the overwrite check; re-run to confirm \
                     overwriting it",
                    bounded_path_line(output)
                ),
                Some((identity, len, modified)) => {
                    let identity_changed = matches!(
                        (identity, file_identity(&effective, &md)),
                        (Some(a), Some(b)) if a != b
                    );
                    let modified_changed = matches!(
                        (modified, md.modified().ok()),
                        (Some(a), Some(b)) if a != b
                    );
                    if identity_changed || modified_changed || md.len() != len {
                        bail!(
                            "output changed since the overwrite \
                             check: {} — re-run to confirm \
                             overwriting the current file",
                            bounded_path_line(output)
                        );
                    }
                    Ok((effective, false))
                }
            },
            // Still absent (or deleted since confirmation — nothing
            // left to protect): the rename creates it, and must be
            // no-replace so a file appearing in the remaining
            // window fails instead of being clobbered. Other stat
            // errors fall through to the rename, which surfaces
            // the real error.
            Err(_) => Ok((effective, true)),
        }
    }
}

/// Stable file identity for the expectation snapshot: (device,
/// inode) on unix, (volume serial, file index) on Windows.
/// `None` when the platform/filesystem cannot report one (a
/// zero Windows file index, an unreadable file) — the snapshot
/// then falls back to length + modification time.
fn file_identity(path: &Path, md: &std::fs::Metadata) -> Option<(u64, u64)> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let _ = path;
        Some((md.dev(), md.ino()))
    }
    #[cfg(windows)]
    {
        let _ = md;
        let (_handle, info) = windows_open_identity(path)?;
        let index = (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow);
        (index != 0).then_some((u64::from(info.dwVolumeSerialNumber), index))
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (path, md);
        None
    }
}

/// Compile `input.mcr` into a standalone exe: parse the commands, serialize
/// them with the settings trailer ([`eng::serialize_with_trailer`] — the
/// the specification resource layout), and append the payload to the
/// `openrecorder-run` template binary.
///
/// `licensed` mirrors the specified `verifyResult != VerifyResult.OK` gate —
/// callers pass the persisted licence state (`LicenseChecker` in the UI,
/// `load_license` + `verify_credentials` for the CLI).
pub fn compile_macro(
    input: &Path,
    output: &Path,
    runner_template: &Path,
    settings: &eng::CompiledExeSettings,
    licensed: bool,
) -> Result<CompileReport> {
    // Snapshot before reading the input: the overwrite decision
    // for this call is "whatever is there now", and a file that
    // appears or changes while the input is read must not be
    // clobbered by the rename at the end.
    let expectation = CompileOutputExpectation::capture(output);
    // `File.OpenText` semantics: BOM sniff (UTF-32/16/8) + lossy UTF-8 —
    // `read_to_string` would reject UTF-16 .mcr files outright. Read the
    // BYTES and decode via `decode_csharp_bytes` (the same
    // `decode_stream_reader` `read_text_csharp` uses) instead of
    // `read_text_csharp(&path.to_string_lossy())`: a non-UTF-8 path
    // (legal on Unix, possible via WTF-8 on Windows) would otherwise
    // get U+FFFD baked into the path and fail to open the real file
    // (zmp). The capped byte read takes the `Path` verbatim — no
    // lossy hop — and bounds the input at the engine macro cap, so a
    // huge file or endless stream fails clearly instead of OOMing
    // before the parse cap can apply.
    let bytes = read_macro_file_bytes(input)
        .with_context(|| format!("cannot read {}", bounded_path_line(input)))?;
    ensure_compile_input_not_executable(&bytes, input)?;
    let text = eng::mcr::decode_csharp_bytes(&bytes);
    // `ReadCommandsFromFile` semantics (delay prefix honoured, first bad
    // line aborts) — the compile input is a `.mcr` document, not a
    // runner payload.
    let commands = eng::mcr::parse_commands(&text).map_err(|e| {
        anyhow::anyhow!(
            "cannot parse {}: {}",
            bounded_path_line(input),
            bounded_error_line(&e)
        )
    })?;
    // `-o` naming the input `.mcr` would overwrite the source with exe
    // bytes — the CLI applies this guard too, but this file API is
    // reachable without it.
    ensure_output_differs(input, output)?;
    compile_commands_with_expectation(
        &commands,
        output,
        runner_template,
        settings,
        licensed,
        &expectation,
    )
}

/// Reject an executable image passed as the compile input.
///
/// The input contract is a `.mcr` text document. Lossy-decoding a
/// compiled exe (or any foreign binary) and strict-parsing it as
/// macro text silently skips every unknown binary line, so the
/// compile reported success for whatever command-looking strings
/// happened to be inside the image — commonly zero commands for a
/// compiled exe, whose payload line is glued to the binary length
/// field. That is the input-side twin of the template-side
/// rejection of an already-compiled exe: name the real problem
/// and point at the source `.mcr` instead. The magic gate is the
/// same one [`payload_from_bytes`] applies, so a text file the
/// runner would refuse as an executable is refused here too.
pub fn ensure_compile_input_not_executable(bytes: &[u8], input: &Path) -> Result<()> {
    if is_executable_image(bytes) {
        bail!(
            "input is an executable image, not a .mcr macro: {} — \
             compile the source .mcr instead",
            bounded_path_line(input)
        );
    }
    Ok(())
}

/// Reject a compiled-exe settings pair whose abort and pause
/// chords are the same hotkey.
///
/// The runner registers abort first and the pause registration
/// then fails on the already-held chord, so the compiled exe's
/// pause hotkey would silently never fire — the same dead-hotkey
/// outcome the compile CLI rejects out-of-range VKs for. The
/// Settings dialog forbids assigning the pair, but `--abortkey P`
/// against the default Ctrl+P pause (or a hand-edited settings
/// store) reached the compiler unchecked. [`compile_commands`]
/// applies this for every caller; the CLI also calls it before
/// the overwrite prompt so the user is not asked to confirm a
/// compile that cannot proceed.
///
/// Compares what registration will arm, via the engine's
/// `hotkey_chords_collide`: alias VK spellings of one physical
/// key collapse, modifiers mask to the four real flags (the
/// trailer parser's sanitize), and a side that arms nothing
/// can never conflict — unbound 0, negative or above-byte-range
/// values the trailer writer drops to unbound, and the
/// LWin/RWin codes 91/92, which the writer likewise drops and
/// registration never arms (the Win key is a modifier). The
/// compile CLI rejects an explicit `--abortkey 91` and
/// settings/UI values heal to 0 before reaching here; counting
/// 91/92 as chords here only falsely rejected direct callers
/// minting the pub fields with the same Win code on both
/// sides, for a pair the runner arms as neither.
pub fn ensure_compile_hotkeys_distinct(settings: &eng::CompiledExeSettings) -> Result<()> {
    if eng::hotkey_chords_collide(
        settings.abort_play_key,
        settings.abort_play_key_mod,
        settings.pause_play_key,
        settings.pause_play_key_mod,
    ) {
        bail!(
            "abort and pause hotkeys are the same hotkey — \
             assign different keys or modifiers"
        );
    }
    Ok(())
}

/// [`compile_macro`] for an already-parsed command list — the UI
/// `file.compile-exe` path compiles the live document collection
/// without round-tripping through a temp `.mcr`.
///
/// `licensed` mirrors the specified `verifyResult != VerifyResult.OK` gate:
/// the 30-command cap and reminder only apply to unlicensed builds.
/// Callers pass persisted licence state — the UI's `is_licensed`, the
/// CLI's `load_license` + `verify_credentials`.
pub fn compile_commands(
    commands: &[eng::SharedCommand],
    output: &Path,
    runner_template: &Path,
    settings: &eng::CompiledExeSettings,
    licensed: bool,
) -> Result<CompileReport> {
    // No caller-side overwrite decision: snapshot now, so a file
    // that appears or changes during the template read / tmp
    // write is not clobbered by the final rename. Callers that
    // asked the user earlier (the CLI prompt, the GUI save
    // dialog's overwrite confirm) pass their own earlier
    // snapshot via [`compile_commands_with_expectation`].
    let expectation = CompileOutputExpectation::capture(output);
    compile_commands_with_expectation(
        commands,
        output,
        runner_template,
        settings,
        licensed,
        &expectation,
    )
}

/// [`compile_commands`] with a caller-taken
/// [`CompileOutputExpectation`]: the output must still be exactly
/// what it was when the snapshot was taken (absent, or the same
/// file unchanged) when the compiled exe is renamed onto it, or
/// the compile fails and the current file is left untouched.
pub fn compile_commands_with_expectation(
    commands: &[eng::SharedCommand],
    output: &Path,
    runner_template: &Path,
    settings: &eng::CompiledExeSettings,
    licensed: bool,
    expectation: &CompileOutputExpectation,
) -> Result<CompileReport> {
    compile_commands_inner(
        commands,
        output,
        runner_template,
        settings,
        licensed,
        expectation,
        None,
    )
}

/// Read and validate the runner template at `runner_template` —
/// the capped read plus the runnable-executable / runner-marker /
/// not-already-compiled checks [`compile_commands`] applies.
/// Split out so a caller that must ask before overwriting (the
/// compile CLI's prompt) can fail on a missing, foreign or
/// already-compiled template BEFORE asking, then hand the bytes
/// to [`compile_commands_with_expectation_and_template`] instead
/// of reading the (potentially hundreds of MB) template twice.
pub fn read_runner_template(runner_template: &Path) -> Result<Vec<u8>> {
    let template = read_bytes_capped(
        runner_template,
        "runner template",
        MAX_RUNNER_TEMPLATE_BYTES,
    )
    .with_context(|| {
        format!(
            "cannot read runner template {} — build the `openrecorder-run` binary first \
             or pass --runner",
            bounded_path_line(runner_template)
        )
    })?;
    validate_runner_template(&template, runner_template)?;
    Ok(template)
}

/// The template must be a runnable executable — the specified
/// `AssemblyDefinition.ReadAssembly` throws on non-assemblies. The
/// port requires BOTH a known binary magic (PE / Mach-O / ELF / FAT)
/// AND the [`RUNNER_TEMPLATE_MARKER`] bytes every `openrecorder-run`
/// build carries: magic alone would accept any foreign executable
/// and produce a "Build successful" exe whose appended payload is
/// dead bytes (the foreign program runs instead of the macro).
/// `runner_template` names the template in error messages.
fn validate_runner_template(template: &[u8], runner_template: &Path) -> Result<()> {
    if !is_executable_image(template) {
        bail!(
            "runner template {} is not a runnable executable",
            bounded_path_line(runner_template)
        );
    }
    // Same BUILD-2b note as `find_magic`: `memmem::find` instead of a
    // `windows().any()` scan — the template is a ~400MB debug binary.
    if memchr::memmem::find(template, RUNNER_TEMPLATE_MARKER).is_none() {
        bail!(
            "runner template {} is not the `openrecorder-run` binary \
             (missing runner marker) — pass the `openrecorder-run` \
             executable built from this workspace",
            bounded_path_line(runner_template)
        );
    }
    // A previously compiled exe also carries the marker — using it as
    // the template would append the new payload after the old one.
    // Extraction finds the new (rightmost) payload, so the result
    // would even run, but the OLD macro text (which can contain
    // typed secrets) stays embedded in every exe compiled from it,
    // and each generation grows by a payload. Reject it: the
    // template must be the bare runner.
    if extract_embedded_payload(template).is_some() {
        bail!(
            "runner template {} is already a compiled macro (it carries \
             an embedded payload) — pass the bare `openrecorder-run` \
             executable instead",
            bounded_path_line(runner_template)
        );
    }
    Ok(())
}

/// [`compile_commands_with_expectation`] with the template bytes
/// already read by [`read_runner_template`] — the caller asked
/// its overwrite question only after the template validated, and
/// the compile embeds exactly the bytes that were validated (a
/// template swapped while the user reads the prompt does not
/// change what gets compiled). The bytes are re-validated here
/// regardless, so passing arbitrary bytes cannot bypass the
/// template checks; `runner_template` still names the template
/// for the output-identity guard and error messages.
pub fn compile_commands_with_expectation_and_template(
    commands: &[eng::SharedCommand],
    output: &Path,
    runner_template: &Path,
    settings: &eng::CompiledExeSettings,
    licensed: bool,
    expectation: &CompileOutputExpectation,
    template: &[u8],
) -> Result<CompileReport> {
    compile_commands_inner(
        commands,
        output,
        runner_template,
        settings,
        licensed,
        expectation,
        Some(template),
    )
}

/// Reject a compiled exe the runner's capped payload read would
/// refuse: template + framing + payload must fit
/// [`MAX_COMPILED_EXE_BYTES`]. The template read and the macro
/// input read are each capped, but their sum is not the whole
/// story — a payload serialized from an in-memory document (the
/// UI compile path) has no file-size cap at all, and a pre-read
/// template handed to
/// [`compile_commands_with_expectation_and_template`] bypasses
/// the template cap — so without this check compile could report
/// success for an exe that fails on launch with "too large".
/// `cap` is explicit so tests can pin the boundary without
/// allocating hundreds of megabytes.
fn ensure_compiled_exe_within_reader_cap(
    output: &Path,
    template_len: usize,
    payload_len: usize,
    cap: u64,
) -> Result<()> {
    let total = (template_len as u64)
        .saturating_add(PAYLOAD_MAGIC.len() as u64)
        .saturating_add(PAYLOAD_LEN_SIZE as u64)
        .saturating_add(payload_len as u64);
    if total > cap {
        bail!(
            "compiled macro is too large: {} ({total} bytes, limit {cap} bytes) — \
             the runner could not read it back; shorten the macro",
            bounded_path_line(output)
        );
    }
    Ok(())
}

/// The commands a compile actually embeds: the trial cap truncates
/// an unlicensed build to the first [`TRIAL_COMMAND_LIMIT`]. Shared
/// by the compile itself and the pre-prompt size check below so the
/// two can never disagree about which payload is being sized — a
/// check over the untruncated list would refuse compiles the trial
/// cap would have made fit.
fn compiled_slice(commands: &[eng::SharedCommand], licensed: bool) -> &[eng::SharedCommand] {
    if !licensed && commands.len() > TRIAL_COMMAND_LIMIT {
        &commands[..TRIAL_COMMAND_LIMIT]
    } else {
        commands
    }
}

/// Reject, before anything is asked or written, a compile whose
/// framed exe would exceed what the runner will read back: the
/// `template_len` runner template plus framing plus the payload
/// serialized from `commands` (trial-truncated exactly as the
/// compile embeds it) must fit `cap` — pass
/// [`MAX_COMPILED_EXE_BYTES`].
///
/// Split out for callers that must ask before overwriting: the
/// compile CLI runs this after validating the template and BEFORE
/// its overwrite prompt, so an oversize compile fails with the
/// size error instead of asking the user to confirm replacing the
/// existing output and only then failing. Nothing is touched
/// either way — the compile's own guard runs before the tmp write
/// and rename, so the existing output was never clobbered; this
/// check only moves the failure ahead of the question.
/// [`compile_commands`] re-checks against the real cap before
/// writing regardless, so a caller passing a wrong `cap` here
/// cannot emit an unreadable exe. `cap` is explicit so tests can
/// pin the boundary without allocating hundreds of megabytes.
pub fn ensure_compile_within_reader_cap(
    commands: &[eng::SharedCommand],
    output: &Path,
    template_len: usize,
    settings: &eng::CompiledExeSettings,
    licensed: bool,
    cap: u64,
) -> Result<()> {
    let payload = eng::serialize_with_trailer(compiled_slice(commands, licensed), settings);
    ensure_compiled_exe_within_reader_cap(output, template_len, payload.len(), cap)
}

fn compile_commands_inner(
    commands: &[eng::SharedCommand],
    output: &Path,
    runner_template: &Path,
    settings: &eng::CompiledExeSettings,
    licensed: bool,
    expectation: &CompileOutputExpectation,
    pre_read_template: Option<&[u8]>,
) -> Result<CompileReport> {
    let total_commands = commands.len();
    let compiled = compiled_slice(commands, licensed);
    let truncated = compiled.len() < total_commands;

    // `-o` naming the runner template would overwrite it with
    // template+payload, corrupting every future compile (and making a
    // bare `openrecorder-run` self-play that macro). The CLI checks
    // this too, but the UI `file.compile-exe` path reaches here
    // directly.
    // `paths_same` also normalizes `.`/`..` spellings, so a not-yet-
    // existing `-o subdir/../openrecorder-run` can't slip past the
    // canonicalize-only compare and overwrite the template. Checked
    // BEFORE reading the template so a same-path call reports the
    // overwrite error even when the template is unreadable.
    if paths_same(output, runner_template) {
        bail!(
            "output path is the runner template: {}",
            bounded_path_line(output)
        );
    }
    // `-o` naming an existing directory can never succeed — without
    // this guard the compile wrote the whole template+payload tmp
    // file first and only failed at the final rename onto the
    // directory, with a generic "cannot write" error. Reject before
    // reading the template so the message names the real problem.
    if output.is_dir() {
        bail!("output path is a directory: {}", bounded_path_line(output));
    }
    // `-o` naming the running executable (the compiler CLI, or the
    // GUI on the `file.compile-exe` path) or a shipped sibling
    // binary would rename-replace the installed application with
    // the compiled macro. Checked before reading the template so
    // the rejection is immediate; the CLI checks before its
    // overwrite prompt too, and neither `--force` nor a prompt
    // "yes" overrides it.
    ensure_compile_output_not_app_binary(output)?;
    // A name Windows would mangle — the typed path or, for a
    // symlinked output, the resolved target it lands on
    // (alternate data stream,
    // stripped trailing space/dot) or that names a reserved
    // device (`nul.exe`) must not report success for a file
    // that is not where the user named it.
    ensure_compile_output_name_not_mangled(output)?;
    ensure_compile_hotkeys_distinct(settings)?;
    // Fail fast when the output already diverged from the
    // overwrite snapshot (appeared / swapped / changed since the
    // prompt or the start of this call) instead of writing the
    // whole tmp exe first; verified again immediately before
    // the rename below. Also resolves the symlink target the
    // rename lands on.
    let (effective_output, _) = expectation.verify(output)?;
    // A non-regular or hard-linked output can never be replaced
    // by the rename — reject it here, before serializing the
    // payload and reading the (potentially hundreds of MB)
    // template, like the directory / app-binary / same-chord
    // guards above; a missing template must not mask the real
    // problem. Re-checked immediately before the rename below.
    ensure_compile_output_replaceable(output, &effective_output)?;
    // A missing (or non-directory) output parent can never be
    // written: reject before reading the (potentially hundreds
    // of MB) template, instead of failing at tmp creation with a
    // generic "cannot write" after the whole template read —
    // and never silently create the directory chain, which
    // would report success for a typo'd path.
    ensure_compile_output_parent_exists(&effective_output)?;
    // Pin where the rename lands (parent identity, and the
    // parent directory fd on Linux/macOS) before the template
    // read, so a parent directory renamed away and replaced
    // at its spelling — since the snapshot, or during the
    // read/write below — is refused instead of the exe
    // landing in the replacement or the tmp orphaning in the
    // renamed directory. See `CompileLanding`.
    let landing = CompileLanding::open(&effective_output, expectation.parent_identity, output)?;

    let payload = eng::serialize_with_trailer(compiled, settings);
    // A caller that already read the template (the compile CLI,
    // before its overwrite prompt) hands the bytes in; everyone
    // else reads them here, after the guards above so those
    // errors still precede a template error. Either way the
    // bytes are validated before anything is written.
    let read_template;
    let template: &[u8] = match pre_read_template {
        Some(bytes) => bytes,
        None => {
            read_template = read_runner_template(runner_template)?;
            &read_template
        }
    };
    validate_runner_template(template, runner_template)?;
    // Fail before writing (and before the append copy) when the
    // framed exe would exceed what the runner will read back.
    ensure_compiled_exe_within_reader_cap(
        output,
        template.len(),
        payload.len(),
        MAX_COMPILED_EXE_BYTES,
    )?;

    let exe = append_payload(template, payload.as_bytes());
    // Write-then-rename so a crash mid-write can't leave a truncated
    // exe that fails payload extraction (settings_store precedent).
    // The tmp is created `create_new` + owner-only (see
    // `create_compile_tmp`): the old `fs::write` on a predictable
    // `<output>.tmp.<pid>.<nanos>` name followed a pre-planted
    // symlink in a shared output directory, truncating its target
    // with exe bytes and chmodding it 0755 before the rename landed
    // the symlink itself on the output. Report the OUTPUT path on
    // failure, not the internal tmp name — "cannot write
    // /no/dir/out.exe.tmp.1234.abcd" sends users hunting for a file
    // they never asked for.
    // A parent swapped during the template read is refused
    // before the sweep/tmp creation below can touch the
    // replacement directory.
    landing.ensure_parent_unchanged(output)?;
    // Clean up a previous crash's orphan compile tmp for THIS
    // output in the user's directory (exact app pattern, stale
    // stamp and mtime, foreign pid — see the engine sweep).
    let sweep_now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    eng::sweep_orphan_tmp_files_for(&effective_output, sweep_now);
    // Long-name outputs use the short tmp base (see
    // `create_compile_tmp`), whose orphans the sweep above cannot
    // match. That base names no output, so sweep it on EVERY
    // compile in the directory, not only long-named ones: an
    // orphan left by a killed long-name compile otherwise stayed
    // in the user's directory forever once the next compile there
    // used a short name. The sweep's stale-stamp + stale-mtime +
    // dead-pid guards still protect a concurrent compile's live
    // tmp, and the base is unambiguously this app's own staging
    // shape, so no other file can be reached.
    if let Some(dir) = effective_output.parent() {
        let dir = if dir.as_os_str().is_empty() {
            Path::new(".")
        } else {
            dir
        };
        eng::sweep_orphan_tmp_files_for(&dir.join(COMPILE_TMP_SHORT_BASE), sweep_now);
    }
    // Declared before the tmp file handle so the handle drops
    // first on unwind and the guard's removal never races an
    // open file (Windows).
    let mut tmp_guard = CompileTmpGuard::new_empty();
    let (tmp, mut tmp_file) = landing
        .create_tmp()
        .with_context(|| format!("cannot write {}", bounded_path_line(output)))?;
    // RAII cleanup for every exit between creation and the rename
    // — errors AND panic unwind. The error paths used to remove
    // the tmp by hand, but a panic (in the attribute copy, a
    // guard, the rename) orphaned it in the user's directory,
    // possibly already widened past owner-only with the macro
    // payload inside; the sweep above cannot reclaim it until it
    // is an hour stale, its pid is foreign and dead, and the same
    // output is compiled again. A hard kill still orphans it —
    // only the sweep can reclaim that, on its stated terms.
    tmp_guard.arm(&tmp, &landing);
    let write_result = (|| -> std::io::Result<()> {
        use std::io::Write;
        tmp_file.write_all(&exe)?;
        // Fsync before the rename (write_json_atomic precedent):
        // without it a power loss right after a reported-successful
        // compile could leave a zero-length or stale exe.
        tmp_file.sync_all()?;
        // Permissions of the output being replaced, captured
        // only now — after the (potentially long) tmp write,
        // immediately before they are carried over — not at
        // compile start: a chmod during the write (which the
        // expectation snapshot cannot see, since it changes
        // neither identity, length nor mtime), or a private
        // file appearing under `--force`, must not be widened
        // by a mode read from the file that was there when
        // the write began. The POSIX ACL mask is captured
        // with the mode for the same reason (see
        // `compile_output_mode`).
        // Read inside the pinned parent directory (see
        // `CompileLanding::previous_mode`) so a parent
        // replaced during the write cannot supply the mode.
        #[cfg(unix)]
        let previous_mode = landing.previous_mode();
        // The ACL mask and attribute copy are spelling-based
        // (engine helpers), so only run them while the
        // spelling still names the pinned parent; a swapped
        // parent is refused at the pre-rename check below
        // regardless, and must not have its file's attributes
        // copied onto the tmp in the meantime.
        #[cfg(unix)]
        let previous_acl_mask = if landing.parent_still_same() {
            eng::posix_acl_access_mask(&effective_output)
        } else {
            None
        };
        // Carry xattrs/ACL/ownership of a previous output onto the
        // tmp before the rename replaces its inode (best-effort;
        // before the mode setting below so the mode stays final).
        if landing.parent_still_same() {
            eng::copy_file_attributes_best_effort(&effective_output, &tmp.path);
        }
        // The output must be directly executable (the specified
        // `asm.Write` produces a runnable .exe). Set the mode only
        // once the content is durable, so a crash mid-write orphans
        // a private tmp, not a world-readable copy of the macro
        // payload. A FRESH output gets 0755; a previous output keeps
        // its permission classes — a payload can contain typed
        // secrets, so recompiling over a 0600/0640 exe must not
        // silently make it world-readable. Execute bits are added
        // where read was granted, plus owner read+execute (the
        // runner reads its own image); setuid/setgid/sticky are
        // never carried over. On a previous output with a POSIX
        // ACL the group bits are the ACL mask, so the added group
        // execute bit would widen every named entry's effective
        // permissions — `compile_output_mode` caps the group bits
        // at the previous mask instead. It also drops other-write
        // unconditionally, so a world-writable previous file never
        // yields a world-writable executable.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = compile_output_mode(previous_mode, previous_acl_mask);
            tmp_file.set_permissions(std::fs::Permissions::from_mode(mode))?;
        }
        Ok(())
    })();
    drop(tmp_file);
    if let Err(e) = write_result {
        // `tmp_guard` removes the tmp on return.
        return Err(e).with_context(|| format!("cannot write {}", bounded_path_line(output)));
    }
    // Re-check immediately before the rename: the guards above
    // ran before the (potentially large) tmp write, so a hard
    // link created — or a non-regular node swapped in — during
    // the write would otherwise be silently broken / destroyed
    // by the rename below. The application-binary guard re-runs
    // for the same reason (output swapped for a symlink onto
    // the running executable during the write), as does the
    // mangled-name guard (output swapped for a symlink onto a
    // target name Windows would mangle), and the overwrite
    // snapshot is re-verified so a file that appeared,
    // was swapped, or changed during the write is not clobbered
    // on the strength of the earlier check. On rejection the
    // tmp is removed and the current output is untouched.
    let no_replace = match ensure_compile_output_replaceable(output, &effective_output)
        .and_then(|()| ensure_compile_output_not_app_binary(output))
        .and_then(|()| ensure_compile_output_name_not_mangled(output))
        .and_then(|()| expectation.verify(output))
        .and_then(|(verified_effective, no_replace)| {
            ensure_compile_effective_unchanged(output, &effective_output, &verified_effective)
                .map(|()| no_replace)
        })
        // The parent directory itself renamed away and
        // replaced during the write (the path-less `any()`
        // form pins no parent in the snapshot; the landing
        // pinned it at compile start): refuse, with the
        // guard removing the tmp inside the original
        // directory and the replacement untouched.
        .and_then(|no_replace| landing.ensure_parent_unchanged(output).map(|()| no_replace))
    {
        Ok(no_replace) => no_replace,
        // `tmp_guard` removes the tmp on return.
        Err(e) => return Err(e),
    };
    // `std::fs::rename` maps to MoveFileExW(REPLACE_EXISTING|COPY_ALLOWED|
    // WRITE_THROUGH) on Windows — it DOES replace an existing file
    // atomically on the same volume, so no remove-first fallback (which
    // would leave a data-loss window if the second rename failed).
    // When the snapshot found no file, the rename is no-replace
    // instead: a file that appeared after the verification above
    // fails the rename rather than being clobbered (see
    // `rename_no_replace` for the platform primitives and the
    // fallback where none exists).
    // Fd-relative inside the pinned parent on Linux/macOS
    // (see `CompileLanding`), so the rename can never land
    // in a replacement directory; spelling-based elsewhere.
    let rename_result = landing.rename_tmp(&tmp, no_replace);
    if let Err(e) = rename_result {
        // `tmp_guard` removes the tmp on return.
        if no_replace && e.kind() == std::io::ErrorKind::AlreadyExists {
            bail!(
                "output already exists: {} — it appeared after \
                 the overwrite check; re-run to confirm \
                 overwriting it",
                bounded_path_line(output)
            );
        }
        return Err(e).with_context(|| format!("cannot write {}", bounded_path_line(output)));
    }
    // The tmp IS the output now; the guard must not remove it.
    tmp_guard.disarm();
    landing.sync_parent();
    // A parent swapped in the final window between the
    // pre-rename check and the rename: the exe is in the
    // original directory and the named path now points at a
    // different one, so report the change instead of success
    // for a path that does not name the exe.
    landing.ensure_parent_unchanged_after_rename(output)?;

    Ok(CompileReport {
        total_commands,
        compiled_commands: compiled.len(),
        truncated,
    })
}

/// Final unix mode for a compiled output. A fresh output gets
/// 0755; a previous output keeps its permission classes with
/// execute added where read was granted, plus owner read+execute
/// (the runner reads its own image) — except other-write, which
/// is always dropped: a previous file left world-writable (0666
/// from a shared folder or permissive umask) must not become a
/// world-writable executable anyone can patch before the owner
/// runs it.
///
/// `acl_mask` is the previous output's POSIX ACL mask, when it has
/// one. There the group permission bits ARE the mask: the chmod
/// this mode feeds would rewrite the mask entry, so adding the
/// group execute bit (previous 0640 with a named-user `rwx` entry
/// masked down to `r--`) silently widened that entry's effective
/// permissions to `r-x`. Cap the group bits at the previous mask
/// so no named entry — and not the owning group either — gains
/// effective permissions the previous file did not grant. The
/// owner/other classes keep the usual execute-where-read rule;
/// their ACL entries are the mode bits themselves.
#[cfg(unix)]
fn compile_output_mode(previous: Option<u32>, acl_mask: Option<u32>) -> u32 {
    match previous {
        None => 0o755,
        Some(prev) => {
            let mut mode = prev | ((prev & 0o444) >> 2) | 0o500;
            if let Some(mask) = acl_mask {
                mode = (mode & !0o070) | ((prev >> 3) & 0o7 & mask) << 3;
            }
            mode & !0o002
        }
    }
}

/// The rename must land on the landing path resolved when
/// the compile started (`effective_output`, where the tmp
/// was written and whose mode/attributes were carried over).
/// The expectation snapshot pins that target for the captured /
/// `--force` forms, but the path-less
/// [`CompileOutputExpectation::any`] form and an `Unknown`
/// snapshot whose capture-time resolve failed pin nothing: their
/// pre-rename `verify` happily returned a NEW resolved target
/// after a link retargeted during the tmp write, the caller
/// discarded it, and the rename landed on the old target while
/// success was reported for a link now pointing at an untouched
/// different file (the old target clobbered unasked). Compare
/// the re-verified target against the compile-start one here so
/// every expectation form refuses a retarget the same way.
fn ensure_compile_effective_unchanged(
    output: &Path,
    effective_output: &Path,
    verified_effective: &Path,
) -> Result<()> {
    if !paths_eq(
        &normalized_absolute(verified_effective),
        &normalized_absolute(effective_output),
    ) {
        bail!(
            "output changed since the overwrite check: {} — \
             re-run to confirm overwriting the current file",
            bounded_path_line(output)
        );
    }
    Ok(())
}

/// Reject a compile output the final tmp+rename must not replace.
///
/// An existing non-regular destination (FIFO, device, socket)
/// must not be rename-replaced: the rename would silently destroy
/// the node and leave a regular file where other processes expect
/// the special file (same guard the atomic writers apply). A
/// dangling symlink resolves to a not-yet-existing target and
/// stays allowed, as does overwriting a regular file.
///
/// A hard-linked output (another name for the same inode, beyond
/// the input/template links the identity guards reject) must not
/// be rename-replaced either: the rename swaps this path to a
/// fresh inode and silently breaks the link, leaving the other
/// name serving the stale exe forever. The atomic writers write
/// hard-linked stores in place, but a compiled exe is large and
/// its other link may be a running binary — truncating it in
/// place would lose the crash-atomicity the tmp+rename exists
/// for. Reject clearly, like the identity guards, and let the
/// user remove the other link or pick another output path.
///
/// `output` is the user-facing path named in errors;
/// `effective_output` is the symlink-resolved path actually
/// replaced, so a symlink onto a hard-linked target is rejected
/// too. A missing destination (or unreadable metadata, where the
/// rename itself will surface the real error) is allowed. Called
/// before the template is read and again immediately before the
/// rename, so a link created during the write is still caught.
fn ensure_compile_output_replaceable(output: &Path, effective_output: &Path) -> Result<()> {
    if let Ok(md) = std::fs::metadata(effective_output) {
        if !md.is_file() {
            bail!(
                "output path is not a regular file: {}",
                bounded_path_line(output)
            );
        }
        if output_is_hard_linked(effective_output, &md) {
            bail!(
                "output path is hard-linked to another file: {} — \
                 remove the other link or choose a different output path",
                bounded_path_line(output)
            );
        }
    }
    Ok(())
}

/// Pre-prompt form of the replaceable-output guard for callers
/// that ask before overwriting (the compile CLI): a FIFO or
/// hard-linked `-o` must be refused before the user is asked to
/// confirm replacing it, like the directory and app-binary
/// guards. Metadata follows symlinks, so a link onto a FIFO or
/// hard-linked target is caught here too; a missing or dangling
/// output is allowed. This is only the early check —
/// [`compile_commands`] re-verifies the symlink-resolved target
/// before writing and again immediately before the rename.
pub fn ensure_compile_output_replaceable_path(output: &Path) -> Result<()> {
    ensure_compile_output_replaceable(output, output)
}

/// Reject a compile output whose parent directory does not exist
/// (or is not a directory): the tmp+rename write can never land
/// there. The CLI calls this before the overwrite prompt and the
/// runner-template lookup, so `-o typo-dir/out.exe` names the
/// missing directory instead of a missing template or a late
/// generic "cannot write"; [`compile_commands`] re-checks the
/// symlink-resolved target before reading the template. The
/// directory chain is never created implicitly — a typo'd path
/// must fail, not sprout folders and report success. A parent
/// that cannot be stat'ed for another reason (permissions) is
/// left to the write itself, which surfaces the real error.
///
/// The check runs on the symlink-resolved target, not the typed
/// path: the rename lands on the target, so a dangling `-o` link
/// into a missing directory (or under a regular file) is doomed
/// even though the link's own parent exists — stat'ing only the
/// link's parent let the overwrite prompt ask to create a target
/// that could never be created, failing only after the user
/// confirmed. A link that resolves nowhere (a loop) fails here
/// for the same reason instead of after the template read.
pub fn ensure_compile_output_parent_exists(output: &Path) -> Result<()> {
    let effective = eng::resolve_symlink_target(output).map_err(|e| {
        anyhow::anyhow!(
            "cannot write {}: {}",
            bounded_path_line(output),
            bounded_error_line(&e)
        )
    })?;
    let Some(parent) = effective.parent().filter(|p| !p.as_os_str().is_empty()) else {
        return Ok(()); // bare file name: the cwd is the parent
    };
    match std::fs::metadata(parent) {
        Ok(md) if md.is_dir() => Ok(()),
        Ok(_) => bail!(
            "output parent is not a directory: {}",
            bounded_path_line(parent)
        ),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => bail!(
            "output directory does not exist: {}",
            bounded_path_line(parent)
        ),
        Err(_) => Ok(()),
    }
}

/// Rename `tmp` onto `dest` only if `dest` still does not
/// exist, failing with `AlreadyExists` when it does. Used when
/// the overwrite snapshot found no output file, so a file
/// created after the last verification (a concurrent compile
/// to the same output) is reported instead of clobbered.
///
/// Primitives: Linux `renameat2(RENAME_NOREPLACE)`, macOS
/// `renamex_np(RENAME_EXCL)`, Windows `MoveFileExW` without
/// `REPLACE_EXISTING` (the tmp is a sibling of `dest`, so no
/// cross-volume copy is ever needed). Where the primitive is
/// unavailable (old kernel, a filesystem that rejects the flag,
/// another unix), this falls back to an existence re-check +
/// plain rename — a narrow race window remains there, stated
/// in [`CompileOutputExpectation`]'s docs rather than hidden.
fn rename_no_replace(tmp: &Path, dest: &Path) -> std::io::Result<()> {
    #[cfg(target_os = "linux")]
    {
        // `renameat2` syscall numbers per architecture; other
        // architectures take the fallback below.
        #[cfg(target_arch = "x86_64")]
        const SYS_RENAMEAT2: std::os::raw::c_long = 316;
        #[cfg(target_arch = "x86")]
        const SYS_RENAMEAT2: std::os::raw::c_long = 353;
        #[cfg(target_arch = "arm")]
        const SYS_RENAMEAT2: std::os::raw::c_long = 382;
        #[cfg(any(
            target_arch = "aarch64",
            target_arch = "riscv64",
            target_arch = "loongarch64"
        ))]
        const SYS_RENAMEAT2: std::os::raw::c_long = 276;
        #[cfg(any(
            target_arch = "x86_64",
            target_arch = "x86",
            target_arch = "arm",
            target_arch = "aarch64",
            target_arch = "riscv64",
            target_arch = "loongarch64"
        ))]
        {
            use std::os::unix::ffi::OsStrExt;
            extern "C" {
                fn syscall(num: std::os::raw::c_long, ...) -> std::os::raw::c_long;
            }
            let c_tmp = std::ffi::CString::new(tmp.as_os_str().as_bytes())
                .map_err(|_| std::io::Error::from(std::io::ErrorKind::InvalidInput))?;
            let c_dest = std::ffi::CString::new(dest.as_os_str().as_bytes())
                .map_err(|_| std::io::Error::from(std::io::ErrorKind::InvalidInput))?;
            const AT_FDCWD: std::os::raw::c_int = -100;
            const RENAME_NOREPLACE: std::os::raw::c_uint = 1;
            // SAFETY: both C strings outlive the call; the
            // remaining arguments are the documented
            // renameat2 values.
            let rc = unsafe {
                syscall(
                    SYS_RENAMEAT2,
                    AT_FDCWD,
                    c_tmp.as_ptr(),
                    AT_FDCWD,
                    c_dest.as_ptr(),
                    RENAME_NOREPLACE,
                )
            };
            if rc == 0 {
                return Ok(());
            }
            let err = std::io::Error::last_os_error();
            // ENOSYS / EINVAL / EPERM / EOPNOTSUPP: kernel,
            // seccomp policy or filesystem without the flag —
            // fall back below. Anything else (EEXIST included)
            // is the real result.
            if !matches!(err.raw_os_error(), Some(38 | 22 | 1 | 95)) {
                return Err(err);
            }
        }
    }
    #[cfg(target_os = "macos")]
    {
        use std::os::unix::ffi::OsStrExt;
        extern "C" {
            fn renamex_np(
                from: *const std::os::raw::c_char,
                to: *const std::os::raw::c_char,
                flags: std::os::raw::c_uint,
            ) -> std::os::raw::c_int;
        }
        let c_tmp = std::ffi::CString::new(tmp.as_os_str().as_bytes())
            .map_err(|_| std::io::Error::from(std::io::ErrorKind::InvalidInput))?;
        let c_dest = std::ffi::CString::new(dest.as_os_str().as_bytes())
            .map_err(|_| std::io::Error::from(std::io::ErrorKind::InvalidInput))?;
        const RENAME_EXCL: std::os::raw::c_uint = 0x0000_0004;
        // SAFETY: both C strings outlive the call.
        if unsafe { renamex_np(c_tmp.as_ptr(), c_dest.as_ptr(), RENAME_EXCL) } == 0 {
            return Ok(());
        }
        let err = std::io::Error::last_os_error();
        // ENOTSUP / EINVAL / EPERM (filesystem without the flag):
        // fall back below; EEXIST and the rest are real.
        if !matches!(err.raw_os_error(), Some(45 | 22 | 1)) {
            return Err(err);
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Storage::FileSystem::{MoveFileExW, MOVEFILE_WRITE_THROUGH};
        let wide_tmp: Vec<u16> = tmp
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let wide_dest: Vec<u16> = dest
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        // Without MOVEFILE_REPLACE_EXISTING the move fails when
        // the destination exists — the no-replace semantics the
        // snapshot needs. WRITE_THROUGH matches the durability
        // `std::fs::rename` asks for on Windows.
        // SAFETY: both wide strings are NUL-terminated and
        // outlive the call.
        if unsafe {
            MoveFileExW(
                wide_tmp.as_ptr(),
                wide_dest.as_ptr(),
                MOVEFILE_WRITE_THROUGH,
            )
        } != 0
        {
            return Ok(());
        }
        return Err(std::io::Error::last_os_error());
    }
    #[cfg(not(windows))]
    {
        // Fallback (other unix, or the primitives above were
        // unavailable): re-check existence, then plain rename.
        // A file appearing between the two is still clobbered —
        // the documented residual for such platforms.
        if dest.symlink_metadata().is_ok() {
            return Err(std::io::Error::from(std::io::ErrorKind::AlreadyExists));
        }
        std::fs::rename(tmp, dest)
    }
}

/// True when the existing compile output has another hard link:
/// unix `nlink > 1`, Windows `nNumberOfLinks > 1` from
/// `GetFileInformationByHandle`. Unknown link counts (a Windows
/// filesystem that cannot report them) answer `false` — the
/// identity guards in [`paths_same`] still apply, and guessing
/// would reject ordinary compiles.
fn output_is_hard_linked(path: &Path, md: &std::fs::Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let _ = path;
        md.nlink() > 1
    }
    #[cfg(windows)]
    {
        let _ = md;
        windows_link_count(path).is_some_and(|links| links > 1)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (path, md);
        false
    }
}

/// File-name length above which the compile tmp cannot be named
/// `<output>.tmp.<pid>.<counter>.<nanos>`: the suffix alone is
/// ~30 bytes, so a perfectly valid 240-255-byte output name (the
/// common `NAME_MAX`) made tmp creation fail `ENAMETOOLONG` and the
/// whole compile reported "cannot write" for a writable output.
/// Such outputs get a short fixed tmp base in the same directory
/// instead (still pid+counter+nanos unique, still `create_new`).
const COMPILE_TMP_LONG_NAME: usize = 200;
const COMPILE_TMP_SHORT_BASE: &str = ".omr-compile";

fn compile_output_name_is_long(output: &Path) -> bool {
    output
        .file_name()
        .is_some_and(|n| n.as_encoded_bytes().len() > COMPILE_TMP_LONG_NAME)
}

/// RAII cleanup for the compile tmp: removes it on drop — error
/// return or panic unwind alike — unless disarmed after the
/// rename lands it on the output. Best-effort: a failed removal
/// leaves the orphan for the stale sweep, exactly as the manual
/// removals this replaces did.
#[derive(Default)]
struct CompileTmpGuard {
    path: Option<std::path::PathBuf>,
    /// Parent-directory fd + tmp name, when the tmp was
    /// created fd-relative (see `CompileLanding`): removal
    /// then unlinks inside the directory the tmp actually
    /// lives in, even if that directory has since been
    /// renamed away and replaced at its spelling — removing
    /// by spelling would resolve into the replacement and
    /// orphan the tmp in the renamed directory.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    at: Option<(std::fs::File, std::ffi::OsString)>,
    /// Spelling-fallback guard: the landing path and its
    /// pinned parent identity, when removal must go by
    /// spelling (no parent fd). Removal by spelling after
    /// the parent was renamed away and replaced resolves
    /// into the replacement, deleting a same-named file the
    /// compile never created while the real tmp orphans in
    /// the renamed directory; when the identity no longer
    /// matches, cleanup must not act by spelling at all
    /// (the orphan is the stale sweep's problem, in the
    /// directory that still has the tmp — deleting a
    /// stranger's file is not an acceptable way to reach it).
    spelling_parent: Option<(std::path::PathBuf, (u64, u64))>,
}

impl CompileTmpGuard {
    #[cfg(test)]
    fn new(path: std::path::PathBuf) -> Self {
        let mut guard = Self::default();
        guard.path = Some(path);
        guard
    }

    fn new_empty() -> Self {
        Self::default()
    }

    fn arm(&mut self, tmp: &CompileTmp, landing: &CompileLanding) {
        self.path = Some(tmp.path.clone());
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            self.at = match (&landing.dir, &tmp.name) {
                (Some(dir), Some(name)) => dir.try_clone().ok().map(|dir| (dir, name.clone())),
                _ => None,
            };
        }
        let fd_relative = {
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            {
                self.at.is_some()
            }
            #[cfg(not(any(target_os = "linux", target_os = "macos")))]
            {
                false
            }
        };
        self.spelling_parent = if fd_relative {
            None
        } else {
            landing
                .parent_identity
                .map(|identity| (landing.effective.clone(), identity))
        };
    }

    fn disarm(&mut self) {
        self.path = None;
        self.spelling_parent = None;
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            self.at = None;
        }
    }
}

impl Drop for CompileTmpGuard {
    fn drop(&mut self) {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        if let Some((dir, name)) = &self.at {
            let _ = unlinkat_compile_tmp(dir, name);
            return;
        }
        if let Some((effective, identity)) = &self.spelling_parent {
            if compile_parent_identity(effective) != Some(*identity) {
                return;
            }
        }
        if let Some(path) = &self.path {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// The compile tmp as created: its spelling beside the
/// landing path, plus — when created fd-relative — the bare
/// name inside the parent directory fd, which is what the
/// rename and the guard's removal act on.
struct CompileTmp {
    path: std::path::PathBuf,
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    name: Option<std::ffi::OsString>,
}

/// Create the compile tmp sibling exclusively: unique name (pid +
/// counter + nanos, the `write_json_atomic` scheme), `create_new` so
/// a pre-planted file or symlink at a guessed name is never followed
/// or truncated, owner-only on unix until the caller widens it to
/// 0755 after the content is synced. A name collision (planted or
/// accidental) retries with a fresh name instead of failing the
/// compile; any other error is returned at once.
fn create_compile_tmp(output: &Path) -> std::io::Result<(std::path::PathBuf, std::fs::File)> {
    let mut last_err = None;
    for _ in 0..16 {
        let name = compile_tmp_name(output);
        let tmp = match output.parent() {
            Some(dir) if !dir.as_os_str().is_empty() => dir.join(&name),
            _ => std::path::PathBuf::from(&name),
        };
        match open_compile_tmp_exclusive(&tmp) {
            Ok(file) => return Ok((tmp, file)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => last_err = Some(e),
            Err(e) => return Err(e),
        }
    }
    Err(last_err.expect("collision loop always records the error"))
}

/// One unique compile tmp name for `output` (bare file name,
/// no directory): `<output-name>.tmp.<pid>.<counter>.<nanos>`,
/// or the short base for long output names.
fn compile_tmp_name(output: &Path) -> std::ffi::OsString {
    static TMP_COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let suffix = format!(
        ".tmp.{}.{:x}.{}",
        std::process::id(),
        TMP_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    );
    if compile_output_name_is_long(output) {
        std::ffi::OsString::from(format!("{COMPILE_TMP_SHORT_BASE}{suffix}"))
    } else {
        let mut name = output
            .file_name()
            .map(|n| n.to_os_string())
            .unwrap_or_default();
        name.push(suffix);
        name
    }
}

/// Single exclusive-create attempt for [`create_compile_tmp`].
fn open_compile_tmp_exclusive(tmp: &Path) -> std::io::Result<std::fs::File> {
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    opts.open(tmp)
}

/// Open a path expected to name a directory (for syncing,
/// flocking or fd chmod) without ever parking in the open
/// itself. Every caller judged the path a directory moments
/// earlier (or just renamed a file into it), but the spelling
/// can be replaced between that judgement and the open — a
/// sync tool or stray cleanup racing a compile, a scheduler
/// commit, a file-association registration or a config-dir
/// heal — and a plain blocking `File::open` of a swapped-in
/// FIFO (or a symlink to one) parks forever, in the sync case
/// after the rename already landed. On unix the open is
/// non-blocking, so a FIFO/device replacement opens at once
/// and the callers' existing `is_dir` / identity re-checks
/// (or, for the best-effort sync, the failing `sync_all`)
/// refuse it; `O_NONBLOCK` is inert on a real directory, and
/// a symlink to one still opens, as before. (The app crate
/// has no libc dependency, so the flag value is declared
/// directly, as in `open_capped_input_judged`.)
#[cfg(unix)]
pub(crate) fn open_directory_without_blocking(dir: &Path) -> std::io::Result<std::fs::File> {
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        // `O_NONBLOCK`: Linux/Android spell it 0o4000, the BSDs
        // and macOS 0x0004.
        #[cfg(any(target_os = "linux", target_os = "android"))]
        const O_NONBLOCK: i32 = 0o4000;
        #[cfg(not(any(target_os = "linux", target_os = "android")))]
        const O_NONBLOCK: i32 = 0x0004;
        opts.custom_flags(O_NONBLOCK);
    }
    opts.open(dir)
}

/// Fsync the parent directory so the rename into it is durable —
/// same best-effort helper as `settings_store`'s (private there):
/// the tmp data was synced before the rename, but without a
/// directory sync a power loss can still roll the entry back.
fn sync_parent_dir(path: &Path) {
    #[cfg(unix)]
    {
        let dir = match path.parent() {
            Some(d) if !d.as_os_str().is_empty() => d,
            _ => Path::new("."),
        };
        if let Ok(dir_file) = open_directory_without_blocking(dir) {
            let _ = dir_file.sync_all();
        }
    }
    #[cfg(not(unix))]
    let _ = path;
}

/// Where a compile rename lands, pinned at compile start.
///
/// The expectation snapshot pins the landing spelling and
/// (unix) the parent directory's identity, but spelling-based
/// tmp creation / rename / cleanup still resolve through
/// that spelling at each step: a parent directory renamed
/// away and replaced mid-write orphaned the tmp in the
/// renamed directory (the guard's removal resolved into the
/// replacement), and a swap in the final window between
/// verification and rename could land the exe in the
/// replacement under a success message. On Linux/macOS this
/// therefore holds the parent directory open and creates,
/// renames and removes the tmp fd-relative (`openat` /
/// `renameat` / `unlinkat`), so every step acts inside the
/// directory the compile started in, whatever its spelling
/// later points at; the parent identity is re-checked
/// against the spelling before the rename (a swap during
/// the write is a clean refusal, tmp removed where it
/// lives, replacement untouched) and again after it (a swap
/// in the final window is reported as an error instead of
/// success for a path that no longer names the exe).
///
/// Fallbacks keep the spelling-based tmp/rename, with the
/// identity checks still applied wherever a parent identity
/// can be read (unix and Windows): a parent directory that
/// cannot be opened even `O_PATH` (Linux) / for reading
/// (macOS write+execute-only), other unix platforms, and
/// Windows. Spelling cleanup there is identity-gated (see
/// `CompileTmpGuard::spelling_parent`) so it cannot delete
/// into a replacement directory. A no-replace rename whose
/// primitive the
/// filesystem rejects likewise falls back to the spelling
/// form, as `rename_no_replace` already did.
struct CompileLanding {
    effective: std::path::PathBuf,
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    parent: std::path::PathBuf,
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    file_name: std::ffi::OsString,
    /// Parent identity pinned at compile start (`None`
    /// when it could not be read, in which case the checks
    /// below cannot run and spelling behaviour applies).
    parent_identity: Option<(u64, u64)>,
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    dir: Option<std::fs::File>,
}

impl CompileLanding {
    /// Pin the landing for `effective` (the resolved output
    /// path). `pinned_parent` is the expectation snapshot's
    /// parent identity: a parent already swapped since the
    /// snapshot — including in the window between the
    /// caller's verification and this open — is refused
    /// here, before anything is written. `output` names the
    /// user-facing path in errors.
    fn open(effective: &Path, pinned_parent: Option<(u64, u64)>, output: &Path) -> Result<Self> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        let parent = match effective.parent() {
            Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
            _ => std::path::PathBuf::from("."),
        };
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        let dir = open_directory_without_blocking(&parent)
            .ok()
            .filter(|f| f.metadata().is_ok_and(|md| md.is_dir()))
            // A write+execute-only parent cannot be opened
            // for reading, which used to drop the whole
            // landing to spelling-based tmp/rename/cleanup.
            // On Linux an `O_PATH` directory fd needs no read
            // right and still anchors `openat`/`renameat`/
            // `unlinkat` (the create/rename permission checks
            // run against the directory as usual), so the
            // fd-relative landing survives there too.
            .or_else(|| {
                #[cfg(target_os = "linux")]
                {
                    open_compile_parent_dir_opath(&parent)
                        .ok()
                        .filter(|f| f.metadata().is_ok_and(|md| md.is_dir()))
                }
                #[cfg(not(target_os = "linux"))]
                {
                    None
                }
            });
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        let parent_identity = match &dir {
            Some(dir) => {
                use std::os::unix::fs::MetadataExt;
                dir.metadata().ok().map(|md| (md.dev(), md.ino()))
            }
            None => compile_parent_identity(effective),
        };
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        let parent_identity = compile_parent_identity(effective);
        let landing = Self {
            effective: effective.to_path_buf(),
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            parent,
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            file_name: effective
                .file_name()
                .map(|n| n.to_os_string())
                .unwrap_or_default(),
            parent_identity,
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            dir,
        };
        if let Some(pinned) = pinned_parent {
            if landing.parent_identity != Some(pinned) {
                bail!(
                    "output changed since the overwrite check: {} — \
                     re-run to confirm overwriting the current file",
                    bounded_path_line(output)
                );
            }
        }
        // The fd (or the identity just read) must still be
        // what the spelling names; a swap during the open
        // itself is the same refusal, not a landing in
        // whichever directory won the race.
        landing.ensure_parent_unchanged(output)?;
        Ok(landing)
    }

    /// True when the parent spelling still names the pinned
    /// directory (or no identity could be pinned).
    fn parent_still_same(&self) -> bool {
        match self.parent_identity {
            Some(pinned) => compile_parent_identity(&self.effective) == Some(pinned),
            None => true,
        }
    }

    /// Refuse when the parent directory was renamed away /
    /// replaced since compile start (or since the snapshot,
    /// via the pinned identity checked in `open`).
    fn ensure_parent_unchanged(&self, output: &Path) -> Result<()> {
        if self.parent_identity.is_some() && !self.parent_still_same() {
            bail!(
                "output changed since the overwrite check: {} — \
                 re-run to confirm overwriting the current file",
                bounded_path_line(output)
            );
        }
        Ok(())
    }

    /// Post-rename form: the exe is already in the original
    /// directory, so a parent swapped in the final window
    /// must not report success for a spelling that now
    /// names a different directory (whose own output, if
    /// any, the fd-relative rename never touched).
    fn ensure_parent_unchanged_after_rename(&self, output: &Path) -> Result<()> {
        if self.parent_identity.is_some() && !self.parent_still_same() {
            bail!(
                "output directory changed during the compile: {} — \
                 the compiled exe was written to the original \
                 directory, which no longer has that name; re-run \
                 to write it to the current directory",
                bounded_path_line(output)
            );
        }
        Ok(())
    }

    /// Create the compile tmp beside the landing path,
    /// fd-relative when the parent fd is held.
    fn create_tmp(&self) -> std::io::Result<(CompileTmp, std::fs::File)> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        if let Some(dir) = &self.dir {
            let mut last_err = None;
            for _ in 0..16 {
                let name = compile_tmp_name(&self.effective);
                match openat_compile_tmp_exclusive(dir, &name) {
                    Ok(file) => {
                        return Ok((
                            CompileTmp {
                                path: self.parent.join(&name),
                                name: Some(name),
                            },
                            file,
                        ));
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => last_err = Some(e),
                    Err(e) => return Err(e),
                }
            }
            return Err(last_err.expect("collision loop always records the error"));
        }
        let (path, file) = create_compile_tmp(&self.effective)?;
        Ok((
            CompileTmp {
                path,
                #[cfg(any(target_os = "linux", target_os = "macos"))]
                name: None,
            },
            file,
        ))
    }

    /// Mode of the output being replaced, read inside the
    /// pinned parent directory when the fd is held so a
    /// replacement directory's file cannot widen (or narrow)
    /// the landed exe's permissions. Follows a final symlink
    /// like the spelling-based metadata did; a non-regular
    /// or unreadable previous output yields `None` (fresh
    /// mode), as before.
    #[cfg(unix)]
    fn previous_mode(&self) -> Option<u32> {
        use std::os::unix::fs::PermissionsExt;
        // While the spelling still names the pinned parent,
        // spelling metadata is exact — including for a
        // previous output with no read permission, whose mode
        // an open-based probe could not read and would widen
        // to the fresh-output mode. Only a parent already
        // swapped (refused at the pre-rename check) reads
        // inside the pinned directory instead, so the
        // replacement's file cannot supply the mode.
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        if !self.parent_still_same() {
            if let Some(dir) = &self.dir {
                let file = openat_compile_output_read(dir, &self.file_name).ok()?;
                let md = file.metadata().ok()?;
                return md.is_file().then(|| md.permissions().mode() & 0o777);
            }
        }
        std::fs::metadata(&self.effective)
            .ok()
            .map(|md| md.permissions().mode() & 0o777)
    }

    /// Rename the tmp onto the landing file name, fd-relative
    /// when possible; `no_replace` keeps the snapshot's
    /// no-clobber semantics (see `rename_no_replace`).
    fn rename_tmp(&self, tmp: &CompileTmp, no_replace: bool) -> std::io::Result<()> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        if let (Some(dir), Some(name)) = (&self.dir, &tmp.name) {
            return renameat_compile_tmp(dir, name, &self.file_name, no_replace).or_else(|e| {
                // Primitive unavailable on this
                // kernel/filesystem: spelling fallback,
                // as `rename_no_replace` already did. The
                // caller re-checked the parent identity
                // immediately before, so only the final
                // window reopens, on such filesystems.
                if no_replace && compile_rename_primitive_unavailable(&e) {
                    rename_no_replace(&tmp.path, &self.effective)
                } else {
                    Err(e)
                }
            });
        }
        if no_replace {
            rename_no_replace(&tmp.path, &self.effective)
        } else {
            std::fs::rename(&tmp.path, &self.effective)
        }
    }

    /// Fsync the parent directory (the pinned fd when held,
    /// so the entry synced is the one the rename made).
    fn sync_parent(&self) {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        if let Some(dir) = &self.dir {
            if dir.sync_all().is_ok() {
                return;
            }
            // An `O_PATH` parent fd cannot be fsynced
            // (EBADF); fall through to the spelling sync
            // while the spelling still names the pinned
            // parent.
            if !self.parent_still_same() {
                return;
            }
        }
        sync_parent_dir(&self.effective);
    }
}

/// True for the errors meaning the no-replace rename
/// primitive itself is unavailable (old kernel, seccomp,
/// filesystem without the flag) rather than a real result
/// such as `EEXIST` — same sets `rename_no_replace` uses.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn compile_rename_primitive_unavailable(err: &std::io::Error) -> bool {
    #[cfg(target_os = "linux")]
    {
        matches!(err.raw_os_error(), Some(38 | 22 | 1 | 95))
    }
    #[cfg(target_os = "macos")]
    {
        matches!(err.raw_os_error(), Some(45 | 22 | 1))
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod compile_at {
    //! Raw `*at` syscalls for the fd-relative compile
    //! landing. No libc dependency in this crate, so the
    //! handful of POSIX entry points and flag values are
    //! declared directly, like the existing `renameat2` /
    //! `renamex_np` declarations in `rename_no_replace`.
    use std::ffi::{CString, OsStr};
    use std::os::raw::{c_char, c_int, c_uint};
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::io::{AsRawFd, FromRawFd};

    extern "C" {
        fn openat(dirfd: c_int, path: *const c_char, flags: c_int, ...) -> c_int;
        #[cfg(target_os = "linux")]
        fn open(path: *const c_char, flags: c_int, ...) -> c_int;
        fn renameat(
            olddirfd: c_int,
            oldpath: *const c_char,
            newdirfd: c_int,
            newpath: *const c_char,
        ) -> c_int;
        fn unlinkat(dirfd: c_int, path: *const c_char, flags: c_int) -> c_int;
        #[cfg(target_os = "macos")]
        fn renameatx_np(
            fromfd: c_int,
            from: *const c_char,
            tofd: c_int,
            to: *const c_char,
            flags: c_uint,
        ) -> c_int;
    }

    #[cfg(target_os = "macos")]
    const O_RDONLY: c_int = 0;
    const O_WRONLY: c_int = 1;
    #[cfg(target_os = "linux")]
    const O_CREAT: c_int = 0o100;
    #[cfg(target_os = "macos")]
    const O_CREAT: c_int = 0x0200;
    #[cfg(target_os = "linux")]
    const O_EXCL: c_int = 0o200;
    #[cfg(target_os = "macos")]
    const O_EXCL: c_int = 0x0800;
    #[cfg(target_os = "macos")]
    const O_NONBLOCK: c_int = 0x0004;
    #[cfg(target_os = "linux")]
    const O_CLOEXEC: c_int = 0o2000000;
    #[cfg(target_os = "macos")]
    const O_CLOEXEC: c_int = 0x1000000;

    fn c_name(name: &OsStr) -> std::io::Result<CString> {
        CString::new(name.as_bytes())
            .map_err(|_| std::io::Error::from(std::io::ErrorKind::InvalidInput))
    }

    /// `openat(dir, name, O_WRONLY|O_CREAT|O_EXCL, 0600)` —
    /// the fd-relative twin of `open_compile_tmp_exclusive`.
    pub(super) fn openat_compile_tmp_exclusive(
        dir: &std::fs::File,
        name: &OsStr,
    ) -> std::io::Result<std::fs::File> {
        let c_name = c_name(name)?;
        // SAFETY: the C string outlives the call; the mode
        // argument is the documented variadic argument for
        // O_CREAT.
        let fd = unsafe {
            openat(
                dir.as_raw_fd(),
                c_name.as_ptr(),
                O_WRONLY | O_CREAT | O_EXCL | O_CLOEXEC,
                0o600 as c_uint,
            )
        };
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: `fd` is a fresh descriptor owned by us.
        Ok(unsafe { std::fs::File::from_raw_fd(fd) })
    }

    /// Open a parent directory `O_PATH|O_DIRECTORY`: no read
    /// right needed (write+execute-only parents), yet usable
    /// as the dirfd for the `*at` calls below and for
    /// `fstat`. Not fsyncable — the caller falls back to a
    /// spelling sync for that step.
    #[cfg(target_os = "linux")]
    pub(super) fn open_compile_parent_dir_opath(
        parent: &std::path::Path,
    ) -> std::io::Result<std::fs::File> {
        const O_PATH: c_int = 0o10000000;
        const O_DIRECTORY: c_int = 0o200000;
        let c_parent = c_name(parent.as_os_str())?;
        // SAFETY: the C string outlives the call; no mode
        // argument without O_CREAT.
        let fd = unsafe { open(c_parent.as_ptr(), O_PATH | O_DIRECTORY | O_CLOEXEC) };
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: `fd` is a fresh descriptor owned by us.
        Ok(unsafe { std::fs::File::from_raw_fd(fd) })
    }

    /// Open the previous output inside `dir` for its mode.
    /// Linux `O_PATH` stats without opening the file itself
    /// (no permission or device semantics); macOS
    /// `O_NONBLOCK` so a planted FIFO cannot block the
    /// compile the way a plain read open would. The caller
    /// only stats the result.
    pub(super) fn openat_compile_output_read(
        dir: &std::fs::File,
        name: &OsStr,
    ) -> std::io::Result<std::fs::File> {
        #[cfg(target_os = "linux")]
        const PROBE_FLAGS: c_int = 0o10000000 | O_CLOEXEC; // O_PATH
        #[cfg(target_os = "macos")]
        const PROBE_FLAGS: c_int = O_RDONLY | O_NONBLOCK | O_CLOEXEC;
        let c_name = c_name(name)?;
        // SAFETY: the C string outlives the call; no mode
        // argument without O_CREAT.
        let fd = unsafe { openat(dir.as_raw_fd(), c_name.as_ptr(), PROBE_FLAGS) };
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: `fd` is a fresh descriptor owned by us.
        Ok(unsafe { std::fs::File::from_raw_fd(fd) })
    }

    /// Rename `tmp_name` onto `file_name` inside `dir`,
    /// no-replace when asked (Linux `renameat2` with both
    /// dirfds, macOS `renameatx_np(RENAME_EXCL)`).
    pub(super) fn renameat_compile_tmp(
        dir: &std::fs::File,
        tmp_name: &OsStr,
        file_name: &OsStr,
        no_replace: bool,
    ) -> std::io::Result<()> {
        let c_tmp = c_name(tmp_name)?;
        let c_dest = c_name(file_name)?;
        if no_replace {
            #[cfg(target_os = "linux")]
            {
                // Same architecture table as `rename_no_replace`;
                // other architectures report the primitive as
                // unavailable (ENOSYS) so the caller falls back.
                #[cfg(target_arch = "x86_64")]
                const SYS_RENAMEAT2: std::os::raw::c_long = 316;
                #[cfg(target_arch = "x86")]
                const SYS_RENAMEAT2: std::os::raw::c_long = 353;
                #[cfg(target_arch = "arm")]
                const SYS_RENAMEAT2: std::os::raw::c_long = 382;
                #[cfg(any(
                    target_arch = "aarch64",
                    target_arch = "riscv64",
                    target_arch = "loongarch64"
                ))]
                const SYS_RENAMEAT2: std::os::raw::c_long = 276;
                #[cfg(any(
                    target_arch = "x86_64",
                    target_arch = "x86",
                    target_arch = "arm",
                    target_arch = "aarch64",
                    target_arch = "riscv64",
                    target_arch = "loongarch64"
                ))]
                {
                    extern "C" {
                        fn syscall(num: std::os::raw::c_long, ...) -> std::os::raw::c_long;
                    }
                    const RENAME_NOREPLACE: c_uint = 1;
                    // SAFETY: both C strings outlive the call;
                    // both dirfds are the pinned parent.
                    let rc = unsafe {
                        syscall(
                            SYS_RENAMEAT2,
                            dir.as_raw_fd(),
                            c_tmp.as_ptr(),
                            dir.as_raw_fd(),
                            c_dest.as_ptr(),
                            RENAME_NOREPLACE,
                        )
                    };
                    if rc == 0 {
                        return Ok(());
                    }
                    return Err(std::io::Error::last_os_error());
                }
                #[cfg(not(any(
                    target_arch = "x86_64",
                    target_arch = "x86",
                    target_arch = "arm",
                    target_arch = "aarch64",
                    target_arch = "riscv64",
                    target_arch = "loongarch64"
                )))]
                return Err(std::io::Error::from_raw_os_error(38));
            }
            #[cfg(target_os = "macos")]
            {
                const RENAME_EXCL: c_uint = 0x0000_0004;
                // SAFETY: both C strings outlive the call;
                // both dirfds are the pinned parent.
                if unsafe {
                    renameatx_np(
                        dir.as_raw_fd(),
                        c_tmp.as_ptr(),
                        dir.as_raw_fd(),
                        c_dest.as_ptr(),
                        RENAME_EXCL,
                    )
                } == 0
                {
                    return Ok(());
                }
                return Err(std::io::Error::last_os_error());
            }
        }
        // SAFETY: both C strings outlive the call; both
        // dirfds are the pinned parent.
        if unsafe {
            renameat(
                dir.as_raw_fd(),
                c_tmp.as_ptr(),
                dir.as_raw_fd(),
                c_dest.as_ptr(),
            )
        } == 0
        {
            return Ok(());
        }
        Err(std::io::Error::last_os_error())
    }

    /// Remove `name` inside `dir` (the tmp guard's cleanup).
    pub(super) fn unlinkat_compile_tmp(dir: &std::fs::File, name: &OsStr) -> std::io::Result<()> {
        let c_name = c_name(name)?;
        // SAFETY: the C string outlives the call; flags 0
        // removes a file, not a directory.
        if unsafe { unlinkat(dir.as_raw_fd(), c_name.as_ptr(), 0) } == 0 {
            return Ok(());
        }
        Err(std::io::Error::last_os_error())
    }
}

#[cfg(target_os = "linux")]
use compile_at::open_compile_parent_dir_opath;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use compile_at::{
    openat_compile_output_read, openat_compile_tmp_exclusive, renameat_compile_tmp,
    unlinkat_compile_tmp,
};

/// the specification port: split the settings trailer, parse the
/// command lines, play via `PlaybackEngine`, and block until
/// `PlaybackEvent::Finished`. Returns the process exit code
/// (0 on completion — including an EMPTY macro: the reference
/// `extp_etl` has no empty check, `PlaybackForm` plays zero commands
/// and auto-closes; the exit-1 "Empty macro." came from the cross-platform design
/// `MacroRunner` approximation).
///
/// The platform host is the REAL OS backend (`create_host`) — a compiled
/// exe must inject input, register the abort/pause hotkeys, capture the
/// screen and read the clipboard exactly like the recorder does. Only
/// the playback-prompt role stays headless (the runner has no UI).
pub fn play_payload(payload: &str) -> i32 {
    play_payload_with_before_playback(payload, || {})
}

/// [`play_payload`] with a hook the runner binary uses for the macOS
/// permission prompts: `before_playback` runs only once the payload
/// is known to parse, be non-empty and hold the playback lock —
/// immediately before the platform host is created. A corrupt payload
/// (exit `1`), an empty one (exit `0`, nothing to play) or a
/// lock-refused run therefore never fires one-shot permission
/// prompts for a run that injects nothing, mirroring the `--play`
/// hook in `cli.rs`.
pub fn play_payload_with_before_playback(payload: &str, before_playback: impl FnOnce()) -> i32 {
    play_payload_auto(payload, PayloadSource::CompiledExe, None, before_playback)
}

/// [`play_payload`] for `openrecorder-run <file>`: the source decides the
/// parse mode — compiled-exe payloads keep the tolerant per-line parse,
/// raw `.mcrpack`/`.mcr` text gets the strict `ReadCommandsFromFile`
/// parse so `<int> : ` delay prefixes survive.
///
/// Agreed headless contract (APP-8 — the two headless paths, `--play`
/// in `cli.rs` vs this runner, now agree wherever they play the SAME
/// macro):
///
/// | behaviour | plain `.mcr` (`RawMcr`) | compiled exe / `.mcrpack` |
/// |---|---|---|
/// | settings | recorder's FULL persisted settings, like `--play` | extp-isolated: only `playback_speed` + `playback_ignore_timeouts` (+ the local accessibility `ui_scale_percent` for the strip/prompt windows) from `settings.json`, hotkeys from the trailer (or zeroed) |
/// | empty macro | exit 1 (`Empty macro.`), like `--play` | exit 0 (extp has no empty check) |
/// | parse failure | exit 1 | exit 1 on malformed lines (APP-4 — corrupt payload plays nothing); unknown lines still skipped |
///
/// One deliberate difference REMAINS and is pinned here, not hidden:
/// the runner always runs with `compiled_runner=true` (the engine's
/// `extp.etl` template build), even for a plain `.mcr` — so `TYPE
/// ENVIRONMENT` uses the compiled-exe date-format behaviour, while
/// `--play` uses the recorder behaviour. A `.mcr` played via
/// `openrecorder-run` is otherwise identical to `--play`.
pub fn play_payload_source(payload: &str, source: PayloadSource) -> i32 {
    play_payload_source_with_before_playback(payload, source, || {})
}

/// [`play_payload_source`] with the permission-prompt hook — see
/// [`play_payload_with_before_playback`] for the ordering contract.
pub fn play_payload_source_with_before_playback(
    payload: &str,
    source: PayloadSource,
    before_playback: impl FnOnce(),
) -> i32 {
    play_payload_auto(payload, source, None, before_playback)
}

/// [`play_payload_source_with_before_playback`] for a payload read
/// from `anchor_file` (`openrecorder-run <file>`): relative
/// PLAY MACRO paths anchor to that file's folder first, CWD
/// fallback — a macro and its children in one folder play from any
/// working directory.
pub fn play_payload_source_anchored_with_before_playback(
    payload: &str,
    source: PayloadSource,
    anchor_file: &Path,
    before_playback: impl FnOnce(),
) -> i32 {
    play_payload_auto(payload, source, Some(anchor_file), before_playback)
}

/// Public-runner entry point: identical to `play_payload_with` but the
/// PlaybackForm strip is allowed to engage (`extp.etl` the specification runs
/// `Application.Run(PlaybackForm)` — the strip shows unless
/// `hideplaybox=1`, with an `OPENRECORDER_RUN_NO_UI`/headless fallback).
///
/// Like `--play` (APP-10), the runner also takes the playback-only lock
/// (`SingleInstanceGuard::try_acquire_playback`): a second compiled exe
/// — or a `--play` run — while one is playing exits `1` instead of
/// injecting input concurrently. The lock is taken inside
/// `play_payload_impl` after the parse/empty checks, so a refused run
/// never masks a bad macro (and vice versa). The platform host is
/// created lazily inside `play_payload_impl` too — passing
/// `create_host` itself, not its result — so a corrupt/empty/refused
/// run never touches the OS backend, and `before_playback` (the
/// macOS permission prompts) fires after the lock but before the
/// host exists.
fn play_payload_auto(
    payload: &str,
    source: PayloadSource,
    anchor_file: Option<&Path>,
    before_playback: impl FnOnce(),
) -> i32 {
    // A compiled exe's macro lives in the exe itself, so its folder
    // is the anchor: children shipped beside the exe are found from
    // any working directory (CWD remains the fallback). Other
    // sources anchor only when the caller names the file the
    // payload was read from.
    let exe_anchor;
    let anchor_file = match (anchor_file, source) {
        (Some(file), _) => Some(file),
        (None, PayloadSource::CompiledExe) => {
            exe_anchor = std::env::current_exe().ok();
            exe_anchor.as_deref()
        }
        (None, _) => None,
    };
    play_payload_impl(
        payload,
        source,
        anchor_file,
        eng::backends::create_host,
        true,
        || eng::SingleInstanceGuard::try_acquire_playback().map(Some),
        before_playback,
    )
}

/// Parse-only preflight mirroring `play_payload_with`'s source-dependent
/// parse. (The runner no longer needs it to gate its macOS permission
/// prompts — they ride the `before_playback` hook inside
/// `play_payload_impl`, after validation and the playback lock.)
/// `CompiledExe` fails
/// when the tolerant parse reports malformed lines (APP-4); unknown
/// lines still pass (never-crash compatibility). A plain `.mcr`
/// (`RawMcr`) also fails when it parses to zero commands — that is
/// the exit-1 "Empty macro." outcome, unlike the exit-0 empty
/// compiled-exe / `.mcrpack` cases.
pub fn payload_parses(payload: &str, source: PayloadSource) -> Result<(), String> {
    let macro_text = match source {
        PayloadSource::RawMcr => payload.to_string(),
        _ => eng::extract_compiled_exe_trailer(payload).0,
    };
    match source {
        PayloadSource::CompiledExe => {
            let parsed = parse_commands_tolerant(&macro_text);
            if parsed.malformed.is_empty() {
                Ok(())
            } else if parsed.malformed.len() == 1 {
                Err(format!("corrupt compiled payload: {}", parsed.malformed[0]))
            } else {
                // Each entry is already one bounded line; joining
                // all of them would still hand the caller an
                // unbounded body for a payload with many bad lines.
                Err(format!(
                    "corrupt compiled payload: {}; \u{2026}and {} more malformed line(s)",
                    parsed.malformed[0],
                    parsed.malformed.len() - 1
                ))
            }
        }
        PayloadSource::RawMcrPack => eng::mcr::parse_commands(&macro_text)
            .map(|_| ())
            .map_err(|e| bounded_error_line(&e)),
        PayloadSource::RawMcr => {
            let commands =
                eng::mcr::parse_commands(&macro_text).map_err(|e| bounded_error_line(&e))?;
            if commands.is_empty() {
                Err("Empty macro.".to_string())
            } else {
                Ok(())
            }
        }
    }
}

/// `ui == false` keeps the runner fully headless — the hermetic variant
/// tests use (`play_payload_with` injects `HeadlessHost`, so no window is
/// ever attempted under `cargo test`). Test-only: the public runner
/// entries go through [`play_payload_auto`].
#[cfg(test)]
fn play_payload_with(
    payload: &str,
    source: PayloadSource,
    platform_host: Box<dyn eng::PlatformHost>,
) -> i32 {
    play_payload_with_lock(payload, source, platform_host, || Ok(None))
}

/// Test-only variant of [`play_payload_with`] with an injectable
/// playback-lock acquire (mirrors `play_text_headless_platform` in
/// `cli.rs`): tests run WITHOUT the lock by default (`Ok(None)` —
/// unit tests share one process and would otherwise exclude each
/// other); the production lock behaviour is covered by tests calling
/// this directly with a stub or real acquire.
#[cfg(test)]
fn play_payload_with_lock(
    payload: &str,
    source: PayloadSource,
    platform_host: Box<dyn eng::PlatformHost>,
    acquire_playback_lock: impl FnOnce() -> Result<Option<eng::SingleInstanceGuard>, eng::AcquireError>,
) -> i32 {
    play_payload_with_lock_and_hook(
        payload,
        source,
        move || platform_host,
        acquire_playback_lock,
        || {},
    )
}

/// Test-only variant with injectable host factory and
/// `before_playback` hook, so tests can assert the runner's
/// permission prompts fire only after validation + lock and before
/// the platform host is created (mirrors
/// `headless_play_before_playback_fires_only_after_validation`).
#[cfg(test)]
fn play_payload_with_lock_and_hook(
    payload: &str,
    source: PayloadSource,
    make_platform: impl FnOnce() -> Box<dyn eng::PlatformHost>,
    acquire_playback_lock: impl FnOnce() -> Result<Option<eng::SingleInstanceGuard>, eng::AcquireError>,
    before_playback: impl FnOnce(),
) -> i32 {
    play_payload_impl(
        payload,
        source,
        None,
        make_platform,
        false,
        acquire_playback_lock,
        before_playback,
    )
}

/// Headless [`play_payload_source`] for `--play <file.mcrpack|file.exe>`
/// (`cli.rs`): same source-dependent parse/settings/exit codes as the
/// runner, but NO PlaybackForm strip — `--play` is the cron/systemd
/// entry point and must never open a window. The platform host is
/// created lazily, only after the parse/empty checks and the playback
/// lock, mirroring `play_text_headless_platform`.
pub(crate) fn play_payload_source_headless_with(
    payload: &str,
    source: PayloadSource,
    anchor_file: Option<&Path>,
    make_platform: impl FnOnce() -> Box<dyn eng::PlatformHost>,
    acquire_playback_lock: impl FnOnce() -> Result<Option<eng::SingleInstanceGuard>, eng::AcquireError>,
    before_playback: impl FnOnce(),
) -> i32 {
    play_payload_impl(
        payload,
        source,
        anchor_file,
        make_platform,
        false,
        acquire_playback_lock,
        before_playback,
    )
}

/// Playback settings for one runner payload: the recorder's full
/// persisted settings for a plain `.mcr`, the isolated compiled-exe
/// set (local speed/timeout keys plus the embedded trailer) for a
/// compiled exe / `.mcrpack`. Split out of `play_payload_impl` so
/// the isolation contract is unit-testable without a display.
fn runner_settings(
    source: PayloadSource,
    user: &eng::Settings,
    trailer_line: Option<&str>,
) -> eng::Settings {
    // Specified `extp_etl` `Settings`: every playback field is a fixed
    // const/default EXCEPT `SpeedCoefficient`, which the static ctor
    // computes from the registry `PlaybackSpeed` +
    // `PlaybackIgnoreTimeouts` values only. The Rust equivalent of that
    // registry read is `settings.json`, so copy just those keys onto
    // a default `Settings` — the recorder's other mutable settings
    // (NumberOfPlaybacks, PauseOnMouse, DontRestore…) must NOT leak into
    // a compiled exe.
    //
    // A plain `.mcr` played through the runner is the SAME recorder
    // macro `--play` runs (cli.rs), so it does NOT get the compiled-exe
    // isolation: it uses the recorder's full persisted settings,
    // exactly like `play_text_headless`. Only compiled exes and
    // `.mcrpack`s (compiled artifacts) get the extp isolation below.
    let mut settings = match source {
        PayloadSource::RawMcr => user.clone(),
        _ => eng::Settings {
            playback_speed: user.playback_speed,
            playback_ignore_timeouts: user.playback_ignore_timeouts,
            // Accessibility scale has no compiled-exe counterpart and
            // is not playback semantics: the strip/prompt windows this
            // process creates scale from the engine settings
            // (`apply_ui_scale` below), so carry the local value or a
            // compiled exe silently opens at native scale while every
            // other window honours UiScalePercent.
            ui_scale_percent: user.ui_scale_percent,
            ..Default::default()
        },
    };
    if source == PayloadSource::RawMcr {
        // No trailer under RawMcr — `load_settings()` above already
        // supplies the recorder's hotkeys (a stray `abortkey=` line in
        // the file is an unknown command, not a trailer).
    } else if let Some(line) = trailer_line {
        // `extp_etl` `Settings` static ctor + `ReadSettings` start from
        // `(Keys)0`/`None` and set all six fields unconditionally — a
        // partial trailer must not inherit the recorder's Q+Ctrl/P+Ctrl
        // defaults `Settings::default()` carries.
        settings.abort_play_key = 0;
        settings.pause_play_key = 0;
        settings.abort_play_key_mod = eng::HotkeyModifiers(0);
        settings.pause_play_key_mod = eng::HotkeyModifiers(0);
        eng::apply_compiled_exe_trailer(&mut settings, line);
    } else {
        // `extp_etl` `Settings` static ctor sets AbortPlayKey/PausePlayKey
        // to `(Keys)0` — a trailer-less compiled payload registers NO
        // playback hotkeys, unlike the recorder defaults
        // `Settings::default()` carries. (A plain `.mcr` never reaches
        // this branch — it uses the full recorder settings above.)
        settings.abort_play_key = 0;
        settings.pause_play_key = 0;
        // `extp_etl` `HotkeyModifiers.None` (0) — the key-0 chords can't
        // register anyway, but zero the flags for exactness.
        settings.abort_play_key_mod = eng::HotkeyModifiers(0);
        settings.pause_play_key_mod = eng::HotkeyModifiers(0);
    }

    settings
}

fn play_payload_impl(
    payload: &str,
    source: PayloadSource,
    anchor_file: Option<&Path>,
    make_platform: impl FnOnce() -> Box<dyn eng::PlatformHost>,
    ui: bool,
    acquire_playback_lock: impl FnOnce() -> Result<Option<eng::SingleInstanceGuard>, eng::AcquireError>,
    before_playback: impl FnOnce(),
) -> i32 {
    // On OSes without a real backend `create_host()` returns
    // `HeadlessHost` (engine `backends/mod.rs`): input injection,
    // screen capture, window ops and clipboard are all trait-default
    // no-ops, so a compiled exe/`--play` run "succeeds" having done
    // nothing. The specified behaviour never shipped on these OSes, so this is a
    // port-extension warning, not a C# behavior. Linux is excluded
    // since ENG-10: `create_host()` is the real X11 `LinuxHost`,
    // which warns itself when no DISPLAY is usable.
    #[cfg(all(not(target_os = "macos"), not(windows), not(target_os = "linux")))]
    openrecorder_engine::err_line!(
        "openrecorder-run: warning: no OS backend on this platform — \
         input, screen, window and clipboard commands will be no-ops"
    );
    // Only compiled-exe and `.mcrpack` payloads carry the `abortkey=`
    // trailer section; a plain `.mcr` file argument is parsed whole.
    let (macro_text, trailer_line) = match source {
        PayloadSource::RawMcr => (payload.to_string(), None),
        _ => {
            let (text, _) = eng::extract_compiled_exe_trailer(payload);
            (text, eng::compiled_exe_trailer_line(payload))
        }
    };

    let commands = match source {
        // APP-4: a corrupt compiled payload must fail loudly — the
        // specified `extp_etl` would throw on a malformed line and play
        // nothing, so the runner reports every malformed line and exits
        // 1 WITHOUT playing the surviving subset. Unknown lines are
        // still skipped (never-crash compatibility with the strict path).
        PayloadSource::CompiledExe => {
            let parsed = parse_commands_tolerant(&macro_text);
            if !parsed.malformed.is_empty() {
                // Cap the per-line reports: a corrupt payload can
                // carry arbitrarily many malformed lines, and
                // echoing each one floods the log; the refusing
                // line below still states the true total.
                for m in parsed.malformed.iter().take(8) {
                    openrecorder_engine::err_line!(
                        "openrecorder-run: corrupt compiled payload — {m}"
                    );
                }
                openrecorder_engine::err_line!(
                    "openrecorder-run: refusing to play a corrupt compiled payload \
                     ({} malformed line(s)); nothing was played.",
                    parsed.malformed.len()
                );
                return 1;
            }
            parsed.commands
        }
        // `ReadCommandsFromFile`: delay-prefix aware, first malformed
        // line aborts — same contract as `--play` (`cli.rs`).
        PayloadSource::RawMcrPack | PayloadSource::RawMcr => {
            match eng::mcr::parse_commands(&macro_text) {
                Ok(cmds) => cmds,
                Err(e) => {
                    openrecorder_engine::err_line!("openrecorder-run: {}", bounded_error_line(&e));
                    return 1;
                }
            }
        }
    };
    // Empty-macro exit code — aligned with `--play` (cli.rs) for a
    // plain `.mcr`, which is the same recorder macro in both entry
    // points: `play_text_headless` exits 1 on an empty macro, so
    // `openrecorder-run file.mcr` does too. A compiled exe / `.mcrpack`
    // keeps the extp behaviour (exit 0): `extp_etl` the specification has NO
    // empty check — an empty collection still runs `PlaybackForm`, whose
    // `ProcessCommandChain` finishes immediately and
    // `AutoCloseAfterPlayback` closes the form. `PlaybackEngine::start`
    // now runs that same degenerate finish (worker -> `Finished(0)`),
    // so this early return is a shortcut to the identical exit code.
    // Only a PARSE failure is fatal (both paths already returned 1
    // above — the strict `.mcr` path and the tolerant runner parse on
    // malformed lines, APP-4).
    if commands.is_empty() {
        if source == PayloadSource::RawMcr {
            openrecorder_engine::err_line!("openrecorder-run: Empty macro.");
            return 1;
        }
        return 0;
    }

    // Compiled-runner playback takes the same playback-only lock as
    // `--play` (APP-10 follow-up): without it two concurrent compiled
    // exes — or a compiled exe racing a `--play` run — would inject
    // input simultaneously. The guard is held until this function
    // returns, i.e. for the whole playback. Parse/empty failures above
    // already returned, so a refused run never masks a bad macro — and
    // a bad macro never masks a refusal.
    //
    // Ordering: the one-shot macOS permission prompts ride the
    // `before_playback` hook below, which fires only after this
    // lock is held — for the compiled runner exactly as for the
    // GUI binary's `--play` — so a lock-refused run never burns
    // them on a playback that injects nothing. The lock itself is
    // taken here, before any hotkey registration or injection.
    let _playback_guard = match acquire_playback_lock() {
        Ok(guard) => guard,
        Err(eng::AcquireError::AlreadyRunning) => {
            openrecorder_engine::err_line!(
                "openrecorder-run: another playback (--play or compiled runner) \
                 is already running; refusing to play concurrently"
            );
            return 1;
        }
        Err(eng::AcquireError::Io(e)) => {
            // Same degraded-run policy as the `--play` path (and the UI
            // path's Io fallback): a broken config dir must not wedge
            // scheduled playback — warn and continue unguarded.
            openrecorder_engine::err_line!(
                "openrecorder-run: playback lock unavailable ({}); continuing unguarded",
                bounded_error_line(&e)
            );
            None
        }
    };

    // Validation and the lock both passed — only now may the
    // one-shot macOS permission prompts fire (the `before_playback`
    // hook both `--play` and the compiled runner pass in), still
    // before the platform host exists. Settings load likewise
    // waits until here so a corrupt/empty/refused payload triggers
    // none of its side effects.
    before_playback();

    let user = eng::load_settings();
    let settings = runner_settings(source, &user, trailer_line.as_deref());

    // The platform host is created only now — after the parse/empty
    // checks and the playback lock — so a refused or malformed run
    // never touches the OS backend (mirrors `--play` in cli.rs).
    let platform_host = make_platform();
    // `Screen.PrimaryScreen` extent fallback for the strip's ctor
    // placement — read before the host moves into the engine.
    let screen_w = platform_host.primary_screen_width();
    let screen_physical = platform_host.screen_coords_physical();

    // `host.IsStoppedFunc = () => engine.IsStopped`: the playback proxy
    // already ORs the engine stop flag, so a constant-false predicate gives
    // identical `is_stopped` semantics.
    //
    // `RunnerPlaybackHost` adds the compiled-runner prompt channel
    // (`runner_prompt.rs`): MESSAGE BOX / IF MESSAGE / REPEAT /
    // SET CLIPBOARD prompts get real dialogs on the Slint event loop
    // instead of the bare `HeadlessHost` auto-answers. When no event
    // loop runs the receiver is dropped and every prompt falls back to
    // the headless answers — identical to before.
    let (prompt_tx, prompt_rx) =
        std::sync::mpsc::channel::<runner_prompt::RunnerPromptRequest>();
    let mut playback_host = runner_prompt::RunnerPlaybackHost::new(prompt_tx);
    playback_host.set_is_stopped_func(|| false);
    // Whether a strip ends up owning `PAUSE PLAYBACK` is only
    // known after the strip creation below (which needs the
    // engine this host is boxed into); the shared flag is set
    // from the outcome before `engine.start()`.
    let strip_owns_pause = playback_host.strip_pause_flag();

    // Same PLAY MACRO inlining as the UI playback path — see cli.rs.
    // Relative children anchor to the macro's own folder (the
    // compiled exe's, or the file the payload was read from), CWD
    // fallback.
    let collection = eng::collection::playback_collection_anchored(commands, anchor_file);
    let engine = eng::PlaybackEngine::new(platform_host, Box::new(playback_host), settings);
    // The compiled runner is the `extp.etl` template build — its
    // command semantics (e.g. TYPE ENVIRONMENT) differ from the
    // recorder app's. This is set for EVERY source, including a plain
    // `.mcr` played via `openrecorder-run <file.mcr>` (documented on
    // `play_payload_source`): the runner binary IS the extp template,
    // so even a recorder macro played through it gets the compiled
    // runner's TYPE ENVIRONMENT date-format behaviour, unlike `--play`.
    engine.set_compiled_runner(true);
    engine.load_collection(&collection);
    // `Arc` so the strip's pause/stop/close callbacks can hold the
    // engine (`PlaybackEngine` is `Send + Sync` — all state is `Arc`).
    let engine = std::sync::Arc::new(engine);

    // Forward EVERY event (not just Finished): the strip consumes
    // ProgressChanged/IterationChanged/StatusChanged for its status
    // text, progress bar and play count; the headless path below still
    // blocks on `Finished` only.
    let (tx, rx) = std::sync::mpsc::channel::<eng::PlaybackEvent>();
    engine.add_event_handler(move |event| {
        let _ = tx.send(event);
    });

    // `extp_etl` the specification: `playbackForm.AutoCloseAfterPlayback =
    // true` then `Application.Run(playbackForm)` — the PlaybackForm
    // strip shows during playback; with `hideplaybox=1`
    // (`Settings.HidePlayWnd`; `apply_compiled_exe_trailer` already wrote
    // it into `settings`) it is created hidden and pops back on pause
    //. `maybe_new` returns `None` only on
    // `OPENRECORDER_RUN_NO_UI` or when no UI can be created, and the
    // `ui` flag keeps `play_payload_with` (tests) headless.
    // Whole-window accessibility scale (`UiScalePercent`): the strip
    // and prompt dialogs are this process's first windows, so export
    // the factor before creating either — the recorder/launcher do
    // the same at startup (see `ui_scale`). Without this the runner
    // strip stayed at native scale while every other window scaled.
    if ui {
        ui_scale::apply_ui_scale(&engine.settings());
    }
    let strip = if ui {
        playback_strip::PlaybackStripUi::maybe_new(
            &engine,
            &engine.settings(),
            screen_w,
            screen_physical,
        )
    } else {
        None
    };
    // No strip (headless `--play`, no-UI runner, or strip
    // creation failed): `PAUSE PLAYBACK` falls back to the
    // terminal Enter prompt instead of parking with no resume
    // surface. With a strip, the strip/hotkey owns the pause.
    strip_owns_pause.store(strip.is_some(), std::sync::atomic::Ordering::SeqCst);

    engine.start();

    match strip {
        Some(strip_ui) => {
            strip_ui.run(
                std::sync::Arc::new(std::sync::Mutex::new(rx)),
                &engine,
                prompt_rx,
            );
        }
        None => {
            // No strip (`OPENRECORDER_RUN_NO_UI`, or Slint could not
            // create/show a window) — but NOT the prompts: the specified
            // PlaybackForm stays `Visible=false` while its
            // `TopMostMessageBox`/`PromptForm` dialogs still appear, so
            // run a prompt-only event loop (same `OPENRECORDER_RUN_NO_UI`
            // escape hatch applies). When UI is off entirely the channel
            // is dropped and the host auto-answers like before.
            let prompt_loop =
                ui && std::env::var_os(playback_strip::NO_UI_ENV).is_none();
            if prompt_loop {
                let events =
                    std::sync::Arc::new(std::sync::Mutex::new(rx));
                match runner_prompt::run_prompt_only_loop(
                    prompt_rx,
                    std::sync::Arc::clone(&events),
                ) {
                    Some(finished_seen) => {
                        playback_strip::wait_playback_finished(
                            events, &engine, &finished_seen,
                        );
                    }
                    // No event loop could start — the prompt receiver
                    // died with the attempt, so the host already falls
                    // back to headless answers; just wait for Finished.
                    None => {
                        playback_strip::wait_playback_finished(
                            events,
                            &engine,
                            &std::sync::atomic::AtomicBool::new(false),
                        );
                    }
                }
            } else {
                // Headless path — close the prompt channel so the host
                // auto-answers, then block on `Finished` like
                // `MacroRunner`'s `ManualResetEventSlim` (the channel
                // now carries all event kinds, so skip to Finished).
                drop(prompt_rx);
                while let Ok(event) = rx.recv() {
                    if matches!(event, eng::PlaybackEvent::Finished { .. }) {
                        break;
                    }
                }
            }
        }
    }
    0
}

/// Which macro-file kind a path's NAME claims, for the surfaces
/// that pick playback semantics by name (`--play` in
/// [`crate::cli`], `openrecorder-run <file>` via
/// [`read_payload_file`]). Both surfaces must classify the same
/// spelling the same way, so they share this one check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PayloadNameKind {
    /// Plain `.mcr` macro text (no trailer extraction).
    Mcr,
    /// `.mcrpack` pack text (trailer consumed as settings).
    McrPack,
    /// Anything else.
    Other,
}

/// [`PayloadNameKind`] for `path`'s file name on this platform.
pub(crate) fn payload_name_kind(path: &Path) -> PayloadNameKind {
    let Some(name) = path.file_name() else {
        return PayloadNameKind::Other;
    };
    payload_name_kind_for(name, cfg!(windows), has_windows_verbatim_prefix(path))
}

/// Whether `path` carries the Windows verbatim prefix, which
/// disables Win32 name normalization: a trailing dot or space
/// is then part of the literal file name, exactly as on
/// Linux/macOS. Only the exact canonical backslash spelling
/// skips normalization. Every other device-namespace spelling
/// (`\\.\C:\...`, `\\.\UNC\...`, `//?/C:/...`, `//./C:/...`,
/// mixed-separator `\\?/...` or `//?\...`) is normalized like
/// an ordinary DOS/UNC path before the file is opened, so a
/// trailing-dot spelling there still opens the canonical name.
fn has_windows_verbatim_prefix(path: &Path) -> bool {
    path.as_os_str().as_encoded_bytes().starts_with(br"\\?\")
}

/// Classify one file-name component. On Windows the name is
/// first reduced the way Windows reduces it before opening the
/// file, so a spelling Windows resolves to `x.mcrpack` /
/// `x.mcr` classifies like that canonical name: an
/// alternate-data-stream suffix (`x.mcr:stream`, `x.mcr:` and
/// `x.mcr::$DATA` all address streams of `x.mcr`) is dropped —
/// stream syntax is filesystem-level and applies under the
/// verbatim prefix too, where a colon is still never a literal
/// file-name character — and, unless `verbatim`, trailing
/// dots/spaces are stripped (`x.mcrpack.`, `x.mcrpack `,
/// `x.mcr. .` open `x.mcrpack` / `x.mcr`). A verbatim trailing
/// dot/space stays literal (`x.mcrpack.` is then a different
/// file from `x.mcrpack`, and `x.mcrpack.:stream` streams from
/// that dotted host). Off Windows the name is literal
/// throughout: `x.mcrpack.` is a different file and `x.mcr:` a
/// literal name, neither folded into the canonical kind.
/// Byte-wise ASCII matching is exact: `.`, `:` space and the
/// extension letters are ASCII, distinct in both UTF-8 and the
/// WTF-8 encoding `OsStr` uses on Windows.
fn payload_name_kind_for(name: &std::ffi::OsStr, windows: bool, verbatim: bool) -> PayloadNameKind {
    let mut bytes = name.as_encoded_bytes();
    if windows {
        // Drop the stream suffix first (`x.mcr:stream` hosts on
        // `x.mcr`), then strip the trailing dots/spaces Win32
        // normalization removes from the host name itself
        // (`x.mcrpack.`, `x.mcrpack `, `x.mcr .`).
        if let Some(colon) = bytes.iter().position(|&b| b == b':') {
            bytes = &bytes[..colon];
        }
        if !verbatim {
            while matches!(bytes.last(), Some(b' ') | Some(b'.')) {
                bytes = &bytes[..bytes.len() - 1];
            }
        }
    }
    // A leading-dot `.mcr` / `.mcrpack` name has NO
    // `Path::extension()` in Rust, but it is still that kind of
    // file — check the whole name as well as the extension.
    if bytes.eq_ignore_ascii_case(b".mcr") {
        return PayloadNameKind::Mcr;
    }
    if bytes.eq_ignore_ascii_case(b".mcrpack") {
        return PayloadNameKind::McrPack;
    }
    match bytes.iter().rposition(|&b| b == b'.') {
        Some(i) if i > 0 && bytes[i + 1..].eq_ignore_ascii_case(b"mcr") => PayloadNameKind::Mcr,
        Some(i) if i > 0 && bytes[i + 1..].eq_ignore_ascii_case(b"mcrpack") => {
            PayloadNameKind::McrPack
        }
        _ => PayloadNameKind::Other,
    }
}

/// Read `path` and return the runnable payload text plus its
/// [`PayloadSource`] — used by `openrecorder-run <file>` for `.mcrpack`
/// payloads and for inspecting a compiled exe's embedded section. A `.mcr`
/// extension selects [`PayloadSource::RawMcr`] (no trailer extraction);
/// other textual payloads keep [`PayloadSource::RawMcrPack`].
pub fn read_payload_file(path: &Path) -> Result<(String, PayloadSource)> {
    let bytes = read_payload_file_bytes(path)
        .with_context(|| format!("cannot read {}", bounded_path_line(path)))?;
    let (text, source) =
        payload_from_bytes(&bytes).with_context(|| format!("{}", bounded_path_line(path)))?;
    // Classify by the shared name check so the runner and
    // `--play` agree on every spelling (leading-dot names, and
    // on Windows trailing-dot/space and stream spellings that
    // resolve to the canonical name): a plain `.mcr` must not
    // fall into the `.mcrpack` semantics (trailer extraction,
    // extp settings isolation, exit-0-on-empty).
    let is_mcr_name = payload_name_kind(path) == PayloadNameKind::Mcr;
    let source = match source {
        PayloadSource::RawMcrPack if is_mcr_name => PayloadSource::RawMcr,
        s => s,
    };
    Ok((text, source))
}

/// Locate the `openrecorder-run` template next to the running executable —
/// the analogue of the specified `Path.Combine(AppContext.BaseDirectory, "extp.etl")`
/// lookup. `.exe` suffix on Windows.
pub fn default_runner_template() -> Option<std::path::PathBuf> {
    runner_template_next_to(&std::env::current_exe().ok()?)
}

/// [`default_runner_template`] against an explicit executable path.
/// The shipped runner sits next to the REAL binary: when the
/// executable was reached through a symlink (`current_exe` does
/// not resolve it on every platform) its own directory holds no
/// runner, so the canonicalized directory is tried as a fallback.
/// The executable's own directory wins when both hold a runner.
fn runner_template_next_to(exe: &Path) -> Option<std::path::PathBuf> {
    let name = if cfg!(windows) {
        "openrecorder-run.exe"
    } else {
        "openrecorder-run"
    };
    let mut dirs = Vec::new();
    if let Some(dir) = exe.parent() {
        dirs.push(dir.to_path_buf());
    }
    if let Ok(real) = exe.canonicalize() {
        if let Some(dir) = real.parent() {
            if !dirs.iter().any(|d| d == dir) {
                dirs.push(dir.to_path_buf());
            }
        }
    }
    dirs.into_iter()
        .map(|dir| dir.join(name))
        .find(|candidate| candidate.is_file())
}

/// Absolute, lexically-normalized form of `path` for equality checks:
/// `std::path::absolute` joins relative paths onto the cwd WITHOUT
/// resolving `..`, so fold the components ourselves — `.` is dropped
/// and `..` pops the preceding normal component. The result is stable
/// even when the file does not exist yet (where `canonicalize` fails),
/// so spellings like `./x`, `sub/../x` and `a/.././x` all collapse to
/// the same `PathBuf`. Falls back to the raw path only if `absolute`
/// itself errors (e.g. no cwd).
fn normalized_absolute(path: &Path) -> std::path::PathBuf {
    use std::path::Component;
    let abs = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    let mut out = std::path::PathBuf::new();
    for comp in abs.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => match out.components().next_back() {
                // `..` cancels the preceding normal component.
                Some(Component::Normal(_)) => {
                    out.pop();
                }
                // `..` at a filesystem root is a no-op.
                Some(Component::RootDir) | Some(Component::Prefix(_)) => {}
                // Leading `..` on a still-relative fallback path: keep it.
                _ => out.push(comp.as_os_str()),
            },
            _ => out.push(comp.as_os_str()),
        }
    }
    out
}

/// "Same target" check for paths where either side may not exist yet:
/// canonicalize when BOTH resolve (symlink-aware), otherwise compare
/// cwd-absolute normalized spellings so `./`, `..` and subdirectory
/// detours can't slip past a lexical `==` compare. For the mixed case
/// (one side missing) the deepest EXISTING ancestor is canonicalized
/// first so a symlinked parent directory can't hide an overwrite of the
/// real target.
///
/// On Windows the final comparison is case-INSENSITIVE (zh5): NTFS is
/// case-insensitive by default, so `foo.mcr` and `FOO.MCR` name the
/// same file — a lexical `==` (and `canonicalize`, which preserves the
/// caller's casing) would let `compile -o FOO.MCR in.mcr`-style guards
/// miss and overwrite the source. Case folding uses Unicode
/// `to_lowercase`, which covers the ASCII case pairs NTFS folds plus
/// the common non-ASCII ones; it can only differ from the OS's own
/// case table on exotic code points, where erring toward "same" is the
/// safe direction for an overwrite guard.
pub fn paths_same(a: &Path, b: &Path) -> bool {
    // Hard links: two different canonical paths, one inode. The
    // lexical compare below misses them, so an output hard-linked
    // to the input (or to the runner template) slipped past the
    // overwrite guards and compile silently broke the link.
    // Identity is (device, inode) on unix and (volume serial, file
    // index) on Windows; when identity can't be read (missing file,
    // no permission, filesystem without file indices) the lexical
    // compare below still applies.
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if let (Ok(x), Ok(y)) = (std::fs::metadata(a), std::fs::metadata(b)) {
            if x.dev() == y.dev() && x.ino() == y.ino() {
                return true;
            }
        }
    }
    #[cfg(windows)]
    {
        if windows_same_file(a, b) {
            return true;
        }
    }
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(x), Ok(y)) => paths_eq(&x, &y),
        _ => paths_eq(&normalized_symlink_aware(a), &normalized_symlink_aware(b)),
    }
}

/// RAII wrapper so every path out of [`windows_open_identity`]
/// closes the handle exactly once.
#[cfg(windows)]
struct WindowsOwnedHandle(windows_sys::Win32::Foundation::HANDLE);

#[cfg(windows)]
impl Drop for WindowsOwnedHandle {
    fn drop(&mut self) {
        // SAFETY: the handle came from a successful CreateFileW
        // and is owned solely by this wrapper.
        unsafe {
            windows_sys::Win32::Foundation::CloseHandle(self.0);
        }
    }
}

/// Open `path` and read its `BY_HANDLE_FILE_INFORMATION`. The
/// handle stays open in the returned wrapper: identity callers
/// hold both files open at once so a file index freed and reused
/// between the two queries can't produce a false match. Any
/// failure (missing file, access denied) yields `None` — never a
/// panic, never a guess.
#[cfg(windows)]
fn windows_open_identity(
    path: &Path,
) -> Option<(
    WindowsOwnedHandle,
    windows_sys::Win32::Storage::FileSystem::BY_HANDLE_FILE_INFORMATION,
)> {
    windows_open_identity_access(path, windows_sys::Win32::Foundation::GENERIC_READ)
}

#[cfg(windows)]
fn windows_open_identity_access(
    path: &Path,
    desired_access: u32,
) -> Option<(
    WindowsOwnedHandle,
    windows_sys::Win32::Storage::FileSystem::BY_HANDLE_FILE_INFORMATION,
)> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_NORMAL,
        FILE_FLAG_BACKUP_SEMANTICS, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
        OPEN_EXISTING,
    };

    let wide: Vec<u16> = path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    // Read-only access with full sharing, so probing identity
    // never blocks (or is blocked by) a concurrent reader,
    // writer, or deleter of the file. BACKUP_SEMANTICS lets
    // directories open too, matching the unix metadata check.
    // SAFETY: `wide` is NUL-terminated and outlives the call;
    // the remaining arguments are plain values/null pointers as
    // CreateFileW documents.
    let handle = unsafe {
        CreateFileW(
            wide.as_ptr(),
            desired_access,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            std::ptr::null(),
            OPEN_EXISTING,
            FILE_ATTRIBUTE_NORMAL | FILE_FLAG_BACKUP_SEMANTICS,
            std::ptr::null_mut(),
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        return None;
    }
    let handle = WindowsOwnedHandle(handle);
    // SAFETY: BY_HANDLE_FILE_INFORMATION is plain data; zeroed
    // is a valid initial value and the call fills it on success.
    let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: `handle` is a live file handle and `info` is a
    // valid, writable BY_HANDLE_FILE_INFORMATION.
    if unsafe { GetFileInformationByHandle(handle.0, &mut info) } == 0 {
        return None;
    }
    Some((handle, info))
}

/// Windows hard-link identity for [`paths_same`]: two paths name
/// the same file when `GetFileInformationByHandle` reports the
/// same volume serial number and file index for both. A
/// filesystem that reports a zero file index (such as FAT) yields
/// `false` and the caller falls back to the lexical comparison.
#[cfg(windows)]
fn windows_same_file(a: &Path, b: &Path) -> bool {
    fn identity(path: &Path) -> Option<(WindowsOwnedHandle, u32, u64)> {
        let (handle, info) = windows_open_identity(path)?;
        let index = (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow);
        if index == 0 {
            // No usable file index on this filesystem: report
            // "unknown" instead of matching every file on the volume.
            return None;
        }
        Some((handle, info.dwVolumeSerialNumber, index))
    }

    match (identity(a), identity(b)) {
        (Some((_ha, vol_a, idx_a)), Some((_hb, vol_b, idx_b))) => vol_a == vol_b && idx_a == idx_b,
        _ => false,
    }
}

/// Number of hard links to `path` on Windows
/// (`nNumberOfLinks`), or `None` when it cannot be read. A zero
/// count is how filesystems without link tracking report, so it
/// is treated as unknown rather than "no links".
#[cfg(windows)]
fn windows_link_count(path: &Path) -> Option<u32> {
    let (_handle, info) = windows_open_identity(path)?;
    (info.nNumberOfLinks > 0).then_some(info.nNumberOfLinks)
}

/// PathBuf equality with the platform's filesystem case rules: exact
/// on case-sensitive filesystems, case-folded on Windows (see
/// [`paths_same`]).
pub(crate) fn paths_eq(x: &Path, y: &Path) -> bool {
    if x == y {
        return true;
    }
    #[cfg(windows)]
    {
        x.as_os_str().to_string_lossy().to_lowercase()
            == y.as_os_str().to_string_lossy().to_lowercase()
    }
    #[cfg(not(windows))]
    {
        false
    }
}

/// Like [`normalized_absolute`] but resolves symlinks in the deepest
/// existing ancestor: `linkdir/x` where `linkdir` is a symlink compares
/// equal to the real directory's `x`.
pub(crate) fn normalized_symlink_aware(path: &Path) -> std::path::PathBuf {
    let abs = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    // Walk up to the deepest ancestor that exists and canonicalize it.
    let mut ancestor = abs.as_path();
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    loop {
        if ancestor.exists() {
            break;
        }
        match ancestor.file_name() {
            Some(name) => {
                tail.push(name.to_os_string());
                match ancestor.parent() {
                    Some(p) => ancestor = p,
                    None => break,
                }
            }
            None => break,
        }
    }
    let mut base = ancestor
        .canonicalize()
        .unwrap_or_else(|_| ancestor.to_path_buf());
    for comp in tail.iter().rev() {
        base.push(comp);
    }
    normalized_absolute(&base)
}

/// Hard-link identity of ONE path — (device, inode) on unix,
/// (volume serial, file index) on Windows — for the scheduler's
/// bounded identity probe, which keys each spelling once instead
/// of comparing pairs. `None` when identity cannot be read
/// (missing file, no permission, filesystem without file indices,
/// other platforms); callers then fall back to the resolved-path
/// comparison, exactly like [`paths_same`].
///
/// This is NOT a replacement for [`paths_same`] in the compile
/// overwrite guards: those keep the unbounded pairwise check
/// (on Windows holding both handles open at once, so a freed file
/// index cannot be reused between the two queries). Sequential
/// per-spelling probes cannot hold that guarantee — a file deleted
/// and recreated between two probes in one batch could in
/// principle reuse the identity — which is acceptable for
/// schedule-entry identity (worst case two entries for one file
/// are merged) and not for an overwrite guard.
pub(crate) fn file_hard_identity(path: &Path) -> Option<(u64, u64)> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let md = std::fs::metadata(path).ok()?;
        Some((md.dev(), md.ino()))
    }
    #[cfg(windows)]
    {
        let (_handle, info) = windows_open_identity(path)?;
        let index = (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow);
        // Zero index: no usable identity on this filesystem (FAT);
        // matching on it would merge every file on the volume.
        (index != 0).then_some((u64::from(info.dwVolumeSerialNumber), index))
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = path;
        None
    }
}

/// Guard for CLI use: reject obviously wrong invocations early.
/// Canonicalizes when both paths exist so `./x.mcr` vs `x.mcr` (and
/// symlinked spellings) can't slip past the lexical compare and get
/// overwritten with exe bytes.
pub fn ensure_output_differs(input: &Path, output: &Path) -> Result<()> {
    if paths_same(input, output) {
        bail!(
            "input and output paths are identical: {}",
            bounded_path_line(input)
        );
    }
    Ok(())
}

/// File names of the shipped application binaries. The compile
/// output must never land on any of them in the running
/// executable's directory (see
/// [`ensure_compile_output_not_app_binary`]).
const APP_BINARY_NAMES: [&str; 4] = [
    "openrecorder",
    "openrecorder-launcher",
    "openrecorder-compile",
    "openrecorder-run",
];

/// Why a compile output would not survive the Windows file
/// namespace verbatim, or `None` when it would. A `:` in a
/// component does not name a file there: `out.exe:hidden`
/// addresses an alternate data stream of `out.exe`, so a compile
/// rename onto it lands the exe in an invisible stream while
/// reporting success for a file the user cannot see or run (and
/// no overwrite prompt ever fires, because the stream need not
/// exist even when its host file does). A reserved device name
/// (`nul.exe`, `CON`, `com1.txt`) is likewise not a file in any
/// directory. A trailing space or dot is stripped by the Win32
/// namespace, silently renaming the output (`out.exe ` becomes
/// `out.exe`, `...` becomes nothing). Every file-name component
/// is checked, so a mangled or reserved directory component
/// (`dir /out.exe`, `dir:name/out.exe`, `dir/com1/out.exe`) is
/// refused too; leading/internal spaces, inner dots and unicode
/// are preserved by Windows and pass.
///
/// The verdict is the engine's shared byte-wise Windows-spelling
/// parse ([`eng::windows_mangled_write_path_reason`], the same
/// one the save/copy/store writers use), not a host `Path`
/// component walk: a walk leaves namespace prefix parts as
/// ordinary components — the `C:` of `\\.\C:\out.exe` and of a
/// DosDevices alias, a `GLOBALROOT` redirector server/share
/// named like a device (`...\\Mup\\con\\share\\out.exe`), a
/// `;session` selector colon — and refused those legitimate
/// outputs, while off Windows it treats `\\` as an ordinary
/// character and cannot judge the spelling at all. Pure and
/// platform-independent so the logic is pinned by tests
/// everywhere; only the refusal in
/// [`ensure_compile_output_name_not_mangled`] is Windows-gated.
#[cfg(any(windows, test))]
fn compile_output_mangled_reason(output: &Path) -> Option<&'static str> {
    eng::windows_mangled_write_path_reason(output)
}

/// The symlink-resolved target of a compile output and why
/// Windows would mangle ITS name, or `None` when the output is
/// not a link, the link does not resolve (a loop — the
/// parent-existence guard reports that), or the target name is
/// clean. A symlinked output keeps the link and the compile
/// rename lands on the resolved target spelled out in full, so
/// a dangling link with a clean typed name (`out.exe` ->
/// `nul.exe`, `real.exe:hidden`, `real.exe `, `CON/out.exe`)
/// would otherwise land the exe on a device, in an alternate
/// data stream, or under the stripped name while reporting
/// success — the typed-name check alone never sees the name
/// the file actually lands at. A symlinked parent directory
/// needs no such check: the rename spells only the clean typed
/// path and traversal through the reparse point uses the
/// stored target verbatim, never re-normalized. Pure verdict,
/// pinned by tests everywhere; only the refusal in
/// [`ensure_compile_output_name_not_mangled`] is Windows-gated.
#[cfg(any(windows, test))]
fn compile_output_link_target_mangled_reason(
    output: &Path,
) -> Option<(std::path::PathBuf, &'static str)> {
    let resolved = eng::resolve_symlink_target(output).ok()?;
    if resolved == output {
        return None;
    }
    compile_output_mangled_reason(&resolved).map(|reason| (resolved, reason))
}

/// Reject a compile output whose name Windows would silently
/// mangle (alternate data streams, stripped trailing space/dot)
/// or that names a reserved Windows device (`nul.exe`, `CON`,
/// `dir/com1/out.exe`); see [`compile_output_mangled_reason`].
/// Both spellings are judged: the typed path (a reserved or
/// stream typed name never reaches a link behind it on
/// Windows) and, for a symlinked output, the resolved target
/// the rename actually lands on (see
/// [`compile_output_link_target_mangled_reason`]). Off Windows
/// these are ordinary file names — colons, trailing
/// spaces/dots and device-like stems are legal and preserved —
/// so the guard is a no-op there. [`compile_commands`] applies
/// this for every caller, before writing and again immediately
/// before the rename; the compile CLI and the UI save picker
/// also call it before their overwrite prompt.
pub fn ensure_compile_output_name_not_mangled(output: &Path) -> Result<()> {
    #[cfg(windows)]
    {
        if let Some(reason) = compile_output_mangled_reason(output) {
            bail!(
                "output path {} {reason} — choose a different output path",
                bounded_path_line(output)
            );
        }
        if let Some((resolved, reason)) = compile_output_link_target_mangled_reason(output) {
            bail!(
                "output path {} resolves to {}, which {reason} — \
                 choose a different output path",
                bounded_path_line(output),
                bounded_path_line(&resolved)
            );
        }
    }
    #[cfg(not(windows))]
    let _ = output;
    Ok(())
}

/// Reject a compile output that would overwrite an application
/// binary: the running executable itself, or one of its shipped
/// siblings (GUI / launcher / compiler / runner) in the same
/// directory.
///
/// The compile write is tmp+rename, and renaming over a running
/// image SUCCEEDS on unix — the process keeps the old inode, but
/// the file on disk becomes a compiled macro, so the next launch
/// runs the macro instead of the application. On Windows the
/// rename onto a running image fails instead, but only after the
/// whole tmp exe was written and with a generic "cannot write"
/// error. The overwrite prompt / `--force` (CLI) and the save
/// dialog's overwrite confirm (UI) are not a guard here: they ask
/// about replacing *a* file, not about destroying the installed
/// application, and `--force` skips even that. Reject up front,
/// unconditionally.
///
/// Identity is [`paths_same`], so `./`/`..` spellings, symlinks
/// (including a dangling link whose target is the protected path,
/// resolved via `resolve_symlink_target` — the path the rename
/// would actually land on), hard links and Windows case variants
/// all match, including when the running executable itself was
/// reached through a symlink (the siblings next to the real
/// binary are protected, not just names next to the link). A
/// same-named file in a DIFFERENT directory, and a
/// symlink onto an ordinary file, stay allowed. When the running
/// executable cannot be located there is nothing definite to
/// protect, so the check passes rather than guessing.
pub fn ensure_compile_output_not_app_binary(output: &Path) -> Result<()> {
    match std::env::current_exe() {
        Ok(exe) => ensure_output_not_app_binary(output, &exe),
        Err(_) => Ok(()),
    }
}

/// [`ensure_compile_output_not_app_binary`] against an explicit
/// running-executable path (testable without a real install).
fn ensure_output_not_app_binary(output: &Path, exe: &Path) -> Result<()> {
    // The rename lands on the symlink-resolved target, so check
    // that spelling too: a dangling symlink pointing at a
    // protected path does not canonicalize to it.
    let mut candidates = vec![output.to_path_buf()];
    if let Ok(resolved) = eng::resolve_symlink_target(output) {
        if resolved != output {
            candidates.push(resolved);
        }
    }
    let mut protected = vec![exe.to_path_buf()];
    // The shipped siblings live next to the REAL binary. When the
    // executable was reached through a symlink (`current_exe`
    // does not resolve it on every platform), the link's directory
    // holds no siblings, so deriving the protected names from it
    // alone left the real GUI/launcher/compiler/runner
    // overwritable. Protect the canonicalized executable and its
    // directory too; a deleted-while-running executable simply
    // fails to canonicalize and keeps the original spelling.
    let mut dirs = Vec::new();
    if let Some(dir) = exe.parent() {
        dirs.push(dir.to_path_buf());
    }
    if let Ok(real) = exe.canonicalize() {
        if real != exe {
            protected.push(real.clone());
        }
        if let Some(dir) = real.parent() {
            if !dirs.iter().any(|d| d == dir) {
                dirs.push(dir.to_path_buf());
            }
        }
    }
    for dir in &dirs {
        for name in APP_BINARY_NAMES {
            let file_name = if cfg!(windows) {
                format!("{name}.exe")
            } else {
                name.to_string()
            };
            protected.push(dir.join(file_name));
        }
    }
    for candidate in &candidates {
        for path in &protected {
            if paths_same(candidate, path) {
                bail!(
                    "output path would overwrite an application binary: {} \
                     — choose a different output path",
                    bounded_path_line(output)
                );
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Regression: the compile landing's parent-dir sync used a
    /// plain blocking `File::open` on the parent spelling. A
    /// parent directory swapped for a FIFO between the rename
    /// and the sync (sync tool / stray cleanup racing a
    /// compile) parked the compile in `open` forever, after the
    /// exe had already landed. The sync must fail fast instead,
    /// while a real directory still syncs.
    #[cfg(unix)]
    #[test]
    fn compile_parent_dir_sync_does_not_block_on_fifo_parent() {
        let dir = std::env::temp_dir().join(format!(
            "or_compile_sync_fifo_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        sync_parent_dir(&dir.join("out.exe"));
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(std::process::Command::new("mkfifo")
            .arg(&dir)
            .status()
            .unwrap()
            .success());
        let (tx, rx) = std::sync::mpsc::channel::<()>();
        let path = dir.join("out.exe");
        std::thread::spawn(move || {
            sync_parent_dir(&path);
            let _ = tx.send(());
        });
        let result = rx.recv_timeout(std::time::Duration::from_secs(5));
        let _ = std::fs::remove_file(&dir);
        result.expect("compile parent-dir sync blocked on a swapped-in FIFO");
    }

    #[test]
    fn append_extract_round_trip() {
        let payload = b"DELAY : 10\nabortkey=81;abortkeymod=2;pausekey=80;pausekeymod=2;hideplaybox=0;blockinput=1";
        let exe = append_payload(b"FAKE-RUNNER-BYTES", payload);
        assert_eq!(extract_embedded_payload(&exe), Some(&payload[..]));
    }

    #[test]
    fn extract_rejects_non_exe_and_bad_lengths() {
        assert_eq!(extract_embedded_payload(b"plain text payload"), None);
        // Magic present but length doesn't land on EOF.
        let mut bad = Vec::new();
        bad.extend_from_slice(b"runner");
        bad.extend_from_slice(PAYLOAD_MAGIC);
        bad.extend_from_slice(&999u64.to_le_bytes());
        bad.extend_from_slice(b"short");
        assert_eq!(extract_embedded_payload(&bad), None);
        // Truncated header.
        let mut trunc = b"runner".to_vec();
        trunc.extend_from_slice(&PAYLOAD_MAGIC[..PAYLOAD_MAGIC.len() - 1]);
        assert_eq!(extract_embedded_payload(&trunc), None);
    }

    #[test]
    fn extract_returns_none_on_large_no_magic_input() {
        // BUILD-2b regression: a ~400MB debug `openrecorder-run`
        // binary with NO payload made the old `windows().rposition()`
        // scan spin 10s+ per pass (bare runner / runner-with-file-arg
        // missed the 30s e2e timeout). 64MB of magic-free bytes must
        // return None — and stay fast with the memmem search (the
        // e2e `compile_then_run_compiled_exe` test is the timing guard).
        let mut buf = vec![0u8; 64 * 1024 * 1024];
        // Deterministic pseudo-random fill so no accidental magic
        // prefix/suffix alignment hides a slow path.
        let mut state: u64 = 0x9E37_79B9_7F4A_7C15;
        for b in buf.iter_mut() {
            state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
            *b = (state >> 33) as u8;
        }
        assert_eq!(extract_embedded_payload(&buf), None);
        // And a magic at the very end of a large buffer is still found.
        let exe = append_payload(&buf, b"DELAY : 1\n");
        assert_eq!(
            extract_embedded_payload(&exe),
            Some(&b"DELAY : 1\n"[..])
        );
    }

    #[test]
    fn extract_skips_magic_inside_payload() {
        // Payload itself contains the magic string; the LAST valid
        // occurrence (the real trailer) must win... actually the appended
        // magic comes after the payload, so rposition finds it first.
        let mut payload = b"COMMENT : hi\n".to_vec();
        payload.extend_from_slice(PAYLOAD_MAGIC);
        payload.extend_from_slice(b"not a length");
        let exe = append_payload(b"RUNNER", &payload);
        assert_eq!(extract_embedded_payload(&exe), Some(&payload[..]));
    }

    #[test]
    fn payload_from_bytes_falls_back_to_raw_text() {
        let text = "DELAY : 5\nabortkey=1;abortkeymod=0;pausekey=2;pausekeymod=0;hideplaybox=0;blockinput=0";
        let (payload, source) = payload_from_bytes(text.as_bytes()).unwrap();
        assert_eq!(payload, text);
        assert_eq!(source, PayloadSource::RawMcrPack);
    }

    #[test]
    fn payload_from_bytes_rejects_executable_without_payload() {
        // A foreign exe (or a compiled exe with a truncated payload)
        // must fail loudly, not decode as macro text: the raw-text
        // fallback skipped every unknown line, so pointing the runner
        // at the wrong binary exited 0 silently — and a command-looking
        // string inside the binary would have been played.
        for bytes in [
            &b"MZ\x90\x00\x03\x00\x00\x00FAKE-PE"[..],
            // The PE signature is two bytes: an exe truncated to
            // just the signature (or signature + one byte) is
            // still an executable image, not macro text — the old
            // blanket 4-byte minimum decoded it as text and the
            // runner exited 0 silently.
            &b"MZ"[..],
            &b"MZ\x90"[..],
            &b"\x7fELF\x02\x01\x01\x00FAKE-ELF"[..],
            &b"\xcf\xfa\xed\xfeFAKE-MACHO"[..],
        ] {
            let err = payload_from_bytes(bytes).unwrap_err();
            assert!(
                format!("{err:#}").contains("No embedded macro found."),
                "{err:#}"
            );
        }
        // Truncated compiled exe: magic present, length runs past EOF.
        let mut trunc = b"\x7fELF".to_vec();
        trunc.extend_from_slice(PAYLOAD_MAGIC);
        trunc.extend_from_slice(&100u64.to_le_bytes());
        trunc.extend_from_slice(b"DELAY : 5");
        assert!(payload_from_bytes(&trunc).is_err());
        // Plain text still falls back to the raw-text path —
        // including a lone `M`, which is not yet the signature.
        assert_eq!(
            payload_from_bytes(b"DELAY : 5\n").unwrap().1,
            PayloadSource::RawMcrPack
        );
        assert_eq!(
            payload_from_bytes(b"M").unwrap().1,
            PayloadSource::RawMcrPack
        );
    }

    #[test]
    fn parse_commands_tolerant_skips_unknown_lines() {
        // Unknown lines are skipped silently (never-crash compatibility with
        // the strict parser); the surviving commands still parse.
        let parsed = parse_commands_tolerant("DELAY : 5\nNOT A COMMAND\nENDIF\n\n");
        assert_eq!(parsed.commands.len(), 2);
        assert!(parsed.malformed.is_empty());
    }

    #[test]
    fn parse_commands_tolerant_reports_malformed_lines() {
        // APP-4: a KNOWN keyword with unparseable fields is reported,
        // not dropped silently — the caller refuses to play the payload.
        let parsed = parse_commands_tolerant("DELAY : 5\nDELAY : notanint\nDELAY : 6\n");
        assert_eq!(parsed.commands.len(), 2);
        assert_eq!(parsed.malformed.len(), 1);
        assert!(
            parsed.malformed[0].starts_with("line 2:"),
            "malformed entry names the real line: {}",
            parsed.malformed[0]
        );
        assert!(parsed.malformed[0].contains("DELAY : notanint"));
    }

    #[test]
    fn parse_commands_tolerant_malformed_entry_is_bounded() {
        // A corrupt payload mega-line must not produce a mega-byte
        // stderr/dialog string (message + raw line both truncated).
        let text = format!("DELAY : {}\n", "9".repeat(100_000));
        let parsed = parse_commands_tolerant(&text);
        assert_eq!(parsed.malformed.len(), 1);
        assert!(
            parsed.malformed[0].len() < 500,
            "malformed entry is bounded: {} bytes",
            parsed.malformed[0].len()
        );
        assert!(parsed.malformed[0].starts_with("line 1:"));
    }

    #[test]
    fn grapheme_safe_head_and_tail_keep_whole_clusters() {
        // Fits: verbatim, even ending in a joiner cluster.
        assert_eq!(grapheme_safe_head("ab", 2), "ab");
        assert_eq!(grapheme_safe_head("a\u{200d}", 2), "a\u{200d}");
        assert_eq!(grapheme_safe_head("abc", 0), "");
        // Exact boundary: the whole cluster within budget stays.
        assert_eq!(grapheme_safe_head("abe\u{301}cd", 4), "abe\u{301}");
        // Straddling cluster drops whole; a head landing right
        // after a joiner drops that cluster too.
        assert_eq!(grapheme_safe_head("abe\u{301}cd", 3), "ab");
        assert_eq!(grapheme_safe_head("xa\u{200d}bcdef", 3), "x");
        assert_eq!(
            grapheme_safe_head(
                "x\u{1f3f4}\u{e0067}\u{e0062}\u{e0065}\u{e006e}\u{e0067}\u{e007f}y",
                8
            ),
            "x\u{1f3f4}\u{e0067}\u{e0062}\u{e0065}\u{e006e}\u{e0067}\u{e007f}"
        );
        assert_eq!(
            grapheme_safe_head(
                "x\u{1f3f4}\u{e0067}\u{e0062}\u{e0065}\u{e006e}\u{e0067}\u{e007f}y",
                7
            ),
            "x"
        );
        // Tail on a boundary is verbatim; inside a cluster it
        // starts after it.
        let text = "ab\u{1f1fb}\u{1f1f3}cd";
        assert_eq!(grapheme_safe_tail(text, 2), "\u{1f1fb}\u{1f1f3}cd");
        assert_eq!(grapheme_safe_tail(text, 2 + '\u{1f1fb}'.len_utf8()), "cd");
        assert_eq!(grapheme_safe_tail("abe\u{301}cd", 3), "cd");
        // An indicator run reaching past the context slack has
        // unknown pairing parity: leading indicators drop.
        let run = format!("{}\u{1f1fb}\u{1f1f3}tail", "\u{1f1fb}".repeat(100));
        let start = run.len() - "\u{1f1f3}tail".len();
        assert_eq!(grapheme_safe_tail(&run, start), "tail");
    }

    #[test]
    fn bounded_display_line_escapes_and_elides() {
        // Ordinary text is verbatim.
        assert_eq!(bounded_display_line("/tmp/a b.mcr"), "/tmp/a b.mcr");
        // Forging chars: newline/CR/tab escaped, controls, bidi
        // and isolated zero-width chars shown as \u{...} — an
        // isolated zero-width char escapes instead of dropping,
        // so a name differing from a plain one only by such a
        // char cannot impersonate it on stderr or in a prompt.
        let evil = "a\nb\rc\td\u{1b}[31me\u{202e}f\u{200b}g\u{2060}h";
        let line = bounded_display_line(evil);
        assert_eq!(
            line,
            "a\\nb\\rc\\td\\u{1b}[31me\\u{202e}f\\u{200b}g\\u{2060}h"
        );
        assert_eq!(
            bounded_display_line("/tmp/safe\u{200b}.mcr"),
            "/tmp/safe\\u{200b}.mcr"
        );
        assert_ne!(
            bounded_display_line("/tmp/safe\u{200b}.mcr"),
            bounded_display_line("/tmp/safe.mcr")
        );
        assert_eq!(
            bounded_display_line("a\u{feff}b \u{200c}c"),
            "a\\u{feff}b \\u{200c}c"
        );
        assert!(!line.contains('\n') && !line.contains('\u{1b}'));
        // Tag chars, blank placeholders outside their script,
        // stray variation selectors and the remaining
        // default-ignorables escape like the UI/engine lines, so
        // a path carrying them cannot look empty or impersonate
        // the space-separated plain name on stderr or in a
        // prompt; script-context spelling (flag tag sequence,
        // braille spacing, Hangul filler, selector after a base)
        // and a joining ZWJ/ZWNJ render as written, while an
        // isolated joiner escapes with the other zero-width
        // chars.
        assert_eq!(
            bounded_display_line("safe\u{e0067}\u{3164}\u{2800}\u{fe0f} \u{2065}\u{00ad}x"),
            "safe\\u{e0067}\\u{3164}\\u{2800}\\u{fe0f} \\u{2065}\\u{ad}x"
        );
        let england = "\u{1f3f4}\u{e0067}\u{e0062}\u{e0065}\u{e006e}\u{e0067}\u{e007f}";
        assert_eq!(bounded_display_line(england), england);
        assert_eq!(
            bounded_display_line("\u{2801}\u{2800}\u{2803} \u{3131}\u{3164} \u{2764}\u{fe0f}"),
            "\u{2801}\u{2800}\u{2803} \u{3131}\u{3164} \u{2764}\u{fe0f}"
        );
        let family = "\u{1f468}\u{200d}\u{1f469}";
        assert_eq!(bounded_display_line(family), family);
        let persian = "\u{645}\u{6cc}\u{200c}\u{62e}";
        assert_eq!(bounded_display_line(persian), persian);
        assert_eq!(bounded_display_line("a \u{200d} b"), "a \\u{200d} b");
        // Extreme length: capped, head and tail survive.
        let long = format!("{}TAIL", "x".repeat(100_000));
        let line = bounded_display_line(&long);
        assert_eq!(line.chars().count(), MAX_DISPLAY_LINE_CHARS);
        assert!(line.starts_with("xxx") && line.ends_with("TAIL"), "{line}");
        assert!(line.contains('\u{2026}'));
    }

    #[test]
    fn malformed_and_payload_errors_render_bounded_lines() {
        // A malformed line carrying terminal/bidi controls is
        // reported escaped, on one line.
        let parsed = parse_commands_tolerant("DELAY : \u{1b}[31m\u{202e}nope\n");
        assert_eq!(parsed.malformed.len(), 1);
        assert!(!parsed.malformed[0].contains('\u{1b}'), "{}", parsed.malformed[0]);
        assert!(!parsed.malformed[0].contains('\u{202e}'), "{}", parsed.malformed[0]);
        // Many malformed lines: the summary names the first and
        // counts the rest instead of joining every entry.
        let payload = "DELAY : nope\n".repeat(500);
        let err = payload_parses(&payload, PayloadSource::CompiledExe).unwrap_err();
        assert!(err.contains("and 499 more malformed line(s)"), "{err}");
        assert!(err.chars().count() <= MAX_DISPLAY_LINE_CHARS + 64, "{err}");
        // An evil path in a compile guard error is one line.
        let evil = Path::new("/tmp/a\nb\u{1b}[31m.mcr");
        let err = ensure_output_differs(evil, evil).unwrap_err();
        let msg = format!("{err:#}");
        assert!(!msg.contains('\n') && !msg.contains('\u{1b}'), "{msg}");
        assert!(msg.contains("identical"), "{msg}");
    }

    #[test]
    fn compile_macro_truncates_at_trial_cap() {
        let tmp = std::env::temp_dir().join(format!("or_compile_test_{}", std::process::id()));
        std::fs::create_dir_all(&tmp).unwrap();
        let mcr = tmp.join("many.mcr");
        let runner = tmp.join("runner-fake");
        let exe = tmp.join("many.exe");
        let mut text = String::new();
        for _ in 0..TRIAL_COMMAND_LIMIT + 5 {
            text.push_str("DELAY : 1\n");
        }
        std::fs::write(&mcr, &text).unwrap();
        // Mach-O magic + runner marker so the template guards accept
        // the fake (executable image AND `openrecorder-run` identity).
        let mut fake_runner = b"\xcf\xfa\xed\xfeFAKE-RUNNER".to_vec();
        fake_runner.extend_from_slice(RUNNER_TEMPLATE_MARKER);
        std::fs::write(&runner, &fake_runner).unwrap();

        let report = compile_macro(
            &mcr,
            &exe,
            &runner,
            &eng::CompiledExeSettings::default(),
            false,
        )
        .unwrap();
        assert_eq!(report.total_commands, TRIAL_COMMAND_LIMIT + 5);
        assert_eq!(report.compiled_commands, TRIAL_COMMAND_LIMIT);
        assert!(report.truncated);

        let exe_bytes = std::fs::read(&exe).unwrap();
        let payload =
            String::from_utf8(extract_embedded_payload(&exe_bytes).unwrap().to_vec()).unwrap();
        assert_eq!(payload.matches("DELAY : 1").count(), TRIAL_COMMAND_LIMIT);
        assert!(payload.contains("abortkey="));
        std::fs::remove_dir_all(&tmp).ok();
    }

    #[test]
    fn runner_settings_compiled_keeps_local_ui_scale_and_trailer_options() {
        // The compiled runner's strip/prompt windows are scaled from
        // the engine settings (`apply_ui_scale(&engine.settings())`),
        // so the isolated compiled-exe settings must carry the local
        // accessibility scale — otherwise a compiled exe always opens
        // at native scale however the user set UiScalePercent, while
        // the same macro as a plain `.mcr` scales. The embedded
        // trailer still decides hideplaybox/blockinput/hotkeys, and
        // unrelated recorder playback settings stay isolated.
        let mut user = eng::Settings::default();
        user.ui_scale_percent = 150;
        user.playback_speed = 9;
        user.playback_ignore_timeouts = true;
        user.number_of_playbacks = 7;
        user.pause_on_mouse = true;
        user.play_rec_forms_on_the_right = true;
        user.hide_play_wnd = true;
        user.block_input_on_playback = false;
        let trailer =
            "abortkey=81;abortkeymod=2;pausekey=80;pausekeymod=2;hideplaybox=0;blockinput=1";
        for source in [PayloadSource::CompiledExe, PayloadSource::RawMcrPack] {
            let s = runner_settings(source, &user, Some(trailer));
            assert_eq!(s.ui_scale_percent, 150, "{source:?}");
            assert_eq!(s.playback_speed, 9, "{source:?}");
            assert!(s.playback_ignore_timeouts, "{source:?}");
            assert!(!s.hide_play_wnd, "{source:?}: trailer wins");
            assert!(s.block_input_on_playback, "{source:?}: trailer wins");
            assert_eq!(s.abort_play_key, 81, "{source:?}");
            assert_eq!(s.number_of_playbacks, 1, "{source:?}: isolated");
            assert!(!s.pause_on_mouse, "{source:?}: isolated");
            assert!(!s.play_rec_forms_on_the_right, "{source:?}: isolated");
        }
        // Trailer-less compiled payload: no hotkeys, scale still local.
        let s = runner_settings(PayloadSource::CompiledExe, &user, None);
        assert_eq!(s.ui_scale_percent, 150);
        assert_eq!(s.abort_play_key, 0);
        assert_eq!(s.pause_play_key, 0);
        // Plain `.mcr`: full persisted settings, trailer ignored.
        let s = runner_settings(PayloadSource::RawMcr, &user, Some(trailer));
        assert_eq!(s.ui_scale_percent, 150);
        assert_eq!(s.number_of_playbacks, 7);
        assert!(s.hide_play_wnd);
    }

    #[test]
    fn play_payload_runs_headless_to_completion() {
        // Tiny macro: two delays + comment + trailer. Exercises the whole
        // MacroRunner path (trailer split, tolerant parse, engine finish).
        let payload = "DELAY : 5\nCOMMENT : hi\nDELAY : 5\n\
                       abortkey=81;abortkeymod=2;pausekey=80;pausekeymod=2;hideplaybox=0;blockinput=0";
        // Hermetic variant — the public `play_payload` uses the real OS
        // backend; tests inject `HeadlessHost` so no permissions/input
        // side effects leak into `cargo test`.
        assert_eq!(
            play_payload_with(
                payload,
                PayloadSource::CompiledExe,
                Box::new(eng::HeadlessHost::new())
            ),
            0
        );
        assert_eq!(
            play_payload_with(
                "",
                PayloadSource::CompiledExe,
                Box::new(eng::HeadlessHost::new())
            ),
            0
        );
        assert_eq!(
            play_payload_with(
                "   \n  ",
                PayloadSource::CompiledExe,
                Box::new(eng::HeadlessHost::new())
            ),
            0
        );
    }

    #[test]
    fn compiled_payload_play_macro_child_anchors_to_exe_folder() {
        // A compiled macro's PLAY MACRO child is read from disk at
        // run time: a relative child shipped beside the exe must
        // play even when the exe is launched from another working
        // directory (the CWD has no such child here). The child's
        // COPY FILE landing is the observable proof it ran; the
        // unanchored run first proves the anchor is what found it.
        let dir = std::env::temp_dir().join(format!(
            "omr-compiled-anchor-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let src = dir.join("src.txt");
        let dst = dir.join("dst.txt");
        std::fs::write(&src, b"copied").unwrap();
        std::fs::write(
            dir.join("child.mcr"),
            format!(
                "COPY FILE : {} : {}\n",
                src.to_string_lossy(),
                dst.to_string_lossy()
            ),
        )
        .unwrap();
        let payload = "PLAY MACRO : child.mcr\n\
                       abortkey=81;abortkeymod=2;pausekey=80;pausekeymod=2;hideplaybox=0;blockinput=0";

        assert_eq!(
            play_payload_with(
                payload,
                PayloadSource::CompiledExe,
                Box::new(eng::HeadlessHost::new())
            ),
            0
        );
        assert!(!dst.exists(), "unanchored run must not find the child");

        assert_eq!(
            play_payload_source_headless_with(
                payload,
                PayloadSource::CompiledExe,
                Some(&dir.join("macro.exe")),
                || Box::new(eng::HeadlessHost::new()),
                || Ok(None),
                || {},
            ),
            0
        );
        assert_eq!(std::fs::read(&dst).unwrap(), b"copied");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn corrupt_compiled_payload_exits_1_and_plays_nothing() {
        // APP-4: a compiled payload with a malformed line exits 1 and
        // plays nothing (the specified behaviour extp would throw and play nothing);
        // the preflight catches it too, before any permission prompt.
        let payload = "DELAY : 5\nDELAY : notanint\nDELAY : 5\n\
                       abortkey=81;abortkeymod=2;pausekey=80;pausekeymod=2;hideplaybox=0;blockinput=0";
        assert_eq!(
            play_payload_with(
                payload,
                PayloadSource::CompiledExe,
                Box::new(eng::HeadlessHost::new())
            ),
            1
        );
        assert!(payload_parses(payload, PayloadSource::CompiledExe).is_err());
        // ...while a well-formed payload with an UNKNOWN line still plays
        // (unknown lines are skipped, never-crash compatibility).
        let with_unknown = "DELAY : 5\nNOT A COMMAND\nDELAY : 5\n\
                       abortkey=81;abortkeymod=2;pausekey=80;pausekeymod=2;hideplaybox=0;blockinput=0";
        assert_eq!(
            play_payload_with(
                with_unknown,
                PayloadSource::CompiledExe,
                Box::new(eng::HeadlessHost::new())
            ),
            0
        );
        assert!(payload_parses(with_unknown, PayloadSource::CompiledExe).is_ok());
    }

    #[test]
    fn payload_parses_rejects_empty_raw_mcr_before_permission_prompts() {
        // The preflight exists so a payload that will exit 1 never
        // fires the one-shot macOS permission prompts. A plain
        // `.mcr` with zero commands exits 1 ("Empty macro."), so
        // the preflight must reject it — including unknown-lines-
        // only text, which parses to zero commands. Compiled-exe /
        // `.mcrpack` empties exit 0 and must still pass.
        assert!(payload_parses("", PayloadSource::RawMcr).is_err());
        assert!(payload_parses("  \n", PayloadSource::RawMcr).is_err());
        assert!(payload_parses("NOT A COMMAND\n", PayloadSource::RawMcr).is_err());
        assert!(payload_parses("DELAY : 1\n", PayloadSource::RawMcr).is_ok());
        assert!(payload_parses("", PayloadSource::RawMcrPack).is_ok());
        assert!(payload_parses("", PayloadSource::CompiledExe).is_ok());
    }

    // ---------- compiled-runner playback lock (APP-10 follow-up) ----------

    #[test]
    fn play_payload_refused_while_playback_lock_held() {
        // A second compiled exe (or a `--play` run) while one playback
        // holds the lock exits 1 and starts no engine.
        let payload = "DELAY : 5\n\
                       abortkey=81;abortkeymod=2;pausekey=80;pausekeymod=2;hideplaybox=0;blockinput=0";
        let code = play_payload_with_lock(
            payload,
            PayloadSource::CompiledExe,
            Box::new(eng::HeadlessHost::new()),
            || Err(eng::AcquireError::AlreadyRunning),
        );
        assert_eq!(code, 1);
    }

    #[test]
    fn play_payload_proceeds_when_lock_io_fails() {
        // Degraded-run policy (same as the `--play` path): warn and play
        // unguarded rather than wedging scheduled playback.
        let payload = "DELAY : 5\n\
                       abortkey=81;abortkeymod=2;pausekey=80;pausekeymod=2;hideplaybox=0;blockinput=0";
        let code = play_payload_with_lock(
            payload,
            PayloadSource::CompiledExe,
            Box::new(eng::HeadlessHost::new()),
            || {
                Err(eng::AcquireError::Io(std::io::Error::new(
                    std::io::ErrorKind::Other,
                    "test lock failure",
                )))
            },
        );
        assert_eq!(code, 0);
    }

    /// The runner's macOS permission prompts ride the
    /// `before_playback` hook: they must fire only after the
    /// payload has parsed, been found non-empty and the playback
    /// lock taken — never for a corrupt payload (exit 1), an empty
    /// compiled/pack payload (exit 0, nothing to play), an empty
    /// plain `.mcr` (exit 1) or a lock refusal — and always before
    /// the platform host is created. A lock I/O failure still
    /// plays (degraded unguarded), so the hook fires there too.
    #[test]
    fn play_payload_before_playback_fires_only_after_validation_and_lock() {
        use std::cell::RefCell;
        use std::rc::Rc;
        // (payload, source, expected exit, expected hook/host events)
        let cases: Vec<(&str, PayloadSource, i32, Vec<&str>)> = vec![
            ("DELAY : notanint\n", PayloadSource::CompiledExe, 1, vec![]),
            ("", PayloadSource::CompiledExe, 0, vec![]),
            ("", PayloadSource::RawMcrPack, 0, vec![]),
            ("", PayloadSource::RawMcr, 1, vec![]),
            ("DELAY : notanint\n", PayloadSource::RawMcrPack, 1, vec![]),
            (
                "DELAY : 1\n",
                PayloadSource::CompiledExe,
                0,
                vec!["before", "host"],
            ),
            (
                "DELAY : 1\n",
                PayloadSource::RawMcr,
                0,
                vec!["before", "host"],
            ),
        ];
        for (payload, source, want_code, want_events) in cases {
            let events: Rc<RefCell<Vec<&'static str>>> = Rc::default();
            let host_events = Rc::clone(&events);
            let hook_events = Rc::clone(&events);
            let code = play_payload_with_lock_and_hook(
                payload,
                source,
                move || {
                    host_events.borrow_mut().push("host");
                    Box::new(eng::HeadlessHost::new())
                },
                || Ok(None),
                move || hook_events.borrow_mut().push("before"),
            );
            assert_eq!(code, want_code, "{payload:?} {source:?}");
            assert_eq!(*events.borrow(), want_events, "{payload:?} {source:?}");
        }
        // A valid macro refused by the playback lock plays nothing,
        // so it must not prompt (or create a host) either.
        let events: Rc<RefCell<Vec<&'static str>>> = Rc::default();
        let host_events = Rc::clone(&events);
        let hook_events = Rc::clone(&events);
        let code = play_payload_with_lock_and_hook(
            "DELAY : 1\n",
            PayloadSource::CompiledExe,
            move || {
                host_events.borrow_mut().push("host");
                Box::new(eng::HeadlessHost::new())
            },
            || Err(eng::AcquireError::AlreadyRunning),
            move || hook_events.borrow_mut().push("before"),
        );
        assert_eq!(code, 1);
        assert!(events.borrow().is_empty());
        // Lock I/O failure degrades to unguarded playback — a real
        // run, so the hook fires (before the host) as usual.
        let events: Rc<RefCell<Vec<&'static str>>> = Rc::default();
        let host_events = Rc::clone(&events);
        let hook_events = Rc::clone(&events);
        let code = play_payload_with_lock_and_hook(
            "DELAY : 1\n",
            PayloadSource::CompiledExe,
            move || {
                host_events.borrow_mut().push("host");
                Box::new(eng::HeadlessHost::new())
            },
            || {
                Err(eng::AcquireError::Io(std::io::Error::new(
                    std::io::ErrorKind::Other,
                    "test lock failure",
                )))
            },
            move || hook_events.borrow_mut().push("before"),
        );
        assert_eq!(code, 0);
        assert_eq!(*events.borrow(), vec!["before", "host"]);
    }

    #[test]
    fn play_payload_excluded_by_real_playback_lock() {
        let dir = std::env::temp_dir()
            .join(format!("or_lib_test_playlock_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        // Hold the lock for this dir like a concurrent playback would.
        let _held = eng::SingleInstanceGuard::try_acquire_playback_in(&dir).unwrap();
        let payload = "DELAY : 5\n\
                       abortkey=81;abortkeymod=2;pausekey=80;pausekeymod=2;hideplaybox=0;blockinput=0";
        let dir2 = dir.clone();
        let code = play_payload_with_lock(
            payload,
            PayloadSource::CompiledExe,
            Box::new(eng::HeadlessHost::new()),
            move || eng::SingleInstanceGuard::try_acquire_playback_in(&dir2).map(Some),
        );
        assert_eq!(code, 1);
        drop(_held);
        // Released: the same acquire now succeeds and the macro plays.
        let dir3 = dir.clone();
        let code = play_payload_with_lock(
            payload,
            PayloadSource::CompiledExe,
            Box::new(eng::HeadlessHost::new()),
            move || eng::SingleInstanceGuard::try_acquire_playback_in(&dir3).map(Some),
        );
        assert_eq!(code, 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn play_payload_raw_mcr_honours_delay_prefixes() {
        // `openrecorder-run file.mcr` parses like `ReadCommandsFromFile`:
        // `<int> : ` prefixes become DelayCommands — the tolerant
        // payload parse would drop those lines entirely.
        let payload = "250 : DELAY\nCOMMENT : hi\nDELAY : 5";
        assert_eq!(
            play_payload_with(
                payload,
                PayloadSource::RawMcr,
                Box::new(eng::HeadlessHost::new())
            ),
            0
        );
        // A factory-level parse failure aborts the strict parse -> exit 1,
        // where the tolerant path drops the bad line and plays on.
        // (`NOT A COMMAND` is only *unknown* — skipped by both parsers.)
        assert_eq!(
            play_payload_with(
                "250 : DELAY\nDELAY : notanint\nDELAY : 5",
                PayloadSource::RawMcr,
                Box::new(eng::HeadlessHost::new())
            ),
            1
        );
        // A stray `abortkey=` line reaches the strict parser under RawMcr
        // (no trailer extraction) where it is an unknown command — skipped
        // per the never-crash policy, so playback still succeeds but the
        // trailer does NOT configure hotkeys. Under RawMcrPack the same
        // text is consumed as the settings trailer. (The hotkey difference
        // is unobservable through the headless host; both exit 0.)
        let with_trailer = "DELAY : 5\nabortkey=81;abortkeymod=2;pausekey=80;pausekeymod=2;hideplaybox=0;blockinput=0";
        for source in [PayloadSource::RawMcr, PayloadSource::RawMcrPack] {
            assert_eq!(
                play_payload_with(with_trailer, source, Box::new(eng::HeadlessHost::new())),
                0
            );
        }
        // Same malformed text under CompiledExe source now FAILS (APP-4):
        // a corrupt compiled payload plays nothing and exits 1 instead
        // of silently playing the surviving lines.
        assert_eq!(
            play_payload_with(
                "250 : DELAY\nDELAY : 5\nDELAY : notanint",
                PayloadSource::CompiledExe,
                Box::new(eng::HeadlessHost::new())
            ),
            1
        );
    }

    #[test]
    fn raw_mcr_empty_macro_exits_1_like_play() {
        // APP-8: a plain `.mcr` via the runner is the same recorder
        // macro `--play` runs — empty exits 1, like
        // `play_text_headless` (cli.rs), while a compiled exe /
        // `.mcrpack` keeps the extp exit-0-on-empty behaviour (pinned
        // by `play_payload_runs_headless_to_completion` above).
        for text in ["", "   \n  "] {
            assert_eq!(
                play_payload_with(
                    text,
                    PayloadSource::RawMcr,
                    Box::new(eng::HeadlessHost::new())
                ),
                1
            );
            assert_eq!(
                play_payload_with(
                    text,
                    PayloadSource::RawMcrPack,
                    Box::new(eng::HeadlessHost::new())
                ),
                0
            );
        }
        // ... and the cli side of the same contract:
        assert_eq!(crate::cli::play_text_headless(""), 1);
        assert_eq!(crate::cli::play_text_headless("   \n  "), 1);
    }

    #[test]
    fn read_payload_file_distinguishes_mcr_from_mcrpack() {
        let dir = std::env::temp_dir().join(format!("or_payload_test_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let text = "DELAY : 5\nabortkey=81;abortkeymod=2;pausekey=80;pausekeymod=2;hideplaybox=0;blockinput=0";
        let mcr = dir.join("t.mcr");
        let pack = dir.join("t.mcrpack");
        let upper = dir.join("T.MCR");
        std::fs::write(&mcr, text).unwrap();
        std::fs::write(&pack, text).unwrap();
        std::fs::write(&upper, text).unwrap();
        assert_eq!(read_payload_file(&mcr).unwrap().1, PayloadSource::RawMcr);
        assert_eq!(
            read_payload_file(&pack).unwrap().1,
            PayloadSource::RawMcrPack
        );
        assert_eq!(read_payload_file(&upper).unwrap().1, PayloadSource::RawMcr);
        // A file literally named `.mcr` is a plain macro too:
        // `Path::extension()` is `None` for leading-dot names, so an
        // extension-only check misclassifies it as a `.mcrpack`
        // (trailer extraction + extp settings + exit-0-on-empty).
        for name in [".mcr", ".MCR"] {
            let dot = dir.join(name);
            std::fs::write(&dot, text).unwrap();
            assert_eq!(
                read_payload_file(&dot).unwrap().1,
                PayloadSource::RawMcr,
                "{name}"
            );
        }
        // Foreign executable: error names the file and the cause.
        let foreign = dir.join("foreign.exe");
        std::fs::write(&foreign, b"\x7fELF\x02\x01\x01\x00FAKE").unwrap();
        let err = read_payload_file(&foreign).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("foreign.exe"), "{msg}");
        assert!(msg.contains("No embedded macro found."), "{msg}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn payload_name_kind_windows_spellings_match_canonical() {
        use PayloadNameKind::{Mcr, McrPack, Other};
        // Canonical and leading-dot names classify the same in
        // both namespaces.
        for windows in [false, true] {
            for (name, kind) in [
                ("x.mcr", Mcr),
                ("X.MCR", Mcr),
                (".mcr", Mcr),
                ("x.mcrpack", McrPack),
                ("X.MCRPACK", McrPack),
                (".mcrpack", McrPack),
                ("x.txt", Other),
                ("x.mcrpack.txt", Other),
                ("mcrpack", Other),
                ("x.", Other),
            ] {
                assert_eq!(
                    payload_name_kind_for(std::ffi::OsStr::new(name), windows, false),
                    kind,
                    "{name:?} windows={windows}"
                );
            }
        }
        // Windows: trailing dots/spaces are stripped before the
        // file is opened, so these spellings resolve to (and
        // must classify as) the canonical name. Before the fix
        // `--play x.mcrpack.` treated the pack as plain text
        // (trailer ignored) while the runner treated `x.mcr.`
        // as a pack (trailer extracted, exit-0-on-empty).
        for (name, kind) in [
            ("x.mcrpack.", McrPack),
            ("x.mcrpack ", McrPack),
            ("x.mcrpack. . ", McrPack),
            ("x.MCRPACK.", McrPack),
            (".mcrpack.", McrPack),
            (".mcrpack ", McrPack),
            ("x.mcr.", Mcr),
            ("x.mcr ", Mcr),
            ("x.mcr .", Mcr),
            (".mcr.", Mcr),
            // Alternate data streams address the host file: the
            // host name decides the kind, whatever the stream.
            ("x.mcrpack:stream", McrPack),
            ("x.mcrpack:", McrPack),
            ("x.mcrpack::$DATA", McrPack),
            (".mcrpack:stream", McrPack),
            ("x.mcr:stream", Mcr),
            ("x.mcr:", Mcr),
            ("x.mcr::$DATA", Mcr),
            // A stream NAMED like a pack does not make its host
            // one, and stripping never invents an extension.
            ("x.txt:mcrpack", Other),
            ("x.txt.", Other),
            ("mcrpack.", Other),
            ("x.mcrpack .txt", Other),
            ("...", Other),
            ("   ", Other),
        ] {
            assert_eq!(
                payload_name_kind_for(std::ffi::OsStr::new(name), true, false),
                kind,
                "{name:?} windows=true"
            );
        }
        // Off Windows trailing dots/spaces and colons are
        // literal name characters — `x.mcrpack.` is a different
        // file from `x.mcrpack` and keeps plain-text semantics
        // under `--play`; nothing is folded.
        for name in [
            "x.mcrpack.",
            "x.mcrpack ",
            ".mcrpack.",
            "x.mcr.",
            "x.mcr ",
            "x.mcr:stream",
            "x.mcrpack:stream",
        ] {
            assert_eq!(
                payload_name_kind_for(std::ffi::OsStr::new(name), false, false),
                Other,
                "{name:?} windows=false"
            );
        }
        // Windows verbatim (`\\?\C:\...`, `\\?\UNC\...`):
        // trailing dots/spaces stay literal, so the dotted host
        // is a different file — but stream syntax still applies,
        // so a stream spelling classifies by its host. Before
        // this split, `--play \\?\C:\x.mcrpack:$DATA` played
        // the pack as plain text and the runner played
        // `\\?\C:\x.mcr:stream` as a pack.
        for (name, kind) in [
            ("x.mcrpack.", Other),
            ("x.mcrpack ", Other),
            (".mcrpack.", Other),
            ("x.mcr.", Other),
            ("x.mcrpack:stream", McrPack),
            ("x.mcrpack:", McrPack),
            ("x.mcrpack::$DATA", McrPack),
            (".mcrpack:stream", McrPack),
            ("x.mcr:stream", Mcr),
            ("x.mcr::$DATA", Mcr),
            // The host keeps its literal trailing dot: a stream
            // of the dotted file is not a stream of the pack.
            ("x.mcrpack.:stream", Other),
            ("x.mcr.:stream", Other),
            ("x.txt:mcrpack", Other),
        ] {
            assert_eq!(
                payload_name_kind_for(std::ffi::OsStr::new(name), true, true),
                kind,
                "{name:?} windows verbatim"
            );
        }
        // Only the exact canonical `\\?\` prefix skips Win32
        // normalization. Every other device-namespace spelling
        // is normalized before the file is opened (separators
        // canonicalised, trailing dots/spaces stripped), so it
        // must classify like the canonical name: `\\.\C:\...`,
        // `\\.\UNC\...`, `//?/C:/...`, `//./C:/...` and mixed
        // `\\?/...` / `//?\...` all open `x.mcrpack` for a
        // trailing-dot spelling, while `\\?\C:\x.mcrpack.` and
        // `\\?\UNC\...\x.mcrpack.` name a literal trailing-dot
        // file. Treating `//?/` as verbatim made `--play
        // //?/C:/dir/x.mcrpack.` play the pack as plain text
        // (trailer ignored) and the runner play `//?/C:/dir/x.mcr.`
        // as a pack (trailer extracted, exit-0-on-empty).
        assert!(has_windows_verbatim_prefix(Path::new(
            r"\\?\C:\dir\x.mcrpack."
        )));
        assert!(has_windows_verbatim_prefix(Path::new(
            r"\\?\UNC\server\share\x.mcrpack."
        )));
        for normalized in [
            "//?/C:/dir/x.mcrpack.",
            r"\\?/C:\dir\x.mcrpack.",
            r"//?\C:\dir\x.mcrpack.",
            r"\\.\C:\dir\x.mcrpack.",
            "//./C:/dir/x.mcrpack.",
            r"\\.\UNC\server\share\x.mcrpack.",
            "//server/share/x.mcrpack.",
            r"C:/dir/x.mcrpack.",
            r"C:\dir/x.mcrpack.",
            r"C:\dir\x.mcrpack.",
            r"dir\\?\x.mcrpack.",
        ] {
            assert!(
                !has_windows_verbatim_prefix(Path::new(normalized)),
                "{normalized:?} is normalized by Windows, not verbatim"
            );
        }
    }

    #[cfg(not(windows))]
    #[test]
    fn read_payload_file_keeps_trailing_dot_name_verbatim() {
        // Off Windows a trailing-dot name is a literal, distinct
        // file: `t.mcr.` is NOT the plain macro `t.mcr`, so the
        // runner keeps its default pack semantics for it (no
        // stripping outside the Windows namespace).
        let dir = std::env::temp_dir().join(format!("or_payload_dot_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let dotted = dir.join("t.mcr.");
        std::fs::write(&dotted, "DELAY : 5\n").unwrap();
        assert_eq!(
            read_payload_file(&dotted).unwrap().1,
            PayloadSource::RawMcrPack
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn capped_byte_reads_reject_oversize_instead_of_truncating() {
        // The CLI byte readers must bound what they load: before the
        // caps, `--play`, `openrecorder-run <file>` and both compile
        // input reads used `fs::read`, so a huge file (or an endless
        // stream — see the /dev/zero test) was pulled into RAM whole
        // before the parse command cap could ever apply.
        let dir = std::env::temp_dir().join(format!("or_capped_read_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();

        // Plain macro text: exactly at the cap reads, one byte over
        // is a clear error — never a silently truncated macro.
        let text = dir.join("t.mcr");
        std::fs::write(&text, vec![b'x'; 100]).unwrap();
        assert_eq!(read_macro_bytes_capped(&text, 100).unwrap().len(), 100);
        let err = read_macro_bytes_capped(&text, 99).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
        assert!(err.to_string().contains("too large"), "{err}");
        assert!(err.to_string().contains("limit 99 bytes"), "{err}");

        // Payload reads: text gets the text cap even when the exe
        // allowance is larger; executable magic gets the exe cap
        // (template + payload) and is still bounded by it.
        let err = read_payload_bytes_capped(&text, 10, 1_000, 0).unwrap_err();
        assert!(err.to_string().contains("limit 10 bytes"), "{err}");
        let exe = dir.join("t.exe");
        let mut exe_bytes = b"MZ".to_vec();
        exe_bytes.extend_from_slice(&vec![0u8; 98]);
        std::fs::write(&exe, &exe_bytes).unwrap();
        assert_eq!(read_payload_bytes_capped(&exe, 10, 100, 0).unwrap().len(), 100);
        let err = read_payload_bytes_capped(&exe, 10, 99, 0).unwrap_err();
        assert!(err.to_string().contains("limit 99 bytes"), "{err}");

        // A compiled exe exactly at the compile cap, then signed:
        // the overlay appended after the payload must not push it
        // past the reader — the reader grants executable-magic
        // files the overlay allowance past the compile cap, and
        // only that much. Text never claims the allowance.
        let signed = dir.join("signed.exe");
        let mut signed_bytes = exe_bytes.clone();
        signed_bytes.extend_from_slice(&[0x30u8; 16]); // overlay
        std::fs::write(&signed, &signed_bytes).unwrap();
        assert_eq!(
            read_payload_bytes_capped(&signed, 10, 100, 16).unwrap().len(),
            116,
            "at-cap exe plus a signing overlay must still read"
        );
        let err = read_payload_bytes_capped(&signed, 10, 100, 15).unwrap_err();
        assert!(err.to_string().contains("limit 115 bytes"), "{err}");
        let err = read_payload_bytes_capped(&text, 10, 100, 1_000).unwrap_err();
        assert!(err.to_string().contains("limit 10 bytes"), "{err}");

        // A regular file over the REAL macro cap fails from metadata
        // (sparse, so this neither writes nor reads 256 MiB), through
        // every public entry point that reads macro bytes.
        let huge = dir.join("huge.mcr");
        std::fs::File::create(&huge)
            .unwrap()
            .set_len(eng::mcr::MAX_MACRO_FILE_BYTES + 1)
            .unwrap();
        let err = read_macro_file_bytes(&huge).unwrap_err();
        assert!(err.to_string().contains("too large"), "{err}");
        let err = read_payload_file(&huge).unwrap_err();
        assert!(format!("{err:#}").contains("too large"), "{err:#}");
        let out = dir.join("huge.exe");
        let err = compile_macro(
            &huge,
            &out,
            &dir.join("no-runner"),
            &eng::CompiledExeSettings::default(),
            true,
        )
        .unwrap_err();
        assert!(format!("{err:#}").contains("too large"), "{err:#}");
        assert!(!out.exists(), "oversize compile must not write output");

        // An oversize runner template is rejected the same way
        // (sparse again: metadata check, no 512 MiB read).
        let template = dir.join("runner-huge");
        std::fs::File::create(&template)
            .unwrap()
            .set_len(MAX_RUNNER_TEMPLATE_BYTES + 1)
            .unwrap();
        let err = compile_commands(
            &[],
            &dir.join("o.exe"),
            &template,
            &eng::CompiledExeSettings::default(),
            true,
        )
        .unwrap_err();
        assert!(format!("{err:#}").contains("too large"), "{err:#}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn compiled_exe_reader_cap_covers_template_payload_and_framing() {
        // The largest template the compiler accepts plus the
        // largest macro payload, framed with the magic + length
        // field, must still be readable by the runner's capped
        // payload read — otherwise compile can report success
        // for an exe the runner then refuses as too large.
        let framed = MAX_RUNNER_TEMPLATE_BYTES
            + eng::mcr::MAX_MACRO_FILE_BYTES
            + PAYLOAD_MAGIC.len() as u64
            + PAYLOAD_LEN_SIZE as u64;
        assert!(
            MAX_COMPILED_EXE_BYTES >= framed,
            "compile cap {MAX_COMPILED_EXE_BYTES} < framed maximum {framed}"
        );
        // Signing that at-cap exe appends an overlay after the
        // payload; the reader cap must leave headroom for it or
        // the signed file is refused on launch. The allowance is
        // reader-side only — the compile guard below still
        // enforces the un-extended cap, so compile cannot spend
        // the headroom and be signed over the read cap again.
        assert_eq!(
            MAX_COMPILED_EXE_READ_BYTES,
            MAX_COMPILED_EXE_BYTES + COMPILED_EXE_OVERLAY_ALLOWANCE_BYTES
        );
        assert!(COMPILED_EXE_OVERLAY_ALLOWANCE_BYTES > 0);

        // The compile-side guard enforces the same bound on the
        // actual template + payload being written (an in-memory
        // document payload and a pre-read template bypass the
        // per-file caps): exactly at the cap compiles, one byte
        // over is refused before anything is written.
        let out = Path::new("out.exe");
        let framing = PAYLOAD_MAGIC.len() + PAYLOAD_LEN_SIZE;
        ensure_compiled_exe_within_reader_cap(out, 100, 50, (100 + framing + 50) as u64).unwrap();
        let err = ensure_compiled_exe_within_reader_cap(out, 100, 51, (100 + framing + 50) as u64)
            .unwrap_err();
        assert!(
            format!("{err:#}").contains("too large"),
            "unexpected error: {err:#}"
        );
        // Lengths near usize::MAX saturate instead of wrapping
        // under the cap.
        assert!(
            ensure_compiled_exe_within_reader_cap(out, usize::MAX, usize::MAX, u64::MAX - 1)
                .is_err()
        );
    }

    #[test]
    fn compile_size_precheck_sizes_the_trial_truncated_payload() {
        // The pre-prompt size check must size the payload the
        // compile actually embeds: an unlicensed build truncates
        // to the trial cap first, so commands past it cannot make
        // the check refuse a compile that would have fit — and a
        // licensed build of the same list is sized whole.
        let settings = eng::CompiledExeSettings::default();
        let text = "DELAY : 1\n".repeat(TRIAL_COMMAND_LIMIT + 5);
        let commands = eng::mcr::parse_commands(&text).unwrap();
        assert_eq!(commands.len(), TRIAL_COMMAND_LIMIT + 5);
        let out = Path::new("out.exe");
        let framing = (PAYLOAD_MAGIC.len() + PAYLOAD_LEN_SIZE) as u64;
        let truncated_payload =
            eng::serialize_with_trailer(&commands[..TRIAL_COMMAND_LIMIT], &settings);
        let cap = 100 + framing + truncated_payload.len() as u64;

        // Exactly at the cap with the truncated payload: fits
        // unlicensed, one byte less of cap refuses.
        ensure_compile_within_reader_cap(&commands, out, 100, &settings, false, cap).unwrap();
        let err =
            ensure_compile_within_reader_cap(&commands, out, 100, &settings, false, cap - 1)
                .unwrap_err();
        assert!(format!("{err:#}").contains("too large"), "{err:#}");
        // Licensed, the same cap is too small: all commands embed.
        let err = ensure_compile_within_reader_cap(&commands, out, 100, &settings, true, cap)
            .unwrap_err();
        assert!(format!("{err:#}").contains("too large"), "{err:#}");
    }

    /// Streamed sources are bounded, non-regular non-FIFO sources
    /// fail fast, and an ordinary FIFO macro still reads to EOF (the
    /// `--play /dev/stdin` path): the CLI byte readers keep the
    /// engine reader's device/socket rejection but not its FIFO one.
    #[cfg(unix)]
    #[test]
    fn capped_byte_reads_bound_streams_but_allow_fifo() {
        // /dev/zero never EOFs: both readers reject it as
        // non-regular BEFORE reading, instead of pulling a cap-sized
        // chunk of zeros into RAM first (or growing until OOM).
        let zero = Path::new("/dev/zero");
        let err = read_macro_bytes_capped(zero, 1024).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
        assert!(err.to_string().contains("not a regular file"), "{err}");
        let err = read_payload_bytes_capped(zero, 1024, 4096, 0).unwrap_err();
        assert!(err.to_string().contains("not a regular file"), "{err}");
        // A directory and a socket path fail the same fast way, and
        // so does a macro-named symlink repointed at a device.
        let dir = std::env::temp_dir().join(format!("or_capped_nonreg_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let err = read_macro_file_bytes(&dir).unwrap_err();
        assert!(err.to_string().contains("not a regular file"), "{err}");
        let sock = dir.join("macro.mcr");
        let _listener = std::os::unix::net::UnixListener::bind(&sock).unwrap();
        let err = read_payload_file_bytes(&sock).unwrap_err();
        assert!(err.to_string().contains("not a regular file"), "{err}");
        let link = dir.join("linked.mcr");
        std::os::unix::fs::symlink("/dev/zero", &link).unwrap();
        let err = read_payload_file_bytes(&link).unwrap_err();
        assert!(err.to_string().contains("not a regular file"), "{err}");
        // A symlink to a regular macro still reads through.
        let real = dir.join("real.mcr");
        std::fs::write(&real, "DELAY : 1\n").unwrap();
        let real_link = dir.join("real-link.mcr");
        std::os::unix::fs::symlink(&real, &real_link).unwrap();
        assert_eq!(read_macro_file_bytes(&real_link).unwrap(), b"DELAY : 1\n");
        let _ = std::fs::remove_dir_all(&dir);

        let dir = std::env::temp_dir().join(format!("or_capped_fifo_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let fifo = dir.join("macro.mcr");
        let _ = std::fs::remove_file(&fifo);
        assert!(std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .unwrap()
            .success());

        // Ordinary FIFO macro: writer finishes, reader gets it all.
        let writer_fifo = fifo.clone();
        let writer = std::thread::spawn(move || {
            std::fs::write(&writer_fifo, "DELAY : 1\n").unwrap();
        });
        let bytes = read_payload_file_bytes(&fifo).unwrap();
        writer.join().unwrap();
        assert_eq!(bytes, b"DELAY : 1\n");

        // Oversize FIFO stream: the reader errors at the cap instead
        // of consuming the stream forever (the writer then gets a
        // broken pipe, which it ignores).
        let writer_fifo = fifo.clone();
        let writer = std::thread::spawn(move || {
            use std::io::Write as _;
            if let Ok(mut f) = std::fs::File::create(&writer_fifo) {
                let _ = f.write_all(&vec![b'x'; 1 << 20]);
            }
        });
        let err = read_macro_bytes_capped(&fifo, 1024).unwrap_err();
        assert!(err.to_string().contains("too large"), "{err}");
        writer.join().unwrap();

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A path swapped between the metadata probe and the open must
    /// not park the CLI readers: a regular file replaced by a FIFO
    /// with no writer blocked the plain `File::open` forever (the
    /// byte cap never got a chance to bound anything), and one
    /// replaced by a character device parked the read on terminal
    /// input. The probed kind is injected here to model the swap
    /// deterministically — in production it comes from the probe
    /// immediately before the open.
    #[cfg(unix)]
    #[test]
    fn capped_input_open_rejects_kind_swapped_after_probe() {
        let dir = std::env::temp_dir().join(format!("or_capped_swap_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let fifo = dir.join("macro.mcr");
        let _ = std::fs::remove_file(&fifo);
        assert!(std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .unwrap()
            .success());

        // Probed regular, opened FIFO (no writer): reject promptly
        // instead of blocking in `open` until a writer appears.
        let err = open_capped_input_judged(&fifo, "macro file", Some(CappedInputKind::Regular))
            .unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
        assert!(err.to_string().contains("not a regular file"), "{err}");
        // Probe could not judge (path appeared after it): a FIFO is
        // still not waved through — only a probed FIFO may stream.
        let err = open_capped_input_judged(&fifo, "macro file", None).unwrap_err();
        assert!(err.to_string().contains("not a regular file"), "{err}");
        // Probed FIFO, opened character device: reject before any
        // read can park on terminal/device input.
        let err = open_capped_input_judged(
            Path::new("/dev/zero"),
            "macro file",
            Some(CappedInputKind::Fifo),
        )
        .unwrap_err();
        assert!(err.to_string().contains("not a regular file"), "{err}");
        // Probed regular, opened regular: the ordinary path, and a
        // missing path keeps the OS not-found error.
        let real = dir.join("real.mcr");
        std::fs::write(&real, "DELAY : 1\n").unwrap();
        assert!(
            open_capped_input_judged(&real, "macro file", Some(CappedInputKind::Regular)).is_ok()
        );
        assert!(open_capped_input_judged(&real, "macro file", None).is_ok());
        let err =
            open_capped_input_judged(&dir.join("missing.mcr"), "macro file", None).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::NotFound);

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Windows twin of the FIFO allowance above: `std` metadata
    /// calls a named pipe and a character device `is_file()`
    /// there, so the CLI readers judge the opened handle's
    /// `GetFileType` — disk and pipe (the piped-macro stream,
    /// bounded by the caps) read, character devices (`CON`,
    /// `COM1`, `NUL`, ...) and unknown types fail fast instead
    /// of parking the read on terminal/serial input. Pure so
    /// the table runs on Linux; values are the Win32
    /// `FILE_TYPE_*` constants, `FILE_TYPE_REMOTE` masked off.
    #[test]
    fn windows_file_type_disk_or_pipe_reads_device_rejected() {
        assert!(windows_file_type_is_disk_or_pipe(0x0001)); // DISK
        assert!(windows_file_type_is_disk_or_pipe(0x8001)); // REMOTE|DISK
        assert!(windows_file_type_is_disk_or_pipe(0x0003)); // PIPE
        assert!(windows_file_type_is_disk_or_pipe(0x8003)); // REMOTE|PIPE
        assert!(!windows_file_type_is_disk_or_pipe(0x0000)); // UNKNOWN
        assert!(!windows_file_type_is_disk_or_pipe(0x0002)); // CHAR
        assert!(!windows_file_type_is_disk_or_pipe(0x8002)); // REMOTE|CHAR
        assert!(!windows_file_type_is_disk_or_pipe(0x8000)); // REMOTE alone
        assert!(!windows_file_type_is_disk_or_pipe(0x0004)); // unassigned
    }

    /// Minimal PE32 image buffer of `len` bytes: `MZ` at 0, `e_lfanew`
    /// = 0x40, `PE\0\0` + a 20-byte COFF header, optional-header magic
    /// 0x10B at 0x58, `NumberOfRvaAndSizes` at 0xB4 and the security
    /// directory (index 4) at 0xD8. `len` may truncate the image at any
    /// point — every read in `pe_signed_payload_end` is bounds-checked.
    fn fake_pe_image(len: usize, num_dirs: u32, sec_file_offset: u32, sec_size: u32) -> Vec<u8> {
        let mut img = vec![0u8; len];
        if len >= 2 {
            img[0..2].copy_from_slice(b"MZ");
        }
        if len >= 0x40 {
            img[0x3C..0x40].copy_from_slice(&0x40u32.to_le_bytes());
        }
        if len >= 0x44 {
            img[0x40..0x44].copy_from_slice(b"PE\0\0");
        }
        if len >= 0x5A {
            img[0x58..0x5A].copy_from_slice(&0x10Bu16.to_le_bytes());
        }
        if len >= 0xB8 {
            img[0xB4..0xB8].copy_from_slice(&num_dirs.to_le_bytes());
        }
        if len >= 0xE0 {
            img[0xD8..0xDC].copy_from_slice(&sec_file_offset.to_le_bytes());
            img[0xDC..0xE0].copy_from_slice(&sec_size.to_le_bytes());
        }
        img
    }

    #[test]
    fn pe_signed_payload_end_rejects_non_pe_and_truncation() {
        assert_eq!(pe_signed_payload_end(b""), None);
        assert_eq!(pe_signed_payload_end(b"MZ"), None);
        assert_eq!(pe_signed_payload_end(b"this is not a pe image"), None);
        // e_lfanew points past EOF.
        let mut img = vec![0u8; 0x40];
        img[0..2].copy_from_slice(b"MZ");
        img[0x3C..0x40].copy_from_slice(&0x1000u32.to_le_bytes());
        assert_eq!(pe_signed_payload_end(&img), None);
        // PE signature + COFF header present but the optional header is
        // truncated before the magic (needs pe_off + 4 + 20 + 2).
        assert_eq!(pe_signed_payload_end(&fake_pe_image(0x50, 16, 0, 0)), None);
        // Magic 0x10B present but truncated before the data-directory
        // array — the NumberOfRvaAndSizes read must be bounds-checked
        // (AE16 regression: this used to index out of bounds).
        for len in [0x5Ausize, 0x60, 0xB0, 0xB4] {
            let img = fake_pe_image(len, 16, 0x100, 0x20);
            assert_eq!(pe_signed_payload_end(&img), None, "len {len:#x}");
            // `extract_embedded_payload` reaches the same helper — it
            // must return None, not panic.
            assert_eq!(extract_embedded_payload(&img), None, "len {len:#x}");
        }
        // Directory array reachable but fewer than 5 entries — the
        // security directory (index 4) does not exist.
        assert_eq!(
            pe_signed_payload_end(&fake_pe_image(0xE0, 4, 0x100, 0x20)),
            None
        );
        // The security entry itself is truncated.
        for len in [0xB8usize, 0xD8, 0xDC, 0xDF] {
            let img = fake_pe_image(len, 16, 0x100, 0x20);
            assert_eq!(pe_signed_payload_end(&img), None, "len {len:#x}");
        }
        // Empty security entry (size == 0).
        assert_eq!(
            pe_signed_payload_end(&fake_pe_image(0xE0, 16, 0x100, 0)),
            None
        );
    }

    #[test]
    fn pe_signed_payload_end_offset_semantics() {
        // file_offset + size == len: the certificate table reaches EOF.
        assert_eq!(
            pe_signed_payload_end(&fake_pe_image(0x200, 16, 0x100, 0x100)),
            Some(0x100)
        );
        // Trailing overlay (file_offset + size < len): the security
        // directory's file offset is authoritative — `len - size` is
        // NOT used even though it would land elsewhere.
        assert_eq!(
            pe_signed_payload_end(&fake_pe_image(0x200, 16, 0x100, 0x40)),
            Some(0x100)
        );
        // Unusable file offset (0 or past EOF) falls back to len - size.
        assert_eq!(
            pe_signed_payload_end(&fake_pe_image(0x200, 16, 0, 0x40)),
            Some(0x1C0)
        );
        assert_eq!(
            pe_signed_payload_end(&fake_pe_image(0x200, 16, 0x300, 0x40)),
            Some(0x1C0)
        );
        // The fallback can't produce a non-positive end.
        assert_eq!(
            pe_signed_payload_end(&fake_pe_image(0x200, 16, 0, 0x400)),
            None
        );
    }

    #[test]
    fn extract_embedded_payload_in_signed_pe() {
        // PE32 header (0xE0 bytes) whose security directory file offset
        // marks where the certificate table begins; the payload ends
        // exactly there, followed by the (fake) certificate bytes.
        let header = fake_pe_image(0xE0, 16, 0, 0);
        let payload = b"DELAY : 5\nabortkey=81;abortkeymod=2;pausekey=80;pausekeymod=2;hideplaybox=0;blockinput=0";
        let cert = b"\x30\x82\x01\x00FAKE-CERTIFICATE-TABLE";
        let mut exe = append_payload(&header, payload);
        let payload_end = exe.len();
        exe.extend_from_slice(cert);
        // Patch the security directory: file offset = payload end,
        // size = cert-table length reaching EOF.
        exe[0xD8..0xDC].copy_from_slice(&(payload_end as u32).to_le_bytes());
        exe[0xDC..0xE0].copy_from_slice(&(cert.len() as u32).to_le_bytes());

        // Sanity: the signed-end helper reports the cert-table offset.
        assert_eq!(pe_signed_payload_end(&exe), Some(payload_end));
        // The payload does NOT reach EOF (the cert table follows), so
        // only the signed-PE path can accept it.
        assert_eq!(extract_embedded_payload(&exe), Some(&payload[..]));
    }

    #[test]
    fn extract_rejects_oversized_payload_length() {
        // u64::MAX length: on 64-bit it fits usize but `checked_add`
        // must reject; on 32-bit `usize::try_from` rejects it outright.
        // Either way the magic occurrence must not validate and no
        // payload may be returned.
        let mut bad = Vec::new();
        bad.extend_from_slice(b"runner");
        bad.extend_from_slice(PAYLOAD_MAGIC);
        bad.extend_from_slice(&u64::MAX.to_le_bytes());
        bad.extend_from_slice(b"payload");
        assert_eq!(extract_embedded_payload(&bad), None);
    }

    #[test]
    fn paths_same_normalizes_dot_and_dotdot() {
        let dir = std::env::temp_dir().join(format!("or_paths_test_{}", std::process::id()));
        let sub = dir.join("sub");
        std::fs::create_dir_all(&sub).unwrap();
        let file = dir.join("x.mcr");
        std::fs::write(&file, b"x").unwrap();

        // `./` spelling of an existing file.
        let dot = dir.join(".").join("x.mcr");
        assert!(paths_same(&file, &dot));
        // `..` detour through the subdirectory.
        let detour = sub.join("..").join("x.mcr");
        assert!(paths_same(&file, &detour));
        // Both sides nonexistent -> canonicalize fails, the normalized
        // absolute fallback must still catch `./`/`..` spellings.
        let ghost = dir.join("ghost.mcr");
        assert!(paths_same(&ghost, &dir.join(".").join("ghost.mcr")));
        assert!(paths_same(&ghost, &sub.join("..").join("ghost.mcr")));
        // Relative spellings of the same target (cwd-joined + normalized).
        assert!(paths_same(
            Path::new("or_rel_test_tmp.mcr"),
            Path::new("./or_rel_test_tmp.mcr")
        ));
        assert!(paths_same(
            Path::new("./or_rel_test_tmp.mcr"),
            Path::new("sub/../or_rel_test_tmp.mcr")
        ));
        // Distinct targets stay distinct.
        assert!(!paths_same(&file, &dir.join("y.mcr")));
        assert!(!paths_same(Path::new("a.mcr"), Path::new("b.mcr")));
        std::fs::remove_dir_all(&dir).ok();
    }

    /// zh5: on Windows NTFS is case-insensitive, so `foo.mcr` and
    /// `FOO.MCR` are the same file — the overwrite guards
    /// (`ensure_output_differs`, `compile_commands`' runner-template
    /// check) must treat case-only differences as identical or
    /// `compile -o FOO.MCR foo.mcr`-style spellings could clobber the
    /// source. `canonicalize` preserves caller casing, so the folded
    /// compare in [`paths_eq`] is what catches it.
    #[cfg(windows)]
    #[test]
    fn paths_same_is_case_insensitive_on_windows() {
        let dir = std::env::temp_dir().join(format!("or_paths_case_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let lower = dir.join("foo.mcr");
        std::fs::write(&lower, b"x").unwrap();
        let upper = dir.join("FOO.MCR");
        let mixed = dir.join("Foo.Mcr");

        // Both exist-check spellings resolve to the same NTFS file.
        assert!(paths_same(&lower, &upper));
        assert!(paths_same(&lower, &mixed));
        assert!(ensure_output_differs(&lower, &upper).is_err());
        // Nonexistent output spelled with different case still guards.
        let ghost_upper = dir.join("GHOST.mcr");
        let ghost_lower = dir.join("ghost.MCR");
        assert!(paths_same(&ghost_upper, &ghost_lower));
        assert!(ensure_output_differs(&lower, &ghost_upper).is_ok());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn ensure_output_differs_catches_spelling_bypasses() {
        let dir = std::env::temp_dir().join(format!("or_diff_test_{}", std::process::id()));
        let sub = dir.join("sub");
        std::fs::create_dir_all(&sub).unwrap();
        let input = dir.join("in.mcr");
        std::fs::write(&input, b"x").unwrap();

        // Existing input, nonexistent output spelled via `..` detour.
        let out_detour = sub.join("..").join("in.mcr");
        assert!(ensure_output_differs(&input, &out_detour).is_err());
        // `./` spelling.
        let out_dot = dir.join(".").join("in.mcr");
        assert!(ensure_output_differs(&input, &out_dot).is_err());
        // Genuinely different output is fine.
        let out_ok = dir.join("out.exe");
        assert!(ensure_output_differs(&input, &out_ok).is_ok());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn compile_macro_rejects_input_equal_to_output() {
        // The file-level API must apply the same guard the CLI does —
        // `compile_macro(&mcr, &mcr, ..)` would overwrite the source
        // `.mcr` with exe bytes.
        let tmp = std::env::temp_dir().join(format!("or_compile_same_{}", std::process::id()));
        std::fs::create_dir_all(&tmp).unwrap();
        let mcr = tmp.join("same.mcr");
        std::fs::write(&mcr, "DELAY : 1\n").unwrap();
        let runner = tmp.join("runner-fake");
        let mut fake_runner = b"\xcf\xfa\xed\xfeFAKE-RUNNER".to_vec();
        fake_runner.extend_from_slice(RUNNER_TEMPLATE_MARKER);
        std::fs::write(&runner, &fake_runner).unwrap();

        let err = compile_macro(
            &mcr,
            &mcr,
            &runner,
            &eng::CompiledExeSettings::default(),
            true,
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("identical"),
            "unexpected error: {err:#}"
        );
        // The source file is untouched.
        assert_eq!(std::fs::read(&mcr).unwrap(), b"DELAY : 1\n");
        std::fs::remove_dir_all(&tmp).ok();
    }

    /// A hard link to the input is the same file under another
    /// name: canonical paths differ, so the lexical guard missed
    /// it and compile silently broke the link (the input name kept
    /// the macro, the output name became an exe). Reject it like
    /// the identical-path case; same for an output hard-linked to
    /// the runner template.
    #[cfg(unix)]
    #[test]
    fn compile_rejects_hardlinked_output() {
        let tmp = std::env::temp_dir().join(format!("or_compile_hardlink_{}", std::process::id()));
        std::fs::create_dir_all(&tmp).unwrap();
        let mcr = tmp.join("in.mcr");
        std::fs::write(&mcr, "DELAY : 1\n").unwrap();
        let out_link = tmp.join("out.exe");
        std::fs::hard_link(&mcr, &out_link).unwrap();
        assert!(paths_same(&mcr, &out_link));
        assert!(ensure_output_differs(&mcr, &out_link).is_err());

        let runner = tmp.join("runner-fake");
        let mut fake_runner = b"\xcf\xfa\xed\xfeFAKE-RUNNER".to_vec();
        fake_runner.extend_from_slice(RUNNER_TEMPLATE_MARKER);
        std::fs::write(&runner, &fake_runner).unwrap();
        let err = compile_macro(
            &mcr,
            &out_link,
            &runner,
            &eng::CompiledExeSettings::default(),
            true,
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("identical"),
            "unexpected error: {err:#}"
        );
        assert_eq!(std::fs::read(&mcr).unwrap(), b"DELAY : 1\n");

        // Output hard-linked to the runner template is rejected by
        // the template guard in compile_commands.
        let template_link = tmp.join("template-link.exe");
        std::fs::hard_link(&runner, &template_link).unwrap();
        let commands = eng::mcr::parse_commands("DELAY : 1\n").unwrap();
        let err = compile_commands(
            &commands,
            &template_link,
            &runner,
            &eng::CompiledExeSettings::default(),
            true,
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("runner template"),
            "unexpected error: {err:#}"
        );
        assert_eq!(std::fs::read(&runner).unwrap(), fake_runner);
        std::fs::remove_dir_all(&tmp).ok();
    }

    /// Windows mirror of the unix hard-link test above: identity
    /// comes from `GetFileInformationByHandle` (volume serial +
    /// file index) instead of (device, inode). Cross-checked for
    /// compilation on Linux; needs a real Windows/NTFS run to
    /// execute (DOC-20).
    #[cfg(windows)]
    #[test]
    fn compile_rejects_hardlinked_output() {
        let tmp = std::env::temp_dir().join(format!("or_compile_hardlink_{}", std::process::id()));
        std::fs::create_dir_all(&tmp).unwrap();
        let mcr = tmp.join("in.mcr");
        std::fs::write(&mcr, "DELAY : 1\n").unwrap();
        let out_link = tmp.join("out.exe");
        std::fs::hard_link(&mcr, &out_link).unwrap();
        assert!(paths_same(&mcr, &out_link));
        assert!(ensure_output_differs(&mcr, &out_link).is_err());

        // A distinct file and a missing path must not match.
        let other = tmp.join("other.mcr");
        std::fs::write(&other, "DELAY : 1\n").unwrap();
        assert!(!paths_same(&mcr, &other));
        assert!(ensure_output_differs(&mcr, &other).is_ok());
        assert!(!paths_same(&mcr, &tmp.join("missing.mcr")));

        let runner = tmp.join("runner-fake");
        let mut fake_runner = b"\xcf\xfa\xed\xfeFAKE-RUNNER".to_vec();
        fake_runner.extend_from_slice(RUNNER_TEMPLATE_MARKER);
        std::fs::write(&runner, &fake_runner).unwrap();
        let err = compile_macro(
            &mcr,
            &out_link,
            &runner,
            &eng::CompiledExeSettings::default(),
            true,
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("identical"),
            "unexpected error: {err:#}"
        );
        assert_eq!(std::fs::read(&mcr).unwrap(), b"DELAY : 1\n");
        std::fs::remove_dir_all(&tmp).ok();
    }

    /// `-o` naming an application binary next to the running
    /// executable (the GUI/launcher/compiler/runner siblings) must
    /// be rejected before anything is written: the tmp+rename
    /// write replaces the file on disk even while it is running
    /// (unix rename over a running image succeeds), so the user
    /// silently loses the application binary to a compiled macro.
    /// The overwrite prompt / `--force` must not override this.
    /// Simulated with a dummy sibling file next to the test binary
    /// so the test never touches a real application binary.
    #[test]
    fn compile_rejects_output_over_app_binary_sibling() {
        let exe = std::env::current_exe().unwrap();
        let dir = exe.parent().unwrap().to_path_buf();
        let sibling_name = if cfg!(windows) {
            "openrecorder.exe"
        } else {
            "openrecorder"
        };
        let sibling = dir.join(sibling_name);
        if sibling.exists() {
            // A real application binary sits there (shared target
            // dir) — never overwrite it even to prove the guard.
            return;
        }
        std::fs::write(&sibling, b"APP-BINARY-SENTINEL").unwrap();

        let tmp = std::env::temp_dir().join(format!("or_compile_selfout_{}", std::process::id()));
        std::fs::create_dir_all(&tmp).unwrap();
        let runner = tmp.join("runner-fake");
        let mut fake_runner = b"\xcf\xfa\xed\xfeFAKE-RUNNER".to_vec();
        fake_runner.extend_from_slice(RUNNER_TEMPLATE_MARKER);
        std::fs::write(&runner, &fake_runner).unwrap();
        let commands = eng::mcr::parse_commands("DELAY : 1\n").unwrap();

        let result = compile_commands(
            &commands,
            &sibling,
            &runner,
            &eng::CompiledExeSettings::default(),
            true,
        );
        let sibling_after = std::fs::read(&sibling).unwrap();
        std::fs::remove_file(&sibling).ok();
        std::fs::remove_dir_all(&tmp).ok();

        let err = result.expect_err("compiling over an app binary sibling must fail");
        assert!(
            err.to_string().contains("application binary"),
            "unexpected error: {err:#}"
        );
        assert_eq!(sibling_after, b"APP-BINARY-SENTINEL");
    }

    /// Identity spellings for the application-binary guard: the
    /// running executable itself and every shipped sibling name
    /// in its directory are protected under `./`/`..` spellings,
    /// symlinks (live and dangling) and hard links, while an
    /// ordinary output — including a same-named file in another
    /// directory and a symlink onto an ordinary file — is allowed.
    #[test]
    fn output_not_app_binary_identity_spellings() {
        let tmp = std::env::temp_dir().join(format!("or_selfout_id_{}", std::process::id()));
        let install = tmp.join("install");
        let elsewhere = tmp.join("elsewhere");
        std::fs::create_dir_all(install.join("sub")).unwrap();
        std::fs::create_dir_all(&elsewhere).unwrap();
        let exe_name = if cfg!(windows) {
            "openrecorder-compile.exe"
        } else {
            "openrecorder-compile"
        };
        let exe = install.join(exe_name);
        std::fs::write(&exe, b"compiler").unwrap();
        for name in APP_BINARY_NAMES {
            let file_name = if cfg!(windows) {
                format!("{name}.exe")
            } else {
                name.to_string()
            };
            let sibling = install.join(&file_name);
            if sibling != exe {
                std::fs::write(&sibling, b"sibling").unwrap();
            }
            // Direct, `./` and `sub/..` spellings of every sibling.
            assert!(
                ensure_output_not_app_binary(&sibling, &exe).is_err(),
                "{sibling:?} must be protected"
            );
            assert!(
                ensure_output_not_app_binary(&install.join(".").join(&file_name), &exe).is_err(),
                "./ spelling of {file_name} must be protected"
            );
            assert!(
                ensure_output_not_app_binary(
                    &install.join("sub").join("..").join(&file_name),
                    &exe
                )
                .is_err(),
                "sub/.. spelling of {file_name} must be protected"
            );
        }
        // The running executable under a name that is not a shipped
        // sibling name (dev/test binary) is protected too.
        let dev_exe = install.join("some-dev-binary");
        std::fs::write(&dev_exe, b"dev").unwrap();
        assert!(ensure_output_not_app_binary(&dev_exe, &dev_exe).is_err());

        // Ordinary outputs stay allowed: fresh name in the install
        // dir, same binary name in a different directory, and (on
        // unix) the `.exe`-suffixed name the CLI's DefaultExt
        // append produces, which is not a shipped binary there.
        assert!(ensure_output_not_app_binary(&install.join("my-macro.exe"), &exe).is_ok());
        assert!(ensure_output_not_app_binary(&elsewhere.join(exe_name), &exe).is_ok());
        #[cfg(not(windows))]
        assert!(ensure_output_not_app_binary(&install.join("openrecorder.exe"), &exe).is_ok());

        #[cfg(unix)]
        {
            // Symlink onto the running executable, dangling symlink
            // onto a sibling path, and hard link to the executable.
            let gui = install.join("openrecorder");
            let link = elsewhere.join("link.exe");
            std::os::unix::fs::symlink(&exe, &link).unwrap();
            assert!(ensure_output_not_app_binary(&link, &exe).is_err());
            std::fs::remove_file(&gui).unwrap();
            let dangling = elsewhere.join("dangling.exe");
            std::os::unix::fs::symlink(&gui, &dangling).unwrap();
            assert!(ensure_output_not_app_binary(&dangling, &exe).is_err());
            let hard = elsewhere.join("hard.exe");
            std::fs::hard_link(&exe, &hard).unwrap();
            assert!(ensure_output_not_app_binary(&hard, &exe).is_err());
            // Symlink onto an ordinary file is fine.
            let ordinary = elsewhere.join("ordinary.exe");
            std::fs::write(&ordinary, b"old macro").unwrap();
            let ordinary_link = elsewhere.join("ordinary-link.exe");
            std::os::unix::fs::symlink(&ordinary, &ordinary_link).unwrap();
            assert!(ensure_output_not_app_binary(&ordinary_link, &exe).is_ok());
        }
        std::fs::remove_dir_all(&tmp).ok();
    }

    /// The running executable may be reached through a symlink
    /// (`current_exe` does not resolve it on every platform): the
    /// shipped siblings live next to the REAL binary, not next to
    /// the link, so deriving the protected directory from the
    /// unresolved path left the real GUI/launcher/runner
    /// overwritable — and the default runner template unfound.
    #[cfg(unix)]
    #[test]
    fn app_binary_guard_and_runner_lookup_follow_symlinked_exe() {
        let tmp = std::env::temp_dir().join(format!("or_selfout_symexe_{}", std::process::id()));
        let install = tmp.join("install");
        let elsewhere = tmp.join("elsewhere");
        std::fs::create_dir_all(&install).unwrap();
        std::fs::create_dir_all(&elsewhere).unwrap();
        let exe = install.join("openrecorder-compile");
        std::fs::write(&exe, b"compiler").unwrap();
        for name in APP_BINARY_NAMES {
            let sibling = install.join(name);
            if sibling != exe {
                std::fs::write(&sibling, b"sibling").unwrap();
            }
            // Output naming the real sibling, exe spelled via link.
            let link = elsewhere.join("compile-link");
            if !link.exists() {
                std::os::unix::fs::symlink(&exe, &link).unwrap();
            }
            assert!(
                ensure_output_not_app_binary(&sibling, &link).is_err(),
                "real {name} must be protected when exe is a symlink"
            );
        }
        // A dangling output link onto a real sibling is refused too.
        let dangling = elsewhere.join("dangling.exe");
        std::os::unix::fs::symlink(install.join("openrecorder"), &dangling).unwrap();
        let link = elsewhere.join("compile-link");
        assert!(ensure_output_not_app_binary(&dangling, &link).is_err());
        // Names in the link's own directory stay protected too
        // (union of both directories); a same-named file in an
        // unrelated directory is allowed.
        assert!(ensure_output_not_app_binary(&elsewhere.join("openrecorder"), &link).is_err());
        let unrelated = tmp.join("unrelated");
        std::fs::create_dir_all(&unrelated).unwrap();
        assert!(ensure_output_not_app_binary(&unrelated.join("openrecorder"), &link).is_ok());
        // The runner template is found next to the real binary.
        assert_eq!(
            runner_template_next_to(&link),
            Some(install.join("openrecorder-run"))
        );
        std::fs::remove_dir_all(&tmp).ok();
    }

    /// Symlinked outputs onto the source macro, the runner
    /// template or a directory are refused before any write, and
    /// a symlink loop fails cleanly — the link and its target
    /// survive every rejection.
    #[cfg(unix)]
    #[test]
    fn compile_output_symlink_to_source_runner_or_dir_rejected() {
        let tmp = std::env::temp_dir().join(format!("or_compile_symout_{}", std::process::id()));
        std::fs::create_dir_all(&tmp).unwrap();
        let runner = fake_runner_template(&tmp);
        let runner_bytes = std::fs::read(&runner).unwrap();
        let mcr = tmp.join("in.mcr");
        std::fs::write(&mcr, "DELAY : 1\n").unwrap();
        let commands = eng::mcr::parse_commands("DELAY : 1\n").unwrap();
        let settings = eng::CompiledExeSettings::default();

        // Output link -> source .mcr.
        let out = tmp.join("out.exe");
        std::os::unix::fs::symlink(&mcr, &out).unwrap();
        let err = compile_macro(&mcr, &out, &runner, &settings, true).unwrap_err();
        assert!(format!("{err:#}").contains("identical"), "{err:#}");
        assert_eq!(std::fs::read(&mcr).unwrap(), b"DELAY : 1\n");
        std::fs::remove_file(&out).unwrap();

        // Output link -> runner template.
        std::os::unix::fs::symlink(&runner, &out).unwrap();
        let err = compile_commands(&commands, &out, &runner, &settings, true).unwrap_err();
        assert!(format!("{err:#}").contains("runner template"), "{err:#}");
        assert_eq!(std::fs::read(&runner).unwrap(), runner_bytes);
        std::fs::remove_file(&out).unwrap();

        // Output link -> directory.
        let dir = tmp.join("a-dir");
        std::fs::create_dir_all(&dir).unwrap();
        std::os::unix::fs::symlink(&dir, &out).unwrap();
        let err = compile_commands(&commands, &out, &runner, &settings, true).unwrap_err();
        assert!(format!("{err:#}").contains("is a directory"), "{err:#}");
        assert!(dir.is_dir());
        std::fs::remove_file(&out).unwrap();

        // Output symlink loop: clean error, link untouched.
        std::os::unix::fs::symlink(&out, &out).unwrap();
        let err = compile_commands(&commands, &out, &runner, &settings, true).unwrap_err();
        assert!(format!("{err:#}").contains("cannot write"), "{err:#}");
        assert!(std::fs::symlink_metadata(&out)
            .unwrap()
            .file_type()
            .is_symlink());
        std::fs::remove_dir_all(&tmp).ok();
    }

    /// A failed compile must never leave a truncated or partial
    /// exe behind, nor destroy the previous output: template
    /// rejection and an unwritable destination (parent is a
    /// regular file) both error with the old bytes intact and no
    /// tmp litter. (The write itself is tmp+rename; these pin
    /// the failure paths around it.)
    #[test]
    fn compile_failure_preserves_previous_output() {
        let tmp = std::env::temp_dir().join(format!("or_compile_keep_{}", std::process::id()));
        std::fs::create_dir_all(&tmp).unwrap();
        let commands = eng::mcr::parse_commands("DELAY : 1\n").unwrap();
        let settings = eng::CompiledExeSettings::default();
        let out = tmp.join("out.exe");
        std::fs::write(&out, b"PREVIOUS-EXE").unwrap();

        // Foreign template: rejected before any write.
        let foreign = tmp.join("foreign");
        std::fs::write(&foreign, b"\x7fELF\x02\x01\x01\x00FAKE-ELF").unwrap();
        assert!(compile_commands(&commands, &out, &foreign, &settings, true).is_err());
        assert_eq!(std::fs::read(&out).unwrap(), b"PREVIOUS-EXE");

        // Missing template: same.
        assert!(
            compile_commands(&commands, &out, &tmp.join("no-runner"), &settings, true).is_err()
        );
        assert_eq!(std::fs::read(&out).unwrap(), b"PREVIOUS-EXE");

        // Destination under a regular file: tmp creation fails,
        // the parent file and the previous output stay intact.
        let runner = fake_runner_template(&tmp);
        let nested = out.join("nested.exe");
        let err = compile_commands(&commands, &nested, &runner, &settings, true).unwrap_err();
        assert!(
            format!("{err:#}").contains("output parent is not a directory"),
            "{err:#}"
        );
        assert_eq!(std::fs::read(&out).unwrap(), b"PREVIOUS-EXE");

        let litter: Vec<_> = std::fs::read_dir(&tmp)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains(".tmp."))
            .collect();
        assert!(litter.is_empty(), "tmp litter: {litter:?}");
        std::fs::remove_dir_all(&tmp).ok();
    }

    #[test]
    fn extract_tolerates_arbitrary_trailing_overlay() {
        // W4-M6: the specified in-PE resource is immune to ANY
        // post-image overlay; the strict pass only knows the
        // Authenticode cert table, so the overlay-tolerant second pass
        // must recover the payload when arbitrary bytes follow it.
        let payload = b"DELAY : 5\nabortkey=81;abortkeymod=2;pausekey=80;pausekeymod=2;hideplaybox=0;blockinput=0";
        for overlay in [
            &b"\x30\x82\x01\x00NOT-A-CERT"[..], // non-PE overlay
            b"concatenated-file-bytes",
            b"\x00\x01\x02\x03binary-signature-blob",
        ] {
            let mut exe = append_payload(b"RUNNER", payload);
            exe.extend_from_slice(overlay);
            assert_eq!(
                extract_embedded_payload(&exe),
                Some(&payload[..]),
                "overlay {overlay:?} must not break extraction"
            );
        }
        // A payload ending exactly at EOF still validates via the strict
        // pass (unchanged behaviour).
        let exe = append_payload(b"RUNNER", payload);
        assert_eq!(extract_embedded_payload(&exe), Some(&payload[..]));
    }

    #[test]
    fn extract_survives_macho_codesign_and_elf_resigning() {
        // APP-5: a compiled exe re-signed AFTER compile keeps its
        // payload as long as the signer only ADDS bytes — the
        // overlay-tolerant second pass recovers the payload whenever
        // it survives anywhere before EOF, exactly like the specified
        // in-PE resource. The audit's "returns None" claim only holds
        // for a signer that TRUNCATES the trailer away (see the
        // residual note in internal notes Z20) — no extraction logic can
        // recover bytes that are gone.
        let payload = b"DELAY : 5\nabortkey=81;abortkeymod=2;pausekey=80;pausekeymod=2;hideplaybox=0;blockinput=0";
        // Fake Apple code-signature superblob: CSMAGIC_EMBEDDED_SIGNATURE
        // (0xfade0cc0, big-endian) + length + count + blob bytes.
        let mut superblob = Vec::new();
        superblob.extend_from_slice(&0xfade0cc0u32.to_be_bytes());
        superblob.extend_from_slice(&64u32.to_be_bytes());
        superblob.extend_from_slice(&1u32.to_be_bytes());
        superblob.extend_from_slice(&[0xABu8; 52]);
        // Fake ELF signature trailer (e.g. an appended `.note` / sbsign
        // blob) — arbitrary bytes after the payload.
        let elf_sig = b"\x7fELF-signature-section: PKCS#7 blob follows, not a payload";

        // (a) macOS: Mach-O 64-bit runner, codesign blob appended
        // AFTER the payload (signature at EOF).
        let mut macho = vec![0xcf, 0xfa, 0xed, 0xfe];
        macho.resize(64, 0);
        let mut signed = append_payload(&macho, payload);
        signed.extend_from_slice(&superblob);
        assert_eq!(
            extract_payload_pass(&signed, false),
            None,
            "strict pass must not accept a payload that no longer ends at EOF"
        );
        assert_eq!(
            extract_embedded_payload(&signed),
            Some(&payload[..]),
            "codesign blob after the payload must not lose it"
        );
        assert_eq!(
            payload_from_bytes(&signed).unwrap().1,
            PayloadSource::CompiledExe,
            "re-signed Mach-O must still classify as a compiled exe"
        );

        // (b) Linux: ELF runner, signature trailer appended after it.
        let mut elf = b"\x7fELF".to_vec();
        elf.resize(64, 0);
        let mut signed_elf = append_payload(&elf, payload);
        signed_elf.extend_from_slice(elf_sig);
        assert_eq!(extract_payload_pass(&signed_elf, false), None);
        assert_eq!(
            extract_embedded_payload(&signed_elf),
            Some(&payload[..]),
            "ELF signature trailer after the payload must not lose it"
        );
        assert_eq!(
            payload_from_bytes(&signed_elf).unwrap().1,
            PayloadSource::CompiledExe
        );

        // (c) Signature INSERTED between the image end and the trailer
        // (codesign extending __LINKEDIT before the appended payload):
        // the magic scan finds the payload wherever it sits.
        let mut inserted = macho.clone();
        inserted.extend_from_slice(&superblob);
        inserted.extend_from_slice(PAYLOAD_MAGIC);
        inserted.extend_from_slice(&(payload.len() as u64).to_le_bytes());
        inserted.extend_from_slice(payload);
        assert_eq!(extract_embedded_payload(&inserted), Some(&payload[..]));
        assert_eq!(
            payload_from_bytes(&inserted).unwrap().1,
            PayloadSource::CompiledExe
        );
    }

    #[test]
    fn extract_overlay_pass_does_not_weaken_exact_framing() {
        // Magic + a length that lands PAST eof must still be rejected —
        // the overlay pass only ignores TRAILING bytes, it does not
        // truncate an over-long payload claim.
        let mut bad = Vec::new();
        bad.extend_from_slice(b"runner");
        bad.extend_from_slice(PAYLOAD_MAGIC);
        bad.extend_from_slice(&((1usize << 20) as u64).to_le_bytes());
        bad.extend_from_slice(b"tiny");
        bad.extend_from_slice(b"overlay");
        assert_eq!(extract_embedded_payload(&bad), None);
    }

    #[test]
    fn payload_from_bytes_ignores_text_container_confusion() {
        // W4-M10: a crafted TEXT file containing `magic + u64len + text`
        // at EOF must NOT be classified `CompiledExe` — it has no
        // executable-image magic, so it falls through to the raw-text
        // (`.mcrpack`/`.mcr`) path and gets the strict parse.
        let payload_text = "DELAY : 5\n";
        let mut crafted = Vec::new();
        crafted.extend_from_slice(b"DELAY : 1\n");
        crafted.extend_from_slice(PAYLOAD_MAGIC);
        crafted.extend_from_slice(&(payload_text.len() as u64).to_le_bytes());
        crafted.extend_from_slice(payload_text.as_bytes());
        // Sanity: the framing alone WOULD extract if we asked directly.
        assert_eq!(
            extract_embedded_payload(&crafted),
            Some(payload_text.as_bytes())
        );
        let (text, source) = payload_from_bytes(&crafted).unwrap();
        assert_eq!(source, PayloadSource::RawMcrPack);
        // Raw-text decode strips the length field's tab/NUL run as
        // line-boundary padding; the classification is the point here.
        assert_eq!(
            text,
            "DELAY : 1\n\n-- openrecorder-rs compiled macro payload v1 --\n\nDELAY : 5\n"
        );

        // The same bytes behind an executable-image magic still extract.
        let mut fake_exe = b"MZ".to_vec();
        fake_exe.extend_from_slice(&crafted);
        let (text, source) = payload_from_bytes(&fake_exe).unwrap();
        assert_eq!(source, PayloadSource::CompiledExe);
        assert_eq!(text, payload_text);
    }

    #[test]
    fn compile_commands_rejects_foreign_executable_template() {
        // W4-M7: any executable-magic file used to pass the runner
        // check and produce a dead-payload exe. The marker requirement
        // now rejects foreign binaries like the specified
        // `ReadAssembly`/resource lookup threw on non-`extp.etl` input.
        let tmp = std::env::temp_dir().join(format!("or_compile_tpl_{}", std::process::id()));
        std::fs::create_dir_all(&tmp).unwrap();
        let mcr = tmp.join("in.mcr");
        let out = tmp.join("out.exe");
        std::fs::write(&mcr, "DELAY : 1\n").unwrap();
        let commands = eng::mcr::parse_commands("DELAY : 1\n").unwrap();

        for (name, bytes) in [
            ("pe-no-marker", &b"MZ\x90\x00\x03\x00\x00\x00FAKE-PE"[..]),
            ("elf-no-marker", &b"\x7fELF\x02\x01\x01\x00FAKE-ELF"[..]),
            ("macho-no-marker", &b"\xcf\xfa\xed\xfeFAKE-MACHO"[..]),
            ("text-no-marker", &b"not even an executable"[..]),
        ] {
            let runner = tmp.join(name);
            std::fs::write(&runner, bytes).unwrap();
            let err = compile_commands(
                &commands,
                &out,
                &runner,
                &eng::CompiledExeSettings::default(),
                true,
            )
            .unwrap_err();
            let msg = format!("{err:#}");
            assert!(
                msg.contains("runner template"),
                "{name}: unexpected error {msg}"
            );
            assert!(
                !out.exists(),
                "{name}: output must not be written on template rejection"
            );
        }
        std::fs::remove_dir_all(&tmp).ok();
    }

    #[test]
    fn compile_output_in_missing_directory_fails_fast_without_creating_it() {
        // `-o missing-dir/out.exe` used to read the whole runner
        // template first and only fail at tmp creation with a
        // generic "cannot write" — and a missing template masked
        // the typo'd output path entirely. It must name the
        // missing directory up front and never create the chain.
        let tmp = std::env::temp_dir().join(format!("or_compile_nodir_{}", std::process::id()));
        std::fs::create_dir_all(&tmp).unwrap();
        let commands = eng::mcr::parse_commands("DELAY : 1\n").unwrap();
        let out = tmp.join("no-such-dir").join("deeper").join("out.exe");
        let err = compile_commands(
            &commands,
            &out,
            &tmp.join("no-such-runner"),
            &eng::CompiledExeSettings::default(),
            true,
        )
        .unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("output directory does not exist"), "{msg}");
        assert!(msg.contains("no-such-dir"), "{msg}");
        assert!(!tmp.join("no-such-dir").exists(), "directory chain created");
        // Bare file name (cwd parent) and an existing parent pass.
        assert!(ensure_compile_output_parent_exists(Path::new("out.exe")).is_ok());
        assert!(ensure_compile_output_parent_exists(&tmp.join("out.exe")).is_ok());
        std::fs::remove_dir_all(&tmp).ok();
    }

    #[test]
    fn compile_macro_input_edges_name_the_input() {
        // Nonexistent and directory inputs fail naming the input
        // (never a silent empty compile); a macro text file
        // without the `.mcr` extension still compiles — the
        // extension is a shell-association hint, not a gate.
        let tmp = std::env::temp_dir().join(format!("or_compile_in_{}", std::process::id()));
        std::fs::create_dir_all(&tmp).unwrap();
        let runner = fake_runner_template(&tmp);
        let settings = eng::CompiledExeSettings::default();
        let out = tmp.join("out.exe");

        let missing = tmp.join("does-not-exist.mcr");
        let err = compile_macro(&missing, &out, &runner, &settings, true).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("cannot read"), "{msg}");
        assert!(msg.contains("does-not-exist.mcr"), "{msg}");
        assert!(!out.exists());

        let dir_input = tmp.join("looks.mcr");
        std::fs::create_dir_all(&dir_input).unwrap();
        let err = compile_macro(&dir_input, &out, &runner, &settings, true).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("cannot read"), "{msg}");
        assert!(msg.contains("not a regular file"), "{msg}");
        assert!(!out.exists());

        for name in ["macro", "macro.txt"] {
            let input = tmp.join(name);
            std::fs::write(&input, "DELAY : 1\n").unwrap();
            let report = compile_macro(&input, &out, &runner, &settings, true)
                .unwrap_or_else(|e| panic!("{name}: {e:#}"));
            assert_eq!(report.compiled_commands, 1, "{name}");
            std::fs::remove_file(&out).unwrap();
        }
        std::fs::remove_dir_all(&tmp).ok();
    }

    #[test]
    fn compile_commands_rejects_directory_output_before_template_read() {
        // `-o existing-dir.exe`: without an early guard the compile
        // wrote the whole template+payload tmp file (hundreds of MB
        // for a debug runner) and only failed at the final rename
        // onto the directory, with a generic "cannot write" error.
        let tmp = std::env::temp_dir().join(format!("or_compile_dirout_{}", std::process::id()));
        let out_dir = tmp.join("out.exe");
        std::fs::create_dir_all(&out_dir).unwrap();
        let commands = eng::mcr::parse_commands("DELAY : 1\n").unwrap();
        let err = compile_commands(
            &commands,
            &out_dir,
            &tmp.join("no-such-runner"),
            &eng::CompiledExeSettings::default(),
            true,
        )
        .unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("is a directory"), "unexpected error {msg}");
        assert!(out_dir.is_dir());
        std::fs::remove_dir_all(&tmp).ok();
    }

    #[test]
    fn compile_tmp_create_is_exclusive_and_private() {
        // The tmp name is guessable (pid + time), so creation must
        // never follow a pre-planted symlink or truncate an existing
        // file in a shared output directory — the old `fs::write`
        // did both, then chmodded the victim 0755.
        let tmp = std::env::temp_dir().join(format!("or_compile_excl_{}", std::process::id()));
        std::fs::create_dir_all(&tmp).unwrap();
        let victim = tmp.join("victim.txt");
        std::fs::write(&victim, "keep me").unwrap();
        let planted = tmp.join("out.exe.tmp.planted");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&victim, &planted).unwrap();
        #[cfg(not(unix))]
        std::fs::write(&planted, "keep me too").unwrap();
        let err = open_compile_tmp_exclusive(&planted).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read_to_string(&victim).unwrap(), "keep me");

        // Fresh tmp: unique name, owner-only until widened.
        let out = tmp.join("out.exe");
        let (path_a, _file_a) = create_compile_tmp(&out).unwrap();
        let (path_b, _file_b) = create_compile_tmp(&out).unwrap();
        assert_ne!(path_a, path_b);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = _file_a.metadata().unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        std::fs::remove_dir_all(&tmp).ok();
    }

    /// `-o` naming a symlink (e.g. `~/bin/macro.exe` -> build dir)
    /// must keep the link and land the exe on its target, like the
    /// specified `asm.Write` truncating through the link. Renaming
    /// over the link path silently replaces it with a regular file
    /// and leaves the target stale.
    #[cfg(unix)]
    #[test]
    fn compile_output_preserves_symlink() {
        let tmp = std::env::temp_dir().join(format!("or_compile_link_{}", std::process::id()));
        std::fs::create_dir_all(&tmp).unwrap();
        let runner = tmp.join("runner-fake");
        let mut template = b"\x7fELF\x02\x01\x01\x00FAKE-ELF".to_vec();
        template.extend_from_slice(RUNNER_TEMPLATE_MARKER);
        std::fs::write(&runner, &template).unwrap();
        let target = tmp.join("real-out.exe");
        std::fs::write(&target, "stale").unwrap();
        let out = tmp.join("out.exe");
        std::os::unix::fs::symlink(&target, &out).unwrap();
        let commands = eng::mcr::parse_commands("DELAY : 1\n").unwrap();
        compile_commands(
            &commands,
            &out,
            &runner,
            &eng::CompiledExeSettings::default(),
            true,
        )
        .unwrap();
        assert!(std::fs::symlink_metadata(&out)
            .unwrap()
            .file_type()
            .is_symlink());
        assert!(std::fs::read(&target).unwrap().starts_with(&template));
        std::fs::remove_dir_all(&tmp).ok();
    }

    #[test]
    fn compile_output_executable_no_tmp_litter() {
        let tmp = std::env::temp_dir().join(format!("or_compile_ok_{}", std::process::id()));
        std::fs::create_dir_all(&tmp).unwrap();
        let runner = tmp.join("runner-fake");
        let mut template = b"\x7fELF\x02\x01\x01\x00FAKE-ELF".to_vec();
        template.extend_from_slice(RUNNER_TEMPLATE_MARKER);
        std::fs::write(&runner, &template).unwrap();
        let out = tmp.join("out.exe");
        let commands = eng::mcr::parse_commands("DELAY : 1\n").unwrap();
        compile_commands(
            &commands,
            &out,
            &runner,
            &eng::CompiledExeSettings::default(),
            true,
        )
        .unwrap();
        let bytes = std::fs::read(&out).unwrap();
        assert!(bytes.starts_with(&template));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&out).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o755);
        }
        let litter: Vec<_> = std::fs::read_dir(&tmp)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains(".tmp."))
            .collect();
        assert!(litter.is_empty(), "tmp litter: {litter:?}");
        std::fs::remove_dir_all(&tmp).ok();
    }

    fn fake_runner_template(dir: &Path) -> std::path::PathBuf {
        let runner = dir.join("runner-fake");
        let mut template = b"\x7fELF\x02\x01\x01\x00FAKE-ELF".to_vec();
        template.extend_from_slice(RUNNER_TEMPLATE_MARKER);
        std::fs::write(&runner, &template).unwrap();
        runner
    }

    /// A valid output name near `NAME_MAX` (255 bytes) used to fail
    /// the whole compile: the tmp sibling appended
    /// `.tmp.<pid>.<counter>.<nanos>` (~30 bytes) to the full name,
    /// so tmp creation hit `ENAMETOOLONG` and a writable output
    /// reported "cannot write". Long names now use a short tmp base
    /// in the same directory; no tmp litter remains either way.
    #[test]
    fn compile_long_output_name_near_name_max() {
        let tmp = std::env::temp_dir().join(format!("or_compile_long_{}", std::process::id()));
        std::fs::create_dir_all(&tmp).unwrap();
        let runner = fake_runner_template(&tmp);
        // 247 + ".exe" = 251-byte file name: legal, but the old tmp
        // name would have been ~281 bytes.
        let out = tmp.join(format!("{}.exe", "a".repeat(247)));
        let commands = eng::mcr::parse_commands("DELAY : 1\n").unwrap();
        compile_commands(
            &commands,
            &out,
            &runner,
            &eng::CompiledExeSettings::default(),
            true,
        )
        .unwrap();
        assert!(std::fs::read(&out).unwrap().len() > 0);
        let litter: Vec<_> = std::fs::read_dir(&tmp)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains(".tmp."))
            .collect();
        assert!(litter.is_empty(), "tmp litter: {litter:?}");
        std::fs::remove_dir_all(&tmp).ok();
    }

    /// A compile killed mid-write orphans its tmp. The next compile
    /// to the same output sweeps a stale orphan of that output, but
    /// a long-name compile's orphan carries the short
    /// `.omr-compile` base, which names no output: sweeping it only
    /// when the NEXT output is also long-named left it in the
    /// user's directory forever once they compiled a short name
    /// there instead. The short base is unambiguously this app's
    /// own staging shape, so every compile sweeps it in the output
    /// directory — still only when stale-stamped, stale-mtime and
    /// foreign-dead-pid, so a concurrent compile's live tmp and
    /// another output's orphan are left alone.
    #[cfg(unix)]
    #[test]
    fn compile_sweeps_stale_short_base_orphan_for_short_output() {
        let tmp = std::env::temp_dir().join(format!("or_compile_sweep_{}", std::process::id()));
        std::fs::create_dir_all(&tmp).unwrap();
        let runner = fake_runner_template(&tmp);
        // A reaped child's pid: foreign and dead, so only the
        // age/mtime guards decide.
        let mut child = std::process::Command::new("true").spawn().unwrap();
        let dead_pid = child.id();
        child.wait().unwrap();
        let now = std::time::SystemTime::now();
        let now_nanos = now
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let stale_nanos = now_nanos - 2 * 3_600_000_000_000;
        let plant = |name: String, mtime: std::time::SystemTime| {
            let path = tmp.join(name);
            let file = std::fs::File::create(&path).unwrap();
            file.set_modified(mtime).unwrap();
            drop(file);
            path
        };
        let stale_short = plant(
            format!("{COMPILE_TMP_SHORT_BASE}.tmp.{dead_pid}.0.{stale_nanos}"),
            now - std::time::Duration::from_secs(2 * 3600),
        );
        let fresh_short = plant(
            format!("{COMPILE_TMP_SHORT_BASE}.tmp.{dead_pid}.1.{now_nanos}"),
            now,
        );
        let stale_other = plant(
            format!("other.exe.tmp.{dead_pid}.0.{stale_nanos}"),
            now - std::time::Duration::from_secs(2 * 3600),
        );
        let out = tmp.join("out.exe");
        let commands = eng::mcr::parse_commands("DELAY : 1\n").unwrap();
        compile_commands(
            &commands,
            &out,
            &runner,
            &eng::CompiledExeSettings::default(),
            true,
        )
        .unwrap();
        assert!(
            !stale_short.exists(),
            "stale short-base orphan must be swept by any compile in its directory"
        );
        assert!(fresh_short.exists(), "fresh tmp may be a live compile's");
        assert!(
            stale_other.exists(),
            "another output's orphan is not this compile's to sweep"
        );
        std::fs::remove_dir_all(&tmp).ok();
    }

    /// The compile tmp must not survive a panic between creation
    /// and the rename: the manual error-path removals never ran
    /// on unwind, orphaning a possibly already-widened copy of
    /// the macro payload in the user's directory, where the
    /// stale sweep could not reclaim it for an hour (and never
    /// in the same process, whose pid the sweep skips). The
    /// guard removes it on drop; disarming after the rename
    /// keeps the landed output.
    #[test]
    fn compile_tmp_guard_removes_on_panic_drop_and_keeps_when_disarmed() {
        let tmp = std::env::temp_dir().join(format!("or_compile_guard_{}", std::process::id()));
        std::fs::create_dir_all(&tmp).unwrap();
        let out = tmp.join("out.exe");

        // Panic unwind past the guard.
        let (panicked_tmp, file) = create_compile_tmp(&out).unwrap();
        drop(file);
        let guard_path = panicked_tmp.clone();
        let result = std::panic::catch_unwind(move || {
            let _guard = CompileTmpGuard::new(guard_path);
            panic!("simulated compile panic");
        });
        assert!(result.is_err());
        assert!(!panicked_tmp.exists(), "panic orphaned the compile tmp");

        // Plain drop (the error-return shape).
        let (dropped_tmp, file) = create_compile_tmp(&out).unwrap();
        drop(file);
        drop(CompileTmpGuard::new(dropped_tmp.clone()));
        assert!(!dropped_tmp.exists());

        // Disarmed (the landed-output shape).
        let (kept_tmp, file) = create_compile_tmp(&out).unwrap();
        drop(file);
        let mut guard = CompileTmpGuard::new(kept_tmp.clone());
        guard.disarm();
        drop(guard);
        assert!(kept_tmp.exists());
        std::fs::remove_dir_all(&tmp).ok();
    }

    /// On Windows a `:` inside a path component does not name a
    /// file: `out:stream` / `out.exe:hidden` address an alternate
    /// data stream of `out` / `out.exe`, so the compile rename
    /// landed the exe in an invisible stream and reported success
    /// for a file the user cannot see or run (and the overwrite
    /// prompt never fired, because the stream did not exist even
    /// when its host file did). A trailing space or dot is
    /// likewise stripped by the Win32 file namespace, silently
    /// renaming the output. Both spellings must be refused on
    /// Windows; on Unix they are ordinary file names and the
    /// guard must stay out of the way.
    #[test]
    fn compile_output_windows_mangled_names_rejected() {
        for bad in [
            "out:stream",
            "out.exe:hidden",
            "dir:name/out.exe",
            "out.exe ",
            "out.exe.",
            "dir /out.exe",
            "dir./out.exe",
            "...",
            ". ",
        ] {
            assert!(
                compile_output_mangled_reason(Path::new(bad)).is_some(),
                "{bad:?} has no mangled component"
            );
            #[cfg(windows)]
            assert!(
                ensure_compile_output_name_not_mangled(Path::new(bad)).is_err(),
                "{bad:?} must be rejected on Windows"
            );
            #[cfg(not(windows))]
            assert!(
                ensure_compile_output_name_not_mangled(Path::new(bad)).is_ok(),
                "{bad:?} is a legal name off Windows"
            );
        }
        // Ordinary names — leading/internal spaces, unicode, dots
        // inside the name — are never mangled.
        for good in ["out.exe", " out ü.exe", "my macro.v2.exe", ".hidden.exe"] {
            assert_eq!(
                compile_output_mangled_reason(Path::new(good)),
                None,
                "{good:?}"
            );
            assert!(ensure_compile_output_name_not_mangled(Path::new(good)).is_ok());
        }
    }

    /// Reserved Windows device names (`CON`, `NUL`, `COM1`, …)
    /// do not name a file in any directory, and an extension does
    /// not rescue them: `-o nul.exe` writes the compiled exe to
    /// the null device and reports success for a file that was
    /// never created, `-o con.exe` writes it to the console.
    /// The check is on the stem before the first dot,
    /// case-insensitive, for every component, and includes the
    /// superscript-digit spellings (`COM¹`–`COM³`, `LPT¹`–`LPT³`)
    /// and the console devices `CONIN$`/`CONOUT$`. Off Windows
    /// these are ordinary file names and stay untouched.
    #[test]
    fn compile_output_windows_reserved_device_names_rejected() {
        let mut bad: Vec<String> = [
            "CON",
            "con.exe",
            "Con.Exe",
            "PRN",
            "aux.txt",
            "NUL",
            "nul.txt",
            "NUL.tar.gz",
            "COM¹",
            "com².exe",
            "LPT³.txt",
            "CONIN$",
            "conout$.exe",
            // A space before the extension is stripped from the
            // stem before the device check on Windows.
            "CON .exe",
            // A reserved directory component is refused too.
            "dir/CON/out.exe",
            "dir/nul.txt/out.exe",
            "a/COM1/b.exe",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        for n in 1..=9 {
            bad.push(format!("COM{n}"));
            bad.push(format!("lpt{n}.exe"));
        }
        for bad in &bad {
            assert!(
                compile_output_mangled_reason(Path::new(bad)).is_some(),
                "{bad:?} has no reserved component"
            );
            #[cfg(windows)]
            assert!(
                ensure_compile_output_name_not_mangled(Path::new(bad)).is_err(),
                "{bad:?} must be rejected on Windows"
            );
            #[cfg(not(windows))]
            assert!(
                ensure_compile_output_name_not_mangled(Path::new(bad)).is_ok(),
                "{bad:?} is a legal name off Windows"
            );
        }
        // Near-miss names are ordinary files on Windows too:
        // longer stems, `COM0`/`LPT0` (not in the Win32 reserved
        // list), two-digit ports, a reserved word that is not
        // the stem, and superscript digits past ³.
        for good in [
            "CONSOLE.exe",
            "COM10.exe",
            "COM0.exe",
            "LPT0",
            "LPT10.txt",
            "COM.exe",
            "LPT",
            "auxiliary.exe",
            "printer.exe",
            "null.exe",
            "my-con.exe",
            "xCON.exe",
            "CONx.exe",
            "my CON.exe",
            ".CON.exe",
            "v2.NUL.exe",
            "CONIN.exe",
            "CONOUT.txt",
            "COM⁴.exe",
            "COM¹0.exe",
            "dir/out.exe",
        ] {
            assert_eq!(
                compile_output_mangled_reason(Path::new(good)),
                None,
                "{good:?}"
            );
            assert!(ensure_compile_output_name_not_mangled(Path::new(good)).is_ok());
        }
    }

    /// A compile output under a Windows namespace prefix must be
    /// judged by its file-name components, not its prefix parts:
    /// a redirector server/share named like a device, a
    /// DosDevices drive colon and a `;session` selector colon are
    /// prefix, so an ordinary `out.exe` under them is not refused
    /// — while a reserved, stream or trailing-dot/space component
    /// after the prefix still flags. The verdict is a pure
    /// Windows-spelling check (the same byte-wise parse the
    /// save/copy/store writers use), so it is pinned here on
    /// every host; only the refusal is Windows-gated.
    #[test]
    fn compile_output_windows_namespace_prefixes_not_overflagged() {
        for good in [
            r"\\?\GLOBALROOT\Device\Mup\con\share\out.exe",
            r"\\?\GLOBALROOT\Device\Mup\server\con\out.exe",
            r"\\.\GLOBALROOT\Device\LanmanRedirector\con\aux\out.exe",
            r"\\?\GLOBALROOT\Device\LanmanRedirector\;Z:0000000000012345\con\share\out.exe",
            r"\\?\GLOBALROOT\DosDevices\C:\data\out.exe",
            r"\\?\GLOBALROOT\??\C:\data\out.exe",
            r"\\?\GLOBALROOT\Global??\C:\data\out.exe",
            r"\\?\GLOBALROOT\DosDevices\UNC\con\share\out.exe",
            r"\\?\GLOBALROOT\Sessions\0\DosDevices\00000000-1234\C:\data\out.exe",
            r"\\?\DosDevices\C:\data\out.exe",
            r"\\.\C:\data\out.exe",
            r"\\.\UNC\con\share\out.exe",
            r"\\?\UNC\con\share\out.exe",
            r"\\?\C:\data\out.exe",
            r"C:\data\out.exe",
            r"\\con\share\out.exe",
        ] {
            assert_eq!(
                compile_output_mangled_reason(Path::new(good)),
                None,
                "{good:?} must pass"
            );
            assert!(ensure_compile_output_name_not_mangled(Path::new(good)).is_ok());
        }
        for bad in [
            r"\\?\GLOBALROOT\Device\Mup\server\share\NUL.exe",
            r"\\?\GLOBALROOT\Device\Mup\server\share\out.exe:hidden",
            r"\\?\GLOBALROOT\Device\Mup\server\share\out.exe.",
            r"\\?\GLOBALROOT\Device\Mup\server\share\dir \out.exe",
            r"\\?\GLOBALROOT\DosDevices\C:\NUL.exe",
            r"\\?\GLOBALROOT\??\con.exe",
            r"\\?\GLOBALROOT\Device\HarddiskVolume1\nul.exe",
            // A trailing dot on a prefix component is not the
            // exact prefix spelling, so it stays checked.
            r"\\?\GLOBALROOT.\Device\Mup\con\share\out.exe",
            r"\\.\C:\NUL.exe",
            r"\\.\NUL",
        ] {
            assert!(
                compile_output_mangled_reason(Path::new(bad)).is_some(),
                "{bad:?} must be flagged"
            );
            #[cfg(windows)]
            assert!(
                ensure_compile_output_name_not_mangled(Path::new(bad)).is_err(),
                "{bad:?} must be rejected on Windows"
            );
            #[cfg(not(windows))]
            assert!(
                ensure_compile_output_name_not_mangled(Path::new(bad)).is_ok(),
                "{bad:?} is a legal name off Windows"
            );
        }
    }

    /// A symlinked compile output keeps the link and the rename
    /// lands on the resolved target spelled out in full, so a
    /// dangling link whose TARGET name Windows would mangle
    /// (`out.exe` -> `nul.exe`, `real.exe:hidden`, `real.exe `,
    /// `CON/out.exe`) must be refused on Windows even though the
    /// typed `-o` name is clean — checking only the typed path
    /// let the exe land on a device, in an alternate data
    /// stream, or under the stripped name while reporting
    /// success. The verdict helper is pinned on every host; only
    /// the refusal is Windows-gated, like the typed-name check.
    #[cfg(unix)]
    #[test]
    fn compile_output_symlink_target_mangled_names_rejected() {
        let tmp =
            std::env::temp_dir().join(format!("or_compile_linkmangled_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        for (i, target) in [
            "nul.exe",
            "real.exe:hidden",
            "real.exe ",
            "real.exe.",
            "CON/out.exe",
            "dir /out.exe",
        ]
        .iter()
        .enumerate()
        {
            let link = tmp.join(format!("out{i}.exe"));
            std::os::unix::fs::symlink(target, &link).unwrap();
            // The typed name is clean; only the target is mangled.
            assert_eq!(compile_output_mangled_reason(&link), None, "{target:?}");
            let (resolved, _reason) = compile_output_link_target_mangled_reason(&link)
                .unwrap_or_else(|| panic!("link to {target:?} must be flagged"));
            assert_eq!(resolved, tmp.join(target), "{target:?}");
            #[cfg(windows)]
            assert!(
                ensure_compile_output_name_not_mangled(&link).is_err(),
                "link to {target:?} must be rejected on Windows"
            );
            #[cfg(not(windows))]
            assert!(
                ensure_compile_output_name_not_mangled(&link).is_ok(),
                "link to {target:?} is a legal name off Windows"
            );
        }
        // A chain of links is followed to the final target.
        std::os::unix::fs::symlink("nul.exe", tmp.join("mid.exe")).unwrap();
        std::os::unix::fs::symlink("mid.exe", tmp.join("chain.exe")).unwrap();
        assert!(
            compile_output_link_target_mangled_reason(&tmp.join("chain.exe")).is_some(),
            "chained link to a reserved name must be flagged"
        );
        // A link to an ordinary target, a regular file, a missing
        // path and a symlink loop (reported by the parent guard,
        // not here) all pass this check.
        std::os::unix::fs::symlink("real.exe", tmp.join("clean.exe")).unwrap();
        assert_eq!(
            compile_output_link_target_mangled_reason(&tmp.join("clean.exe")),
            None
        );
        std::fs::write(tmp.join("plain.exe"), b"x").unwrap();
        assert_eq!(
            compile_output_link_target_mangled_reason(&tmp.join("plain.exe")),
            None
        );
        assert_eq!(
            compile_output_link_target_mangled_reason(&tmp.join("missing.exe")),
            None
        );
        std::os::unix::fs::symlink("loop.exe", tmp.join("loop.exe")).unwrap();
        assert_eq!(
            compile_output_link_target_mangled_reason(&tmp.join("loop.exe")),
            None
        );
        std::fs::remove_dir_all(&tmp).ok();
    }

    /// Off Windows, special characters in the input and output
    /// names (leading/trailing spaces, a colon, CR/LF, unicode)
    /// survive compile byte-for-byte: the payload embeds no path,
    /// and the rename lands on exactly the named output.
    #[cfg(unix)]
    #[test]
    fn compile_special_character_paths_verbatim() {
        let tmp = std::env::temp_dir().join(format!("or_compile_special_{}", std::process::id()));
        std::fs::create_dir_all(&tmp).unwrap();
        let runner = fake_runner_template(&tmp);
        let input = tmp.join(" đầu vào\r\n.mcr");
        std::fs::write(&input, "DELAY : 1\n").unwrap();
        let out_name = " ra: ü\n.exe ";
        let out = tmp.join(out_name);
        compile_macro(
            &input,
            &out,
            &runner,
            &eng::CompiledExeSettings::default(),
            true,
        )
        .unwrap();
        let names: Vec<_> = std::fs::read_dir(&tmp)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name())
            .collect();
        assert!(
            names.iter().any(|n| n == out_name),
            "exact output name missing: {names:?}"
        );
        let bytes = std::fs::read(&out).unwrap();
        let payload = extract_embedded_payload(&bytes).expect("payload round-trips");
        assert!(String::from_utf8_lossy(payload).contains("DELAY"));
        std::fs::remove_dir_all(&tmp).ok();
    }

    /// Empty / whitespace-only and comment-only macros compile
    /// successfully (0 and 1 commands): the runner plays an empty
    /// payload to exit 0, so compile must not invent an error the
    /// reference build does not have — and the payload must still
    /// round-trip through extraction.
    #[test]
    fn compile_empty_and_comment_only_macro() {
        let tmp = std::env::temp_dir().join(format!("or_compile_empty_{}", std::process::id()));
        std::fs::create_dir_all(&tmp).unwrap();
        let runner = fake_runner_template(&tmp);
        for (name, text, want) in [
            ("empty", "", 0usize),
            ("blank", "  \n\n", 0),
            ("comment", "COMMENT : only a note\n", 1),
        ] {
            let mcr = tmp.join(format!("{name}.mcr"));
            std::fs::write(&mcr, text).unwrap();
            let out = tmp.join(format!("{name}.exe"));
            let report = compile_macro(
                &mcr,
                &out,
                &runner,
                &eng::CompiledExeSettings::default(),
                true,
            )
            .unwrap();
            assert_eq!(report.total_commands, want, "{name}");
            assert_eq!(report.compiled_commands, want, "{name}");
            let bytes = std::fs::read(&out).unwrap();
            let payload = extract_embedded_payload(&bytes).expect("payload round-trips");
            assert!(
                String::from_utf8_lossy(payload).contains("abortkey="),
                "{name}: trailer missing"
            );
        }
        std::fs::remove_dir_all(&tmp).ok();
    }

    /// An executable image is not a `.mcr` document: feeding a
    /// compiled exe (or any foreign binary) as the compile input
    /// used to lossy-decode the image and strict-parse it as macro
    /// text, where unknown binary lines are skipped — so the
    /// compile reported success for whatever command-looking
    /// strings happened to be inside the image (often zero, for a
    /// foreign exe), instead of telling the user to compile the
    /// source `.mcr`. The template side already rejects a compiled
    /// exe the same way; the input side must too.
    #[test]
    fn compile_macro_rejects_executable_image_input() {
        let tmp = std::env::temp_dir().join(format!("or_compile_exeinput_{}", std::process::id()));
        std::fs::create_dir_all(&tmp).unwrap();
        let runner = fake_runner_template(&tmp);
        // A compiled exe: runner bytes + embedded payload. The
        // old code lossy-decoded the whole image as macro text
        // and reported success with zero commands (the payload's
        // first line is glued to the binary length field, the
        // trailer line is unknown and skipped).
        let template = std::fs::read(&runner).unwrap();
        let compiled = tmp.join("already-compiled.exe");
        std::fs::write(
            &compiled,
            append_payload(
                &template,
                b"DELAY : 1\nabortkey=81;abortkeymod=2;pausekey=80;pausekeymod=2;hideplaybox=0;blockinput=0",
            ),
        )
        .unwrap();
        // A foreign executable with no payload at all.
        let foreign = tmp.join("foreign.exe");
        std::fs::write(&foreign, b"MZforeign-image-bytes").unwrap();
        // An exe truncated to its two-byte signature: still an
        // executable image, not an empty macro — the old 4-byte
        // magic minimum compiled it "successfully" with zero
        // commands.
        let truncated = tmp.join("truncated.exe");
        std::fs::write(&truncated, b"MZ\x90").unwrap();
        for input in [&compiled, &foreign, &truncated] {
            let out = tmp.join("out.exe");
            let err = compile_macro(
                input,
                &out,
                &runner,
                &eng::CompiledExeSettings::default(),
                true,
            )
            .unwrap_err();
            assert!(
                err.to_string().contains("executable"),
                "{}: unexpected error: {err:#}",
                input.display()
            );
            assert!(!out.exists(), "rejected compile must not write output");
        }
        std::fs::remove_dir_all(&tmp).ok();
    }

    /// A non-regular or hard-linked output can never be replaced
    /// by the compile rename, so it must be rejected before the
    /// runner template is read — like the directory / app-binary /
    /// same-chord guards — not after the (potentially hundreds of
    /// MB) template read, where a missing template also masked
    /// the real problem with a template error.
    #[test]
    fn compile_rejects_unreplaceable_output_before_template_read() {
        let tmp = std::env::temp_dir().join(format!("or_compile_unrepl_{}", std::process::id()));
        std::fs::create_dir_all(&tmp).unwrap();
        let missing_runner = tmp.join("no-such-runner");
        let commands = eng::mcr::parse_commands("DELAY : 1\n").unwrap();

        // Hard-linked output (another name for the same inode).
        let original = tmp.join("original.exe");
        std::fs::write(&original, b"previous").unwrap();
        let linked = tmp.join("linked.exe");
        std::fs::hard_link(&original, &linked).unwrap();
        let err = compile_commands(
            &commands,
            &linked,
            &missing_runner,
            &eng::CompiledExeSettings::default(),
            true,
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("hard-linked"),
            "unexpected error: {err:#}"
        );
        assert_eq!(std::fs::read(&original).unwrap(), b"previous");

        // FIFO output: the rename must not destroy the node.
        #[cfg(unix)]
        {
            let fifo = tmp.join("fifo.exe");
            assert!(std::process::Command::new("mkfifo")
                .arg(&fifo)
                .status()
                .unwrap()
                .success());
            let err = compile_commands(
                &commands,
                &fifo,
                &missing_runner,
                &eng::CompiledExeSettings::default(),
                true,
            )
            .unwrap_err();
            assert!(
                err.to_string().contains("not a regular file"),
                "unexpected error: {err:#}"
            );
        }
        std::fs::remove_dir_all(&tmp).ok();
    }

    /// Recompiling over an existing output must not widen its
    /// permissions: a macro payload can contain typed secrets, so a
    /// previous output the user kept private (0600) or group-only
    /// (0640) must stay that way — the old unconditional 0755 made
    /// every recompiled exe world-readable. Execute bits are added
    /// where read was granted (plus owner read+execute, which the
    /// runner needs to read its own image), nothing else widens.
    #[cfg(unix)]
    #[test]
    fn compile_output_preserves_existing_permissions() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = std::env::temp_dir().join(format!("or_compile_mode_{}", std::process::id()));
        std::fs::create_dir_all(&tmp).unwrap();
        let runner = tmp.join("runner-fake");
        let mut template = b"\x7fELF\x02\x01\x01\x00FAKE-ELF".to_vec();
        template.extend_from_slice(RUNNER_TEMPLATE_MARKER);
        std::fs::write(&runner, &template).unwrap();
        let commands = eng::mcr::parse_commands("DELAY : 1\n").unwrap();
        for (before, after) in [(0o600, 0o700), (0o640, 0o750), (0o444, 0o555)] {
            let out = tmp.join(format!("out-{before:o}.exe"));
            std::fs::write(&out, "stale").unwrap();
            std::fs::set_permissions(&out, std::fs::Permissions::from_mode(before)).unwrap();
            compile_commands(
                &commands,
                &out,
                &runner,
                &eng::CompiledExeSettings::default(),
                true,
            )
            .unwrap();
            let mode = std::fs::metadata(&out).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, after, "mode {before:o} widened to {mode:o}");
        }
        std::fs::remove_dir_all(&tmp).ok();
    }

    /// A previous output that was world-writable (0666/0777, e.g.
    /// left by a shared folder or a permissive umask) must not
    /// become a world-writable executable: anyone could then patch
    /// the compiled macro the owner later runs. Other-write is
    /// dropped; every other class is preserved as usual.
    #[cfg(unix)]
    #[test]
    fn compile_output_never_world_writable() {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(compile_output_mode(Some(0o666), None), 0o775);
        assert_eq!(compile_output_mode(Some(0o777), None), 0o775);
        assert_eq!(compile_output_mode(Some(0o602), None), 0o700);
        let tmp = std::env::temp_dir().join(format!("or_compile_ww_{}", std::process::id()));
        std::fs::create_dir_all(&tmp).unwrap();
        let runner = fake_runner_template(&tmp);
        let out = tmp.join("out.exe");
        std::fs::write(&out, "stale").unwrap();
        std::fs::set_permissions(&out, std::fs::Permissions::from_mode(0o666)).unwrap();
        let commands = eng::mcr::parse_commands("DELAY : 1\n").unwrap();
        compile_commands(
            &commands,
            &out,
            &runner,
            &eng::CompiledExeSettings::default(),
            true,
        )
        .unwrap();
        let mode = std::fs::metadata(&out).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode & 0o002, 0, "compiled exe is world-writable: {mode:o}");
        assert_eq!(mode, 0o775);
        std::fs::remove_dir_all(&tmp).ok();
    }

    /// Pure mode computation behind the ACL-mask cap: with a mask,
    /// the group bits never gain the execute bit the no-ACL rule
    /// adds, so named ACL entries keep their effective permissions.
    #[cfg(unix)]
    #[test]
    fn compile_acl_hardlink_mode_caps_group_at_mask() {
        // No previous output / no ACL: the long-standing rule.
        assert_eq!(compile_output_mode(None, None), 0o755);
        assert_eq!(compile_output_mode(Some(0o600), None), 0o700);
        assert_eq!(compile_output_mode(Some(0o640), None), 0o750);
        assert_eq!(compile_output_mode(Some(0o444), None), 0o555);
        // Mask r-- on a 0640/0644 output: group stays r-- (the
        // chmod writes the mask), owner/other still gain execute
        // where they had read.
        assert_eq!(compile_output_mode(Some(0o640), Some(0o4)), 0o740);
        assert_eq!(compile_output_mode(Some(0o644), Some(0o4)), 0o745);
        // Mask ---: named entries were fully masked out and stay
        // that way; a mask already granting execute keeps it.
        assert_eq!(compile_output_mode(Some(0o600), Some(0o0)), 0o700);
        assert_eq!(compile_output_mode(Some(0o750), Some(0o5)), 0o750);
        // A mask narrower than the group bits (defensive; the
        // kernel keeps them equal) still caps.
        assert_eq!(compile_output_mode(Some(0o670), Some(0o4)), 0o740);
    }

    /// An output hard-linked to an unrelated file: the tmp+rename
    /// replace would silently break the link and leave the other
    /// name on the stale exe. Reject before writing anything,
    /// like the input/template identity guards.
    #[cfg(unix)]
    #[test]
    fn compile_acl_hardlink_rejects_linked_output() {
        use std::os::unix::fs::MetadataExt;
        let tmp =
            std::env::temp_dir().join(format!("or_compile_acl_hardlink_{}", std::process::id()));
        std::fs::create_dir_all(&tmp).unwrap();
        let runner = tmp.join("runner-fake");
        let mut template = b"\x7fELF\x02\x01\x01\x00FAKE-ELF".to_vec();
        template.extend_from_slice(RUNNER_TEMPLATE_MARKER);
        std::fs::write(&runner, &template).unwrap();
        let out = tmp.join("out.exe");
        let other = tmp.join("other.exe");
        std::fs::write(&out, "stale").unwrap();
        std::fs::hard_link(&out, &other).unwrap();
        let commands = eng::mcr::parse_commands("DELAY : 1\n").unwrap();
        let err = compile_commands(
            &commands,
            &out,
            &runner,
            &eng::CompiledExeSettings::default(),
            true,
        )
        .unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("hard-linked"), "unexpected error: {msg}");
        // Both names untouched and still the same inode.
        assert_eq!(std::fs::read(&out).unwrap(), b"stale");
        assert_eq!(std::fs::read(&other).unwrap(), b"stale");
        assert_eq!(
            std::fs::metadata(&out).unwrap().ino(),
            std::fs::metadata(&other).unwrap().ino()
        );
        std::fs::remove_dir_all(&tmp).ok();
    }

    /// A symlinked `-o` resolves to its target before the
    /// hard-link guard, so a symlink onto a hard-linked file is
    /// rejected the same way — the rename would otherwise break
    /// the target's link while leaving the symlink pointing at
    /// the fresh inode.
    #[cfg(unix)]
    #[test]
    fn compile_hardlink_rejects_symlink_to_linked_output() {
        use std::os::unix::fs::MetadataExt;
        let tmp = std::env::temp_dir().join(format!(
            "or_compile_hardlink_symlink_{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&tmp).unwrap();
        let runner = tmp.join("runner-fake");
        let mut template = b"\x7fELF\x02\x01\x01\x00FAKE-ELF".to_vec();
        template.extend_from_slice(RUNNER_TEMPLATE_MARKER);
        std::fs::write(&runner, &template).unwrap();
        let target = tmp.join("target.exe");
        let other = tmp.join("other.exe");
        std::fs::write(&target, "stale").unwrap();
        std::fs::hard_link(&target, &other).unwrap();
        let link = tmp.join("out.exe");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let commands = eng::mcr::parse_commands("DELAY : 1\n").unwrap();
        let err = compile_commands(
            &commands,
            &link,
            &runner,
            &eng::CompiledExeSettings::default(),
            true,
        )
        .unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("hard-linked"), "unexpected error: {msg}");
        // Symlink, target and other name all untouched.
        assert!(std::fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(std::fs::read(&target).unwrap(), b"stale");
        assert_eq!(std::fs::read(&other).unwrap(), b"stale");
        assert_eq!(
            std::fs::metadata(&target).unwrap().ino(),
            std::fs::metadata(&other).unwrap().ino()
        );
        std::fs::remove_dir_all(&tmp).ok();
    }

    /// The replaceability guard runs again immediately before
    /// the rename: a hard link created after the first check
    /// (e.g. during the tmp write) must fail the second check,
    /// while a missing or single-linked output stays allowed.
    #[cfg(unix)]
    #[test]
    fn compile_hardlink_recheck_catches_link_created_later() {
        let tmp = std::env::temp_dir().join(format!(
            "or_compile_hardlink_recheck_{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&tmp).unwrap();
        let out = tmp.join("out.exe");
        // Missing output: allowed (fresh compile).
        ensure_compile_output_replaceable(&out, &out).unwrap();
        std::fs::write(&out, "stale").unwrap();
        // Single-linked existing output: allowed (recompile).
        ensure_compile_output_replaceable(&out, &out).unwrap();
        // Link appears after that check: the pre-rename re-check
        // must reject instead of breaking it.
        let other = tmp.join("other.exe");
        std::fs::hard_link(&out, &other).unwrap();
        let err = ensure_compile_output_replaceable(&out, &out).unwrap_err();
        assert!(
            err.to_string().contains("hard-linked"),
            "unexpected error: {err:#}"
        );
        assert_eq!(std::fs::read(&out).unwrap(), b"stale");
        assert_eq!(std::fs::read(&other).unwrap(), b"stale");
        std::fs::remove_dir_all(&tmp).ok();
    }

    /// TOCTOU: the output did not exist when the overwrite
    /// decision was made, then a file appeared (a concurrent
    /// compile to the same `-o` was the common case) before the
    /// rename. The rename must not silently clobber a file the
    /// user was never asked about.
    #[test]
    fn compile_expectation_rejects_output_that_appeared() {
        let tmp = std::env::temp_dir().join(format!(
            "or_compile_expect_appeared_{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&tmp).unwrap();
        let runner = fake_runner_template(&tmp);
        let out = tmp.join("out.exe");
        let expectation = CompileOutputExpectation::capture(&out);
        // Another process creates the output after the check.
        std::fs::write(&out, b"CONCURRENT-COMPILE").unwrap();
        let commands = eng::mcr::parse_commands("DELAY : 1\n").unwrap();
        let err = compile_commands_with_expectation(
            &commands,
            &out,
            &runner,
            &eng::CompiledExeSettings::default(),
            true,
            &expectation,
        )
        .unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("already exists"), "unexpected error: {msg}");
        assert_eq!(std::fs::read(&out).unwrap(), b"CONCURRENT-COMPILE");
        let litter: Vec<_> = std::fs::read_dir(&tmp)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains(".tmp."))
            .collect();
        assert!(litter.is_empty(), "tmp litter: {litter:?}");
        std::fs::remove_dir_all(&tmp).ok();
    }

    /// TOCTOU: the user confirmed overwriting one file, then a
    /// different file was swapped in (or the same file changed
    /// in place) before the rename. Neither may be clobbered on
    /// the strength of the earlier confirmation; the unchanged
    /// confirmed file, a since-deleted output, and the `--force`
    /// (`any`) form still compile.
    #[test]
    fn compile_expectation_rejects_swapped_or_changed_output() {
        let tmp = std::env::temp_dir().join(format!(
            "or_compile_expect_swapped_{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&tmp).unwrap();
        let runner = fake_runner_template(&tmp);
        let out = tmp.join("out.exe");
        let commands = eng::mcr::parse_commands("DELAY : 1\n").unwrap();
        let settings = eng::CompiledExeSettings::default();

        // Swapped for a different file after confirmation
        // (different length, so the check holds even if the
        // filesystem reuses the inode).
        std::fs::write(&out, b"CONFIRMED").unwrap();
        let expectation = CompileOutputExpectation::capture(&out);
        std::fs::remove_file(&out).unwrap();
        std::fs::write(&out, b"SWAPPED-IN-FILE").unwrap();
        let err = compile_commands_with_expectation(
            &commands,
            &out,
            &runner,
            &settings,
            true,
            &expectation,
        )
        .unwrap_err();
        assert!(
            format!("{err:#}").contains("changed"),
            "unexpected error: {err:#}"
        );
        assert_eq!(std::fs::read(&out).unwrap(), b"SWAPPED-IN-FILE");

        // Changed in place after confirmation.
        let expectation = CompileOutputExpectation::capture(&out);
        std::fs::write(&out, b"SWAPPED-IN-FILE-EDITED").unwrap();
        let err = compile_commands_with_expectation(
            &commands,
            &out,
            &runner,
            &settings,
            true,
            &expectation,
        )
        .unwrap_err();
        assert!(
            format!("{err:#}").contains("changed"),
            "unexpected error: {err:#}"
        );
        assert_eq!(std::fs::read(&out).unwrap(), b"SWAPPED-IN-FILE-EDITED");

        // Unchanged confirmed file: overwrite proceeds.
        let expectation = CompileOutputExpectation::capture(&out);
        compile_commands_with_expectation(
            &commands,
            &out,
            &runner,
            &settings,
            true,
            &expectation,
        )
        .unwrap();
        assert_ne!(std::fs::read(&out).unwrap(), b"SWAPPED-IN-FILE-EDITED");

        // Deleted after confirmation: nothing left to protect,
        // the compile recreates it.
        std::fs::write(&out, b"CONFIRMED-AGAIN").unwrap();
        let expectation = CompileOutputExpectation::capture(&out);
        std::fs::remove_file(&out).unwrap();
        compile_commands_with_expectation(
            &commands,
            &out,
            &runner,
            &settings,
            true,
            &expectation,
        )
        .unwrap();
        assert!(out.exists());

        // `--force` form: a file appearing after the decision is
        // replaced without asking, as pre-authorized.
        std::fs::remove_file(&out).unwrap();
        std::fs::write(&out, b"APPEARED-UNDER-FORCE").unwrap();
        compile_commands_with_expectation(
            &commands,
            &out,
            &runner,
            &settings,
            true,
            &CompileOutputExpectation::any(),
        )
        .unwrap();
        assert_ne!(std::fs::read(&out).unwrap(), b"APPEARED-UNDER-FORCE");
        std::fs::remove_dir_all(&tmp).ok();
    }

    /// TOCTOU via symlink: the output link pointed at one target
    /// when captured and was retargeted at another existing file
    /// before the rename — the new target must not be clobbered.
    /// Same for a plain output replaced by a hard link to another
    /// file after confirmation.
    #[cfg(unix)]
    #[test]
    fn compile_expectation_rejects_retargeted_link_and_hardlink_swap() {
        let tmp = std::env::temp_dir().join(format!(
            "or_compile_expect_link_{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&tmp).unwrap();
        let runner = fake_runner_template(&tmp);
        let commands = eng::mcr::parse_commands("DELAY : 1\n").unwrap();
        let settings = eng::CompiledExeSettings::default();

        let target_a = tmp.join("a.exe");
        let target_b = tmp.join("b.exe");
        std::fs::write(&target_a, b"TARGET-A").unwrap();
        std::fs::write(&target_b, b"TARGET-B-UNTOUCHED").unwrap();
        let out = tmp.join("out.exe");
        std::os::unix::fs::symlink(&target_a, &out).unwrap();
        let expectation = CompileOutputExpectation::capture(&out);
        std::fs::remove_file(&out).unwrap();
        std::os::unix::fs::symlink(&target_b, &out).unwrap();
        let err = compile_commands_with_expectation(
            &commands,
            &out,
            &runner,
            &settings,
            true,
            &expectation,
        )
        .unwrap_err();
        assert!(
            format!("{err:#}").contains("changed"),
            "unexpected error: {err:#}"
        );
        assert_eq!(std::fs::read(&target_b).unwrap(), b"TARGET-B-UNTOUCHED");
        assert_eq!(std::fs::read(&target_a).unwrap(), b"TARGET-A");

        // Plain output swapped for a hard link to another file.
        std::fs::remove_file(&out).unwrap();
        std::fs::write(&out, b"CONFIRMED").unwrap();
        let expectation = CompileOutputExpectation::capture(&out);
        std::fs::remove_file(&out).unwrap();
        std::fs::hard_link(&target_b, &out).unwrap();
        let err = compile_commands_with_expectation(
            &commands,
            &out,
            &runner,
            &settings,
            true,
            &expectation,
        )
        .unwrap_err();
        let msg = format!("{err:#}");
        assert!(
            msg.contains("changed") || msg.contains("hard-linked"),
            "unexpected error: {msg}"
        );
        assert_eq!(std::fs::read(&target_b).unwrap(), b"TARGET-B-UNTOUCHED");
        std::fs::remove_dir_all(&tmp).ok();
    }

    /// `--force` pre-authorizes replacing whatever file occupies
    /// the output, but not landing the exe somewhere else: the
    /// rename goes to the symlink target resolved when the
    /// compile starts, so a link retargeted after the force
    /// decision (while the prompt-free compile writes the tmp
    /// exe) used to report success for the output path while
    /// the compiled exe landed on the OLD target and the link
    /// now pointed at an untouched different file. The force
    /// snapshot must pin the resolved target and refuse a
    /// retarget, leaving both targets untouched; an unchanged
    /// link still compiles onto its target.
    #[cfg(unix)]
    #[test]
    fn compile_force_expectation_rejects_retargeted_link() {
        let tmp =
            std::env::temp_dir().join(format!("or_compile_force_link_{}", std::process::id()));
        std::fs::create_dir_all(&tmp).unwrap();
        let runner = fake_runner_template(&tmp);
        let commands = eng::mcr::parse_commands("DELAY : 1\n").unwrap();
        let settings = eng::CompiledExeSettings::default();

        let target_a = tmp.join("a.exe");
        let target_b = tmp.join("b.exe");
        std::fs::write(&target_a, b"TARGET-A").unwrap();
        std::fs::write(&target_b, b"TARGET-B-UNTOUCHED").unwrap();
        let out = tmp.join("out.exe");
        std::os::unix::fs::symlink(&target_a, &out).unwrap();
        let expectation = CompileOutputExpectation::any_for(&out);
        std::fs::remove_file(&out).unwrap();
        std::os::unix::fs::symlink(&target_b, &out).unwrap();
        let err = compile_commands_with_expectation(
            &commands,
            &out,
            &runner,
            &settings,
            true,
            &expectation,
        )
        .unwrap_err();
        assert!(
            format!("{err:#}").contains("changed"),
            "unexpected error: {err:#}"
        );
        assert_eq!(std::fs::read(&target_a).unwrap(), b"TARGET-A");
        assert_eq!(std::fs::read(&target_b).unwrap(), b"TARGET-B-UNTOUCHED");

        // Unchanged link under force: compiles onto the target,
        // link itself stays a link.
        let expectation = CompileOutputExpectation::any_for(&out);
        compile_commands_with_expectation(&commands, &out, &runner, &settings, true, &expectation)
            .unwrap();
        assert_ne!(std::fs::read(&target_b).unwrap(), b"TARGET-B-UNTOUCHED");
        assert!(std::fs::symlink_metadata(&out)
            .unwrap()
            .file_type()
            .is_symlink());
        std::fs::remove_dir_all(&tmp).ok();
    }

    /// The pre-rename re-verification must land on the target
    /// resolved when the compile started, for EVERY expectation
    /// form. The captured / `--force` snapshots pin that target
    /// themselves, but the path-less `any()` form (and an
    /// `Unknown` snapshot whose capture-time resolve failed) pin
    /// nothing: a link retargeted during the tmp write used to
    /// re-verify cleanly against the NEW target, whose path the
    /// caller discarded, so the rename clobbered the OLD target
    /// while success was reported for a link now pointing at an
    /// untouched different file. The compile-start comparison
    /// refuses that retarget; the same target (any spelling)
    /// stays allowed.
    #[test]
    fn compile_effective_unchanged_rejects_retarget() {
        let out = Path::new("/tmp/out.exe");
        ensure_compile_effective_unchanged(
            out,
            Path::new("/tmp/a.exe"),
            Path::new("/tmp/sub/../a.exe"),
        )
        .unwrap();
        let err = ensure_compile_effective_unchanged(
            out,
            Path::new("/tmp/a.exe"),
            Path::new("/tmp/b.exe"),
        )
        .unwrap_err();
        assert!(
            err.to_string()
                .contains("changed since the overwrite check"),
            "unexpected error: {err:#}"
        );
    }

    /// Parent-directory link retarget: `-o linkdir/out.exe`
    /// where `linkdir` pointed at one directory when the
    /// overwrite decision was made and at another by the time
    /// the compile ran (or during the tmp write). The final
    /// component is not a link, so resolving only it kept the
    /// `linkdir/out.exe` spelling: the snapshot compared equal
    /// against itself, a missing file in the new directory
    /// read as "deleted since confirmation", and the compile
    /// silently created/replaced the output in the NEW
    /// directory — or, retargeted mid-write, the tmp created
    /// through the old spelling was orphaned in the old
    /// directory because the guard's removal path now resolved
    /// into the new one. The pinned target must be where the
    /// rename actually lands, parent links included, so every
    /// expectation form refuses the retarget and the tmp
    /// beside the landing path is always removable. An
    /// unchanged parent link still compiles onto its target.
    #[cfg(unix)]
    #[test]
    fn compile_parent_link_retarget_refused_no_orphan() {
        let tmp =
            std::env::temp_dir().join(format!("or_compile_parent_link_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        let runner = fake_runner_template(&tmp);
        let commands = eng::mcr::parse_commands("DELAY : 1\n").unwrap();
        let settings = eng::CompiledExeSettings::default();
        let dir_a = tmp.join("dir-a");
        let dir_b = tmp.join("dir-b");
        std::fs::create_dir_all(&dir_a).unwrap();
        std::fs::create_dir_all(&dir_b).unwrap();
        let linkdir = tmp.join("linkdir");
        std::os::unix::fs::symlink(&dir_a, &linkdir).unwrap();
        let out = linkdir.join("out.exe");
        let retarget = |target: &Path| {
            std::fs::remove_file(&linkdir).unwrap();
            std::os::unix::fs::symlink(target, &linkdir).unwrap();
        };
        let assert_no_litter = |dir: &Path| {
            let litter: Vec<_> = std::fs::read_dir(dir)
                .unwrap()
                .filter_map(|e| e.ok())
                .filter(|e| e.file_name().to_string_lossy().contains(".tmp."))
                .collect();
            assert!(litter.is_empty(), "tmp litter in {dir:?}: {litter:?}");
        };
        let compile = |expectation: &CompileOutputExpectation| {
            compile_commands_with_expectation(
                &commands,
                &out,
                &runner,
                &settings,
                true,
                expectation,
            )
        };

        // Captured existing file in dir-a; dir-b has no output,
        // so the retarget must not read as "deleted since
        // confirmation" and create the exe in dir-b.
        std::fs::write(dir_a.join("out.exe"), b"CONFIRMED-A").unwrap();
        let expectation = CompileOutputExpectation::capture(&out);
        retarget(&dir_b);
        let err = compile(&expectation).unwrap_err();
        assert!(
            format!("{err:#}").contains("changed"),
            "unexpected error: {err:#}"
        );
        assert_eq!(
            std::fs::read(dir_a.join("out.exe")).unwrap(),
            b"CONFIRMED-A"
        );
        assert!(!dir_b.join("out.exe").exists());
        assert_no_litter(&dir_a);
        assert_no_litter(&dir_b);

        // Captured missing output: the retarget must not create
        // the exe in the new directory either.
        std::fs::remove_file(dir_a.join("out.exe")).unwrap();
        retarget(&dir_a);
        let expectation = CompileOutputExpectation::capture(&out);
        retarget(&dir_b);
        let err = compile(&expectation).unwrap_err();
        assert!(
            format!("{err:#}").contains("changed"),
            "unexpected error: {err:#}"
        );
        assert!(!dir_a.join("out.exe").exists());
        assert!(!dir_b.join("out.exe").exists());
        assert_no_litter(&dir_a);
        assert_no_litter(&dir_b);

        // `--force` pre-authorizes replacing the file, not
        // landing in a different directory than the one the
        // force decision named.
        std::fs::write(dir_a.join("out.exe"), b"FORCE-A").unwrap();
        retarget(&dir_a);
        let expectation = CompileOutputExpectation::any_for(&out);
        retarget(&dir_b);
        let err = compile(&expectation).unwrap_err();
        assert!(
            format!("{err:#}").contains("changed"),
            "unexpected error: {err:#}"
        );
        assert_eq!(std::fs::read(dir_a.join("out.exe")).unwrap(), b"FORCE-A");
        assert!(!dir_b.join("out.exe").exists());
        assert_no_litter(&dir_a);
        assert_no_litter(&dir_b);

        // Unchanged parent link: compiles onto dir-a's file,
        // the link itself stays a link.
        retarget(&dir_a);
        compile_commands(&commands, &out, &runner, &settings, true).unwrap();
        assert_ne!(std::fs::read(dir_a.join("out.exe")).unwrap(), b"FORCE-A");
        assert!(std::fs::symlink_metadata(&linkdir)
            .unwrap()
            .file_type()
            .is_symlink());
        assert_no_litter(&dir_a);

        // The verified landing path names the real directory,
        // so a tmp created beside it stays removable after a
        // retarget instead of orphaning in the old directory.
        let expectation = CompileOutputExpectation::capture(&out);
        let (effective, _) = expectation.verify(&out).unwrap();
        assert_eq!(
            effective,
            std::fs::canonicalize(&dir_a).unwrap().join("out.exe")
        );
        let (tmp_path, tmp_file) = create_compile_tmp(&effective).unwrap();
        drop(tmp_file);
        retarget(&dir_b);
        drop(CompileTmpGuard::new(tmp_path));
        assert_no_litter(&dir_a);
        assert_no_litter(&dir_b);

        // Path-less `any()` pins nothing itself, but the
        // compile-start landing path it verifies to must
        // differ after a retarget so the pre-rename comparison
        // refuses instead of renaming onto the old directory
        // under a success message for the new one.
        retarget(&dir_a);
        let any = CompileOutputExpectation::any();
        let (start, _) = any.verify(&out).unwrap();
        retarget(&dir_b);
        let (later, _) = any.verify(&out).unwrap();
        assert!(ensure_compile_effective_unchanged(&out, &start, &later).is_err());
        std::fs::remove_dir_all(&tmp).ok();
    }

    /// Parent directory renamed and replaced (not a link): the
    /// output spelling is unchanged, so a spelling-only pin
    /// compares equal against itself — a confirmed existing
    /// file read as "deleted since confirmation" and the exe
    /// silently landed in the replacement directory, while
    /// the confirmed file sat untouched in the renamed one.
    /// Every expectation form must refuse, land nothing in
    /// either directory, and leave no tmp litter; restoring
    /// the original directory compiles normally again.
    #[cfg(unix)]
    #[test]
    fn compile_parent_dir_renamed_replaced_refused_no_orphan() {
        let tmp =
            std::env::temp_dir().join(format!("or_compile_parent_rename_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        let runner = fake_runner_template(&tmp);
        let commands = eng::mcr::parse_commands("DELAY : 1\n").unwrap();
        let settings = eng::CompiledExeSettings::default();
        let assert_no_litter = |dir: &Path| {
            let litter: Vec<_> = std::fs::read_dir(dir)
                .unwrap()
                .filter_map(|e| e.ok())
                .filter(|e| e.file_name().to_string_lossy().contains(".tmp."))
                .collect();
            assert!(litter.is_empty(), "tmp litter in {dir:?}: {litter:?}");
        };
        // One scenario per expectation form, each in its own
        // parent directory: capture, rename the parent away,
        // put a fresh empty directory at the spelling, compile.
        for (name, existing, force) in [
            ("existing", true, false),
            ("missing", false, false),
            ("force", true, true),
        ] {
            let parent = tmp.join(name);
            let moved = tmp.join(format!("{name}-moved"));
            std::fs::create_dir_all(&parent).unwrap();
            let out = parent.join("out.exe");
            if existing {
                std::fs::write(&out, b"CONFIRMED").unwrap();
            }
            let expectation = if force {
                CompileOutputExpectation::any_for(&out)
            } else {
                CompileOutputExpectation::capture(&out)
            };
            std::fs::rename(&parent, &moved).unwrap();
            std::fs::create_dir_all(&parent).unwrap();
            let err = compile_commands_with_expectation(
                &commands,
                &out,
                &runner,
                &settings,
                true,
                &expectation,
            )
            .unwrap_err();
            assert!(
                format!("{err:#}").contains("changed"),
                "{name}: unexpected error: {err:#}"
            );
            assert!(
                !parent.join("out.exe").exists(),
                "{name}: exe landed in the replacement directory"
            );
            if existing {
                assert_eq!(std::fs::read(moved.join("out.exe")).unwrap(), b"CONFIRMED");
            } else {
                assert!(!moved.join("out.exe").exists());
            }
            assert_no_litter(&parent);
            assert_no_litter(&moved);
            // Restoring the original directory at the spelling
            // compiles (and overwrites) normally again.
            std::fs::remove_dir_all(&parent).unwrap();
            std::fs::rename(&moved, &parent).unwrap();
            compile_commands(&commands, &out, &runner, &settings, true).unwrap();
            assert_ne!(std::fs::read(&out).unwrap(), b"CONFIRMED");
            assert_no_litter(&parent);
        }
        std::fs::remove_dir_all(&tmp).ok();
    }

    /// Mid-write parent swap at the landing level (the
    /// compile-level test above swaps before the compile
    /// starts): the tmp is created fd-relative in the
    /// original directory, the parent is then renamed away
    /// and replaced at its spelling. The pre-rename identity
    /// check must refuse and the guard must remove the tmp
    /// inside the renamed directory — removal by spelling
    /// would resolve into the replacement and orphan it. A
    /// swap after that check (the final window) still cannot
    /// land in the replacement: the fd-relative rename lands
    /// in the original directory, the replacement's own file
    /// is untouched, and the post-rename check reports the
    /// change instead of success.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn compile_landing_parent_swap_mid_write_no_orphan() {
        let tmp =
            std::env::temp_dir().join(format!("or_compile_landing_swap_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        let assert_no_litter = |dir: &Path| {
            let litter: Vec<_> = std::fs::read_dir(dir)
                .unwrap()
                .filter_map(|e| e.ok())
                .filter(|e| e.file_name().to_string_lossy().contains(".tmp."))
                .collect();
            assert!(litter.is_empty(), "tmp litter in {dir:?}: {litter:?}");
        };

        // Refusal + cleanup inside the renamed directory.
        let parent = tmp.join("refuse");
        let moved = tmp.join("refuse-moved");
        std::fs::create_dir_all(&parent).unwrap();
        let out = parent.join("out.exe");
        let landing = CompileLanding::open(&out, None, &out).unwrap();
        let (compile_tmp, tmp_file) = landing.create_tmp().unwrap();
        drop(tmp_file);
        let mut guard = CompileTmpGuard::new_empty();
        guard.arm(&compile_tmp, &landing);
        std::fs::rename(&parent, &moved).unwrap();
        std::fs::create_dir_all(&parent).unwrap();
        assert!(landing.ensure_parent_unchanged(&out).is_err());
        drop(guard);
        assert_no_litter(&moved);
        assert_no_litter(&parent);
        assert!(!parent.join("out.exe").exists());
        assert!(!moved.join("out.exe").exists());

        // Final-window swap: rename lands in the original
        // directory only, post-rename check reports it.
        let parent = tmp.join("final");
        let moved = tmp.join("final-moved");
        std::fs::create_dir_all(&parent).unwrap();
        let out = parent.join("out.exe");
        std::fs::write(&out, b"ORIGINAL").unwrap();
        let landing = CompileLanding::open(&out, None, &out).unwrap();
        let (compile_tmp, mut tmp_file) = landing.create_tmp().unwrap();
        use std::io::Write;
        tmp_file.write_all(b"NEW-EXE").unwrap();
        drop(tmp_file);
        landing.ensure_parent_unchanged(&out).unwrap();
        std::fs::rename(&parent, &moved).unwrap();
        std::fs::create_dir_all(&parent).unwrap();
        std::fs::write(parent.join("out.exe"), b"REPLACEMENT").unwrap();
        landing.rename_tmp(&compile_tmp, false).unwrap();
        assert_eq!(std::fs::read(moved.join("out.exe")).unwrap(), b"NEW-EXE");
        assert_eq!(
            std::fs::read(parent.join("out.exe")).unwrap(),
            b"REPLACEMENT"
        );
        assert!(landing.ensure_parent_unchanged_after_rename(&out).is_err());
        assert_no_litter(&moved);
        assert_no_litter(&parent);
        std::fs::remove_dir_all(&tmp).ok();
    }

    /// Spelling-fallback cleanup (parent fd unavailable:
    /// write+execute-only parent, other unix, Windows): the
    /// tmp guard removes by spelling, so a parent renamed
    /// away and replaced mid-write made cleanup resolve into
    /// the replacement — deleting a same-named file there
    /// that the compile never created, while the real tmp
    /// orphaned in the renamed directory. Cleanup must
    /// refuse to act by spelling once the parent identity
    /// no longer matches. Simulated by dropping the landing
    /// fd, which is exactly the fallback state (this VM runs
    /// as root, so chmod cannot force the open to fail).
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn compile_tmp_guard_spelling_fallback_spares_replacement() {
        let tmp = std::env::temp_dir().join(format!(
            "or_compile_guard_fallback_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        let parent = tmp.join("parent");
        let moved = tmp.join("parent-moved");
        std::fs::create_dir_all(&parent).unwrap();
        let out = parent.join("out.exe");
        let mut landing = CompileLanding::open(&out, None, &out).unwrap();
        landing.dir = None; // spelling fallback
        let (compile_tmp, tmp_file) = landing.create_tmp().unwrap();
        drop(tmp_file);
        let tmp_name = compile_tmp.path.file_name().unwrap().to_os_string();
        let mut guard = CompileTmpGuard::new_empty();
        guard.arm(&compile_tmp, &landing);
        std::fs::rename(&parent, &moved).unwrap();
        std::fs::create_dir_all(&parent).unwrap();
        std::fs::write(parent.join(&tmp_name), b"NOT-OURS").unwrap();
        drop(guard);
        assert_eq!(
            std::fs::read(parent.join(&tmp_name)).unwrap(),
            b"NOT-OURS",
            "fallback cleanup deleted a file in the replacement directory"
        );
        std::fs::remove_dir_all(&tmp).ok();
    }

    /// An `O_PATH` parent fd (the write+execute-only parent
    /// fallback on Linux) must anchor the fd-relative tmp
    /// creation and guard cleanup exactly like a read fd:
    /// after a parent swap the tmp is removed inside the
    /// renamed directory, not orphaned there.
    #[cfg(target_os = "linux")]
    #[test]
    fn compile_landing_opath_parent_fd_relative_cleanup() {
        let tmp =
            std::env::temp_dir().join(format!("or_compile_opath_parent_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        let parent = tmp.join("parent");
        let moved = tmp.join("parent-moved");
        std::fs::create_dir_all(&parent).unwrap();
        let out = parent.join("out.exe");
        let mut landing = CompileLanding::open(&out, None, &out).unwrap();
        landing.dir = Some(open_compile_parent_dir_opath(&parent).unwrap());
        let (compile_tmp, tmp_file) = landing.create_tmp().unwrap();
        drop(tmp_file);
        let mut guard = CompileTmpGuard::new_empty();
        guard.arm(&compile_tmp, &landing);
        std::fs::rename(&parent, &moved).unwrap();
        std::fs::create_dir_all(&parent).unwrap();
        drop(guard);
        let litter: Vec<_> = std::fs::read_dir(&moved)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains(".tmp."))
            .collect();
        assert!(litter.is_empty(), "tmp litter in moved dir: {litter:?}");
        std::fs::remove_dir_all(&tmp).ok();
    }

    /// Windows parent identity: a replaced parent directory
    /// must read as a different identity (it pinned nothing
    /// before, so the swap was invisible and the exe landed
    /// in the replacement under success).
    #[cfg(windows)]
    #[test]
    fn compile_parent_identity_windows_distinguishes_replacement() {
        let tmp = std::env::temp_dir().join(format!(
            "or_compile_parent_identity_win_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&tmp);
        let parent = tmp.join("parent");
        let moved = tmp.join("parent-moved");
        std::fs::create_dir_all(&parent).unwrap();
        let out = parent.join("out.exe");
        let before = compile_parent_identity(&out);
        assert!(before.is_some(), "parent identity must pin on Windows");
        std::fs::rename(&parent, &moved).unwrap();
        std::fs::create_dir_all(&parent).unwrap();
        assert_ne!(compile_parent_identity(&out), before);
        std::fs::remove_dir_all(&tmp).ok();
    }

    /// `--force` semantics pin: the force snapshot is taken
    /// when the compile is decided, and it pre-authorizes
    /// replacing whatever file occupies the output by rename
    /// time — a file that appeared after the decision, one
    /// changed/swapped in place, and a since-deleted output
    /// all compile without a fresh prompt. Only landing
    /// somewhere else (a retargeted final or parent link) is
    /// refused, as pinned above; the identity guards
    /// (application binary, hard link, non-regular) still
    /// apply under force.
    #[test]
    fn compile_force_replaces_appeared_or_changed_output() {
        let tmp =
            std::env::temp_dir().join(format!("or_compile_force_replace_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        let runner = fake_runner_template(&tmp);
        let commands = eng::mcr::parse_commands("DELAY : 1\n").unwrap();
        let settings = eng::CompiledExeSettings::default();
        let out = tmp.join("out.exe");
        let compile = |expectation: &CompileOutputExpectation| {
            compile_commands_with_expectation(
                &commands,
                &out,
                &runner,
                &settings,
                true,
                expectation,
            )
        };

        // Absent at the force decision, appeared since: replaced.
        let expectation = CompileOutputExpectation::any_for(&out);
        std::fs::write(&out, b"APPEARED-UNDER-FORCE").unwrap();
        compile(&expectation).unwrap();
        assert_ne!(std::fs::read(&out).unwrap(), b"APPEARED-UNDER-FORCE");

        // Present at the force decision, changed since: replaced.
        let expectation = CompileOutputExpectation::any_for(&out);
        std::fs::write(&out, b"CHANGED-UNDER-FORCE").unwrap();
        compile(&expectation).unwrap();
        assert_ne!(std::fs::read(&out).unwrap(), b"CHANGED-UNDER-FORCE");

        // Deleted since the force decision: recreated.
        let expectation = CompileOutputExpectation::any_for(&out);
        std::fs::remove_file(&out).unwrap();
        compile(&expectation).unwrap();
        assert!(out.exists());
        std::fs::remove_dir_all(&tmp).ok();
    }

    /// Symlinked `-o` semantics at the writer level, beyond the
    /// link-preservation pin above: a dangling link creates its
    /// target (fresh-output mode 0755, no tmp litter in the
    /// target's directory); an existing target keeps its
    /// permission classes through the link (0600 stays private,
    /// world-writable is dropped, never widened); and a failed
    /// compile leaves the target's bytes and mode untouched —
    /// the tmp+rename never writes through the link in place.
    #[cfg(unix)]
    #[test]
    fn compile_symlink_dangling_mode_and_failure_semantics() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = std::env::temp_dir().join(format!(
            "or_compile_symlink_semantics_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        let runner = fake_runner_template(&tmp);
        let commands = eng::mcr::parse_commands("DELAY : 1\n").unwrap();
        let settings = eng::CompiledExeSettings::default();
        let mode_of = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;

        // Dangling link into another directory: target created,
        // link kept, fresh mode, no tmp litter beside the target.
        let elsewhere = tmp.join("elsewhere");
        std::fs::create_dir_all(&elsewhere).unwrap();
        let target = elsewhere.join("created.exe");
        let link = tmp.join("dangling.exe");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        compile_commands(&commands, &link, &runner, &settings, true).unwrap();
        assert!(std::fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink());
        assert!(!std::fs::read(&target).unwrap().is_empty());
        assert_eq!(mode_of(&target), 0o755);
        let litter: Vec<_> = std::fs::read_dir(&elsewhere)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains(".tmp."))
            .collect();
        assert!(litter.is_empty(), "tmp litter: {litter:?}");

        // Existing target mode through the link: private stays
        // private (execute added for the owner only), and a
        // world-writable target never yields a world-writable exe.
        for (before, after) in [(0o600, 0o700), (0o666, 0o775)] {
            std::fs::set_permissions(&target, std::fs::Permissions::from_mode(before)).unwrap();
            compile_commands(&commands, &link, &runner, &settings, true).unwrap();
            assert_eq!(mode_of(&target), after, "mode {before:o} through link");
            assert!(std::fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink());
        }

        // Failed compile (foreign template): target bytes + mode
        // and the link itself are exactly as before.
        let bytes_before = std::fs::read(&target).unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o640)).unwrap();
        let foreign = tmp.join("foreign");
        std::fs::write(&foreign, b"\x7fELF\x02\x01\x01\x00FAKE-ELF").unwrap();
        assert!(compile_commands(&commands, &link, &foreign, &settings, true).is_err());
        assert_eq!(std::fs::read(&target).unwrap(), bytes_before);
        assert_eq!(mode_of(&target), 0o640);
        assert!(std::fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink());
        std::fs::remove_dir_all(&tmp).ok();
    }

    /// Recompiling over an output with a POSIX ACL must not widen
    /// the ACL mask: previous 0640, named user `rwx` masked to
    /// `r--`; the old mode rule chmodded 0750, and since the group
    /// bits are the mask that raised the named user's effective
    /// permissions to `r-x`. Skips cleanly where the filesystem
    /// refuses the ACL xattr (no setfacl needed — the kernel
    /// encoding is written directly).
    #[cfg(target_os = "linux")]
    #[test]
    fn compile_acl_hardlink_mask_not_widened() {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        use std::os::unix::fs::PermissionsExt;
        extern "C" {
            fn setxattr(
                path: *const std::ffi::c_char,
                name: *const std::ffi::c_char,
                value: *const std::ffi::c_void,
                size: usize,
                flags: std::ffi::c_int,
            ) -> std::ffi::c_int;
        }
        let tmp = std::env::temp_dir().join(format!("or_compile_acl_mask_{}", std::process::id()));
        std::fs::create_dir_all(&tmp).unwrap();
        let runner = tmp.join("runner-fake");
        let mut template = b"\x7fELF\x02\x01\x01\x00FAKE-ELF".to_vec();
        template.extend_from_slice(RUNNER_TEMPLATE_MARKER);
        std::fs::write(&runner, &template).unwrap();
        let out = tmp.join("out.exe");
        std::fs::write(&out, "stale").unwrap();
        std::fs::set_permissions(&out, std::fs::Permissions::from_mode(0o640)).unwrap();
        // user_obj rw-, named user 65534 rwx, group_obj r--,
        // mask r--, other --- (kernel system.posix_acl_access
        // encoding: version word + tag/perm/id entries).
        let mut acl = 2u32.to_le_bytes().to_vec();
        for (tag, perm, id) in [
            (1u16, 6u16, u32::MAX),
            (2, 7, 65534),
            (4, 4, u32::MAX),
            (16, 4, u32::MAX),
            (32, 0, u32::MAX),
        ] {
            acl.extend(tag.to_le_bytes());
            acl.extend(perm.to_le_bytes());
            acl.extend(id.to_le_bytes());
        }
        let cout = CString::new(out.as_os_str().as_bytes()).unwrap();
        let cname = CString::new("system.posix_acl_access").unwrap();
        // SAFETY: both C strings and the ACL buffer outlive the call.
        let rc = unsafe {
            setxattr(
                cout.as_ptr(),
                cname.as_ptr(),
                acl.as_ptr() as *const std::ffi::c_void,
                acl.len(),
                0,
            )
        };
        if rc != 0 {
            // Filesystem without POSIX ACL support: nothing to pin
            // here (the pure mode test above still covers the cap).
            std::fs::remove_dir_all(&tmp).ok();
            return;
        }
        assert_eq!(eng::posix_acl_access_mask(&out), Some(0o4));
        let commands = eng::mcr::parse_commands("DELAY : 1\n").unwrap();
        compile_commands(
            &commands,
            &out,
            &runner,
            &eng::CompiledExeSettings::default(),
            true,
        )
        .unwrap();
        assert_eq!(
            eng::posix_acl_access_mask(&out),
            Some(0o4),
            "ACL mask widened on recompile"
        );
        let mode = std::fs::metadata(&out).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o740, "mode {mode:o}, expected 740");
        std::fs::remove_dir_all(&tmp).ok();
    }

    /// Recompiling in a directory with a default ACL over an output
    /// that has no ACL of its own must not let the tmp's inherited
    /// access ACL ride along: the final chmod writes the ACL mask,
    /// so the default ACL's named entries would gain effective
    /// permissions (group execute over a previous 0640) the old
    /// output never granted. Skips cleanly where the filesystem
    /// refuses the default-ACL xattr.
    #[cfg(target_os = "linux")]
    #[test]
    fn compile_acl_default_dir_inherited_acl_not_kept() {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        use std::os::unix::fs::PermissionsExt;
        extern "C" {
            fn setxattr(
                path: *const std::ffi::c_char,
                name: *const std::ffi::c_char,
                value: *const std::ffi::c_void,
                size: usize,
                flags: std::ffi::c_int,
            ) -> std::ffi::c_int;
            fn removexattr(
                path: *const std::ffi::c_char,
                name: *const std::ffi::c_char,
            ) -> std::ffi::c_int;
        }
        let tmp =
            std::env::temp_dir().join(format!("or_compile_acl_default_{}", std::process::id()));
        std::fs::create_dir_all(&tmp).unwrap();
        // Default ACL: user_obj rwx, named user 65534 rwx,
        // group_obj r-x, mask r--, other --- (kernel encoding).
        let mut acl = 2u32.to_le_bytes().to_vec();
        for (tag, perm, id) in [
            (1u16, 7u16, u32::MAX),
            (2, 7, 65534),
            (4, 5, u32::MAX),
            (16, 4, u32::MAX),
            (32, 0, u32::MAX),
        ] {
            acl.extend(tag.to_le_bytes());
            acl.extend(perm.to_le_bytes());
            acl.extend(id.to_le_bytes());
        }
        let ctmp = CString::new(tmp.as_os_str().as_bytes()).unwrap();
        let cdefault = CString::new("system.posix_acl_default").unwrap();
        // SAFETY: both C strings and the ACL buffer outlive the call.
        let rc = unsafe {
            setxattr(
                ctmp.as_ptr(),
                cdefault.as_ptr(),
                acl.as_ptr() as *const std::ffi::c_void,
                acl.len(),
                0,
            )
        };
        if rc != 0 {
            // Filesystem without POSIX ACL support: nothing to pin.
            std::fs::remove_dir_all(&tmp).ok();
            return;
        }
        let runner = tmp.join("runner-fake");
        let mut template = b"\x7fELF\x02\x01\x01\x00FAKE-ELF".to_vec();
        template.extend_from_slice(RUNNER_TEMPLATE_MARKER);
        std::fs::write(&runner, &template).unwrap();
        // Previous output with NO ACL of its own (as if stripped or
        // moved in): creating it inherits the default ACL, so
        // remove that again and pin the plain 0640 mode.
        let out = tmp.join("out.exe");
        std::fs::write(&out, "stale").unwrap();
        let cout = CString::new(out.as_os_str().as_bytes()).unwrap();
        let caccess = CString::new("system.posix_acl_access").unwrap();
        // SAFETY: both C strings outlive the call.
        let rc = unsafe { removexattr(cout.as_ptr(), caccess.as_ptr()) };
        assert_eq!(rc, 0, "could not strip inherited ACL from fixture");
        std::fs::set_permissions(&out, std::fs::Permissions::from_mode(0o640)).unwrap();
        assert_eq!(eng::posix_acl_access_mask(&out), None);
        let commands = eng::mcr::parse_commands("DELAY : 1\n").unwrap();
        compile_commands(
            &commands,
            &out,
            &runner,
            &eng::CompiledExeSettings::default(),
            true,
        )
        .unwrap();
        assert_eq!(
            eng::posix_acl_access_mask(&out),
            None,
            "inherited default ACL kept on recompile (mask widened by chmod)"
        );
        let mode = std::fs::metadata(&out).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o750, "mode {mode:o}, expected 750");
        std::fs::remove_dir_all(&tmp).ok();
    }

    /// A previously compiled exe carries the runner marker, so it
    /// used to pass the template check: the new payload was appended
    /// after the old one and the old macro text (typed secrets
    /// included) stayed embedded in the distributed exe. The
    /// template must be the bare runner.
    #[test]
    fn compile_rejects_already_compiled_template() {
        let tmp = std::env::temp_dir().join(format!("or_compile_tpl2_{}", std::process::id()));
        std::fs::create_dir_all(&tmp).unwrap();
        let mut bare = b"\x7fELF\x02\x01\x01\x00FAKE-ELF".to_vec();
        bare.extend_from_slice(RUNNER_TEMPLATE_MARKER);
        let compiled = append_payload(&bare, b"TYPE TEXT : hunter2\n");
        let runner = tmp.join("already-compiled.exe");
        std::fs::write(&runner, &compiled).unwrap();
        let out = tmp.join("out.exe");
        let commands = eng::mcr::parse_commands("DELAY : 1\n").unwrap();
        let err = compile_commands(
            &commands,
            &out,
            &runner,
            &eng::CompiledExeSettings::default(),
            true,
        )
        .unwrap_err();
        let msg = format!("{err:#}");
        assert!(
            msg.contains("already a compiled macro"),
            "unexpected error {msg}"
        );
        assert!(!out.exists(), "output must not be written");
        assert_eq!(std::fs::read(&runner).unwrap(), compiled);
        std::fs::remove_dir_all(&tmp).ok();
    }

    /// `-o` naming a FIFO/device must fail cleanly instead of the
    /// final rename silently destroying the node (the atomic
    /// writers refuse non-regular destinations for the same reason).
    #[cfg(unix)]
    #[test]
    fn compile_rejects_non_regular_output() {
        use std::os::unix::fs::FileTypeExt;
        let tmp = std::env::temp_dir().join(format!("or_compile_fifo_{}", std::process::id()));
        std::fs::create_dir_all(&tmp).unwrap();
        let runner = tmp.join("runner-fake");
        let mut template = b"\x7fELF\x02\x01\x01\x00FAKE-ELF".to_vec();
        template.extend_from_slice(RUNNER_TEMPLATE_MARKER);
        std::fs::write(&runner, &template).unwrap();
        let out = tmp.join("out.exe");
        let status = std::process::Command::new("mkfifo")
            .arg(&out)
            .status()
            .unwrap();
        assert!(status.success(), "mkfifo failed: {status}");
        let commands = eng::mcr::parse_commands("DELAY : 1\n").unwrap();
        let err = compile_commands(
            &commands,
            &out,
            &runner,
            &eng::CompiledExeSettings::default(),
            true,
        )
        .unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("not a regular file"), "unexpected error {msg}");
        assert!(
            std::fs::metadata(&out).unwrap().file_type().is_fifo(),
            "FIFO node must survive the rejected compile"
        );
        std::fs::remove_dir_all(&tmp).ok();
    }

    /// Abort and pause on the SAME chord (exact, or alias spellings
    /// of one physical key) must be rejected at compile time: the
    /// runner registers abort first and the pause registration then
    /// fails on the already-held chord, so the compiled exe's pause
    /// hotkey would silently never fire. The Settings dialog
    /// forbids assigning the pair; the compile CLI (`--abortkey P`
    /// against the default Ctrl+P pause) and a hand-edited
    /// settings store reached here without that check. Unbound
    /// (0 / negative) and same-key-different-modifier pairs stay
    /// legal.
    #[test]
    fn compile_rejects_abort_pause_same_chord() {
        let tmp =
            std::env::temp_dir().join(format!("or_compile_chord_{}", std::process::id()));
        std::fs::create_dir_all(&tmp).unwrap();
        let runner = fake_runner_template(&tmp);
        let commands = eng::mcr::parse_commands("DELAY : 1\n").unwrap();
        let out = tmp.join("out.exe");
        let settings = |abort: i32, abort_mod: i32, pause: i32, pause_mod: i32| {
            let mut s = eng::CompiledExeSettings::default();
            s.abort_play_key = abort;
            s.abort_play_key_mod = eng::HotkeyModifiers(abort_mod);
            s.pause_play_key = pause;
            s.pause_play_key_mod = eng::HotkeyModifiers(pause_mod);
            s
        };
        // Exact duplicate, alias duplicate (Print 0x2A vs Snapshot
        // 0x2C), and a duplicate visible only after the runner's
        // modifier masking (mod 18 masks to Control=2).
        for (abort, abort_mod, pause, pause_mod) in
            [(0x50, 2, 0x50, 2), (0x2A, 2, 0x2C, 2), (0x50, 18, 0x50, 2)]
        {
            let err = compile_commands(
                &commands,
                &out,
                &runner,
                &settings(abort, abort_mod, pause, pause_mod),
                true,
            )
            .unwrap_err();
            let msg = format!("{err:#}");
            assert!(
                msg.contains("same hotkey"),
                "abort {abort:#x}/{abort_mod} pause {pause:#x}/{pause_mod}: {msg}"
            );
            assert!(!out.exists(), "rejected compile must not write output");
        }
        // Same key with different modifiers, and unbound spellings
        // (0, negative fail-closed) on either side, compile fine.
        // LWin/RWin (91/92) are unbound spellings too: the trailer
        // writer drops them to 0 and registration never arms them,
        // so the same Win code on both sides is not a duplicate
        // chord. (The compile CLI still rejects an explicit
        // `--abortkey 91`; settings/UI values heal to 0 before
        // reaching here — this pins the shared compile gate for
        // direct callers minting the pub fields.)
        for (abort, abort_mod, pause, pause_mod) in [
            (0x50, 2, 0x50, 6),
            (0, 2, 0, 2),
            (-1, 2, -1, 2),
            (0x50, 2, 0, 2),
            (91, 2, 91, 2),
            (92, 2, 92, 2),
            (91, 2, 92, 2),
        ] {
            compile_commands(
                &commands,
                &out,
                &runner,
                &settings(abort, abort_mod, pause, pause_mod),
                true,
            )
            .unwrap();
            std::fs::remove_file(&out).unwrap();
        }
        // The Win codes heal to unbound in the written trailer —
        // never armed as a different chord — while a valid pause
        // chord beside a healed abort is preserved verbatim.
        for (abort, pause, trailer) in [
            (91, 91, "abortkey=0;abortkeymod=2;pausekey=0;pausekeymod=2"),
            (
                92,
                0x50,
                "abortkey=0;abortkeymod=2;pausekey=80;pausekeymod=2",
            ),
        ] {
            compile_commands(
                &commands,
                &out,
                &runner,
                &settings(abort, 2, pause, 2),
                true,
            )
            .unwrap();
            let exe = std::fs::read(&out).unwrap();
            let payload =
                String::from_utf8(extract_embedded_payload(&exe).unwrap().to_vec()).unwrap();
            assert!(
                payload.contains(trailer),
                "abort {abort} pause {pause}: payload {payload:?} lacks {trailer:?}"
            );
            std::fs::remove_file(&out).unwrap();
        }
        std::fs::remove_dir_all(&tmp).ok();
    }
}

#[cfg(test)]
mod stdio_panic_guard {
    /// `println!`/`eprintln!`/`print!`/`eprint!` panic when the write
    /// fails — broken pipe, full disk, closed log pipe under cron.
    /// Every informational line in this crate goes through the lossy
    /// engine `out_line!`/`err_line!` instead; this guard keeps a
    /// future diagnostic from reintroducing the panic (the ui crate
    /// has the same guard). `build.rs` is exempt by construction:
    /// only `src/` is scanned, and cargo directives need `println!`.
    #[test]
    fn no_panicking_stdio_macros_in_app_sources() {
        // Tokens built with concat! so this guard does not flag itself.
        let macros = [
            concat!("print", "ln!("),
            concat!("eprint", "ln!("),
            concat!("print", "!("),
            concat!("eprint", "!("),
        ];
        let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut dirs = vec![src];
        let mut offenders = Vec::new();
        while let Some(dir) = dirs.pop() {
            for entry in std::fs::read_dir(&dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    dirs.push(path);
                    continue;
                }
                if path.extension().is_some_and(|e| e == "rs") {
                    let text = std::fs::read_to_string(&path).unwrap();
                    for (i, line) in text.lines().enumerate() {
                        let trimmed = line.trim_start();
                        if trimmed.starts_with("//") {
                            continue;
                        }
                        for m in macros {
                            let mut from = 0;
                            while let Some(at) = line[from..].find(m) {
                                let at = from + at;
                                // Word boundary: `my_println!(` or a
                                // path-qualified lookalike is not the
                                // std macro.
                                let before_ok = at == 0
                                    || !matches!(
                                        line.as_bytes()[at - 1],
                                        b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'_' | b':'
                                    );
                                if before_ok {
                                    offenders.push(format!("{}:{}", path.display(), i + 1));
                                }
                                from = at + m.len();
                            }
                        }
                    }
                }
            }
        }
        assert!(
            offenders.is_empty(),
            "panicking stdio macros remain (use openrecorder_engine::out_line!/err_line!): {offenders:?}"
        );
    }
}
