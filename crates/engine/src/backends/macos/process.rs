//! Process enumeration for the macOS backend — implementation of
//! `Host.ProcessExists` (`IfProcessExistsCommand.FindProcessByName`).
//!
//! Process names come from `sysctl(KERN_PROC_ALL)`, which returns an array
//! of `struct kinfo_proc` covering EVERY process regardless of owner —
//! the macOS equivalent of `Process.ProcessName` (`ps -o comm`). The
//! `libproc`/`proc_pidinfo` alternative was rejected: `PROC_PIDTBSDINFO`
//! fails for processes owned by other users (launchd, WindowServer,
//! kernel_task…), which `IF PROCESS EXISTS` legitimately checks.
//!
//! `libc` does not ship the macOS `kinfo_proc`/`extern_proc` layouts, so
//! the fields we read are mirrored below with `repr(C)` and pinned by
//! compile-time size/offset assertions against the XNU headers
//! (`bsd/sys/proc.h`: `sizeof(extern_proc)=296`, `p_comm` at 243,
//! `sizeof(kinfo_proc)=648`). The `.exe`-strip/match algorithm itself is
//! shared with Windows via `crate::backends::process_match`.

use std::mem::{offset_of, size_of};

use crate::backends::macos_pure::{
    process_exists_checked_from_enumeration, process_exists_checked_playback_stoppable,
    process_exists_from_enumeration, process_exists_from_enumeration_stoppable,
    PartialEnumerationRearm,
};
#[cfg(test)]
use crate::backends::process_match::process_name_matches;
use crate::backends::process_match::restore_truncated_process_name;

/// Mirror of XNU `struct extern_proc` (bsd/sys/proc.h) — only the
/// layout matters; we never dereference the pointer fields. Field order
/// and types reproduce the LP64 layout exactly; the const asserts below
/// fail the build if a header revision ever shifts them.
#[repr(C)]
struct ExternProc {
    p_un: [u64; 2], // union { p_forw/p_back | p_starttime } — 16 bytes
    p_vmspace: *mut libc::c_void,
    p_sigacts: *mut libc::c_void,
    p_flag: libc::c_int,
    p_stat: libc::c_char,
    p_pid: libc::pid_t,
    p_oppid: libc::pid_t,
    p_dupfd: libc::c_int,
    user_stack: *mut libc::c_void, // caddr_t
    exit_thread: *mut libc::c_void,
    p_debugger: libc::c_int,
    sigwait: u32, // boolean_t
    p_estcpu: u32,
    p_cpticks: libc::c_int,
    p_pctcpu: u32, // fixpt_t
    p_wchan: *mut libc::c_void,
    p_wmesg: *mut libc::c_char,
    p_swtime: u32,
    p_slptime: u32,
    p_realtimer: libc::itimerval,
    p_rtime: libc::timeval,
    p_uticks: u64, // u_quad_t
    p_sticks: u64,
    p_iticks: u64,
    p_traceflag: libc::c_int,
    p_tracep: *mut libc::c_void, // struct vnode *
    p_siglist: libc::c_int,
    p_textvp: *mut libc::c_void, // struct vnode *
    p_holdcnt: libc::c_int,
    p_sigmask: u32, // sigset_t = __uint32_t
    p_sigignore: u32,
    p_sigcatch: u32,
    p_priority: u8,
    p_usrpri: u8,
    p_nice: i8, // char
    /// `char p_comm[MAXCOMLEN + 1]` — NUL-terminated, kernel-truncated to
    /// MAXCOMLEN (16) chars + NUL.
    p_comm: [libc::c_char; 17],
    p_pgrp: *mut libc::c_void,
    p_addr: *mut libc::c_void,
    p_xstat: u16,
    p_acflag: u16,
    p_ru: *mut libc::c_void, // struct rusage *
}

/// Mirror of XNU `struct kinfo_proc` = `{ extern_proc kp_proc; eproc
/// kp_eproc; }`. `struct eproc` is 352 bytes on LP64; we never read it,
/// so it stays an opaque tail.
#[repr(C)]
struct KinfoProc {
    kp_proc: ExternProc,
    kp_eproc: [u8; 352],
}

// XNU ABI pins (verified against <sys/proc.h> on macOS 15 SDK).
const _: () = assert!(size_of::<ExternProc>() == 296);
const _: () = assert!(offset_of!(ExternProc, p_comm) == 243);
const _: () = assert!(offset_of!(ExternProc, p_pid) == 40);
const _: () = assert!(offset_of!(ExternProc, p_stat) == 36);
const _: () = assert!(size_of::<KinfoProc>() == 648);

const P_COMM_OFFSET: usize = offset_of!(ExternProc, p_comm);
const P_PID_OFFSET: usize = offset_of!(ExternProc, p_pid);
const P_STAT_OFFSET: usize = offset_of!(ExternProc, p_stat);
const KINFO_PROC_SIZE: usize = size_of::<KinfoProc>();
/// `MAXCOMLEN + 1` — `p_comm` field width.
const P_COMM_LEN: usize = size_of::<[libc::c_char; 17]>();

/// All process comm names, like
/// `Process.GetProcesses().Select(p => p.ProcessName)`, plus the
/// sysctl stage error when enumeration fails. Names from the
/// records copied before a partway failure are kept alongside
/// the error: a match among them still counts (with a
/// warn-once), and the picker list shows them as possibly
/// incomplete instead of discarding them into a silently empty
/// combo.
pub(crate) fn process_names_checked() -> (Vec<String>, Option<String>) {
    process_names_checked_stoppable(&|| false)
}

/// Playback form of [`process_names_checked`]: a stop landing
/// during the fetch/record walk abandons it instead of
/// walking the whole process list first (IF PROCESS EXISTS
/// on a huge process list). The names collected so far
/// travel with no failure; the caller checks the stop flag
/// and reports no verdict for the abandoned walk. The sysctl
/// fetch itself is one bulk kernel copy and cannot be
/// interrupted mid-call; the retry loop and the per-record
/// walk poll between steps.
pub(crate) fn process_names_checked_stoppable(
    is_stopped: &dyn Fn() -> bool,
) -> (Vec<String>, Option<String>) {
    // sysctl MIB: CTL_KERN / KERN_PROC / KERN_PROC_ALL / 0 (all pids).
    let mut mib = [libc::CTL_KERN, libc::KERN_PROC, libc::KERN_PROC_ALL, 0];

    // The process table can grow between the size query and the
    // fetch: sysctl then copies as much as fits and fails with
    // ENOMEM (`oldlenp` reports the amount copied), so a retry
    // with a fresh size query and growing slack is cheap
    // insurance (bounded at 3). The records an ENOMEM fetch did
    // copy are kept: if every retry still fails partway, they
    // travel with the stage error instead of being discarded.
    let mut partial: Option<(Vec<u8>, usize)> = None;
    let mut failure = "sysctl KERN_PROC_ALL fetch failed after retries".to_string();
    for attempt_no in 0..3 {
        if is_stopped() {
            return (Vec::new(), None);
        }
        // First call with oldp=NULL reports the required buffer size.
        let mut qsize = 0 as libc::size_t;
        // SAFETY: mib is a valid 4-element CTL array; NULL oldp is the
        // documented size query. No pointers are formed from `qsize`.
        let rc = unsafe {
            libc::sysctl(
                mib.as_mut_ptr(),
                mib.len() as libc::c_uint,
                std::ptr::null_mut(),
                &mut qsize,
                std::ptr::null_mut(),
                0,
            )
        };
        // `Process.GetProcesses()` throws on sysctl failure — the
        // command-error path, not a silent "no processes". The
        // checked form returns the names collected plus the
        // stage error so each caller can shape it: lookup paths
        // panic naming the searched process when no collected
        // name matches, warn once when one does, and the picker
        // list warns once instead of panicking on the UI thread.
        if rc != 0 || qsize == 0 {
            failure = format!("sysctl KERN_PROC_ALL size query failed (rc={rc})");
            break;
        }
        // Slack for spawns between the query and the fetch,
        // growing per retry so a spawn storm still converges on
        // a clean enumeration instead of a partway one.
        let slack_records = [1usize, 16, 256][attempt_no];
        let mut attempt = vec![0u8; qsize + slack_records * KINFO_PROC_SIZE];
        // sysctl treats `oldlenp`'s incoming value as buffer CAPACITY,
        // not the required size — passing the stale query `qsize` would
        // cap the write at `qsize` bytes and truncate the tail record
        // the slack exists for.
        let mut written = attempt.len() as libc::size_t;
        // SAFETY: `attempt` is writable for `attempt.len()` bytes;
        // sysctl writes at most `written` bytes and updates it to what
        // it wrote (on ENOMEM, the amount that fit).
        let rc = unsafe {
            libc::sysctl(
                mib.as_mut_ptr(),
                mib.len() as libc::c_uint,
                attempt.as_mut_ptr().cast::<libc::c_void>(),
                &mut written,
                std::ptr::null_mut(),
                0,
            )
        };
        if rc == 0 {
            return (names_from_records(&attempt, written, is_stopped), None);
        }
        // Capture errno before anything can clobber it. Only an
        // ENOMEM fetch guarantees the buffer holds the records
        // that fit; any other failure leaves its contents
        // unspecified, so those bytes are discarded.
        let errno = std::io::Error::last_os_error().raw_os_error();
        if errno == Some(libc::ENOMEM) && written > 0 {
            partial = Some((attempt, written));
            failure =
                "sysctl KERN_PROC_ALL fetch failed after retries (the process table kept growing)"
                    .to_string();
        } else {
            failure = format!(
                "sysctl KERN_PROC_ALL fetch failed after retries (rc={rc}, errno={})",
                errno.map_or_else(|| "unknown".to_string(), |e| e.to_string())
            );
        }
    }
    let names = partial.map_or_else(Vec::new, |(buf, size)| {
        names_from_records(&buf, size, is_stopped)
    });
    (names, Some(failure))
}

/// Process names from the whole `kinfo_proc` records in
/// `buf[..size]`; a partial tail record (an ENOMEM fetch cut
/// mid-record) is dropped by `as_chunks` below.
fn names_from_records(buf: &[u8], size: usize, is_stopped: &dyn Fn() -> bool) -> Vec<String> {
    let mut names = Vec::new();
    for record in buf[..size.min(buf.len())].as_chunks::<KINFO_PROC_SIZE>().0 {
        if is_stopped() {
            return names;
        }
        // A zombie (`p_stat == SZOMB`) has exited — only its exit
        // status lingers until the parent reaps it, but the record
        // (and its `p_comm`) stays listed, so without this check
        // `WAIT FOR PROCESS ... disappear` hangs until the parent
        // wait()s (never, for a long-running parent that doesn't
        // reap), like the Linux `/proc` scan already guards.
        if crate::backends::macos_pure::macos_process_state_is_dead(record[P_STAT_OFFSET] as i8) {
            continue;
        }
        // Read `p_comm` by byte offset (the buffer is a Vec<u8> — only
        // guaranteed 1-byte aligned, so no typed reference is formed).
        // Every remaining record is a live process, pid 0
        // (`kernel_task`) included — same coverage as
        // `Process.GetProcesses`.
        let name = comm_name(&record[P_COMM_OFFSET..P_COMM_OFFSET + P_COMM_LEN]);
        if !name.is_empty() {
            // `p_comm` truncates at MAXCOMLEN (16) chars: a
            // longer-named process would only match its prefix.
            // Restore the full exe basename when it proves the
            // truncation (same rule as the Linux scan); processes
            // owned by other users refuse `proc_pidpath` and keep
            // the truncated name.
            let name = if name.len() == libc::MAXCOMLEN {
                let pid = i32::from_ne_bytes(
                    record[P_PID_OFFSET..P_PID_OFFSET + 4]
                        .try_into()
                        .unwrap_or([0; 4]),
                );
                let exe = exe_basename(pid);
                restore_truncated_process_name(&name, exe.as_deref(), libc::MAXCOMLEN)
            } else {
                name
            };
            names.push(name);
        }
    }
    names
}

/// Warn-once `(key, message)` for a failed picker-list enumeration
/// (see [`process_names_checked`]).
pub(crate) fn process_names_failure_warning(detail: &str) -> (&'static str, String) {
    crate::backends::macos_pure::process_list_enumeration_failure(detail)
}

/// All process comm names, panicking with the enumeration-failure
/// text when sysctl fails. Test/support surface; production
/// callers use [`process_names_checked`] or the lookup form so the
/// failure is shaped for their surface.
#[cfg(test)]
pub(crate) fn process_names() -> Vec<String> {
    match process_names_checked() {
        (names, None) => names,
        (_, Some(detail)) => panic!(
            "{}",
            crate::backends::macos_pure::process_enumeration_failure(None, &detail)
        ),
    }
}

/// Decode the fixed-width `p_comm` field: bytes up to the first NUL.
/// Returns an empty string for an all-zero field.
fn comm_name(field: &[u8]) -> String {
    let end = field.iter().position(|&b| b == 0).unwrap_or(field.len());
    // Process names are ASCII in practice; lossy keeps hostile bytes
    // from ever panicking (never-crash rule).
    String::from_utf8_lossy(&field[..end]).into_owned()
}

/// Executable basename for `pid` via libproc `proc_pidpath`, or
/// `None` when the kernel refuses (other user's process, pid 0,
/// exited mid-scan) — the caller keeps the truncated `p_comm` then.
fn exe_basename(pid: libc::pid_t) -> Option<String> {
    if pid <= 0 {
        return None;
    }
    let mut buf = vec![0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
    // SAFETY: buf is writable for its full length; proc_pidpath
    // writes at most `buffersize` bytes, NUL-terminated.
    let rc = unsafe {
        libc::proc_pidpath(
            pid,
            buf.as_mut_ptr().cast::<libc::c_void>(),
            buf.len() as u32,
        )
    };
    if rc <= 0 {
        return None;
    }
    let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    let path = String::from_utf8_lossy(&buf[..end]).into_owned();
    let base = path.rsplit('/').next().unwrap_or("");
    (!base.is_empty()).then(|| base.to_string())
}

/// `PlatformHost::process_exists` — shared three-stage matcher over the
/// sysctl process names. `IfProcessExistsCommand.FindProcessByName`
/// strips a trailing `.exe` ONCE up front and uses the stripped name for
/// ALL THREE passes. A match collected before a partway
/// enumeration failure still counts, with a deduplicated stderr
/// warning naming the searched process (no GUI sink on this
/// surface); no match plus a failure panics naming it.
pub fn process_exists(process_name: &str, treat_as_regex: bool) -> bool {
    let (names, failure) = process_names_checked();
    process_exists_from_enumeration(names, failure, process_name, treat_as_regex, None, None)
}

/// Playback variant: warnings (unevaluatable pattern, partway
/// enumeration with a match) go through the caller's GUI sink
/// instead of the stderr-only log, and a clean enumeration
/// re-arms the partway warning in the host gate.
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
/// A sysctl failure with no collected match honors the `Option`
/// contract as `None` (could-not-determine, distinguishable from
/// not-found `Some(false)`); a match collected before a partway
/// failure is `Some(true)` with a deduplicated stderr warning
/// naming the process. The matcher itself stays behind
/// `catch_unwind` like the trait default, and a clean
/// enumeration re-arms the partway warning.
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
/// stop landing during the enumeration or the candidate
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
/// deduplicated stderr log (no GUI sink headless), re-armed by a
/// clean enumeration. The trait default would delegate to the
/// btnTest checked variant, collapsing an enumeration failure
/// into the invalid-pattern `None` — enumerate through the
/// checked-playback seam instead.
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

#[cfg(test)]
mod tests {
    use super::*;

    /// `comm_name` reads the fixed-width field up to its NUL terminator.
    #[test]
    fn comm_name_stops_at_nul() {
        let mut field = [0u8; 17];
        field[..6].copy_from_slice(b"Safari");
        assert_eq!(comm_name(&field), "Safari");
    }

    #[test]
    fn comm_name_handles_unterminated_field() {
        let field = *b"0123456789abcdef0"; // 17 bytes, no NUL
        assert_eq!(comm_name(&field), "0123456789abcdef0");
    }

    #[test]
    fn comm_name_empty_field_is_empty() {
        assert_eq!(comm_name(&[0u8; 17]), "");
    }

    /// The checked playback variant's `None` is the invalid-pattern
    /// signal only: a valid pattern that matches nothing is
    /// `Some(false)`, and the btnTest variant agrees. (An
    /// enumeration failure panics naming the searched process
    /// instead of returning `None` — see
    /// the pure seams in `macos_pure`; sysctl cannot be made to
    /// fail from a test, so that leg is pinned there.)
    #[test]
    fn checked_variants_distinguish_invalid_pattern_from_not_found() {
        let warn = |_: &str, _: String| {};
        assert_eq!(process_exists_checked_warned("([", true, &warn, None), None);
        assert_eq!(process_exists_checked("([", true, None), None);
        assert_eq!(process_exists_checked_headless("([", true), None);
        assert_eq!(
            process_exists_checked_warned("definitely-not-a-real-process-xyzzy", true, &warn, None),
            Some(false)
        );
        assert_eq!(
            process_exists_checked("definitely-not-a-real-process-xyzzy", false, None),
            Some(false)
        );
    }

    /// `process_names` returns kernel comm names for ALL processes —
    /// pid 1 (`launchd`) is owned by root and only visible via sysctl,
    /// not `proc_pidinfo`, so its presence proves full coverage.
    #[test]
    fn live_process_names_are_enumerated() {
        let names = process_names();
        assert!(names.iter().any(|n| n == "launchd"));
        // A name that cannot exist never matches.
        assert!(!process_name_matches(
            &names,
            "definitely-not-a-real-process-xyzzy",
            false
        ));
        // And the shared matcher finds a real one case-insensitively.
        assert!(process_name_matches(&names, "LAUNCHD", false));
    }
}
