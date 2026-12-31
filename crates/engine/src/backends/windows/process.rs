//! Process enumeration for the Windows backend — implementation of
//! `Host.ProcessExists` (`IfProcessExistsCommand.FindProcessByName`):
//! strip a trailing ".exe", exact `ProcessName` match first, then a scan of
//! all processes with regex or `Ext.Like` wildcard matching.
//!
//! Process names come from a Toolhelp32 snapshot (`PROCESSENTRY32W
//! .szExeFile` minus the ".exe" suffix) — the Windows equivalent of
//! `Process.ProcessName`.

use windows::Win32::Foundation::{CloseHandle, ERROR_NO_MORE_FILES};
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
};

use crate::backends::windows_pure::{
    process_exists_checked_from_enumeration, process_exists_checked_playback_stoppable,
    process_exists_from_enumeration, process_exists_from_enumeration_stoppable,
    process_list_enumeration_failure, PartialEnumerationRearm,
};

/// All process names (without the ".exe" extension), like
/// `Process.GetProcesses().Select(p => p.ProcessName)`, plus the
/// Toolhelp32 stage error when enumeration fails. Names collected
/// before a partway failure are kept alongside the error: a match
/// among them still counts (with a warn-once), and the picker
/// list shows them as possibly incomplete instead of discarding
/// them into a silently empty combo.
///
/// RESIDUAL (needs Windows runtime verification): Toolhelp32 can report
/// an EMPTY `szExeFile` for synthesized system processes (System/Idle —
/// PID 0/4 on modern Windows), while .NET `Process.ProcessName`
/// synthesizes names ("System", "Idle") for them. Those entries are
/// dropped here by the `!base.is_empty()` filter, so
/// `WAIT FOR PROCESS "System"`/`IF PROCESS EXISTS "Idle"` may behave
/// differently than the specified. No special-casing was added — unverifiable
/// on macOS; see docs/internal design notes.
pub(crate) fn process_names_checked() -> (Vec<String>, Option<String>) {
    process_names_checked_stoppable(&|| false)
}

/// Playback form of [`process_names_checked`]: a stop landing
/// during the snapshot walk abandons it at the next entry
/// instead of walking the whole process list first (IF
/// PROCESS EXISTS on a huge process list). The names
/// collected so far travel with no failure; the caller
/// checks the stop flag and reports no verdict for the
/// abandoned walk.
pub(crate) fn process_names_checked_stoppable(
    is_stopped: &dyn Fn() -> bool,
) -> (Vec<String>, Option<String>) {
    let mut names = Vec::new();
    // SAFETY: snapshot handle is closed on all paths below.
    unsafe {
        // `Process.GetProcesses()` has no try/catch in
        // `FindProcessByName` — a snapshot failure propagates as a
        // command error, not a silent "no processes". The checked
        // form returns the names collected plus the stage error so
        // each caller can shape it: lookup paths panic naming the
        // searched process when no collected name matches, warn
        // once when one does, and the picker list warns once
        // instead of panicking on the UI thread.
        let snap = match CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) {
            Ok(snap) => snap,
            Err(e) => {
                return (
                    names,
                    Some(format!("CreateToolhelp32Snapshot failed: {e:?}")),
                )
            }
        };
        if snap.is_invalid() {
            return (
                names,
                Some("CreateToolhelp32Snapshot returned an invalid handle.".to_string()),
            );
        }
        let mut entry = PROCESSENTRY32W {
            dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };
        // `Process.GetProcesses()` throws on ANY enumeration failure
        // (including Process32First) — only ERROR_NO_MORE_FILES ends the
        // scan cleanly. A transient snapshot error must surface,
        // not become a silent partial/empty process list: the
        // names collected so far travel with the stage error.
        if let Err(e) = Process32FirstW(snap, &mut entry) {
            let _ = CloseHandle(snap);
            return (names, Some(format!("Process32FirstW failed: {e:?}")));
        }
        loop {
            if is_stopped() {
                let _ = CloseHandle(snap);
                return (names, None);
            }
            // NUL-terminated UTF-16 decode + `Process.ProcessName`
            // last-extension strip + empty-base drop — pure logic in
            // windows_pure (unit-tested off-Windows).
            if let Some(base) =
                crate::backends::windows_pure::process_name_from_sz_exe_file(&entry.szExeFile)
            {
                names.push(base);
            }
            match Process32NextW(snap, &mut entry) {
                Ok(()) => {}
                Err(e) if e.code() == windows::core::HRESULT::from_win32(ERROR_NO_MORE_FILES.0) => {
                    break
                }
                Err(e) => {
                    let _ = CloseHandle(snap);
                    return (names, Some(format!("Process32NextW failed: {e:?}")));
                }
            }
        }
        let _ = CloseHandle(snap);
    }
    (names, None)
}

/// Warn-once `(key, message)` for a failed picker-list enumeration
/// (see [`process_names_checked`]).
pub(crate) fn process_names_failure_warning(detail: &str) -> (&'static str, String) {
    process_list_enumeration_failure(detail)
}

/// `Host.ProcessExists` — the shared three-stage matcher in
/// `crate::backends::process_match` over the Toolhelp32 process names.
/// `IfProcessExistsCommand.FindProcessByName` strips a trailing `.exe`
/// ONCE up front and uses the stripped name for ALL THREE passes.
/// `PlatformHost::process_exists`. A match collected before a
/// partway enumeration failure still counts, with a deduplicated
/// stderr warning naming the searched process (no GUI sink on
/// this surface); no match plus a failure panics naming it.
pub fn process_exists(process_name: &str, treat_as_regex: bool) -> bool {
    let (names, failure) = process_names_checked();
    process_exists_from_enumeration(names, failure, process_name, treat_as_regex, None, None)
}

/// Playback variant: warnings (unevaluatable pattern, partway
/// enumeration with a match) go through the caller's GUI sink
/// instead of the stderr-only log.
#[cfg_attr(not(test), allow(dead_code))]
pub fn process_exists_warned(
    process_name: &str,
    treat_as_regex: bool,
    warn: &dyn Fn(&str, String),
    rearm: PartialEnumerationRearm<'_>,
) -> bool {
    process_exists_warned_stoppable(process_name, treat_as_regex, warn, rearm, &|| false)
}

/// Stoppable form of [`process_exists_warned`]: a stop
/// landing during the enumeration or the candidate scan
/// abandons the WAIT FOR PROCESS poll with `false` and no
/// verdict, warning or enumeration-failure panic.
pub fn process_exists_warned_stoppable(
    process_name: &str,
    treat_as_regex: bool,
    warn: &dyn Fn(&str, String),
    rearm: PartialEnumerationRearm<'_>,
    is_stopped: &dyn Fn() -> bool,
) -> bool {
    if is_stopped() {
        return false;
    }
    let (names, failure) = process_names_checked_stoppable(is_stopped);
    process_exists_from_enumeration_stoppable(
        names,
        failure,
        process_name,
        treat_as_regex,
        Some(warn),
        rearm,
        is_stopped,
    )
}

/// Headless WAIT FOR PROCESS poll: like
/// [`process_exists_warned_stoppable`] but warnings keep the
/// deduplicated stderr log (no GUI sink headless).
pub fn process_exists_stoppable(
    process_name: &str,
    treat_as_regex: bool,
    is_stopped: &dyn Fn() -> bool,
) -> bool {
    if is_stopped() {
        return false;
    }
    let (names, failure) = process_names_checked_stoppable(is_stopped);
    process_exists_from_enumeration_stoppable(
        names,
        failure,
        process_name,
        treat_as_regex,
        None,
        None,
        is_stopped,
    )
}

/// `PlatformHost::process_exists_checked` — the non-panicking variant
/// for the edit dialog's Test button (`btnTest_Click` catch-all).
/// A Toolhelp32 failure with no collected match honors the
/// `Option` contract as `None` (could-not-determine,
/// distinguishable from not-found `Some(false)`); a match
/// collected before a partway failure is `Some(true)` with a
/// deduplicated stderr warning naming the process. The matcher
/// itself stays behind `catch_unwind` like the trait default.
pub fn process_exists_checked(
    process_name: &str,
    treat_as_regex: bool,
    rearm: PartialEnumerationRearm<'_>,
) -> Option<bool> {
    let (names, failure) = process_names_checked();
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        process_exists_checked_from_enumeration(
            names,
            failure,
            process_name,
            treat_as_regex,
            None,
            rearm,
        )
    }))
    .ok()
    .flatten()
}

/// Playback variant of [`process_exists_checked`]: `None` means an
/// unevaluatable pattern ONLY (the command layer reports it as an
/// invalid regular expression), GUI warning sink for that pattern
/// and for a partway enumeration with a collected match. An
/// enumeration failure with no match must not collapse into that
/// `None` — it panics naming the searched process, so the playback
/// `catch_unwind` reports the real cause instead of blaming the
/// pattern, and never as a silent not-found.
pub fn process_exists_checked_warned(
    process_name: &str,
    treat_as_regex: bool,
    warn: &dyn Fn(&str, String),
    rearm: PartialEnumerationRearm<'_>,
) -> Option<bool> {
    process_exists_checked_warned_stoppable(process_name, treat_as_regex, warn, rearm, &|| false)
}

/// Stoppable form of [`process_exists_checked_warned`]: a
/// stop landing during the snapshot walk or the candidate
/// scan abandons the check with `Some(false)` and no
/// verdict, warning or enumeration-failure panic.
pub fn process_exists_checked_warned_stoppable(
    process_name: &str,
    treat_as_regex: bool,
    warn: &dyn Fn(&str, String),
    rearm: PartialEnumerationRearm<'_>,
    is_stopped: &dyn Fn() -> bool,
) -> Option<bool> {
    if is_stopped() {
        return Some(false);
    }
    let (names, failure) = process_names_checked_stoppable(is_stopped);
    process_exists_checked_playback_stoppable(
        names,
        failure,
        process_name,
        treat_as_regex,
        Some(warn),
        rearm,
        is_stopped,
    )
}

/// Headless playback variant of [`process_exists_checked_warned`]:
/// same `None`-means-pattern-only contract, but warnings keep the
/// deduplicated stderr log (no GUI sink headless). The trait
/// default would delegate to the btnTest checked variant,
/// collapsing an enumeration failure into the invalid-pattern
/// `None` — enumerate through the checked-playback seam instead.
pub fn process_exists_checked_headless(process_name: &str, treat_as_regex: bool) -> Option<bool> {
    process_exists_checked_headless_stoppable(process_name, treat_as_regex, &|| false)
}

/// Stoppable form of [`process_exists_checked_headless`].
pub fn process_exists_checked_headless_stoppable(
    process_name: &str,
    treat_as_regex: bool,
    is_stopped: &dyn Fn() -> bool,
) -> Option<bool> {
    if is_stopped() {
        return Some(false);
    }
    let (names, failure) = process_names_checked_stoppable(is_stopped);
    process_exists_checked_playback_stoppable(
        names,
        failure,
        process_name,
        treat_as_regex,
        None,
        None,
        is_stopped,
    )
}
