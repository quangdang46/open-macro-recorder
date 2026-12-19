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
    process_name_matches, process_name_matches_checked, process_name_matches_checked_warned,
    process_name_matches_warned,
};

/// All process names (without the ".exe" extension), like
/// `Process.GetProcesses().Select(p => p.ProcessName)`.
///
/// RESIDUAL (needs Windows runtime verification): Toolhelp32 can report
/// an EMPTY `szExeFile` for synthesized system processes (System/Idle —
/// PID 0/4 on modern Windows), while .NET `Process.ProcessName`
/// synthesizes names ("System", "Idle") for them. Those entries are
/// dropped here by the `!base.is_empty()` filter, so
/// `WAIT FOR PROCESS "System"`/`IF PROCESS EXISTS "Idle"` may behave
/// differently than the specified. No special-casing was added — unverifiable
/// on macOS; see docs/internal design notes.
pub(crate) fn process_names() -> Vec<String> {
    let mut names = Vec::new();
    // SAFETY: snapshot handle is closed on all paths below.
    unsafe {
        // `Process.GetProcesses()` has no try/catch in
        // `FindProcessByName` — a snapshot failure propagates as a
        // command error, not a silent "no processes".
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0)
            .unwrap_or_else(|e| panic!("CreateToolhelp32Snapshot failed: {e:?}"));
        if snap.is_invalid() {
            panic!("CreateToolhelp32Snapshot returned an invalid handle.");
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
            panic!("Process32FirstW failed: {e:?}");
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
                Err(e) => panic!("Process32NextW failed: {e:?}"),
            }
        }
        let _ = CloseHandle(snap);
    }
    names
}

/// `Host.ProcessExists` — the shared three-stage matcher in
/// `crate::backends::process_match` over the Toolhelp32 process names.
/// `IfProcessExistsCommand.FindProcessByName` strips a trailing `.exe`
/// ONCE up front and uses the stripped name for ALL THREE passes.
/// `PlatformHost::process_exists`.
pub fn process_exists(process_name: &str, treat_as_regex: bool) -> bool {
    process_name_matches(&process_names(), process_name, treat_as_regex)
}

/// Playback variant: an unevaluatable pattern warns through the
/// caller's GUI sink instead of the stderr-only log.
pub fn process_exists_warned(
    process_name: &str,
    treat_as_regex: bool,
    warn: &dyn Fn(&str, String),
) -> bool {
    process_name_matches_warned(&process_names(), process_name, treat_as_regex, Some(warn))
}

/// `PlatformHost::process_exists_checked` — the non-panicking variant
/// for the edit dialog's Test button (`btnTest_Click` catch-all).
/// `process_names()` panics on Toolhelp32 failure (the specified
/// `Process.GetProcesses()` throw propagates); the checked variant must
/// honor the `Option` contract — panic -> `None`, same as the trait
/// default's `catch_unwind`.
pub fn process_exists_checked(process_name: &str, treat_as_regex: bool) -> Option<bool> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        process_name_matches_checked(&process_names(), process_name, treat_as_regex)
    }))
    .ok()
    .flatten()
}

/// Playback variant of [`process_exists_checked`]: same `None`
/// contract, GUI warning sink for an unevaluatable pattern.
pub fn process_exists_checked_warned(
    process_name: &str,
    treat_as_regex: bool,
    warn: &dyn Fn(&str, String),
) -> Option<bool> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        process_name_matches_checked_warned(
            &process_names(),
            process_name,
            treat_as_regex,
            Some(warn),
        )
    }))
    .ok()
    .flatten()
}
