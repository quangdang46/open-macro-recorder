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

use crate::backends::process_match::{
    process_name_matches, process_name_matches_checked, process_name_matches_warned,
};
use crate::backends::windows_pure::{
    process_enumeration_failure, process_exists_checked_playback, process_list_enumeration_failure,
};

/// All process names (without the ".exe" extension), like
/// `Process.GetProcesses().Select(p => p.ProcessName)`, or the
/// Toolhelp32 stage error when enumeration fails.
///
/// RESIDUAL (needs Windows runtime verification): Toolhelp32 can report
/// an EMPTY `szExeFile` for synthesized system processes (System/Idle —
/// PID 0/4 on modern Windows), while .NET `Process.ProcessName`
/// synthesizes names ("System", "Idle") for them. Those entries are
/// dropped here by the `!base.is_empty()` filter, so
/// `WAIT FOR PROCESS "System"`/`IF PROCESS EXISTS "Idle"` may behave
/// differently than the specified. No special-casing was added — unverifiable
/// on macOS; see docs/internal design notes.
pub(crate) fn process_names_checked() -> Result<Vec<String>, String> {
    let mut names = Vec::new();
    // SAFETY: snapshot handle is closed on all paths below.
    unsafe {
        // `Process.GetProcesses()` has no try/catch in
        // `FindProcessByName` — a snapshot failure propagates as a
        // command error, not a silent "no processes". The checked
        // form returns the stage error so each caller can shape it:
        // the lookup paths panic naming the searched process, the
        // picker list warns once instead of panicking on the UI
        // thread.
        let snap = match CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) {
            Ok(snap) => snap,
            Err(e) => return Err(format!("CreateToolhelp32Snapshot failed: {e:?}")),
        };
        if snap.is_invalid() {
            return Err("CreateToolhelp32Snapshot returned an invalid handle.".to_string());
        }
        let mut entry = PROCESSENTRY32W {
            dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };
        // `Process.GetProcesses()` throws on ANY enumeration failure
        // (including Process32First) — only ERROR_NO_MORE_FILES ends the
        // scan cleanly. A transient snapshot error must surface as a
        // command error, not a silent partial/empty process list.
        if let Err(e) = Process32FirstW(snap, &mut entry) {
            let _ = CloseHandle(snap);
            return Err(format!("Process32FirstW failed: {e:?}"));
        }
        loop {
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
                    return Err(format!("Process32NextW failed: {e:?}"));
                }
            }
        }
        let _ = CloseHandle(snap);
    }
    Ok(names)
}

/// Process names for a lookup of `searched`: an enumeration failure
/// panics naming the searched process (the specified
/// `Process.GetProcesses()` throw, surfaced as a command error by
/// the playback `catch_unwind`) instead of the bare Toolhelp32
/// stage error, and never as a silent "process not found".
fn process_names_for_lookup(searched: &str) -> Vec<String> {
    match process_names_checked() {
        Ok(names) => names,
        Err(detail) => panic!("{}", process_enumeration_failure(Some(searched), &detail)),
    }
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
/// `PlatformHost::process_exists`.
pub fn process_exists(process_name: &str, treat_as_regex: bool) -> bool {
    process_name_matches(
        &process_names_for_lookup(process_name),
        process_name,
        treat_as_regex,
    )
}

/// Playback variant: an unevaluatable pattern warns through the
/// caller's GUI sink instead of the stderr-only log.
pub fn process_exists_warned(
    process_name: &str,
    treat_as_regex: bool,
    warn: &dyn Fn(&str, String),
) -> bool {
    process_name_matches_warned(
        &process_names_for_lookup(process_name),
        process_name,
        treat_as_regex,
        Some(warn),
    )
}

/// `PlatformHost::process_exists_checked` — the non-panicking variant
/// for the edit dialog's Test button (`btnTest_Click` catch-all).
/// A Toolhelp32 failure honors the `Option` contract as `None`
/// (could-not-determine, distinguishable from not-found `Some(false)`);
/// the matcher itself stays behind `catch_unwind` like the trait
/// default.
pub fn process_exists_checked(process_name: &str, treat_as_regex: bool) -> Option<bool> {
    let names = process_names_checked().ok()?;
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        process_name_matches_checked(&names, process_name, treat_as_regex)
    }))
    .ok()
    .flatten()
}

/// Playback variant of [`process_exists_checked`]: `None` means an
/// unevaluatable pattern ONLY (the command layer reports it as an
/// invalid regular expression), GUI warning sink for that pattern.
/// An enumeration failure must not collapse into that `None` — it
/// panics naming the searched process, so the playback
/// `catch_unwind` reports the real cause instead of blaming the
/// pattern, and never as a silent not-found.
pub fn process_exists_checked_warned(
    process_name: &str,
    treat_as_regex: bool,
    warn: &dyn Fn(&str, String),
) -> Option<bool> {
    process_exists_checked_playback(
        process_names_checked(),
        process_name,
        treat_as_regex,
        Some(warn),
    )
}

/// Headless playback variant of [`process_exists_checked_warned`]:
/// same `None`-means-pattern-only contract, but the pattern warning
/// keeps the deduplicated stderr log (no GUI sink headless). The
/// trait default would delegate to the btnTest checked variant,
/// collapsing an enumeration failure into the invalid-pattern
/// `None` — enumerate through the checked-playback seam instead.
pub fn process_exists_checked_headless(process_name: &str, treat_as_regex: bool) -> Option<bool> {
    process_exists_checked_playback(process_names_checked(), process_name, treat_as_regex, None)
}
