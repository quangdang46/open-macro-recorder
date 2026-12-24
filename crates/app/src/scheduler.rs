//! Scheduled macros — implementation of the reference design the specification
//! (the cross-platform successor of the specified behaviour the desktop UI `ScheduleForm`,
//! which used TaskService COM and has no direct Rust equivalent).
//!
//! A [`ScheduledMacro`] entry records the `.mcr` file, a frequency
//! (`Daily`/`Weekly`/`Monthly`/`OneTime`/`Hourly`), the picked first-run
//! date/time and the Every-interval nudges. Entries persist as a JSON list
//! at `<config>/OpenMacroRecorder/scheduled.json` — the same layout the
//! `ApplicationData/OpenMacroRecorder` store uses (see
//! [`eng::settings_store::config_dir`]).
//!
//! [`ScheduledMacros::apply`] registers the OS-level task:
//!
//! - **macOS**: a launchd agent plist under `~/Library/LaunchAgents/`
//!   (`StartCalendarInterval` for Daily/Weekly/Monthly/OneTime and
//!   for Hourly intervals that divide the day — anchored at the
//!   picked time like cron/schtasks — `StartInterval` seconds for
//!   other Hourly intervals), then `launchctl unload; load`
//!   — but ONLY when the on-disk plist actually changed: an identical
//!   registration is left untouched so `unload;load` cannot restart the
//!   `StartInterval` clock on every app start / scheduled firing
//!   (W3-M8/F4). "Identical" is semantic, not byte-wise
//!   ([`launchd_plist_drift`]): a plist rewritten by `plutil` or edited
//!   by hand — key order, indentation, entity/CDATA spellings, extra
//!   user keys such as `WorkingDirectory`/`RunAtLoad` — is left exactly
//!   as it stands while the fields this app owns still match, and a
//!   user-added `Disabled` is never healed back on. Only a proven
//!   difference in an app-owned field rewrites the plist, preserving
//!   the user's extra top-level keys. [`ScheduledMacros::apply_all`]
//!   additionally skips entries whose plist is absent, so a
//!   user-deleted LaunchAgent is
//!   not resurrected every launch — matching the reference behaviour,
//!   which never re-registers at startup (Task Scheduler owns
//!   persistence). Recurring specs have no start-date field, so the
//!   plist gates through `/bin/sh` on the picked first-run stamp
//!   ([`recurring_start_boundary`]) instead of firing at the next
//!   matching slot before the picked start. OneTime entries whose picked start has passed are
//!   never re-armed — re-arming a fired "once" task is the
//!   w10-registry-equiv re-fire bug — and once the effective
//!   boundary is more than a day past, `apply_all` heals the dead
//!   registration away (plist/block/task removed without running,
//!   logged, tombstoned in the applied-spec marker) instead of
//!   leaving it installed forever. That heal is not startup-only:
//!   a removal the OS would not confirm, and a OneTime that only
//!   expires while a long-lived GUI/launcher process stays open,
//!   are retried in-process by a bounded background sweep
//!   ([`ScheduledMacros::start_onetime_heal_retry`]) instead of
//!   waiting for the next launch.
//! - **Windows**: `schtasks /create /tn "<file> - Macro" /tr ... /f
//!   /rl HIGHEST /it` — the cross-platform design argument strings (lowercase `/sc`,
//!   `/sd yyyy/MM/dd`) plus `/rl HIGHEST` and `/it`, matching the
//!   specified the desktop UI `RunLevel.Highest` + `LogonType.InteractiveToken`
//!   (cross-platform design itself drops both; we follow the specified behaviour reference).
//!   `schtasks` has no description flag, so the specified
//!   `RegistrationInfo.Description` ("Launch macro - <file>") is
//!   applied afterwards with a best-effort `powershell
//!   Set-ScheduledTask` call ([`powershell_set_description_args`]).
//!   Two deviations from the cross-platform design `WriteSchtasks` shell-out, both toward
//!   the specified `RegisterTaskDefinition` semantics (b2q):
//!   `apply_all` skips entries whose recorded spec fingerprint
//!   (`scheduled.applied.json` sidecar) is unchanged — no per-launch
//!   `/create /f`, so deleted tasks stay deleted and repetition
//!   anchors survive restarts — except that a present task provably
//!   differing from the entry (`schtasks /query /xml` drift probe,
//!   e.g. a same-slot race loser left installed while store+marker
//!   settled on the winner) re-registers; absent/unreadable trusts
//!   the marker. And a nonzero schtasks exit, or an
//!   exit status the runner cannot determine, surfaces as
//!   [`ApplyOutcome::Failed`] instead of an unconditional `Applied`:
//!   no applied-marker is recorded, so the next `apply_all` retries
//!   instead of deduping a task that may never have registered
//!   (APP-3 unknown-status masking).
//! - **Linux**: a marker-delimited block in the user's crontab
//!   (`# openrecorder-begin/end: <task>`), installed by reading the
//!   current crontab into a temp file, filtering it with `awk`, and
//!   installing the result with `crontab -` — the cron analogue of
//!   the launchd plist / schtasks task. The read/filter/install
//!   steps are checked individually, never piped: a pipeline's exit
//!   status is its last command's, so a failed `crontab -l` (spool
//!   unreadable) or `awk` would otherwise install only the new
//!   block (or nothing, on remove) over every unrelated user job
//!   and still report success. Only a `crontab -l` failure that
//!   says there is no crontab yet is treated as empty; any other
//!   failure aborts before `crontab -` runs. Daily/Weekly/
//!   Monthly/OneTime map to one cron line; Hourly maps to an anchored
//!   daily line-set when the interval divides the 24-hour day (the
//!   only cadence a daily cron pattern can reproduce exactly —
//!   `*/7` would bunch at the hour boundary and `MM */5` at
//!   midnight). Intervals cron cannot express exactly (e.g. every
//!   7 or 70 minutes, every 5 hours) report
//!   [`ApplyOutcome::Failed`] rather than silently running at
//!   the wrong cadence. Recurring lines carry a start-date guard
//!   (cron fields have no start date, so a future-picked first run
//!   would otherwise fire at the next matching slot). OneTime lines carry a full-date guard
//!   (cron has no year field, so an unguarded 2099 pick would fire
//!   next year) and self-delete after firing (the same checked
//!   read/filter/install shape, with an end-anchored
//!   `grep -vE ': <marker>$'` filter — not the block filter, so the
//!   embedded marker text cannot cut the range short), since a
//!   date-specific cron line would otherwise re-fire every year.
//!   Every crontab read/filter/install — upsert, remove, and the
//!   OneTime self-deletion running under cron — first takes a
//!   shared advisory `flock` (see [`CRON_LOCK_SETUP`]), so two of
//!   this app's processes (GUI, launcher heal, a firing OneTime)
//!   cannot lose each other's update; a manual `crontab -e` does
//!   not take that lock and can still race. Like the Windows
//!   backend, `apply_all` dedups through the `scheduled.applied.json`
//!   sidecar fingerprint — a user-deleted block is not resurrected
//!   (the recorded spec no longer matches once the entry is edited,
//!   so the heal path still works), while a present block provably
//!   differing from the entry (same-slot race loser, a hand-edited
//!   schedule/command — the app-owned job lines) heals through the
//!   idempotent upsert. The probe is semantic, like the launchd
//!   one: whitespace/order/`@daily`-style serialisation variants
//!   and user lines inside the block (comments, environment
//!   assignments) are not drift, a commented-out job line is user
//!   intent (the `Disabled` analogue) and is never healed back
//!   on by `apply_all`, and a heal/re-schedule preserves the
//!   user's comment/environment lines inside the block. That
//!   drift probe reads
//!   the crontab once per `apply_all` pass (one shared `crontab
//!   -l` snapshot for every marker-current entry, refreshed
//!   after the pass itself rewrites the crontab), not once per
//!   entry; the Windows probe stays per-task because an unscoped
//!   `schtasks /query /xml` dumps every task on the machine. The
//!   scripts run under
//!   `/bin/sh` and append the system directories to the inherited
//!   `PATH` (see [`CRON_PATH_SETUP`]), so a GUI/cron environment
//!   with a minimal `PATH` still finds
//!   `mktemp`/`grep`/`awk`/`date`/`crontab`. `crontab` missing (no cron
//!   installed) surfaces as `Failed`, not a silent no-op.
//! - **other platforms**: [`ApplyOutcome::UnsupportedPlatform`]; the specified
//!   `OperatingSystem.IsMacOS()/IsWindows()` chain silently no-ops there,
//!   we surface the outcome so callers can report it.
//! - **write failures**: [`ApplyOutcome::Failed`] when the launchd plist
//!   cannot be created/written (audit M1 — the specified lets the exception
//!   crash `btnOK_Click`; we propagate it to the caller instead).
//!
//! Scheduled invocations run the app as `<exe> "<file>" /a /c` — the
//! shell-open autoplay+autoclose path (the specification compatibility; `/a`/`/c` are
//! `cli::parse_cli_args` switches). The headless `--play` mode exists but
//! the reference implementation deliberately uses `/a /c`, so we match it.
//!
//! Faithful quirks kept from the specified:
//!
//! - `Load` never clears `all` (the the desktop UI variant *did*
//!   `Clear()`; the Avalonia one is our reference). A missing store is
//!   a no-op and an unknown frequency falls through to Daily, but
//!   entries now parse one by one: an unparseable entry is warned
//!   about and preserved verbatim across `Save` instead of silently
//!   discarding every schedule (see `ScheduledMacros::load`). A
//!   hand-wrapped array (`{"entries":[...]}`) loads and keeps its
//!   wrapper key spelling and sibling keys verbatim across save
//!   (a bare array stays bare), while a lone entry object heals
//!   to the bare array on save (original kept as `.bak`); any
//!   other strictly parseable top-level shape is refused at
//!   save time with a surfaced error instead of `.bak`-overwritten,
//!   while corrupt/empty documents keep the `.bak` recovery. The
//!   applied-spec fingerprint covers the known entry fields only,
//!   so editing an unknown/future entry key never re-registers
//!   the OS task.
//! - `Save` swallows I/O errors; `save()` here returns `io::Result` so
//!   callers can log, matching `settings_store::save_settings`.
//! - The plist `<string>` values ARE XML-escaped ([`xml_escape`]): the
//!   reference implementation interpolated them raw, so a file path containing
//!   `&`/`<`/`>` produced invalid XML that launchd refuses to load.
//!   The specified behaviour the desktop UI product has no plist at all, so there is no
//!   reference bug to preserve — escaping is the strict fix (xv3).
//! - `launchctl` is invoked as `unload "<plist>" 2>/dev/null; launchctl load "<plist>"`
//!   — the specified passes that whole string to `ProcessStartInfo.Arguments`
//!   where no shell interprets it; our [`CommandRunner`] runs it through
//!   `sh -c`/`cmd /c`, which is what the specified author clearly intended (the
//!   redirect and `;` only make sense under a shell). The plist path is
//!   single-quote escaped ([`sh_single_quote`]) so a `~/Library` path
//!   containing spaces/`$`/backticks/quotes cannot break or inject —
//!   the specified's bare `"..."` would already misbehave under a real shell.
//! - No `RunAtLoad`/`KeepAlive` keys in the plist (absent = false), and no
//!   unschedule UI exists in the specified behaviour — [`ScheduledMacros::remove`]
//!   ports the specified `Remove` for completeness.

use std::collections::HashMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration as StdDuration, Instant};

use chrono::{
    offset::LocalResult, DateTime, Datelike, Duration, Local, NaiveDate, NaiveDateTime, TimeZone,
    Timelike, Utc,
};
use serde::{Deserialize, Serialize};

use openrecorder_engine as eng;

/// `scheduled.json` file name inside the app config dir.
pub const SCHEDULED_FILE: &str = eng::settings_store::SCHEDULED_FILE;

/// One scheduled-macro entry — field-for-field implementation of the specified
/// `ScheduledMacro` class (System.Text.Json writes the CLR property names,
/// hence the PascalCase serde names).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ScheduledMacro {
    /// Absolute path of the `.mcr` file to play.
    #[serde(rename = "File", default, deserialize_with = "de_string_empty")]
    pub file: String,
    /// `"HH:mm"` start time (parsed leniently by [`parse_time`]).
    #[serde(
        rename = "Time",
        default = "default_time",
        deserialize_with = "de_string_time"
    )]
    pub time: String,
    /// `Daily` | `Weekly` | `Monthly` | `OneTime` | `Hourly`.
    #[serde(rename = "Frequency", default)]
    pub frequency: Frequency,
    /// 0=Sunday .. 6=Saturday (Weekly; also the launchd `Weekday` value).
    #[serde(rename = "DayOfWeek", default)]
    pub day_of_week: i32,
    /// 1..31 (Monthly; launchd `Day` / schtasks `/d`).
    #[serde(rename = "DayOfMonth", default = "default_day_of_month")]
    pub day_of_month: i32,
    /// Every-interval hours (Hourly).
    #[serde(rename = "IntervalHours", default = "default_interval_hours")]
    pub interval_hours: i32,
    /// Every-interval minutes (Hourly).
    #[serde(rename = "IntervalMinutes", default)]
    pub interval_minutes: i32,
    /// ISO datetime used for the OneTime calendar keys / schtasks `/sd`
    /// (empty -> "now + 5 minutes", the specified `FirstRunDate` fallback).
    #[serde(rename = "FirstRun", default, deserialize_with = "de_string_empty")]
    pub first_run: String,
    /// Unknown/future entry keys, preserved verbatim across
    /// load/save (like foreign settings keys) instead of being
    /// dropped by the typed re-serialize on the next save: an
    /// entry written by a newer build, or a hand-added note,
    /// must not silently lose content just because this build
    /// does not know the key yet. Re-registering the same macro
    /// inherits the replaced entry's keys (see `register`).
    #[serde(flatten)]
    pub extra: serde_json::Map<String, serde_json::Value>,
}

/// The eight stored entry keys, canonical spelling.
const SCHEDULED_ENTRY_KEYS: [&str; 8] = [
    "File",
    "Time",
    "Frequency",
    "DayOfWeek",
    "DayOfMonth",
    "IntervalHours",
    "IntervalMinutes",
    "FirstRun",
];

/// Parse one stored entry, recognizing a case-variant spelling
/// of a known field (`file`, `frequency`, ...) as that field:
/// hand-edited, it was previously ignored as an unknown key, so
/// the entry loaded with defaults (empty file, Daily) and the
/// schedule the user plainly wrote never ran, then the next
/// save dropped their values. An exact canonical key in the
/// same entry is authoritative over a variant shadow; among
/// variants of one field the last in map order wins. The next
/// save heals the spelling to canonical, with the original
/// document `.bak`-preserved by the lossy predicate. Genuinely
/// unknown keys pass through untouched into
/// [`ScheduledMacro::extra`].
fn parse_scheduled_entry(entry: &serde_json::Value) -> Result<ScheduledMacro, serde_json::Error> {
    let Some(fields) = entry.as_object() else {
        return serde_json::from_value(entry.clone());
    };
    let canonical_of = |key: &str| {
        SCHEDULED_ENTRY_KEYS
            .iter()
            .find(|known| known.eq_ignore_ascii_case(key))
            .copied()
    };
    if !fields
        .keys()
        .any(|key| canonical_of(key).is_some_and(|canonical| canonical != key))
    {
        return serde_json::from_value(entry.clone());
    }
    let mut normalized = serde_json::Map::with_capacity(fields.len());
    let mut variants: Vec<(&'static str, serde_json::Value)> = Vec::new();
    for (key, value) in fields {
        match canonical_of(key) {
            Some(canonical) if canonical != key => {
                variants.push((canonical, value.clone()));
            }
            _ => {
                normalized.insert(key.clone(), value.clone());
            }
        }
    }
    for (canonical, value) in variants {
        if !fields.contains_key(canonical) {
            normalized.insert(canonical.to_string(), value);
        }
    }
    serde_json::from_value(serde_json::Value::Object(normalized))
}

/// Wrapper keys a hand edit may put around the entry array
/// (`{"entries":[...]}`), matched case-insensitively like the
/// entry fields themselves.
const SCHEDULED_WRAPPER_KEYS: [&str; 6] = [
    "entries",
    "scheduledmacros",
    "scheduled",
    "macros",
    "schedules",
    "items",
];

/// A wrapper object around the entry array
/// (`{"entries":[...],"note":"x"}`): the exact wrapper key
/// spelling plus every sibling key, preserved verbatim across
/// load/save so unknown/future top-level content is not lost
/// from the live store just because this build only edits the
/// entries. A sibling that merely shares a wrapper name (a
/// case-variant of `entries`, an alias) but holds a non-array
/// is a sibling like any other; a second wrapper *array* is
/// ambiguous and stays [`ScheduledStoreShape::Unrecognized`].
#[derive(Debug, Clone, PartialEq)]
struct ScheduledWrapper {
    key: String,
    siblings: serde_json::Map<String, serde_json::Value>,
}

/// What one [`ScheduledMacros::save`] should write: the merged
/// entries, the wrapper to write them under (`None` for the
/// bare array), and whether the document currently on disk is
/// a wrapper (which decides how the `.bak` preserve step
/// judges it).
struct MergedScheduledStore {
    all: Vec<ScheduledMacro>,
    unparsed: Vec<serde_json::Value>,
    wrapper: Option<ScheduledWrapper>,
    disk_is_wrapper: bool,
}

/// Top-level shape of a parsed `scheduled.json` document.
enum ScheduledStoreShape {
    /// The entry array itself (no wrapper: a bare array stays
    /// bare on save), an unambiguous wrapper around it (kept,
    /// siblings included, on save), or a lone entry object
    /// (known entry fields, brackets dropped by a hand edit;
    /// the next save heals that rescue to the bare array, with
    /// the original document `.bak`-preserved by the
    /// corrupt-shape guard).
    Entries(Vec<serde_json::Value>, Option<ScheduledWrapper>),
    /// `null` / `{}` / `""`: no content to lose, so the save
    /// keeps the corrupt-file recovery (`.bak` + overwrite).
    Empty,
    /// Strictly parseable content this build does not understand: an
    /// object with neither a wrapper array nor known entry
    /// fields, a lone wrapper key holding a non-array, several
    /// wrapper arrays, a wrapper array beside entry fields, or a
    /// non-empty string/number/boolean. Guessing would risk
    /// running the wrong schedules, and `.bak`+overwrite
    /// silently dropped the content from the live store, so
    /// [`ScheduledMacros::save`] refuses and surfaces the error
    /// instead, leaving the file for the user to fix. A
    /// corrupt (not strictly parseable) document is not this
    /// case: it keeps the
    /// settings/license corrupt recovery (`.bak` + overwrite),
    /// since a torn write must not brick scheduling.
    Unrecognized,
}

fn scheduled_store_shape(value: serde_json::Value) -> ScheduledStoreShape {
    match value {
        serde_json::Value::Array(entries) => ScheduledStoreShape::Entries(entries, None),
        serde_json::Value::Object(mut fields) => {
            if fields.is_empty() {
                return ScheduledStoreShape::Empty;
            }
            let is_wrapper_key = |key: &str| {
                SCHEDULED_WRAPPER_KEYS
                    .iter()
                    .any(|known| known.eq_ignore_ascii_case(key))
            };
            // Wrapper-named keys holding an array are schedule
            // list candidates; wrapper-named keys holding
            // anything else beside the one candidate are
            // siblings to preserve, not a second list.
            let array_wrappers: Vec<String> = fields
                .iter()
                .filter(|(key, value)| is_wrapper_key(key) && value.is_array())
                .map(|(key, _)| key.clone())
                .collect();
            let has_wrapper_key = fields.keys().any(|key| is_wrapper_key(key));
            let has_entry_field = fields.keys().any(|key| {
                SCHEDULED_ENTRY_KEYS
                    .iter()
                    .any(|known| known.eq_ignore_ascii_case(key))
            });
            match array_wrappers.as_slice() {
                [] if !has_wrapper_key && has_entry_field => {
                    ScheduledStoreShape::Entries(vec![serde_json::Value::Object(fields)], None)
                }
                [key] if !has_entry_field => {
                    let Some(serde_json::Value::Array(entries)) = fields.remove(key) else {
                        return ScheduledStoreShape::Unrecognized;
                    };
                    ScheduledStoreShape::Entries(
                        entries,
                        Some(ScheduledWrapper {
                            key: key.clone(),
                            siblings: fields,
                        }),
                    )
                }
                _ => ScheduledStoreShape::Unrecognized,
            }
        }
        serde_json::Value::Null => ScheduledStoreShape::Empty,
        serde_json::Value::String(s) if s.is_empty() => ScheduledStoreShape::Empty,
        _ => ScheduledStoreShape::Unrecognized,
    }
}

/// Lossy predicate for a wrapper document, for the `.bak`
/// preserve step in [`ScheduledMacros::save`]: the wrapper key
/// spelling and siblings are preserved verbatim, so only the
/// entry array inside can lose content (a case-variant field
/// spelling healing to canonical, a wrong-typed field, ...),
/// judged by the shared array predicate. Anything that is not
/// a recognized wrapper falls back to that predicate as-is.
fn scheduled_wrapper_document_is_lossy(text: &str) -> bool {
    let stripped = text.strip_prefix('\u{feff}').unwrap_or(text);
    if let Ok(serde_json::Value::Object(fields)) =
        serde_json::from_str::<serde_json::Value>(stripped)
    {
        if let ScheduledStoreShape::Entries(entries, Some(_)) =
            scheduled_store_shape(serde_json::Value::Object(fields))
        {
            return eng::settings_store::scheduled_document_is_lossy(
                &serde_json::Value::Array(entries).to_string(),
            );
        }
    }
    eng::settings_store::scheduled_document_is_lossy(text)
}

/// STJ accepts `null` for reference-type fields — map it to the same
/// value the specified consumers see for a null string (`""` file/first_run;
/// `ParseTime` has `t ?? "09:00"` for `Time`).
fn de_string_empty<'de, D: serde::Deserializer<'de>>(d: D) -> Result<String, D::Error> {
    Ok(Option::<String>::deserialize(d)?.unwrap_or_default())
}

fn de_string_time<'de, D: serde::Deserializer<'de>>(d: D) -> Result<String, D::Error> {
    Ok(Option::<String>::deserialize(d)?.unwrap_or_else(default_time))
}

fn default_time() -> String {
    "09:00".to_string()
}
fn default_day_of_month() -> i32 {
    1
}
fn default_interval_hours() -> i32 {
    1
}

impl ScheduledMacro {
    /// `SchedulerDialog` OK-click construction from the picked
    /// `dateTimePicker1` value: derives `Time` (`HH:mm`), `DayOfWeek`
    /// (0=Sunday — the specified Weekly/Monthly triggers take the day
    /// from the same picker value) and `FirstRun` (ISO `yyyy-MM-ddTHH:mm:ss`)
    /// from the first-run datetime, plus the Every-interval nudges.
    #[allow(clippy::too_many_arguments)]
    pub fn at_first_run(
        file: &str,
        frequency: Frequency,
        year: i32,
        month: u32,
        day: u32,
        hour: u32,
        minute: u32,
        interval_hours: i32,
        interval_minutes: i32,
    ) -> Self {
        let date = NaiveDate::from_ymd_opt(year, month, day);
        let day_of_week = date
            .map(|d| d.weekday().num_days_from_sunday() as i32)
            .unwrap_or(0);
        // The picker only yields valid components, but the signature is
        // `pub` — hand-built callers can pass absurd values. Clamp into
        // the documented domains: `day as i32` alone would WRAP negative
        // for day > i32::MAX, and `day_of_month` is documented 1..=31.
        // `hour`/`minute` clamp like `parse_time` does for `Time`.
        // `first_run` is emitted only when the date actually parses —
        // an unparseable string just falls back to now+5min at apply
        // time anyway, so leaving it empty states that explicitly.
        let (hh, mm) = (hour.clamp(0, 23), minute.clamp(0, 59));
        Self {
            file: file.to_string(),
            time: format!("{hh:02}:{mm:02}"),
            frequency,
            day_of_week,
            day_of_month: day.clamp(1, 31) as i32,
            interval_hours,
            interval_minutes,
            // .NET `DateTime.ToString("o")` always emits 7 fractional
            // digits — the picker has minute precision so seconds and
            // fraction are zero, but the format must round-trip.
            first_run: if date.is_some() {
                format!("{year:04}-{month:02}-{day:02}T{hh:02}:{mm:02}:00.0000000")
            } else {
                String::new()
            },
            extra: serde_json::Map::new(),
        }
    }
}

impl Default for ScheduledMacro {
    /// C# field initializers: `Time="09:00"`, `Frequency="Daily"`,
    /// `DayOfMonth=1`, `IntervalHours=1`, the rest zero/empty.
    fn default() -> Self {
        Self {
            file: String::new(),
            time: default_time(),
            frequency: Frequency::Daily,
            day_of_week: 0,
            day_of_month: default_day_of_month(),
            interval_hours: default_interval_hours(),
            interval_minutes: 0,
            first_run: String::new(),
            extra: serde_json::Map::new(),
        }
    }
}

/// `ScheduledMacro.Frequency` — the five C# string values verbatim.
///
/// The C# field is a plain `string`, so `JsonSerializer` accepts ANY
/// value (unknown names, `null`, non-strings serialize-fail only for
/// truly wrong JSON types); every consumer's `switch` falls through
/// `_` to the Daily-ish arm. Deserialize mirrors that tolerance:
/// anything unrecognized becomes `Daily` instead of failing the whole
/// `scheduled.json` load.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Default)]
pub enum Frequency {
    #[serde(rename = "Daily")]
    #[default]
    Daily,
    #[serde(rename = "Weekly")]
    Weekly,
    #[serde(rename = "Monthly")]
    Monthly,
    #[serde(rename = "OneTime")]
    OneTime,
    #[serde(rename = "Hourly")]
    Hourly,
}

impl<'de> Deserialize<'de> for Frequency {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s = Option::<String>::deserialize(d)?;
        // A case-variant spelling (`weekly`) is the frequency
        // the hand editor plainly meant, like a case-variant
        // field name (see `parse_scheduled_entry`); anything
        // else unrecognized still falls through to Daily.
        Ok(match s.as_deref() {
            Some(v) if v.eq_ignore_ascii_case("Weekly") => Self::Weekly,
            Some(v) if v.eq_ignore_ascii_case("Monthly") => Self::Monthly,
            Some(v) if v.eq_ignore_ascii_case("OneTime") => Self::OneTime,
            Some(v) if v.eq_ignore_ascii_case("Hourly") => Self::Hourly,
            _ => Self::Daily,
        })
    }
}

impl Frequency {
    /// The C# string stored in JSON / produced by `SchedulerDialog`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Daily => "Daily",
            Self::Weekly => "Weekly",
            Self::Monthly => "Monthly",
            Self::OneTime => "OneTime",
            Self::Hourly => "Hourly",
        }
    }
}

/// What [`ScheduledMacros::apply`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApplyOutcome {
    /// OS task registered (plist written + launchctl, or schtasks /create).
    Applied,
    /// `.mcr` file does not exist — `Apply` returns early.
    SkippedMissingFile,
    /// Neither macOS nor Windows — C# silently does nothing; we report it.
    UnsupportedPlatform,
    /// The OS backend write failed (launchd plist create/write). The C#
    /// reference has no try/catch around `File.WriteAllText`, so a failure
    /// crashes `btnOK_Click`; we propagate it so the caller can tell the
    /// user instead of silently never firing the task (audit M1).
    Failed(String),
}

/// What [`ScheduledMacros::register`] did: the OS-apply outcome PLUS
/// whether the entry actually landed in `scheduled.json`.
///
/// The two halves can disagree: `register` applies the OS task first
/// (C# `Apply` throws before `Save` on failure), so a store write
/// failure after a successful apply leaves a live OS task the app has
/// no record of — it cannot list, heal (`apply_all` iterates the
/// store), or remove it. Reporting that as plain `Applied` success
/// (the old `eprintln!`-only path) orphaned the task silently, so the
/// save error is part of the outcome and the caller must surface it.
/// The OS task is deliberately NOT rolled back on save failure:
/// a rollback delete can itself fail unconfirmed, and when re-registering it
/// would also delete the previously working schedule under the same
/// task name; a transient store error (full disk, permissions) is
/// healed by fixing the store and scheduling again, which overwrites
/// the same task and retries the save.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegisterOutcome {
    pub apply: ApplyOutcome,
    /// `Some(error)` when persisting `scheduled.json` failed. Always
    /// `None` when `apply` is `Failed` (save is not attempted, matching
    /// the reference throw-before-save).
    pub save_error: Option<String>,
}

/// Spawns OS commands. The `Run(file, args)` is
/// `ProcessStartInfo(file, args)` + `WaitForExit(10000)` with every error
/// swallowed; [`ProcessRunner`] implements that through the platform shell
/// so quoting/redirects behave the way the specified author intended.
pub trait CommandRunner {
    /// Run `program` with the verbatim `args` string (shell syntax allowed,
    /// e.g. the launchctl `unload ...; load ...` compound command).
    fn run(&self, program: &str, args: &str);

    /// `ProcessStartInfo(file, args)` argv form — no shell, so values
    /// containing spaces/metacharacters are passed verbatim. The default
    /// falls back to [`CommandRunner::run`] with naive quoting; real
    /// runners should override.
    fn run_argv(&self, program: &str, args: &[String]) {
        let quoted = args
            .iter()
            .map(|a| {
                if a.contains(char::is_whitespace) || a.contains('"') {
                    format!("\"{}\"", a.replace('"', "\\\""))
                } else {
                    a.clone()
                }
            })
            .collect::<Vec<_>>()
            .join(" ");
        self.run(program, &quoted);
    }

    /// [`run_argv`] plus the child's exit status: `Some(true)` on a zero
    /// exit, `Some(false)` on a nonzero exit or a killed/timed-out
    /// child, `None` when the status cannot be determined (spawn
    /// failure is `Some(false)` — the command definitively did not
    /// run). The default forwards to [`run_argv`] and reports `None`;
    /// [`ProcessRunner`] overrides with a real status. Callers treat
    /// `None` as failure, NOT success (APP-3): an unverifiable
    /// `schtasks /create` / `crontab` install must not be recorded
    /// `Applied` with a dedup marker, or it would never be retried.
    /// The specified behaviour's `RegisterTaskDefinition` either registers the
    /// task or throws — there is no "unknown, assume applied" state.
    fn try_run_argv(&self, program: &str, args: &[String]) -> Option<bool> {
        self.run_argv(program, args);
        None
    }

    /// Run `program` argv-form and capture stdout: `Some((success,
    /// stdout))` when the child ran and its output fit the capture
    /// bound, `None` when the output cannot be trusted (runner has
    /// no capture channel, output over the bound, status unknown).
    /// Used only by the `apply_all` OS-side drift probe, which
    /// treats `None` as "unknown — trust the applied marker", never
    /// as absence or mismatch.
    fn capture_argv(&self, _program: &str, _args: &[String]) -> Option<(bool, Vec<u8>)> {
        None
    }
}

/// `ProcessStartInfo.WaitForExit(10000)` — wait up to 10s, then kill so a
/// hung OS tool cannot block `ApplyAll` forever (the specified leaves the child
/// running after the timeout; killing is the deliberate hardening).
fn wait_exit_timeout(child: &mut std::process::Child) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        match child.try_wait() {
            Ok(Some(_)) | Err(_) => return,
            Ok(None) if std::time::Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                return;
            }
            Ok(None) => std::thread::sleep(std::time::Duration::from_millis(50)),
        }
    }
}

/// Real runner: `cmd /c` on Windows, `sh -c` elsewhere for [`run`];
/// [`run_argv`] spawns the program directly like `ProcessStartInfo`.
/// Errors are swallowed exactly like the specified `catch { }`.
#[derive(Debug, Default, Clone, Copy)]
pub struct ProcessRunner;

impl CommandRunner for ProcessRunner {
    fn run(&self, program: &str, args: &str) {
        let line = format!("{program} {args}");
        #[cfg(windows)]
        let mut cmd = {
            let mut c = std::process::Command::new("cmd");
            c.args(["/c", &line]);
            c
        };
        #[cfg(not(windows))]
        let mut cmd = {
            let mut c = std::process::Command::new("sh");
            c.args(["-c", &line]);
            c
        };
        if let Ok(mut child) = cmd.spawn() {
            wait_exit_timeout(&mut child);
        }
    }

    fn run_argv(&self, program: &str, args: &[String]) {
        if let Ok(mut child) = std::process::Command::new(program).args(args).spawn() {
            wait_exit_timeout(&mut child);
        }
    }

    fn try_run_argv(&self, program: &str, args: &[String]) -> Option<bool> {
        // Same direct-spawn shape as `run_argv` (`ProcessStartInfo`
        // argv form — no shell), but keep the exit status instead of
        // discarding it. A spawn failure means the command never ran:
        // report `Some(false)` so callers see a definitive failure.
        let mut child = match std::process::Command::new(program).args(args).spawn() {
            Ok(c) => c,
            // Spawn failure = the command definitively never ran.
            Err(_) => return Some(false),
        };
        wait_exit_timeout(&mut child);
        // After `wait_exit_timeout` the child has exited (or been
        // killed); `try_wait` reaps the status without blocking.
        child.try_wait().ok()?.map(|s| s.success())
    }

    fn capture_argv(&self, program: &str, args: &[String]) -> Option<(bool, Vec<u8>)> {
        use std::io::Read;
        // Bound the kept output: a crontab / task XML is small, and
        // an unbounded capture at startup is a memory hazard. The
        // reader keeps DRAINING past the bound (discarding) so the
        // child never blocks on a full pipe; over-bound output
        // reports `None` (unknown) instead of a truncated verdict.
        const CAPTURE_BOUND: usize = 1024 * 1024;
        let mut child = match std::process::Command::new(program)
            .args(args)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .spawn()
        {
            Ok(c) => c,
            // Spawn failure = the command definitively never ran.
            Err(_) => return Some((false, Vec::new())),
        };
        let mut stdout = child.stdout.take()?;
        let reader = std::thread::spawn(move || {
            let mut kept = Vec::new();
            let mut buf = [0u8; 8192];
            let mut over = false;
            loop {
                match stdout.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        if kept.len() + n <= CAPTURE_BOUND {
                            kept.extend_from_slice(&buf[..n]);
                        } else {
                            over = true;
                        }
                    }
                }
            }
            (kept, over)
        });
        wait_exit_timeout(&mut child);
        let success = child.try_wait().ok()??.success();
        let (kept, over) = reader.join().ok()?;
        if over {
            return None;
        }
        Some((success, kept))
    }
}

/// Everything a backend call needs that is not stored in the JSON:
/// the running executable (scheduled task target), the launchd agents
/// directory and the command runner (injected for tests).
pub struct SchedulerEnv {
    /// `Application.ExecutablePath` / `Environment.ProcessPath` equivalent.
    pub exe: String,
    /// `~/Library/LaunchAgents` (macOS only).
    pub launchd_dir: PathBuf,
    pub runner: Box<dyn CommandRunner>,
}

impl SchedulerEnv {
    /// Production environment: current exe, the real LaunchAgents dir,
    /// [`ProcessRunner`].
    pub fn platform_default() -> Self {
        let exe = std::env::current_exe()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|_| "openrecorder".to_string());
        let launchd_dir = directories::BaseDirs::new()
            .map(|b| b.home_dir().join("Library").join("LaunchAgents"))
            .unwrap_or_else(|| PathBuf::from("Library/LaunchAgents"));
        Self {
            exe,
            launchd_dir,
            runner: Box::new(ProcessRunner),
        }
    }
}

/// The `ScheduledMacros` store: an in-memory list mirroring the specified static
/// `All`, persisted to `store_path` as a JSON array.
pub struct ScheduledMacros {
    /// `public static readonly List<ScheduledMacro> All`.
    pub all: Vec<ScheduledMacro>,
    /// Entries from `scheduled.json` that failed to deserialize
    /// (wrong-typed field, non-object entry — hand-edited or
    /// version-skewed store), kept verbatim so [`save`](Self::save)
    /// re-emits them instead of silently deleting the user's
    /// schedules. They never reach `apply`/`apply_all`.
    unparsed: Vec<serde_json::Value>,
    /// Snapshot of the store as last read from (or written to)
    /// disk by this object — the merge base for
    /// [`save`](Self::save). `all`/`unparsed` may be a stale
    /// snapshot by save time (the dialog loads, the user thinks,
    /// OK registers; meanwhile the launcher or a second copy
    /// registers/removes its own entry), so `save` diffs
    /// base -> current and replays only that delta onto the
    /// fresh on-disk entries under the cross-process lock,
    /// instead of overwriting the other process's update with
    /// the stale snapshot.
    base_all: Vec<ScheduledMacro>,
    base_unparsed: Vec<serde_json::Value>,
    /// Wrapper (key spelling + sibling keys) as last read from
    /// or written to disk by this object. There is no API to
    /// edit siblings in-session, so [`save`](Self::save)
    /// normally takes the wrapper from the fresh on-disk
    /// document instead — a foreign sibling edit, wrap or
    /// unwrap after load wins over this snapshot — and this
    /// copy only covers the fallback where disk cannot be
    /// re-read as entries (corrupt/unreadable), so the
    /// siblings still survive that save.
    wrapper: Option<ScheduledWrapper>,
    store_path: PathBuf,
}

/// Serialises every scheduler mutation in this process
/// (`register`, `apply`, `apply_all`, `remove`, and the periodic
/// OneTime heal sweep). The sweep runs on a background thread
/// against a freshly loaded store, so without this it could load
/// an expired entry, lose the race with the schedule dialog
/// re-registering that same macro, and then delete the fresh OS
/// registration (and tombstone its marker). Cross-process crontab
/// races are handled separately, inside the crontab scripts
/// themselves ([`CRON_LOCK_SETUP`]), because the OneTime
/// self-deletion runs under cron with no app process involved.
/// OS calls under the lock are already bounded by the
/// runner's 10s timeout.
static SCHEDULER_MUTATION_LOCK: Mutex<()> = Mutex::new(());

fn scheduler_mutation_lock() -> std::sync::MutexGuard<'static, ()> {
    SCHEDULER_MUTATION_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

/// Outcome of one expired-OneTime heal attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HealOutcome {
    /// Not expired (or not trusted enough for a periodic sweep):
    /// the registration may still legitimately fire.
    NotExpired,
    /// Expired and confirmed gone (now, or tombstoned earlier).
    Healed,
    /// Expired but the OS removal could not be confirmed: no
    /// tombstone was recorded, so a later sweep/startup retries.
    RemovalUnconfirmed,
}

/// The OS scheduler backend `apply` dispatches to on this
/// platform, for the per-backend interval ceiling in
/// [`invalid_hourly_interval_for`]. `None` on a platform with no
/// backend: nothing installs there, so no ceiling applies.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HourlyBackend {
    Cron,
    Schtasks,
    Launchd,
}

fn current_hourly_backend() -> Option<HourlyBackend> {
    if cfg!(target_os = "macos") {
        Some(HourlyBackend::Launchd)
    } else if cfg!(windows) {
        Some(HourlyBackend::Schtasks)
    } else if cfg!(target_os = "linux") {
        Some(HourlyBackend::Cron)
    } else {
        None
    }
}

/// Why an Hourly entry's interval cannot be scheduled on this
/// platform, or `None` when it can — see
/// [`invalid_hourly_interval_for`].
fn invalid_hourly_interval(m: &ScheduledMacro) -> Option<String> {
    invalid_hourly_interval_for(m, current_hourly_backend())
}

/// Why an Hourly entry's interval cannot be scheduled on
/// `backend`, or `None` when it can. Only a hand-edited store
/// reaches this — the dialog rejects a zero total, its spins
/// cannot go negative, and they cap the total at 23h59m.
/// Without the check every backend floored the degenerate
/// interval to its minimum instead of refusing it: cron emitted
/// `* * * * *`, schtasks `/sc minute /mo 1`, and launchd a 60s
/// `StartInterval` — the macro fired EVERY MINUTE while `apply`
/// reported success. A negative operand is invalid even when
/// the other operand would make the total positive (`-1h90m`,
/// `1h-30m`): the backends clamped each operand at 0 separately,
/// silently installing a different cadence than the entry
/// states. Non-Hourly entries ignore the interval fields, so a
/// stale zero there is not an error.
///
/// The same silent substitution happened at the top end, with a
/// different ceiling per backend: cron clamped the total to
/// 1439 minutes and then failed on the clamped value, schtasks
/// clamped `/mo` to 23 hours / 1439 minutes and reported
/// success at that wrong cadence, and launchd clamped
/// `StartInterval` to `i32::MAX` seconds (~68 years) and
/// likewise reported success. An interval past the backend's
/// exact ceiling is therefore rejected here instead. The
/// ceilings keep every interval the backend expresses exactly:
/// 1439 minutes for cron/schtasks (23h59m, the dialog maximum;
/// cron additionally refuses totals that do not divide the
/// day), and for launchd any total whose seconds fit the
/// `i32::MAX` `StartInterval` the plist builder emits — a
/// crafted 100000h interval stays exact there even though the
/// other backends refuse it. The pure spec builders keep their
/// defensive clamps for direct callers; this gate makes them
/// unreachable through `apply`/`register`/`apply_all`.
fn invalid_hourly_interval_for(
    m: &ScheduledMacro,
    backend: Option<HourlyBackend>,
) -> Option<String> {
    if m.frequency != Frequency::Hourly {
        return None;
    }
    let total = i64::from(m.interval_hours) * 60 + i64::from(m.interval_minutes);
    if m.interval_hours < 0 || m.interval_minutes < 0 || total < 1 {
        return Some(format!(
            "invalid hourly interval {}h {}m: the interval must be at least \
             1 minute and neither part may be negative",
            m.interval_hours, m.interval_minutes
        ));
    }
    // Exact ceiling in total minutes, and how the message names
    // it. Launchd's ceiling is a seconds value: the largest
    // whole-minute total whose seconds fit `i32::MAX`.
    let (max_total_minutes, ceiling) = match backend {
        Some(HourlyBackend::Cron) => (1439, "1439 minutes".to_string()),
        Some(HourlyBackend::Schtasks) => (1439, "1439 minutes".to_string()),
        Some(HourlyBackend::Launchd) => (i64::from(i32::MAX) / 60, format!("{} seconds", i32::MAX)),
        None => return None,
    };
    (total > max_total_minutes).then(|| {
        format!(
            "invalid hourly interval {}h {}m: this platform's scheduler \
             cannot express an interval over {ceiling} exactly",
            m.interval_hours, m.interval_minutes
        )
    })
}

/// Why an entry's `FirstRun` cannot be scheduled, or `None` when
/// it can. Only a hand-edited store reaches this — the dialog
/// picker yields real dates, and [`ScheduledMacro::at_first_run`]
/// emits empty rather than an unparseable string. The check is
/// deliberately narrow: a string that plainly states a date —
/// the ISO forms [`first_run_parsed`] accepts, a near-ISO
/// variant of one, another numeric spelling (slash/dot
/// separated in any component order, compact `yyyyMMdd`,
/// mixed separators), a month-name spelling (`30 Feb 2099`),
/// or an ISO week/ordinal date (`2099-W06-1`, `2099-060`) —
/// that the parser still declines, because a component names a
/// date/time that does not exist (Feb 30, Apr 31, month 13,
/// day 0, hour 25, minute or second 60, a year outside
/// 1..=9999, a zone offset beyond ±14:00) or because the spelling itself is
/// unsupported. Without it such an entry silently took the
/// parse-failure fallback on every backend: a OneTime task
/// firing ~5 minutes after registration, or a recurring task
/// with no start boundary, while `apply` reported success. An
/// empty `FirstRun` (the specified now+5min fallback) and a
/// non-date-shaped garbage string keep that fallback — only a
/// date the entry plainly tried to state, and got wrong, is
/// refused instead of being silently replaced by another day.
fn invalid_first_run(m: &ScheduledMacro) -> Option<String> {
    if first_run_parsed(m).is_some() || !date_shaped_first_run(m.first_run.trim()) {
        return None;
    }
    Some(format!(
        "invalid FirstRun date {}: use a real ISO date/time \
         (yyyy-MM-ddTHH:mm:ss)",
        crate::bounded_display_line(m.first_run.trim())
    ))
}

/// Whether `s` plainly states a date, in any spelling a
/// hand-edited store might use: three numeric components joined
/// by `-`, `/`, `.`, `_`, whitespace or (year-first) `:` —
/// separators may mix, and the non-dash forms need a 4-digit
/// year component, or a 2-digit year last, so a version-like
/// `1.2.3` stays garbage — a compact 8-digit `yyyyMMdd`, a
/// month-name date in any component order (`30 Feb 2099`,
/// `Feb 30, 2099`, ordinal day suffixes, an optional weekday
/// prefix), or an ISO week/ordinal date (`2099-W06-1`,
/// `2099W061`, `2099-060`, `2099060`); optionally followed by
/// a numeric time in any plainly-stated spelling
/// (`T`/`t`/whitespace/comma/`_`/`@`-separated, signed
/// components, whitespace inside the time, `.`/`h`/`-`/`_`/`/`
/// component separators, compact `HHmm`/`HHmmss` and hour-only
/// forms, seconds and a `.`/`,` fraction optional, extra or
/// empty components, AM/PM in plain or dotted spelling) and/or
/// a zone (`Z`/`z`, a numeric offset in any digit-group
/// spelling, a zone abbreviation like `UTC`, a bracketed zone
/// name, or a parenthesised zone).
/// Component RANGES and component ORDER are not judged here —
/// a shaped string that [`first_run_parsed`] still declines
/// names a date/time that does not exist, converts out of the
/// supported year range, or uses a spelling the parser does
/// not support, which is exactly what [`invalid_first_run`]
/// refuses rather than silently replacing with the fallback
/// day. An incomplete statement (a bare month-year, a bare
/// time, an unknown month word) is not shaped and keeps the
/// garbage fallback.
fn date_shaped_first_run(s: &str) -> bool {
    fn digits(b: &[u8], pos: &mut usize) -> usize {
        let start = *pos;
        while b.get(*pos).is_some_and(u8::is_ascii_digit) {
            *pos += 1;
        }
        *pos - start
    }
    /// Length of the whitespace at `pos`: ASCII whitespace, or
    /// a no-break space (the parser's space literal matches it,
    /// so an invalid time after one must still be recognised).
    fn ws_len(b: &[u8], pos: usize) -> usize {
        match b.get(pos) {
            Some(c) if c.is_ascii_whitespace() => 1,
            Some(0xC2) if b.get(pos + 1) == Some(&0xA0) => 2,
            _ => 0,
        }
    }
    fn skip_ws(b: &[u8], mut pos: usize) -> usize {
        loop {
            let n = ws_len(b, pos);
            if n == 0 {
                return pos;
            }
            pos += n;
        }
    }
    /// A bracketed zone name (`[Asia/Saigon]`, `[UTC]`) or a
    /// parenthesised zone (`(UTC+07:00)`, `(ICT)`) at `pos`,
    /// ending the string.
    fn bracket_zone(b: &[u8], pos: usize) -> bool {
        let (open, close) = match b.get(pos) {
            Some(b'[') => (b'[', b']'),
            Some(b'(') => (b'(', b')'),
            _ => return false,
        };
        if b.last() != Some(&close) || pos + 2 >= b.len() {
            return false;
        }
        let inner = &b[pos + 1..b.len() - 1];
        if open == b'[' {
            // A zone id: letters, digits and `+-_/. :` separators.
            inner.iter().all(|c| {
                c.is_ascii_alphanumeric() || matches!(c, b'+' | b'-' | b'_' | b'/' | b'.' | b':')
            }) && inner.iter().any(u8::is_ascii_alphanumeric)
        } else {
            zone(inner, 0) || zone_abbrev(inner, 0)
        }
    }
    fn zone(b: &[u8], pos: usize) -> bool {
        match b.get(pos) {
            None => true,
            Some(b'Z' | b'z') => {
                let end = pos + 1;
                end == b.len() || bracket_zone(b, skip_ws(b, end))
            }
            Some(b'[' | b'(') => bracket_zone(b, pos),
            Some(b'+' | b'-') => {
                // Digit groups joined by `:` or `.`, whitespace
                // allowed around the joins and after the sign —
                // one group of any length (`±H`, `±HH`, `±HHMM`,
                // `±HHMMSS`, and the in-between lengths a
                // hand edit produces) or several groups of 1-2
                // digits (`±H:MM`, `±HH:MM:SS`, a signed minute
                // group, an extra group). After the offset an
                // abbreviation or bracketed zone may follow.
                let mut pos = skip_ws(b, pos + 1);
                let mut groups = 0;
                loop {
                    if groups > 0 && matches!(b.get(pos), Some(b'+' | b'-')) {
                        pos += 1;
                    }
                    // Digits may be empty: an empty group
                    // (`+:07`) or a trailing join (`+07:`).
                    digits(b, &mut pos);
                    groups += 1;
                    let after_ws = skip_ws(b, pos);
                    if matches!(b.get(after_ws), Some(b':' | b'.')) {
                        pos = skip_ws(b, after_ws + 1);
                        continue;
                    }
                    pos = after_ws;
                    break;
                }
                pos == b.len() || bracket_zone(b, pos) || zone_abbrev(b, pos)
            }
            _ => false,
        }
    }
    /// A zone abbreviation (`UTC`, `ICT`, `EST`, …) at `pos`,
    /// optionally followed by a numeric offset (`UTC+07:00`,
    /// `UTC +07:00`) or a bracketed zone, ending the string.
    /// A known list, so a trailing garbage word after a date
    /// does not count as a zone.
    fn zone_abbrev(b: &[u8], pos: usize) -> bool {
        const ZONES: &[&str] = &[
            "UT", "UTC", "GMT", "EST", "EDT", "CST", "CDT", "MST", "MDT", "PST", "PDT", "AKST",
            "AKDT", "HST", "HAST", "HADT", "CET", "CEST", "EET", "EEST", "BST", "IST", "JST",
            "KST", "AEST", "AEDT", "ACST", "ACDT", "AWST", "NZST", "NZDT", "MSK", "SAST", "ICT",
            "WIB", "WITA", "WIT", "SST", "CHST",
        ];
        let start = pos;
        let mut end = pos;
        while b.get(end).is_some_and(u8::is_ascii_alphabetic) {
            end += 1;
        }
        end > start
            && ZONES
                .iter()
                .any(|z| b[start..end].eq_ignore_ascii_case(z.as_bytes()))
            && (zone(b, end) || zone(b, skip_ws(b, end)))
    }
    /// After a time: optional whitespace, an optional AM/PM
    /// marker (dotted spellings included), optional whitespace,
    /// then a zone or the end.
    fn tail(b: &[u8], pos: usize) -> bool {
        let mut pos = skip_ws(b, pos);
        // `AM`, `am.`, `a.m.`, `a.m` and the `P` forms, not
        // followed by another letter (`amps` is not a marker).
        let marker = |b: &[u8], pos: usize| -> Option<usize> {
            let first = *b.get(pos)?;
            if !matches!(first, b'A' | b'a' | b'P' | b'p') {
                return None;
            }
            let mut end = pos + 1;
            if b.get(end) == Some(&b'.') {
                end += 1;
            }
            if !b.get(end).is_some_and(|c| c.eq_ignore_ascii_case(&b'M')) {
                return None;
            }
            end += 1;
            if b.get(end) == Some(&b'.') {
                end += 1;
            }
            (!b.get(end).is_some_and(u8::is_ascii_alphabetic)).then_some(end)
        };
        if let Some(end) = marker(b, pos) {
            pos = skip_ws(b, end);
        }
        zone(b, pos) || zone_abbrev(b, pos)
    }
    /// A time at `pos` plus its [`tail`]: colon-separated
    /// (`HH:MM`, seconds and fraction optional) or any other
    /// plainly-stated spelling a hand-edited store might use —
    /// a signed component, whitespace around a separator or
    /// between components, another separator (`.`, `h`, `-`,
    /// `_`, `/`, `,`), an `m`/`s` component suffix, an extra,
    /// empty or trailing component, or a compact/hour-only
    /// form (`0915`, `091500`, `09`). Component ranges are not
    /// judged here, exactly as for the date part.
    fn time(b: &[u8], pos: usize) -> bool {
        let mut pos = skip_ws(b, pos);
        if matches!(b.get(pos), Some(b'+' | b'-')) {
            pos += 1;
        }
        if digits(b, &mut pos) == 0 {
            return false;
        }
        let mut components = 1;
        loop {
            let save = pos;
            let after_ws = skip_ws(b, pos);
            let separated = match b.get(after_ws) {
                Some(c) if matches!(c, b':' | b'.' | b',' | b'-' | b'_' | b'/' | b'h' | b'H') => {
                    pos = skip_ws(b, after_ws + 1);
                    true
                }
                // Whitespace itself separates the components
                // (`09 15`); the tail attempt below still gets
                // its chance when what follows is not a number.
                Some(c) if after_ws > save && c.is_ascii_digit() => {
                    pos = after_ws;
                    true
                }
                _ => false,
            };
            if !separated {
                pos = save;
                break;
            }
            if matches!(b.get(pos), Some(b'+' | b'-')) {
                pos += 1;
            }
            // Digits may be empty: an empty component (`09::15`)
            // or a trailing separator (`09:15:`, `09:15.`).
            digits(b, &mut pos);
            components += 1;
            // An `m`/`s` suffix on the minute/second component
            // (`09h15m`, `09:15:30s`); digits straight after it
            // are the next component (`09h15m30`).
            let suffix = match components {
                2 => Some(b'M'),
                _ => Some(b'S'),
            };
            if suffix.is_some_and(|sfx| b.get(pos).is_some_and(|c| c.eq_ignore_ascii_case(&sfx))) {
                pos += 1;
                if b.get(pos).is_some_and(u8::is_ascii_digit) {
                    digits(b, &mut pos);
                    components += 1;
                }
            }
        }
        if components >= 3 && b.get(pos).is_some_and(|c| c.eq_ignore_ascii_case(&b'S')) {
            // Trailing second unit after `09h15m30`.
            pos += 1;
        }
        if components == 1 && matches!(b.get(pos), Some(b'h' | b'H')) {
            // Hour-only with its unit (`9h`).
            pos += 1;
        }
        tail(b, pos)
    }
    /// What may follow the date part: the end, a zone, or a
    /// `T`/`t`/whitespace/comma/`_`/`@`-separated time (the
    /// separator may itself be surrounded by whitespace, and
    /// the time may be compact or hour-only after any date).
    fn after_date(b: &[u8], pos: usize) -> bool {
        match b.get(pos) {
            None => true,
            Some(b'T' | b't') => time(b, pos + 1),
            Some(c) if ws_len(b, pos) > 0 || matches!(c, b',' | b'_' | b'@') => {
                let mut start = pos;
                loop {
                    let n = ws_len(b, start);
                    if n > 0 {
                        start += n;
                    } else if matches!(b.get(start), Some(b',' | b'_' | b'@')) {
                        start += 1;
                    } else {
                        break;
                    }
                }
                match b.get(start) {
                    Some(b'T' | b't') => time(b, start + 1),
                    Some(c) if c.is_ascii_digit() || matches!(c, b'+' | b'-') => time(b, start),
                    _ => zone(b, start) || zone_abbrev(b, start),
                }
            }
            _ => zone(b, pos) || zone_abbrev(b, pos),
        }
    }

    /// End of a month-name date at the start of `b`, or `None`
    /// when the string does not state one: an optional weekday
    /// prefix, then three components in any order — one English
    /// month name (full or abbreviated) and two numbers (a
    /// 1-2 digit day, optionally with an ordinal suffix, and a
    /// 2- or 4-digit year) — joined by whitespace, commas, `-`,
    /// `/`, `.` or `_` in any mix, or written adjacently
    /// (`30Feb2099`). An unknown month word, a missing
    /// component, or a number that is neither day- nor
    /// year-shaped is not a stated date.
    fn textual_date_end(b: &[u8]) -> Option<usize> {
        const MONTHS: &[&str] = &[
            "january",
            "jan",
            "february",
            "feb",
            "march",
            "mar",
            "april",
            "apr",
            "may",
            "june",
            "jun",
            "july",
            "jul",
            "august",
            "aug",
            "september",
            "sep",
            "sept",
            "october",
            "oct",
            "november",
            "nov",
            "december",
            "dec",
        ];
        const WEEKDAYS: &[&str] = &[
            "monday",
            "mon",
            "tuesday",
            "tue",
            "tues",
            "wednesday",
            "wed",
            "thursday",
            "thu",
            "thur",
            "thurs",
            "friday",
            "fri",
            "saturday",
            "sat",
            "sunday",
            "sun",
        ];
        fn alpha_end(b: &[u8], mut pos: usize) -> usize {
            while b.get(pos).is_some_and(u8::is_ascii_alphabetic) {
                pos += 1;
            }
            pos
        }
        fn word_in(b: &[u8], start: usize, end: usize, words: &[&str]) -> bool {
            words
                .iter()
                .any(|w| b[start..end].eq_ignore_ascii_case(w.as_bytes()))
        }
        let mut pos = 0;
        // Optional weekday prefix (`Mon, `, `Monday `).
        if b.first().is_some_and(u8::is_ascii_alphabetic) {
            let end = alpha_end(b, 0);
            if word_in(b, 0, end, WEEKDAYS) {
                match b.get(end) {
                    Some(c) if c.is_ascii_whitespace() || *c == b',' => {
                        pos = end;
                        while b
                            .get(pos)
                            .is_some_and(|c| c.is_ascii_whitespace() || *c == b',')
                        {
                            pos += 1;
                        }
                    }
                    Some(b'-') => pos = end + 1,
                    _ => return None,
                }
            }
        }
        let mut months = 0;
        let mut numbers: Vec<(usize, bool)> = Vec::new();
        let mut last_was_month = false;
        for component in 0..3 {
            if component > 0 {
                while b.get(pos).is_some_and(|c| {
                    c.is_ascii_whitespace() || matches!(c, b',' | b'-' | b'/' | b'.' | b'_')
                }) {
                    pos += 1;
                }
            }
            match b.get(pos) {
                Some(c) if c.is_ascii_digit() => {
                    let n = digits(b, &mut pos);
                    // Ordinal day suffix (`30th`), not followed
                    // by another letter (`30thx` is garbage).
                    let suffix = b.get(pos..pos + 2);
                    let ordinal = suffix.is_some_and(|sfx| {
                        ["st", "nd", "rd", "th"]
                            .iter()
                            .any(|s| sfx.eq_ignore_ascii_case(s.as_bytes()))
                    }) && !b.get(pos + 2).is_some_and(u8::is_ascii_alphabetic);
                    if ordinal {
                        pos += 2;
                    }
                    numbers.push((n, ordinal));
                    last_was_month = false;
                }
                Some(c) if c.is_ascii_alphabetic() => {
                    let end = alpha_end(b, pos);
                    if !word_in(b, pos, end, MONTHS) {
                        return None;
                    }
                    months += 1;
                    pos = end;
                    last_was_month = true;
                }
                _ => return None,
            }
        }
        // Abbreviation dot on a trailing month (`2099 30 Feb.`).
        if last_was_month && b.get(pos) == Some(&b'.') {
            pos += 1;
        }
        if months != 1 || numbers.len() != 2 {
            return None;
        }
        let (a, a_ordinal) = numbers[0];
        let (c, c_ordinal) = numbers[1];
        if (a_ordinal && a > 2) || (c_ordinal && c > 2) {
            return None;
        }
        // One number is the day (1-2 digits), the other the
        // year (2 or 4 digits); two short numbers are a day
        // and a short year in some order.
        let day_and_year = (a <= 2 && matches!(c, 2 | 4)) || (c <= 2 && matches!(a, 2 | 4));
        day_and_year.then_some(pos)
    }
    /// Whether `b` states an ISO week date (`2099-W06-1`,
    /// `2099W061`, separators may mix) or ordinal date
    /// (`2099-060`, compact `2099060`), with the usual optional
    /// time/zone after it.
    fn week_or_ordinal_date(b: &[u8]) -> bool {
        if b.len() < 5 || !b[..4].iter().all(u8::is_ascii_digit) {
            return false;
        }
        // Compact ordinal `yyyyDDD`: exactly seven digits.
        if b[4..7].iter().all(u8::is_ascii_digit) && !b.get(7).is_some_and(u8::is_ascii_digit) {
            return after_date(b, 7);
        }
        let (sep, mut pos) = match b[4] {
            b'-' | b'/' | b'.' | b'_' => (true, 5),
            _ => (false, 4),
        };
        if matches!(b.get(pos), Some(b'W' | b'w')) {
            pos += 1;
            if sep {
                let week = digits(b, &mut pos);
                if !(1..=2).contains(&week) {
                    return false;
                }
                if matches!(b.get(pos), Some(b'-' | b'/' | b'.' | b'_')) {
                    pos += 1;
                    let weekday = digits(b, &mut pos);
                    if !(1..=2).contains(&weekday) {
                        return false;
                    }
                }
            } else {
                // Compact: exactly two week digits, then an
                // optional one-digit weekday.
                if !b
                    .get(pos..pos + 2)
                    .is_some_and(|w| w.iter().all(u8::is_ascii_digit))
                {
                    return false;
                }
                pos += 2;
                if b.get(pos).is_some_and(u8::is_ascii_digit) {
                    pos += 1;
                }
            }
            return after_date(b, pos);
        }
        // Extended ordinal `yyyy-DDD` (separator may vary).
        if sep {
            let start = pos;
            if digits(b, &mut pos) == 3 {
                return after_date(b, start + 3);
            }
        }
        false
    }

    let b = s.as_bytes();
    if let Some(end) = textual_date_end(b) {
        return after_date(b, end);
    }
    if week_or_ordinal_date(b) {
        return true;
    }
    let mut pos = 0;
    // A signed year (`+2099-…`, `-2099-…`) is still a stated date.
    if matches!(b.first(), Some(b'+' | b'-')) && b.get(1).is_some_and(u8::is_ascii_digit) {
        pos = 1;
    }
    let first = digits(b, &mut pos);
    if first == 0 {
        return false;
    }
    // Compact `yyyyMMdd`, alone or with a time/zone after it.
    if first == 8 && pos == s.len() {
        return true;
    }
    if first == 8 && !matches!(b.get(pos), Some(b'-' | b'/' | b'.')) {
        return after_date(b, pos);
    }
    // Three numeric components; the two separators may differ
    // (`2099/02-30` states a date just as plainly).
    fn separator(b: &[u8], pos: usize) -> Option<(u8, usize)> {
        match b.get(pos) {
            Some(c @ (b'-' | b'/' | b'.' | b'_' | b':')) => Some((*c, pos + 1)),
            Some(c) if c.is_ascii_whitespace() => {
                let mut end = pos;
                while b.get(end).is_some_and(u8::is_ascii_whitespace) {
                    end += 1;
                }
                Some((b' ', end))
            }
            _ => None,
        }
    }
    let Some((sep1, next)) = separator(b, pos) else {
        return false;
    };
    pos = next;
    let second = digits(b, &mut pos);
    let Some((sep2, next)) = separator(b, pos) else {
        return false;
    };
    if second == 0 {
        return false;
    }
    pos = next;
    let third = digits(b, &mut pos);
    if third == 0 {
        return false;
    }
    if sep1 != b'-' || sep2 != b'-' {
        // Non-dash: require a recognisable year component and
        // 1-2 digit day/month components, so `1.2.3` and other
        // dotted numbers stay non-date garbage. A purely
        // colon-separated triple needs the year first, so a
        // bare time (`09:15:00`) stays garbage; a purely
        // whitespace-separated triple needs a 4-digit year, so
        // three loose numbers with a short last component do
        // not count either.
        let year_first = first == 4 && second <= 2 && third <= 2;
        let year_last = third == 4 && first <= 2 && second <= 2;
        let short_year_last = third == 2 && first <= 2 && second <= 2;
        let recognised = if sep1 == b':' && sep2 == b':' {
            year_first
        } else if sep1 == b' ' && sep2 == b' ' {
            year_first || year_last
        } else {
            year_first || year_last || short_year_last
        };
        if !recognised {
            return false;
        }
    }
    after_date(b, pos)
}
impl ScheduledMacros {
    /// Platform store: `<config>/OpenMacroRecorder/scheduled.json`.
    /// `None` when the platform has no config dir (`StorePath` would
    /// still produce a path; we treat it like an unwritable store).
    pub fn platform_default() -> Option<Self> {
        eng::config_dir().map(|d| Self::at_path(d.join(SCHEDULED_FILE)))
    }

    /// Store rooted at an explicit path (tests, portable installs).
    pub fn at_path(store_path: PathBuf) -> Self {
        Self {
            all: Vec::new(),
            unparsed: Vec::new(),
            base_all: Vec::new(),
            base_unparsed: Vec::new(),
            wrapper: None,
            store_path,
        }
    }

    pub fn store_path(&self) -> &Path {
        &self.store_path
    }

    /// `Load()`: deserialize the JSON array and append to `all`.
    /// Missing/unreadable file is a no-op. Entries are parsed ONE BY
    /// ONE: the previous whole-array deserialize let a single
    /// wrong-typed entry (hand-edited or version-skewed store)
    /// silently discard EVERY schedule, and the next `save()` then
    /// overwrote the file without them — permanent data loss with no
    /// log (same blast-radius class settings/recent/license already
    /// fixed per-field/per-entry in `settings_store`). An entry that
    /// fails to parse is kept verbatim in `unparsed`, warned about,
    /// and re-emitted by [`save`](Self::save). A wrapped array
    /// (`{"entries":[...]}`) loads its entries and keeps the
    /// wrapper key spelling and sibling keys verbatim across
    /// save; a lone entry object heals to the bare array; any other
    /// non-array shape is warned about and left untouched (and
    /// [`save`](Self::save) refuses to overwrite it — see
    /// [`ScheduledStoreShape::Unrecognized`]).
    /// Note the Avalonia `Load` does NOT `Clear()` first (the the desktop UI
    /// variant did); calling `load` twice duplicates entries, verbatim.
    pub fn load(&mut self) {
        let text = match eng::read_store_text(&self.store_path) {
            Ok(text) => text,
            Err(e) => {
                if e.kind() == io::ErrorKind::NotFound {
                    // No store on disk: the merge base is empty,
                    // so a later save replays everything this
                    // object holds as additions.
                    self.base_all.clear();
                    self.base_unparsed.clear();
                    self.wrapper = None;
                }
                return;
            }
        };
        let entries = match eng::parse_store_value(&text).map(scheduled_store_shape) {
            Some(ScheduledStoreShape::Entries(entries, wrapper)) => {
                self.wrapper = wrapper;
                entries
            }
            Some(ScheduledStoreShape::Empty) => {
                self.wrapper = None;
                openrecorder_engine::err_line!(
                    "openrecorder: {} is not a JSON array of scheduled macros; \
                     leaving it untouched",
                    crate::bounded_path_line(&self.store_path)
                );
                return;
            }
            _ => {
                openrecorder_engine::err_line!(
                    "openrecorder: {} is not a JSON array of scheduled macros; \
                     leaving it untouched",
                    crate::bounded_path_line(&self.store_path)
                );
                return;
            }
        };
        let mut unparseable = 0_usize;
        let mut disk_all = Vec::new();
        let mut disk_unparsed = Vec::new();
        for entry in entries {
            match parse_scheduled_entry(&entry) {
                Ok(m) => {
                    disk_all.push(m.clone());
                    self.all.push(m);
                }
                Err(e) => {
                    unparseable += 1;
                    // Cap the per-entry reports: a corrupt store
                    // can carry arbitrarily many bad entries, and
                    // echoing each one floods the log at every
                    // startup; the summary below states the total.
                    if unparseable <= 8 {
                        openrecorder_engine::err_line!(
                            "openrecorder: keeping unparseable scheduled-macro entry \
                             in {} ({}); it will not run until fixed",
                            crate::bounded_path_line(&self.store_path),
                            crate::bounded_error_line(&e)
                        );
                    }
                    disk_unparsed.push(entry.clone());
                    self.unparsed.push(entry);
                }
            }
        }
        // The merge base is what disk held, not what this object
        // accumulated (`load` appends without clearing): entries
        // pushed by hand before the load stay additions, and a
        // second load does not turn the duplicated entries into
        // base state a save would then preserve as duplicates.
        self.base_all = disk_all;
        self.base_unparsed = disk_unparsed;
        if unparseable > 8 {
            openrecorder_engine::err_line!(
                "openrecorder: keeping {} unparseable scheduled-macro entries \
                 in {} in total; they will not run until fixed",
                unparseable,
                crate::bounded_path_line(&self.store_path)
            );
        }
    }

    /// `Save()`: create the directory and write compact JSON
    /// (`JsonSerializer.Serialize(All)` — the Avalonia variant is not
    /// indented), followed by any `unparsed` entries preserved
    /// verbatim from [`load`](Self::load) so a save never silently
    /// deletes a schedule this build could not parse. Errors are
    /// returned for the caller to log.
    ///
    /// The write is a locked three-way merge, not a blind
    /// snapshot overwrite: `all` is typically a snapshot loaded
    /// before a dialog sat open or an OS registration ran, and
    /// another of this app's processes (GUI vs launcher heal
    /// sweep vs a second copy) may have registered or removed
    /// an entry in between. Overwriting with the stale snapshot
    /// lost that update — an orphaned OS task nothing lists,
    /// heals or removes, or a removed schedule resurrected.
    /// Under [`acquire_scheduler_lock`] (the same bounded
    /// advisory lock the applied-marker sidecar uses; on Unix
    /// both flock the config directory, so they also exclude
    /// each other) the store is re-read and only this object's
    /// delta against its load/save base is replayed onto the
    /// fresh entries: additions upsert by task slot (or exact
    /// file spelling), removals drop exact matches. When disk
    /// still matches the base the snapshot is written verbatim,
    /// so single-process behaviour — duplicate entries
    /// included — is unchanged. A store that cannot be re-read
    /// as entries (corrupt, unreadable) falls back to the
    /// snapshot write, with the `.bak` preserve below still
    /// guarding its bytes — except an unrecognized top-level
    /// shape, which is refused outright (see the guard in
    /// `save_with_lock_timeout`); a lock that times out or cannot be
    /// taken falls back to the same merge unlocked, warned,
    /// rather than dropping the save. Nothing under the lock
    /// records/removes an applied marker or saves again, so
    /// there is no nesting to deadlock: every caller
    /// (`register`, `remove`, the `apply_all` prune) reaches
    /// `save` only after its marker updates have released the
    /// lock. On success `all`/`unparsed` and the merge base
    /// become the merged state actually written. The wrapper
    /// follows the same fresh-disk rule: when the on-disk
    /// document is a wrapper its key spelling and sibling keys
    /// are written back verbatim (a foreign sibling edit, wrap
    /// or unwrap after load wins; deleting every entry keeps
    /// them), a bare array stays bare, and only the
    /// corrupt/unreadable fallback reuses the loaded wrapper.
    pub fn save(&mut self) -> io::Result<()> {
        self.save_with_lock_timeout(SCHEDULER_LOCK_TIMEOUT)
    }

    /// [`save`](Self::save) with an explicit lock wait, so
    /// tests can exercise the timeout fallback without waiting
    /// out the production bound.
    fn save_with_lock_timeout(&mut self, lock_timeout: StdDuration) -> io::Result<()> {
        if let Some(dir) = self.store_path.parent() {
            if !dir.as_os_str().is_empty() {
                fs::create_dir_all(dir)?;
            }
        }
        // Held across the re-read/merge/write below; `None` is
        // the unlocked fallback, not a failure.
        let _lock = acquire_scheduler_lock(&self.store_path, lock_timeout);
        #[cfg(any(unix, windows))]
        if _lock.is_none() {
            openrecorder_engine::err_line!(
                "openrecorder: could not lock {} for the scheduled-macro \
                 save; saving without the cross-process lock, so a \
                 concurrent schedule change may be overwritten",
                crate::bounded_path_line(&self.store_path)
            );
        }
        // A strictly parseable document in a shape this build
        // does not understand is refused, not
        // `.bak`-overwritten (see
        // [`ScheduledStoreShape::Unrecognized`]): the error
        // surfaces through the caller (`register`'s save_error,
        // `remove`'s result, the prune log) and the file stays
        // exactly as the user left it. Judged on the current
        // disk bytes under the lock, so a foreign edit into
        // such a shape after load is refused too. Strict parse
        // only: a document the salvage repair had to fix up
        // (`{not json`) is corrupt, not intentional, and keeps
        // the `.bak` recovery below with the empty shapes; an
        // unreadable file is left to the preserve /
        // atomic-write guards, which already refuse to destroy
        // bytes nobody read.
        if let Ok(text) = eng::read_store_text(&self.store_path) {
            let strict = serde_json::from_str::<serde_json::Value>(
                text.strip_prefix('\u{feff}').unwrap_or(&text),
            )
            .ok();
            if let Some(ScheduledStoreShape::Unrecognized) = strict.map(scheduled_store_shape) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "{} is not a JSON array of scheduled macros \
                         (unrecognized top-level shape); refusing to \
                         overwrite it — fix or move the file, then \
                         schedule again",
                        crate::bounded_path_line(&self.store_path)
                    ),
                ));
            }
        }
        let MergedScheduledStore {
            all,
            unparsed,
            wrapper,
            disk_is_wrapper,
        } = self.merged_with_disk();
        // A rescued single-entry store (see `load`) and a
        // valid-shaped but lossy one (a case-variant field
        // spelling, an unknown `Frequency`, wrong-typed fields)
        // would lose content
        // on this save; preserve its bytes before replacing it,
        // like the other stores. The predicate lives in the
        // engine, shared with the shared writer, so a direct
        // write that never ran this preserve step is judged
        // the same way. A wrapper document is judged as the
        // object it is, with only its entry array checked for
        // lossiness: its key spelling and siblings are written
        // back verbatim, so a clean wrapper needs no `.bak`
        // (a duplicate key anywhere in it still gets one from
        // the preserve step's duplicate scan).
        if disk_is_wrapper {
            eng::settings_store::preserve_store_before_save(
                &self.store_path,
                eng::StoreShape::Object,
                scheduled_wrapper_document_is_lossy,
            );
        } else {
            eng::settings_store::preserve_store_before_save(
                &self.store_path,
                eng::StoreShape::Array,
                eng::settings_store::scheduled_document_is_lossy,
            );
        }
        let mut values: Vec<serde_json::Value> = Vec::with_capacity(all.len() + unparsed.len());
        for m in &all {
            values.push(
                serde_json::to_value(m)
                    .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?,
            );
        }
        values.extend(unparsed.iter().cloned());
        let json = match &wrapper {
            Some(wrapper) => {
                let mut document = wrapper.siblings.clone();
                document.insert(wrapper.key.clone(), serde_json::Value::Array(values));
                serde_json::Value::Object(document).to_string()
            }
            None => serde_json::Value::Array(values).to_string(),
        };
        eng::write_json_atomic(&self.store_path, &json)?;
        self.base_all = all.clone();
        self.base_unparsed = unparsed.clone();
        self.all = all;
        self.unparsed = unparsed;
        self.wrapper = wrapper;
        Ok(())
    }

    /// The store [`save`](Self::save) should write: this
    /// object's delta against its merge base replayed onto the
    /// entries currently on disk, under the wrapper currently
    /// on disk (see `save`). Falls back to the in-memory
    /// snapshot under the loaded wrapper when the on-disk
    /// store cannot be re-read as entries — the preserve step
    /// in `save` still `.bak`-guards those bytes, exactly as
    /// the pre-merge snapshot write did.
    fn merged_with_disk(&self) -> MergedScheduledStore {
        let Some((disk_all, disk_unparsed, disk_wrapper)) = self.read_disk_entries() else {
            // Corrupt/unreadable disk: snapshot entries under
            // the loaded wrapper, so its siblings survive too.
            return MergedScheduledStore {
                all: self.all.clone(),
                unparsed: self.unparsed.clone(),
                wrapper: self.wrapper.clone(),
                disk_is_wrapper: false,
            };
        };
        let disk_is_wrapper = disk_wrapper.is_some();
        if disk_all == self.base_all && disk_unparsed == self.base_unparsed {
            // Nobody else wrote entries since the base: write
            // the snapshot verbatim (duplicates and order
            // included), under the wrapper currently on disk —
            // a foreign sibling-only edit still wins.
            return MergedScheduledStore {
                all: self.all.clone(),
                unparsed: self.unparsed.clone(),
                wrapper: disk_wrapper,
                disk_is_wrapper,
            };
        }
        let (added, removed) = entry_delta(&self.base_all, &self.all);
        let mut merged = disk_all;
        // Additions upsert first, in place of the first entry
        // they replace, so a re-registration keeps its slot
        // position and a concurrent same-slot registration is
        // replaced (its OS task was overwritten by this
        // process's apply) rather than kept as a duplicate.
        // Identity here is task slot or exact file spelling:
        // probing fresh spellings for same-file identity under
        // the lock could stall on a dead share, and a
        // differently-spelled same-file entry that survives is
        // pruned (with its OS task) by the next `apply_all`
        // superseded sweep, as before.
        for entry in &added {
            let slot = task_name(entry);
            let replaces = |e: &ScheduledMacro| {
                task_names_same_slot(&task_name(e), &slot) || e.file == entry.file
            };
            match merged.iter().position(|e| replaces(e)) {
                Some(i) => {
                    // Unknown/future keys of the replaced disk
                    // entries ride along (the added entry's own
                    // keys win): a concurrent newer build's
                    // entry content must not be dropped just
                    // because this process re-registered the
                    // same slot from an older snapshot.
                    let mut replacement = entry.clone();
                    let mut inherited = serde_json::Map::new();
                    for old in merged.iter().filter(|e| replaces(e)) {
                        for (k, v) in &old.extra {
                            inherited.insert(k.clone(), v.clone());
                        }
                    }
                    for (k, v) in &replacement.extra {
                        inherited.insert(k.clone(), v.clone());
                    }
                    replacement.extra = inherited;
                    merged[i] = replacement;
                    let mut seen = false;
                    merged.retain(|e| {
                        if !replaces(e) {
                            return true;
                        }
                        if seen {
                            return false;
                        }
                        seen = true;
                        true
                    });
                }
                None => merged.push(entry.clone()),
            }
        }
        // Removals drop exact matches only: a concurrent
        // re-registration of the same slot with a different
        // schedule is not the entry this object removed, and
        // dropping it would orphan its OS task.
        if !removed.is_empty() {
            let mut drop_counts: HashMap<String, usize> = HashMap::new();
            for entry in &removed {
                *drop_counts.entry(entry_key(entry)).or_default() += 1;
            }
            merged.retain(|e| match drop_counts.get_mut(&entry_key(e)) {
                Some(count) if *count > 0 => {
                    *count -= 1;
                    false
                }
                _ => true,
            });
        }
        let (added_unparsed, removed_unparsed) = value_delta(&self.base_unparsed, &self.unparsed);
        let mut merged_unparsed = disk_unparsed;
        if !removed_unparsed.is_empty() {
            let mut drop_counts: HashMap<String, usize> = HashMap::new();
            for entry in &removed_unparsed {
                *drop_counts.entry(entry.to_string()).or_default() += 1;
            }
            merged_unparsed.retain(|e| match drop_counts.get_mut(&e.to_string()) {
                Some(count) if *count > 0 => {
                    *count -= 1;
                    false
                }
                _ => true,
            });
        }
        merged_unparsed.extend(added_unparsed);
        MergedScheduledStore {
            all: merged,
            unparsed: merged_unparsed,
            wrapper: disk_wrapper,
            disk_is_wrapper,
        }
    }

    /// Entries currently on disk, split parsed/unparsed exactly
    /// as [`load`](Self::load) splits them but without its
    /// warnings (the merge re-read must not re-report entries
    /// the load already reported), plus the wrapper around
    /// them when the document has one. `None` when the store
    /// exists but cannot be read as entries; a missing store
    /// is an empty, unwrapped one.
    fn read_disk_entries(
        &self,
    ) -> Option<(
        Vec<ScheduledMacro>,
        Vec<serde_json::Value>,
        Option<ScheduledWrapper>,
    )> {
        let text = match eng::read_store_text(&self.store_path) {
            Ok(text) => text,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                return Some((Vec::new(), Vec::new(), None));
            }
            Err(_) => return None,
        };
        // Same shape rescue as `load`, so a foreign edit into a
        // wrapped/single-entry document merges instead of
        // falling back to the snapshot; an empty shape is an
        // empty store. Unrecognized/corrupt stays `None` (the
        // save guard refuses the former, the `.bak` preserve
        // covers the latter).
        let (entries, wrapper) = match eng::parse_store_value(&text).map(scheduled_store_shape) {
            Some(ScheduledStoreShape::Entries(entries, wrapper)) => (entries, wrapper),
            Some(ScheduledStoreShape::Empty) => (Vec::new(), None),
            _ => return None,
        };
        let mut all = Vec::new();
        let mut unparsed = Vec::new();
        for entry in entries {
            match parse_scheduled_entry(&entry) {
                Ok(m) => all.push(m),
                Err(_) => unparsed.push(entry),
            }
        }
        Some((all, unparsed, wrapper))
    }

    /// `SchedulerDialog` OK click: apply the OS task, then upsert the
    /// entry (same task name — the file's basename — or the same file
    /// under another spelling replaces the previous one) and save.
    /// Returns the apply outcome and whether
    /// the store save landed ([`RegisterOutcome`]).
    pub fn register(&mut self, entry: &ScheduledMacro, env: &SchedulerEnv) -> RegisterOutcome {
        let _mutation = scheduler_mutation_lock();
        // ONE bounded identity/presence probe for the new entry plus
        // every stored spelling (see [`sched_file_keys`]): a stored
        // entry on a dead network share must not hang the dialog OK
        // inside a pairwise canonicalise, and the new file's
        // presence check shares the same budget instead of probing
        // again in `apply`.
        let mut spellings: Vec<&str> = self.all.iter().map(|e| e.file.as_str()).collect();
        spellings.push(entry.file.as_str());
        let keys = sched_file_keys_for_store(&spellings, &self.store_path);
        let presence = sched_presence(&keys, &entry.file);
        let outcome = self.apply_with_presence(entry, env, presence);
        // `btnOK_Click` -> `Apply(m)` THROWS on a plist write failure,
        // so the upsert+`Save` below never runs and the entry is NOT
        // persisted. `SkippedMissingFile` is not an exception — the
        // entry still saves in C#.
        if matches!(outcome, ApplyOutcome::Failed(_)) {
            return RegisterOutcome {
                apply: outcome,
                save_error: None,
            };
        }
        // Upsert key is the OS task name (file basename), NOT the full
        // path: two `.mcr` files sharing a basename map to ONE schtasks
        // task / launchd plist (`Path.GetFileName(file) + " - Macro"`),
        // so keeping both entries would leave a permanent phantom whose
        // registration is always overwritten by the other (F5/b2q).
        // Keying by task name keeps `scheduled.json` 1:1 with the OS
        // tasks — the store is a port invention (the specified behaviour has no
        // list), so there is no C# upsert semantics to contradict.
        // The same FILE under a differently-spelled path (symlink with
        // another basename, `./` detour) is also replaced, not kept
        // alongside: its task name differs, so keying on the name
        // alone registered a second OS task running the same macro
        // twice. A displaced entry whose task name differs from the
        // new one still has its old OS registration installed, so it
        // is removed below — dropping only the store entry would
        // orphan a task nothing lists, heals or removes.
        let new_task_name = task_name(entry);
        let replaces = |e: &ScheduledMacro| {
            task_names_same_slot(&task_name(e), &new_task_name)
                || same_sched_file_with_keys(&keys, &e.file, &entry.file)
                // An entry an older build stored under this
                // macro's healed spelling (CR/LF/padding/quotes
                // mangled) is this schedule too, when the healed
                // spelling provably names no regular file now;
                // a real namesake there is kept (see
                // [`healed_schedule_twin`]). Its slot differs, so
                // it flows through the displaced-removal path
                // below like a same-file alias.
                || healed_schedule_twin(&keys, &e.file, &entry.file)
        };
        let displaced: Vec<ScheduledMacro> = self
            .all
            .iter()
            .filter(|e| replaces(e) && !task_names_same_slot(&task_name(e), &new_task_name))
            .cloned()
            .collect();
        // Whether this registration replaces a same-slot entry:
        // when the new file is proven missing, `apply` installed
        // nothing, so that slot's old registration is still the
        // replaced macro's (handled below).
        let replaced_same_slot = self
            .all
            .iter()
            .any(|e| task_names_same_slot(&task_name(e), &new_task_name));
        // Slots still owned by entries this registration keeps: a
        // displaced entry sharing one of those slots (same
        // basename, different file) does not own that slot's
        // registration — the kept entry does, exactly the guard
        // the `apply_all` superseded sweep applies. Removing it
        // here silently unscheduled the kept macro (and dropped
        // its marker) until a later startup healed it.
        let kept_slots: Vec<String> = self
            .all
            .iter()
            .filter(|e| !replaces(e))
            .map(task_name)
            .collect();
        // The fresh dialog entry carries no unknown/future
        // keys; inherit the replaced entries' so re-scheduling
        // a macro does not silently delete content a newer
        // build (or a hand edit) stored on it. The new entry's
        // own keys, when present, win.
        let mut entry = entry.clone();
        let mut inherited = serde_json::Map::new();
        for old in self.all.iter().filter(|e| replaces(e)) {
            for (k, v) in &old.extra {
                inherited.insert(k.clone(), v.clone());
            }
        }
        for (k, v) in &entry.extra {
            inherited.insert(k.clone(), v.clone());
        }
        entry.extra = inherited;
        match self.all.iter().position(|e| replaces(e)) {
            Some(i) => {
                self.all[i] = entry.clone();
                // Drop any further duplicates of the same task name
                // or file (hand-edited store, or one written before
                // the upsert key became the task name): a stale
                // duplicate left behind differs from the applied-spec
                // marker, so the next `apply_all` would re-apply the
                // OLD schedule over this fresh registration on every
                // startup.
                let mut seen = false;
                self.all.retain(|e| {
                    if !replaces(e) {
                        return true;
                    }
                    if seen {
                        return false;
                    }
                    seen = true;
                    true
                });
            }
            None => self.all.push(entry.clone()),
        }
        // A displaced entry whose OS removal could not be confirmed
        // is kept in the store, ahead of the winner: dropping it
        // (and its marker) here orphaned the old task firing at the
        // stale schedule alongside the new one, with nothing left
        // that lists or retries it. Kept as a superseded entry,
        // the next `apply_all` retries the removal through the
        // superseded sweep (and tombstones it once done).
        let mut unremoved: Vec<ScheduledMacro> = Vec::new();
        let mut removed_slots: Vec<String> = Vec::new();
        for old in displaced {
            let old_slot = task_name(&old);
            if kept_slots
                .iter()
                .any(|slot| task_names_same_slot(slot, &old_slot))
            {
                // The slot registration belongs to a kept entry;
                // if it still carries the displaced spec, that
                // entry's marker mismatch makes the next
                // `apply_all` overwrite it with the kept schedule.
                continue;
            }
            if removed_slots
                .iter()
                .any(|slot| task_names_same_slot(slot, &old_slot))
            {
                continue;
            }
            removed_slots.push(old_slot);
            if !self.remove_os_registration(&old, env) {
                openrecorder_engine::err_line!(
                    "openrecorder: could not remove the previous scheduled \
                     task for {}; the macro may run at both schedules until \
                     the removal succeeds at a later startup",
                    crate::bounded_display_line(&old.file)
                );
                unremoved.push(old);
            }
        }
        for (i, old) in unremoved.into_iter().enumerate() {
            self.all.insert(i, old);
        }
        // Proven-missing new file replacing a same-slot schedule:
        // `apply` installed nothing, so without this the replaced
        // macro's registration kept firing at its old schedule
        // while the dialog reported no task was created. Remove
        // the slot registration (and marker, so the saved entry
        // heals at the next startup once the file appears) on the
        // marker-gated backends. macOS keeps the plist: its
        // `apply_all` gate is plist existence, so removing it
        // would also remove the only heal path — the stale plist
        // firing until re-scheduled is the accepted residual
        // there. An unverifiable file (`presence == None`) never
        // deletes on a guess.
        if cfg!(any(windows, target_os = "linux"))
            && outcome == ApplyOutcome::SkippedMissingFile
            && presence == Some(false)
            && replaced_same_slot
            && !self.remove_os_registration(&entry, env)
        {
            openrecorder_engine::err_line!(
                "openrecorder: could not remove the replaced scheduled \
                 task for {}; the previous schedule may keep running \
                 until the removal succeeds at a later startup",
                crate::bounded_display_line(&entry.file)
            );
        }
        // A save failure here must NOT collapse into plain success:
        // for `Applied` the OS task already exists and will fire, but
        // without the store entry the app cannot list/heal/remove it
        // (orphan); for `SkippedMissingFile`/`UnsupportedPlatform` the
        // entry the UI claims was saved was not. Surface it in the
        // outcome (see [`RegisterOutcome`] for why no rollback).
        let save_error = match self.save() {
            Ok(()) => None,
            Err(e) => {
                openrecorder_engine::err_line!(
                    "openrecorder: cannot save scheduled macros: {}",
                    crate::bounded_error_line(&e)
                );
                Some(crate::bounded_error_line(&e))
            }
        };
        RegisterOutcome {
            apply: outcome,
            save_error,
        }
    }

    /// Startup path — `MainWindow` ctor: `Load()` then `ApplyAll()`.
    /// Loads the platform store (when present) and re-registers every
    /// entry. Returns the store for callers that need it; `None` when the
    /// platform store path is unavailable.
    pub fn load_and_apply_all() -> Option<Self> {
        let Some(mut store) = Self::platform_default() else {
            // No config dir: every persisted schedule silently stays
            // un-healed. Say so once instead of looking like a clean
            // startup (the dialog OK path already surfaces this).
            openrecorder_engine::err_line!(
                "openrecorder: no config directory for scheduled macros; \
                 saved schedules were not checked at startup"
            );
            return None;
        };
        store.load();
        let env = SchedulerEnv::platform_default();
        store.apply_all(&env);
        // Startup is not the only heal opportunity any more: keep
        // retrying unconfirmed expired-OneTime removals (and
        // OneTimes that expire while this process stays open) on
        // a background sweep, so a GUI left open for days cannot
        // leave a leftover registration to fire late.
        Self::start_onetime_heal_retry();
        Some(store)
    }

    /// Start the in-process expired-OneTime heal sweep, once per
    /// process. The recorder starts it from
    /// [`load_and_apply_all`](Self::load_and_apply_all); the
    /// launcher — which never runs `apply_all` and can stay open
    /// for days — starts it directly. Each sweep reloads the
    /// store and runs only the heal
    /// ([`heal_expired_onetime_entries`](Self::heal_expired_onetime_entries)):
    /// it never registers, re-arms, or runs a macro, and a
    /// confirmed removal tombstones exactly as at startup, after
    /// which sweeps make no OS calls for that entry. While a
    /// removal stays unconfirmed the retry backs off
    /// ([`onetime_heal_retry_delay`]); otherwise the sweep wakes
    /// every 15 minutes so a OneTime expiring mid-process is
    /// still cleaned up. The thread is detached and dies with
    /// the process.
    pub fn start_onetime_heal_retry() {
        static STARTED: AtomicBool = AtomicBool::new(false);
        if STARTED.swap(true, Ordering::SeqCst) {
            return;
        }
        let Some(exe) = heal_retry_exe() else {
            // Launcher without its sibling recorder binary: the
            // recorded spec fingerprints name the recorder exe,
            // so sweeping as the launcher could misjudge a
            // pending rolled-forward OneTime. Stay startup-only
            // rather than guess.
            STARTED.store(false, Ordering::SeqCst);
            return;
        };
        let spawned = std::thread::Builder::new()
            .name("onetime-heal-retry".to_string())
            .spawn(move || {
                // First retry soon after startup: the usual
                // unconfirmed removal is a transient backend
                // failure (cron/schtasks service still coming up).
                std::thread::sleep(StdDuration::from_secs(60));
                let mut pending_streak = 0u32;
                loop {
                    let pending = Self::platform_default().map_or(0, |mut store| {
                        store.load();
                        let mut env = SchedulerEnv::platform_default();
                        env.exe = exe.clone();
                        store.heal_expired_onetime_entries(&env)
                    });
                    pending_streak = if pending > 0 {
                        pending_streak.saturating_add(1)
                    } else {
                        0
                    };
                    std::thread::sleep(onetime_heal_retry_delay(pending_streak));
                }
            });
        if let Err(e) = spawned {
            STARTED.store(false, Ordering::SeqCst);
            openrecorder_engine::err_line!(
                "openrecorder: could not start the scheduled-macro heal retry thread: {}; \
                 expired one-time tasks will be retried at the next startup",
                crate::bounded_error_line(&e)
            );
        }
    }

    /// Heal-only sweep over the store: remove every expired
    /// OneTime registration (without running or re-arming it),
    /// exactly as `apply_all`'s heal step does, but registering
    /// nothing. Returns how many expired entries still have an
    /// unconfirmed removal, so the caller can back off.
    ///
    /// Superseded duplicates are skipped with the same rule as
    /// `apply_all` (only the last entry for a task slot / file
    /// owns the OS registration), so an expired duplicate can
    /// never delete a later entry's live registration. Unlike
    /// the startup heal, the sweep only acts on a trusted marker
    /// (see [`heal_expired_onetime`](Self::heal_expired_onetime)):
    /// it runs unattended for the process lifetime, so a marker
    /// recorded for a different entry/exe is left for the next
    /// startup `apply_all` to judge instead of falling back to
    /// the picked candidate here.
    pub fn heal_expired_onetime_entries(&self, env: &SchedulerEnv) -> usize {
        if !self.all.iter().any(|m| m.frequency == Frequency::OneTime) {
            return 0;
        }
        let _mutation = scheduler_mutation_lock();
        let spellings: Vec<&str> = self.all.iter().map(|e| e.file.as_str()).collect();
        let keys = sched_file_keys_for_store(&spellings, &self.store_path);
        let mut pending = 0;
        for (i, m) in self.all.iter().enumerate() {
            if m.frequency != Frequency::OneTime {
                continue;
            }
            if self.all[i + 1..].iter().any(|later| {
                task_names_same_slot(&task_name(later), &task_name(m))
                    || same_sched_file_with_keys(&keys, &later.file, &m.file)
            }) {
                continue;
            }
            if self.heal_expired_onetime(m, env, true) == HealOutcome::RemovalUnconfirmed {
                pending += 1;
            }
        }
        pending
    }

    /// Startup-heal warning for one [`apply_all`](Self::apply_all)
    /// outcome, or `None` when the entry re-registered cleanly.
    /// `apply_all` used to discard the outcome entirely, so a
    /// schedule whose macro file had moved, whose backend install
    /// failed (no cron, schtasks refusal, unwritable plist), or
    /// that cannot run on this platform died silently at every
    /// startup — the user only found out when the macro never ran
    /// (or, for a missing file, when the stale OS task fired at a
    /// path that no longer exists).
    fn apply_all_outcome_warning(m: &ScheduledMacro, outcome: &ApplyOutcome) -> Option<String> {
        // `m.file` comes from the store and `Failed` can embed an
        // OS error: render the whole warning as one bounded
        // escaped line so neither can forge log lines or flood
        // the log. Ordinary warnings render exactly as before.
        let warning = match outcome {
            ApplyOutcome::Applied => None,
            ApplyOutcome::SkippedMissingFile => Some(format!(
                "openrecorder: scheduled macro {} was not re-registered at startup: \
                 macro file not found; an existing scheduled task, if any, is unchanged",
                m.file
            )),
            ApplyOutcome::UnsupportedPlatform => Some(format!(
                "openrecorder: scheduled macro {} will not run: \
                 scheduled tasks are not supported on this platform",
                m.file
            )),
            ApplyOutcome::Failed(e) => Some(format!(
                "openrecorder: scheduled macro {} could not be re-registered \
                 at startup: {e}; it may not run until it is scheduled again",
                m.file
            )),
        };
        warning.map(|w| crate::bounded_display_line(&w))
    }

    /// apply_all gate: should `apply` run for this entry at startup?
    ///
    /// - **macOS**: the LaunchAgent plist IS the registration, so an
    ///   absent plist is a user-deleted agent and is NOT resurrected.
    ///   A present plist is probed semantically
    ///   ([`launchd_plist_drift`]): a proven difference in an
    ///   app-owned field heals, a `Disabled` agent is user intent and
    ///   never heals back on, and a serialisation variant (reordered
    ///   keys, `plutil` formatting, extra user keys) or an
    ///   unparseable/binary plist trusts the recorded marker — the
    ///   same conservative verdict as the Windows/Linux probes. A
    ///   stale marker (edited entry, moved exe, legacy install with
    ///   no marker) still applies; [`write_launchd`] then skips the
    ///   rewrite when the plist already matches semantically, so
    ///   that path only records the marker.
    /// - **Windows**: the gate is a spec-marker check —
    ///   [`schtasks_spec_is_current`] compares the entry+exe
    ///   fingerprint recorded at the last successful `/create`
    ///   ([`record_schtasks_marker`]). An unchanged spec is skipped
    ///   entirely: no per-launch `/create /f`, so the schtasks
    ///   repetition anchor is not reset on every app start / `/a /c`
    ///   firing, and a user-deleted task stays deleted (b2q — the
    ///   Windows analogue of the macOS plist probe + identical-plist
    ///   skip). A changed entry (edited `scheduled.json`, moved exe)
    ///   still re-registers — the heal path is preserved. The marker
    ///   cannot see the OS side, though: a same-slot race between
    ///   two processes can leave the task holding the loser's
    ///   schedule while store+marker agree on the winner, so an
    ///   unchanged spec additionally probes the installed task
    ///   ([`schtasks_os_task_mismatch`](Self::schtasks_os_task_mismatch))
    ///   and re-registers only on a PROVEN difference; absent or
    ///   unreadable still trusts the marker.
    /// - **Linux**: same shape as Windows — the cron-spec marker
    ///   ([`cron_spec_is_current`]) plus the installed-block probe
    ///   ([`cron_os_block_mismatch`](Self::cron_os_block_mismatch)):
    ///   an unchanged spec with a matching (or absent/unreadable)
    ///   block is skipped and a user-deleted block stays deleted; a
    ///   present block that provably differs heals. A block whose
    ///   job line the user commented out is disabled intent, like
    ///   the macOS `Disabled` agent: it never heals back on here,
    ///   whatever else drifted or changed in the store — explicit
    ///   re-scheduling (`register`/`apply`) still re-enables it.
    ///   Unlike Windows
    ///   the probe is batched: every block lives in the one user
    ///   crontab, so `cron_snapshot` carries a single `crontab -l`
    ///   capture shared by every gate in this `apply_all` pass
    ///   (filled lazily on the first probe, invalidated by
    ///   `apply_all` whenever it mutates the crontab itself).
    ///   Windows has no scoped batch form to share: this app's
    ///   tasks live in the Task Scheduler root folder (the task
    ///   name is the bare `<basename> - Macro`, no app folder),
    ///   and `schtasks /query` takes `/tn` as one specific task
    ///   by full path and name — no wildcards, no folder
    ///   enumeration form. Without `/tn`, `/query /xml` dumps
    ///   every task definition on the machine as concatenated
    ///   XML, which would blow the capture bound on a typical
    ///   install; falling back to the per-task queries then
    ///   pays for the full dump AND the probes it was meant to
    ///   replace, so it is not a saving either. Moving the tasks
    ///   into an app folder would not create a scoped schtasks
    ///   query (and would orphan/double-fire every existing
    ///   root task until migrated); the remaining batch routes
    ///   — one PowerShell `Export-ScheduledTask` pass, or COM
    ///   task-folder enumeration — need real-Windows evidence
    ///   first (exported-XML dialect vs the `/query /xml` one
    ///   the verdict is tuned to, absent-vs-denied error
    ///   mapping, stdout encoding, and startup cost against a
    ///   handful of `schtasks` spawns) before they can replace
    ///   the probe without risking a false mismatch — and a
    ///   `/create /f` on every launch. Until then the per-task
    ///   query stays: one bounded capture per marker-current
    ///   entry, scoped to exactly that entry's task.
    /// - **other platforms**: always `true`; `apply` reports
    ///   [`ApplyOutcome::UnsupportedPlatform` anyway.
    fn apply_all_gate(
        &self,
        m: &ScheduledMacro,
        env: &SchedulerEnv,
        cron_snapshot: &mut Option<Option<String>>,
    ) -> bool {
        if cfg!(target_os = "macos") {
            let path = Self::plist_path(m, &env.launchd_dir);
            match fs::read(&path) {
                Ok(bytes) => match launchd_plist_drift(
                    &bytes,
                    m,
                    &env.exe,
                    self.recorded_onetime_boundary(m),
                ) {
                    // Disabled is user intent, like a deleted agent:
                    // startup heal must not re-enable it, whatever
                    // else drifted or changed in the store. Explicit
                    // re-scheduling (`register`/`apply`) still does.
                    LaunchdPlistDrift::Disabled => false,
                    LaunchdPlistDrift::Mismatch => true,
                    // Matching or unknown shape: only a stale marker
                    // needs the apply (to record it / migrate a
                    // legacy plist); a current marker trusts the
                    // plist exactly as the user left it.
                    LaunchdPlistDrift::Match | LaunchdPlistDrift::Unknown => {
                        !self.launchd_spec_is_current(m, env)
                    }
                },
                // Absent: user-deleted, stays deleted. Present but
                // unreadable: trust a current marker; a stale one
                // applies and the atomic replace may still land.
                Err(_) => path.exists() && !self.launchd_spec_is_current(m, env),
            }
        } else if cfg!(windows) {
            !self.schtasks_spec_is_current(m, env) || self.schtasks_os_task_mismatch(m, env)
        } else if cfg!(target_os = "linux") {
            // Disabled (commented-out job line) wins over a stale
            // marker too, exactly like the macOS arm above: the
            // probe therefore runs even when the spec changed.
            !self.cron_os_block_disabled(m, env, cron_snapshot)
                && (!self.cron_spec_is_current(m, env)
                    || self.cron_os_block_mismatch(m, env, cron_snapshot))
        } else {
            true
        }
    }

    /// `ApplyAll()` — the startup heal path (`load_and_apply_all`).
    ///
    /// The reference behaviour has NO startup re-registration at all:
    /// scheduled tasks live in Windows Task Scheduler and persist (or
    /// stay deleted) without the app's involvement. The cross-platform design port's
    /// `ApplyAll` exists to heal drift (moved exe, edited entry), so we
    /// keep it — gated per-platform by [`apply_all_gate`]. On macOS a
    /// missing plist means the user deleted the LaunchAgent (or it was
    /// never written); on Windows the recorded-spec marker means an
    /// unchanged `/create` is not re-emitted at all, so a user-deleted
    /// task stays deleted AND the schtasks repetition anchor survives
    /// every app start (b2q — pre-fix every launch re-`/create /f`-ed
    /// every entry, resurrecting deletions when elevated and resetting
    /// `/st`/`/sd` clocks).
    /// Explicit (re)scheduling via [`ScheduledMacros::register`] /
    /// [`ScheduledMacros::apply`] is unaffected and still writes.
    ///
    /// OneTime entries whose picked start has already passed are skipped
    /// outright ([`onetime_pick_passed`]): their registered task either
    /// already fired or is still pending at the date it was registered
    /// with, and re-applying can only roll `onetime_start` forward to a
    /// fresh "now+1min" boundary — rewriting the plist / re-`/create`
    /// `/f`-ing the schtasks task and firing the "once" macro again
    /// ~1 minute after EVERY app start, forever (w10-registry-equiv).
    /// The reference behaviour never re-registers at startup, so a fired
    /// Once-task stays fired. A OneTime whose pick is still in the
    /// future produces a byte-identical spec and is unaffected.
    ///
    /// Skipping alone left the dead registration installed forever,
    /// though: a cron block missed while the machine was off only
    /// self-deletes at its next ANNUAL invocation (and a pre-bound
    /// `cron2:` block would RUN a year late), a launchd plist with a
    /// past calendar date never fires but stays loaded, and an
    /// expired schtasks task lingers. [`Self::heal_expired_onetime`]
    /// therefore removes the OS registration once its effective
    /// boundary is more than the run window in the past — without
    /// running the macro — and logs that it did so.
    pub fn apply_all(&mut self, env: &SchedulerEnv) {
        let _mutation = scheduler_mutation_lock();
        // ONE bounded probe batch for every stored spelling, shared
        // by the dedup, presence and superseded checks below: the
        // pairwise `same_scheduled_file` this replaces canonicalised
        // both sides of every pair synchronously at startup, so one
        // entry on a dead network share hung the launch (and a
        // healthy store paid O(n^2) canonicalisations). Unknown
        // (timed-out/skipped) spellings are conservatively NOT the
        // same file as anything else and of unknown presence: both
        // entries then apply/keep their registrations — a possible
        // temporary double registration until a later startup can
        // probe the share again (the persisted probe rotation
        // puts this startup's starved spellings first at the
        // next one, so a store too large/slow for one batch
        // still heals instead of starving the same tail) —
        // rather than merging two distinct entries or deleting
        // another entry's registration.
        let spellings: Vec<&str> = self.all.iter().map(|e| e.file.as_str()).collect();
        let keys = sched_file_keys_for_store(&spellings, &self.store_path);
        // Entries whose OS slot is settled after this startup —
        // applied now, gate-skipped as already current, an expired
        // OneTime handled by the heal, or a passed OneTime left
        // pending/fired. The superseded sweep below may only
        // prune a same-slot duplicate behind a settled winner:
        // behind an unsettled one (macro file missing, backend
        // failed) the slot still holds the duplicate's own
        // registration, and pruning it orphaned that registration
        // firing a schedule nothing lists.
        let mut settled = vec![false; self.all.len()];
        // Shared Linux drift-probe snapshot (see `apply_all_gate`):
        // `None` = not read yet / invalidated, `Some(None)` = the
        // one `crontab -l` failed or was unreadable (every gate
        // trusts its marker, exactly the per-entry failure
        // verdict), `Some(Some(text))` = the captured crontab.
        // Lazily filled on the first marker-current entry, so a
        // pass with nothing to probe spawns nothing, and reset
        // after any step below that may have rewritten the
        // crontab (expired-OneTime removal, an `apply`), so a
        // later gate never judges against state this pass itself
        // superseded. Between fills the only intervening work is
        // in-process gate evaluation, so the snapshot is at most
        // that old: drift appearing after the capture is healed
        // at the next startup (the marker is untouched, so it
        // cannot become permanent), and drift fixed or deleted
        // externally after the capture heals through the same
        // idempotent upsert the probe-then-apply race already
        // allowed — the upsert re-reads the crontab under its
        // lock and preserves every other block.
        let mut cron_snapshot: Option<Option<String>> = None;
        for (i, m) in self.all.iter().enumerate() {
            // Duplicate entries already on disk (hand-edited store,
            // one predating the task-name upsert key, or the same
            // file spelled two ways): only the LAST may apply.
            // Applying every duplicate flip-flops the applied-spec
            // marker, so each startup re-installs them all and the
            // stale earlier entry ends up winning over a fresh
            // re-registration. `register` drops duplicates outright
            // (and removes a displaced entry's OS registration);
            // the sweep after this loop does the same here.
            //
            // A proven healed twin ([`healed_schedule_twin`]) is
            // superseded by its verbatim entry wherever the two
            // sit in the store — the verbatim spelling is the
            // schedule `register`/`remove`/prefill keep, so the
            // twin never applies at startup either, and a later
            // twin never supersedes the verbatim entry ahead of
            // it (same slot included: last-wins would install
            // the twin's schedule, or skip the verbatim entry
            // behind a twin whose file is proven missing).
            if self
                .all
                .iter()
                .enumerate()
                .any(|(j, other)| j != i && healed_schedule_twin(&keys, &m.file, &other.file))
                || self.all[i + 1..].iter().any(|later| {
                    !healed_schedule_twin(&keys, &later.file, &m.file)
                        && (task_names_same_slot(&task_name(later), &task_name(m))
                            || same_sched_file_with_keys(&keys, &later.file, &m.file))
                })
            {
                continue;
            }
            // Expired OneTime heal runs BEFORE the gate: the gate
            // deliberately skips unchanged specs (and, on macOS,
            // missing plists), which is exactly the state a missed
            // OneTime registration sits in.
            if m.frequency == Frequency::OneTime
                && self.heal_expired_onetime(m, env, false) != HealOutcome::NotExpired
            {
                // The heal may have removed a crontab block.
                cron_snapshot = None;
                settled[i] = true;
                continue;
            }
            if !self.apply_all_gate(m, env, &mut cron_snapshot) {
                // The gate skips an unchanged spec before `apply`
                // can report a missing macro file, so a renamed /
                // deleted file left its recorded registration
                // firing at a dead path with no startup warning at
                // all on Windows/Linux. The registration itself is
                // left untouched (the file may be on a drive that
                // is only temporarily absent); just say so.
                if let Some(warning) =
                    self.apply_all_gate_skip_warning(m, env, sched_presence(&keys, &m.file))
                {
                    openrecorder_engine::err_line!("{warning}");
                }
                settled[i] = true;
                continue;
            }
            if m.frequency == Frequency::OneTime && onetime_pick_passed(m) {
                settled[i] = true;
                continue;
            }
            // Never discard the outcome: a failed heal is the
            // difference between "schedule works" and "macro
            // silently never runs" (see `apply_all_outcome_warning`).
            let presence = sched_presence(&keys, &m.file);
            let outcome = self.apply_with_presence(m, env, presence);
            // The apply may have rewritten the crontab (even a
            // failed install can have landed before reporting);
            // the next gate re-probes instead of trusting the
            // pre-apply snapshot.
            cron_snapshot = None;
            // Unknown presence already logged its own distinct
            // line in `apply_with_presence`; the generic
            // "macro file not found" warning would be a guess.
            let warning = if presence.is_none() && outcome == ApplyOutcome::SkippedMissingFile {
                None
            } else {
                Self::apply_all_outcome_warning(m, &outcome)
            };
            if let Some(warning) = warning {
                openrecorder_engine::err_line!("{warning}");
            }
            settled[i] = outcome == ApplyOutcome::Applied;
        }
        // A superseded entry whose task name DIFFERS from the
        // winner's (the same file under a symlink/other spelling,
        // registered before same-file identity or hand-edited into
        // the store) still has its own OS task installed: merely
        // skipping it above left that task firing the macro at the
        // stale schedule alongside the winner's, forever.
        // `register` already removes such a displaced entry's
        // registration for exactly this reason; do the same here,
        // after the winners have applied. The delete itself only
        // ever targets this app's own registration for the stored
        // entry — the marker-delimited crontab block, the
        // `<basename> - Macro` task, or the launchd plist — the
        // same targets `register`/`remove` delete unconditionally
        // for a displaced entry. Never remove when a later entry
        // shares this entry's task slot — that task is the later
        // entry's registration, not this one's.
        //
        // Once a displaced entry's registration is confirmed gone
        // (or owned by a later same-slot entry), the entry itself
        // is pruned from the store and the store saved: leaving it
        // behind made the duplicate permanent bookkeeping — it
        // resurrected at its stale schedule if the winner ever
        // left the store, and every later heal depended on the
        // applied-spec tombstone surviving. An entry whose
        // removal cannot be confirmed is kept (and logged) so the
        // next startup retries, exactly like `register`'s
        // unremoved displaced entries. Identity-unknown pairs are
        // never displaced (see `same_sched_file_with_keys`), so
        // nothing is removed or pruned on a guess.
        //
        // The sweep runs back-to-front so a chain resolves in one
        // pass: an entry pruned here settles its slot for earlier
        // duplicates sharing it. A same-slot duplicate is pruned
        // only behind a SETTLED later entry (see `settled` above)
        // — behind an unsettled winner the slot registration is
        // still this entry's, so it is kept (superseded, never
        // applied) until a startup where the winner settles, and
        // its slot is likewise never removed out from under the
        // unsettled entry sharing it.
        //
        // A proven healed twin is the one exception to
        // last-wins: its verbatim entry wins wherever it sits,
        // so a later twin neither takes nor settles the verbatim
        // entry's slot, and the twin itself is pruned like a
        // same-file spelling — removing its registration, or
        // pruning without removal when a settled verbatim entry
        // already owns the shared slot (a gate-skipped verbatim
        // entry is settled, so a user-deleted/disabled
        // registration is never removed out from under it).
        // Behind an UNSETTLED verbatim entry sharing the slot
        // the slot registration is removed with the twin: it
        // points at the proven-missing healed spelling, and the
        // verbatim entry stays to retry its own registration
        // at the next startup. A slot taken by any other later
        // entry still keeps the twin, exactly as above, so
        // another macro's registration is never removed here.
        let mut prune = vec![false; self.all.len()];
        for i in (0..self.all.len()).rev() {
            let m = &self.all[i];
            let later = &self.all[i + 1..];
            let is_twin = self
                .all
                .iter()
                .enumerate()
                .any(|(j, other)| j != i && healed_schedule_twin(&keys, &m.file, &other.file));
            let slot_taken = later.iter().any(|e| {
                !healed_schedule_twin(&keys, &e.file, &m.file)
                    && task_names_same_slot(&task_name(e), &task_name(m))
            });
            // The slot is taken by a later entry that is neither
            // this entry's twin nor its verbatim winner: that
            // entry's registration must not be removed here.
            let slot_taken_by_other = later.iter().any(|e| {
                !healed_schedule_twin(&keys, &e.file, &m.file)
                    && !healed_schedule_twin(&keys, &m.file, &e.file)
                    && task_names_same_slot(&task_name(e), &task_name(m))
            });
            let slot_settled = later.iter().enumerate().any(|(j, e)| {
                settled[i + 1 + j]
                    && !healed_schedule_twin(&keys, &e.file, &m.file)
                    && task_names_same_slot(&task_name(e), &task_name(m))
            });
            let same_file = later
                .iter()
                .any(|e| same_sched_file_with_keys(&keys, &e.file, &m.file));
            if slot_settled {
                // A settled later entry owns the OS slot; this
                // entry has no registration of its own to remove.
                openrecorder_engine::err_line!(
                    "openrecorder: scheduled macro {} is superseded by a later \
                     entry for the same scheduled task; removing the duplicate \
                     entry so only the later schedule remains",
                    crate::bounded_display_line(&m.file)
                );
                prune[i] = true;
                settled[i] = true;
            } else if slot_taken && (!is_twin || slot_taken_by_other) {
                openrecorder_engine::err_line!(
                    "openrecorder: scheduled macro {} is superseded by a later \
                     entry for the same scheduled task, but that entry could \
                     not be registered yet; keeping the duplicate entry so \
                     its scheduled task is not orphaned",
                    crate::bounded_display_line(&m.file)
                );
            } else if is_twin {
                // A settled verbatim entry sharing this slot
                // already owns its registration; anything else
                // in the slot is this twin's own.
                let settled_verbatim_owns_slot = self.all.iter().enumerate().any(|(j, other)| {
                    j != i
                        && settled[j]
                        && healed_schedule_twin(&keys, &m.file, &other.file)
                        && task_names_same_slot(&task_name(other), &task_name(m))
                });
                openrecorder_engine::err_line!(
                    "openrecorder: scheduled macro {} is superseded by the \
                     verbatim entry for the same file; removing the duplicate \
                     entry so only the verbatim schedule remains",
                    crate::bounded_display_line(&m.file)
                );
                prune[i] =
                    settled_verbatim_owns_slot || self.remove_superseded_registration(m, env);
                settled[i] = prune[i];
            } else if same_file {
                openrecorder_engine::err_line!(
                    "openrecorder: scheduled macro {} is superseded by a later \
                     entry for the same file; removing its scheduled task so \
                     the macro does not run at both schedules",
                    crate::bounded_display_line(&m.file)
                );
                prune[i] = self.remove_superseded_registration(m, env);
                settled[i] = prune[i];
            }
        }
        if prune.iter().any(|&p| p) {
            let mut idx = 0;
            self.all.retain(|_| {
                let keep = !prune[idx];
                idx += 1;
                keep
            });
            if let Err(e) = self.save() {
                openrecorder_engine::err_line!(
                    "openrecorder: removed duplicate scheduled entries but \
                     could not save scheduled macros: {}; the duplicates \
                     will be cleaned up again at the next startup",
                    crate::bounded_error_line(&e)
                );
            }
        }
    }

    /// Startup warning for an entry the apply_all gate skipped, or
    /// `None` when there is nothing to report: the macro file is
    /// gone but a registration for it is on record, so the OS task
    /// will fire at a path that does not exist. Without this the
    /// dedup gate hid the missing file entirely on Windows/Linux
    /// (the entry spec is unchanged by a rename, so `apply` — and
    /// its `SkippedMissingFile` warning — never ran).
    fn apply_all_gate_skip_warning(
        &self,
        m: &ScheduledMacro,
        env: &SchedulerEnv,
        presence: Option<bool>,
    ) -> Option<String> {
        // An invalid Hourly interval or a nonexistent `FirstRun`
        // date with a recorded registration warns even when the
        // file is present: the gate skipped `apply`, so nothing
        // else this startup says the recorded task may be an
        // every-minute floor, a clamped-ceiling cadence, or a
        // parse-failure fallback installed by an older build (or
        // a schedule the edited entry no longer states). The
        // registration is left untouched —
        // removing it here would also destroy the previous
        // schedule when the entry was hand-edited into
        // invalidity — but it must not stay silent. Without a
        // recorded registration nothing fires, so there is
        // nothing to warn about.
        let invalid = invalid_hourly_interval(m)
            .map(|e| (e, "a valid interval"))
            .or_else(|| invalid_first_run(m).map(|e| (e, "a real date")));
        if let Some((error, remedy)) = invalid {
            if !self.os_registration_recorded(m, env) {
                return None;
            }
            return Some(crate::bounded_display_line(&format!(
                "openrecorder: scheduled macro {} has an {error}; its existing \
                 scheduled task is unchanged — schedule it again with {remedy}",
                m.file
            )));
        }
        // Only a PROVEN-missing file warns: `presence` is `None`
        // when the bounded probe could not verify the spelling
        // (dead share / probe budget spent), and claiming "not found"
        // then would be a guess. The registration is left
        // untouched either way.
        if presence != Some(false) || !self.os_registration_recorded(m, env) {
            return None;
        }
        Self::apply_all_outcome_warning(m, &ApplyOutcome::SkippedMissingFile)
    }

    /// Remove `m`'s OS registration, returning whether it is
    /// confirmed gone. Marker bookkeeping is the caller's: each
    /// caller records a different outcome (superseded/expired
    /// tombstone, or dropping the marker), and only on `true`.
    ///
    /// Linux confirms through the crontab script's exit status
    /// (removing an absent block still succeeds), so a failed
    /// removal — no `crontab` binary, say — is unconfirmed.
    /// Windows probes task existence by exit code
    /// (`schtasks /query /tn <name>`): absent is confirmed gone
    /// with no delete at all (a bare `/delete` also fails for an
    /// absent task, indistinguishable from a refused delete),
    /// present is deleted, and a refused/unknown probe or delete
    /// is unconfirmed. On macOS the agent is unloaded and the
    /// plist removed; its absence afterwards is the confirmation,
    /// so an unremovable plist stays unconfirmed. A platform with
    /// no backend confirms nothing.
    fn remove_registration_confirmed(&self, m: &ScheduledMacro, env: &SchedulerEnv) -> bool {
        if cfg!(target_os = "macos") {
            self.remove_launchd(m, env);
            !Self::plist_path(m, &env.launchd_dir).exists()
        } else if cfg!(windows) {
            let name = task_name(m);
            match env.runner.try_run_argv(
                "schtasks",
                &["/query".to_string(), "/tn".to_string(), name.clone()],
            ) {
                // Task not found: already gone, nothing to delete.
                Some(false) => true,
                Some(true) => {
                    env.runner.try_run_argv(
                        "schtasks",
                        &[
                            "/delete".to_string(),
                            "/tn".to_string(),
                            name,
                            "/f".to_string(),
                        ],
                    ) == Some(true)
                }
                None => false,
            }
        } else if cfg!(target_os = "linux") {
            env.runner
                .try_run_argv("/bin/sh", &["-c".to_string(), cron_remove_script(m)])
                == Some(true)
        } else {
            false
        }
    }

    /// Remove a superseded entry's OS registration, returning
    /// whether it is confirmed gone (so the caller may prune the
    /// store entry). A confirmed removal leaves the superseded
    /// tombstone in the marker ([`SUPERSEDED_REMOVED_SUFFIX`])
    /// instead of clearing it, so an identical entry re-added
    /// later does not look already applied while its registration
    /// is gone. An unconfirmed removal
    /// ([`Self::remove_registration_confirmed`]) records no
    /// tombstone and is retried at the next startup —
    /// tombstoning it (the previous behaviour) left a refused
    /// task firing alongside the winner forever, only cleanable
    /// by re-registering. On macOS the marker is dropped instead
    /// (the plist's absence is itself the record the gate reads).
    fn remove_superseded_registration(&self, m: &ScheduledMacro, env: &SchedulerEnv) -> bool {
        let confirmed = self.remove_registration_confirmed(m, env);
        if confirmed {
            if cfg!(any(windows, target_os = "linux")) {
                if let Some(spec) = self.platform_spec_key(m, env) {
                    self.record_applied_marker(
                        &task_name(m),
                        &format!("{spec}{SUPERSEDED_REMOVED_SUFFIX}"),
                    );
                }
            } else if cfg!(target_os = "macos") {
                self.remove_applied_marker(&task_name(m));
            }
        } else {
            openrecorder_engine::err_line!(
                "openrecorder: could not remove the superseded scheduled \
                 task for {}; keeping the duplicate entry and will retry \
                 at the next startup",
                crate::bounded_display_line(&m.file)
            );
        }
        confirmed
    }

    /// Whether an OS registration for `m` is on record: the plist
    /// itself on macOS (the launchd gate's probe), the applied-spec
    /// marker on Windows/Linux.
    fn os_registration_recorded(&self, m: &ScheduledMacro, env: &SchedulerEnv) -> bool {
        if cfg!(target_os = "macos") {
            Self::plist_path(m, &env.launchd_dir).exists()
        } else if cfg!(any(windows, target_os = "linux")) {
            self.applied_marker(&task_name(m)).is_some()
        } else {
            false
        }
    }

    /// Remove `m`'s OS registration when its OneTime boundary is
    /// already missed beyond the run window
    /// ([`ONETIME_RUN_WINDOW_DAYS`]). [`HealOutcome::Healed`] /
    /// [`HealOutcome::RemovalUnconfirmed`] mean the entry is fully
    /// handled here and `apply_all` must not apply it;
    /// [`HealOutcome::NotExpired`] means the registration may
    /// still legitimately fire (future pick, a
    /// rolled-forward "run ASAP" boundary still pending, or a late
    /// fire still inside the window) and the normal path decides.
    ///
    /// The effective boundary comes from, in order: the boundary
    /// recorded in the applied-spec marker at registration time
    /// (trusted only when the marker's spec still matches this entry
    /// + exe), the launchd plist's own calendar keys (legacy macOS
    /// registrations recorded no marker), or — legacy Windows/Linux
    /// markers and never-registered entries — the picked candidate
    /// itself. The legacy fallback can in principle cancel a
    /// rolled-forward task registered by an older build less than a
    /// minute before an upgrade + restart; that narrow window is
    /// accepted over leaving a pre-bound cron block installed to run
    /// a year late, and registrations made by this build always
    /// record their boundary.
    ///
    /// The expired tombstone is recorded in the marker (see the
    /// OneTime bookkeeping notes at
    /// [`marker_with_onetime_boundary`]) only once the removal is
    /// confirmed gone ([`Self::remove_registration_confirmed`] —
    /// on Windows an already-deleted task is confirmed by the
    /// existence probe, so it is not retried forever). An
    /// unconfirmed removal leaves the marker untouched, so the
    /// next startup retries instead of the store considering the
    /// entry done while a leftover OS registration can still
    /// fire the macro late. Retries happen at the next startup
    /// and, in a long-lived process, on the periodic heal sweep
    /// ([`Self::heal_expired_onetime_entries`]). Until a retry
    /// succeeds that leftover registration is outside this
    /// process's control and may still fire; the entry is
    /// nevertheless reported handled for this startup, because
    /// falling through to
    /// `apply` would re-register it rolled forward and run the
    /// overdue macro about a minute later. The outcome is logged
    /// either way so a missed macro is never silently dropped.
    /// The store entry is kept; re-scheduling overwrites it.
    ///
    /// With `trusted_marker_only` (the periodic sweep), a marker
    /// whose spec does not match this entry+exe is not judged at
    /// all: the recorded boundary cannot be trusted, and the
    /// picked-candidate fallback could cancel a pending
    /// rolled-forward registration recorded by another exe/copy.
    /// The startup heal (`false`) keeps the legacy fallback.
    fn heal_expired_onetime(
        &self,
        m: &ScheduledMacro,
        env: &SchedulerEnv,
        trusted_marker_only: bool,
    ) -> HealOutcome {
        let Some(spec) = self.platform_spec_key(m, env) else {
            return HealOutcome::NotExpired; // no backend, nothing installed
        };
        let marker = self.applied_marker(&task_name(m));
        if let Some(marker) = &marker {
            if trusted_marker_only && !spec_keys_equivalent(marker_spec_part(marker), &spec) {
                return HealOutcome::NotExpired;
            }
            // Already healed on an earlier start: stay handled (and
            // silent) until the entry/exe changes, which changes the
            // spec and re-opens the decision below.
            if spec_keys_equivalent(marker_spec_part(marker), &spec)
                && marker_onetime_stamp(marker, ONETIME_EXPIRED_SEP).is_some()
            {
                return HealOutcome::Healed;
            }
        }
        let (hh, mm) = parse_time(&m.time);
        let recorded = marker.as_ref().and_then(|marker| {
            spec_keys_equivalent(marker_spec_part(marker), &spec)
                .then(|| marker_onetime_stamp(marker, ONETIME_BOUNDARY_SEP))
                .flatten()
        });
        let boundary = recorded
            .or_else(|| {
                // Legacy macOS: the plist is the boundary record.
                if cfg!(target_os = "macos") {
                    fs::read(Self::plist_path(m, &env.launchd_dir))
                        .ok()
                        .and_then(|bytes| decode_schtasks_xml(&bytes))
                        .and_then(|plist| plist_onetime_boundary(&plist))
                } else {
                    None
                }
            })
            .unwrap_or_else(|| onetime_candidate(m, hh, mm));
        if boundary + Duration::days(ONETIME_RUN_WINDOW_DAYS) >= Local::now().naive_local() {
            return HealOutcome::NotExpired;
        }
        // Expired: remove the OS registration WITHOUT running the
        // macro, mirroring what the cron guard does at its next
        // annual invocation — just now instead of up to a year
        // later (and, for a pre-bound block, instead of running).
        let removed = self.remove_registration_confirmed(m, env);
        if removed {
            self.record_applied_marker(
                &task_name(m),
                &format!("{spec}{ONETIME_EXPIRED_SEP}{}", start_stamp(boundary)),
            );
        }
        openrecorder_engine::err_line!(
            "openrecorder: scheduled macro {} was set to run once at {} and that \
             time has passed; {}",
            crate::bounded_display_line(&m.file),
            boundary.format("%Y-%m-%d %H:%M"),
            if removed {
                "removed its scheduled task without running it".to_string()
            } else {
                "could not confirm removal of its scheduled task; \
                 will keep retrying while the app runs and at the next startup"
                    .to_string()
            }
        );
        if removed {
            HealOutcome::Healed
        } else {
            HealOutcome::RemovalUnconfirmed
        }
    }

    /// `Apply(m)`: skip missing files, then dispatch per-OS.
    pub fn apply(&self, m: &ScheduledMacro, env: &SchedulerEnv) -> ApplyOutcome {
        let _mutation = scheduler_mutation_lock();
        let keys = sched_file_keys(&[m.file.as_str()]);
        self.apply_with_presence(m, env, sched_presence(&keys, &m.file))
    }

    /// [`apply`](Self::apply) with the macro file's presence
    /// already probed by the caller's bounded batch: `Some(true)`
    /// present, `Some(false)` proven missing (or not a regular
    /// file), `None` unverifiable within the probe budget (dead
    /// network share, skip window, batch total ceiling spent
    /// on earlier spellings). Unverifiable is treated like
    /// missing — no new registration is written and any existing one is left
    /// untouched, so the schedule heals on a later startup once
    /// the share answers — but logged distinctly, since the file
    /// may well exist.
    fn apply_with_presence(
        &self,
        m: &ScheduledMacro,
        env: &SchedulerEnv,
        presence: Option<bool>,
    ) -> ApplyOutcome {
        // `File.Exists` early-return — inherited from the reference implementation
        // (`ScheduledMacros.Apply`); false for directories, unlike
        // `Path::exists`.
        match presence {
            Some(true) => {}
            Some(false) => return ApplyOutcome::SkippedMissingFile,
            None => {
                openrecorder_engine::err_line!(
                    "openrecorder: could not verify scheduled macro {} within the \
                     probe budget (unresponsive filesystem?); leaving any existing \
                     scheduled task unchanged",
                    crate::bounded_display_line(&m.file)
                );
                return ApplyOutcome::SkippedMissingFile;
            }
        }
        // An invalid Hourly interval installs nothing and
        // reports `Failed` (so `register` persists no phantom and
        // `apply_all` warns and moves on to the next entry)
        // instead of flooring to an every-minute task or clamping
        // to the backend's ceiling cadence — see
        // [`invalid_hourly_interval`]. Any existing
        // registration is left untouched, like the missing-file
        // arm above: on a failed re-register it is still the
        // previous schedule, and the gate-skip warning covers a
        // recorded registration for the invalid entry itself.
        if let Some(error) = invalid_hourly_interval(m) {
            return ApplyOutcome::Failed(error);
        }
        // A `FirstRun` naming a date/time that does not exist
        // installs nothing and reports `Failed` for the same
        // reason instead of silently taking the parse-failure
        // fallback (OneTime ~5 minutes out, recurring with no
        // start boundary) on every backend — see
        // [`invalid_first_run`]. Existing registrations and the
        // gate-skip warning follow the interval arm above.
        if let Some(error) = invalid_first_run(m) {
            return ApplyOutcome::Failed(error);
        }
        let (hh, mm) = parse_time(&m.time);
        // ONE effective OneTime boundary computation, shared by the
        // backend spec and the recorded marker: computing it again
        // inside the backend could straddle a minute boundary for a
        // rolled-forward past pick, and the expiry heal would then
        // judge a boundary the OS task was never registered with.
        let onetime = (m.frequency == Frequency::OneTime).then(|| onetime_start(m, hh, mm));
        if cfg!(target_os = "macos") {
            match self.write_launchd(m, hh, mm, env, onetime) {
                Ok(()) => {
                    self.record_launchd_marker(m, env, onetime);
                    ApplyOutcome::Applied
                }
                Err(e) => ApplyOutcome::Failed(format!(
                    "cannot write launchd plist: {}",
                    crate::bounded_error_line(&e)
                )),
            }
        } else if cfg!(windows) {
            match self.write_schtasks(m, hh, mm, env, onetime) {
                Some(true) => {
                    self.record_schtasks_marker(m, env, onetime);
                    ApplyOutcome::Applied
                }
                // schtasks reported failure (nonzero exit / spawn
                // error) — the `RegisterTaskDefinition` throw analogue:
                // `register` must NOT persist the entry (b2q/K13), and
                // no marker is recorded, so `apply_all` retries.
                Some(false) => ApplyOutcome::Failed("schtasks /create failed".to_string()),
                // Status unknown (runner cannot report one, or the
                // child's status could not be reaped): the task may
                // never have registered, so this is a failure too —
                // recording `Applied` + the dedup marker here masked
                // the failure forever (APP-3). No marker => retried
                // on the next `apply_all`/startup.
                None => {
                    ApplyOutcome::Failed("schtasks /create status unknown; will retry".to_string())
                }
            }
        } else if cfg!(target_os = "linux") {
            match self.write_crontab(m, hh, mm, env, onetime) {
                // The interval cannot be expressed as a cron schedule
                // at all — fail loudly (and, via `register`, do NOT
                // persist a phantom entry) instead of running the
                // macro at the wrong cadence.
                Err(e) => ApplyOutcome::Failed(e),
                // `crontab` reported failure (nonzero exit / spawn
                // error — e.g. no cron installed): same
                // `RegisterTaskDefinition` throw analogue as the
                // schtasks arm.
                Ok(Some(false)) => ApplyOutcome::Failed(
                    "crontab failed to install the scheduled task (is cron installed?)".to_string(),
                ),
                // Status unknown: same APP-3 masking fix as the
                // schtasks arm — fail without recording the dedup
                // marker so the next `apply_all` retries.
                Ok(None) => {
                    ApplyOutcome::Failed("crontab install status unknown; will retry".to_string())
                }
                Ok(Some(true)) => {
                    self.record_cron_marker(m, env, onetime);
                    ApplyOutcome::Applied
                }
            }
        } else {
            ApplyOutcome::UnsupportedPlatform
        }
    }

    /// `Remove(m)` — used by nothing in the specified behaviour UI (there is no
    /// unschedule dialog) but kept for compatibility/tests.
    ///
    /// Also drops the entry from the store and saves: leaving it in
    /// `scheduled.json` while deleting the OS task + applied-spec
    /// marker made the next `apply_all` resurrect the schedule the
    /// user just removed (Windows/Linux gate is the marker).
    ///
    /// When the OS removal cannot be confirmed (backend failure or
    /// unknown status — the mirror of the apply-side unknown-status
    /// rule), the entry and its marker are KEPT and an error is
    /// returned: dropping them orphaned a still-installed task
    /// firing forever, with nothing left that lists it or could
    /// retry the delete. Keeping the marker also keeps the
    /// `apply_all` gate closed, so the kept entry is not
    /// re-registered meanwhile. On Windows an already-gone task is
    /// confirmed by the existence probe
    /// ([`Self::remove_registration_confirmed`]), so only a
    /// refused/unknown probe or delete keeps the entry. A
    /// store-save failure is likewise returned so the caller
    /// knows the entry may reappear (retrying `remove` is
    /// idempotent: removing an absent registration still
    /// confirms).
    pub fn remove(&mut self, m: &ScheduledMacro, env: &SchedulerEnv) -> io::Result<()> {
        let _mutation = scheduler_mutation_lock();
        // Every registration of this macro goes with it: entries
        // sharing `m`'s slot AND same-file aliases under another
        // basename (hand-edited store, or one predating same-file
        // identity), each with its own OS task. Removing only the
        // slot left the alias task firing the macro after removal.
        // Identity comes from the same bounded probe batch as
        // `register`/`apply_all`; an unverifiable spelling is
        // conservatively not the same file and is kept.
        let mut spellings: Vec<&str> = self.all.iter().map(|e| e.file.as_str()).collect();
        spellings.push(m.file.as_str());
        let keys = sched_file_keys_for_store(&spellings, &self.store_path);
        let name = task_name(m);
        let is_target = |e: &ScheduledMacro| {
            task_names_same_slot(&task_name(e), &name)
                || same_sched_file_with_keys(&keys, &e.file, &m.file)
                // The healed twin an older build stored for this
                // macro goes with it, under the same proof as
                // `register` (see [`healed_schedule_twin`]): a
                // real namesake at the healed spelling is kept.
                || healed_schedule_twin(&keys, &e.file, &m.file)
        };
        // One removal per distinct slot among the targets (plus
        // `m`'s own slot, which may have a registration even when
        // no store entry matches). A slot a kept entry also
        // shares is that entry's registration, not a target's —
        // the same guard as the superseded sweep — so it is
        // settled without deleting anything.
        let kept_slots: Vec<String> = self
            .all
            .iter()
            .filter(|e| !is_target(e))
            .map(task_name)
            .collect();
        let mut representatives: Vec<ScheduledMacro> = vec![m.clone()];
        for e in self.all.iter().filter(|e| is_target(e)) {
            if !representatives
                .iter()
                .any(|r| task_names_same_slot(&task_name(r), &task_name(e)))
            {
                representatives.push(e.clone());
            }
        }
        let mut unconfirmed_slots: Vec<String> = Vec::new();
        for rep in &representatives {
            let slot = task_name(rep);
            if kept_slots
                .iter()
                .any(|kept| task_names_same_slot(kept, &slot))
            {
                continue;
            }
            if !self.remove_os_registration(rep, env) {
                unconfirmed_slots.push(slot);
            }
        }
        // Drop every target whose slot removal confirmed; a target
        // on an unconfirmed slot stays (with its marker) so the
        // removal can be retried, and the failure surfaces.
        self.all.retain(|e| {
            !is_target(e)
                || unconfirmed_slots
                    .iter()
                    .any(|slot| task_names_same_slot(slot, &task_name(e)))
        });
        self.save()?;
        if unconfirmed_slots.is_empty() {
            Ok(())
        } else {
            Err(io::Error::other(format!(
                "could not confirm removal of the scheduled task for {}; \
                 entry kept so removal can be retried",
                crate::bounded_display_line(&m.file)
            )))
        }
    }

    /// Remove only `m`'s OS registration (task/plist/cron block and
    /// its applied-spec marker), leaving the store untouched —
    /// `register` uses this for a displaced same-file entry whose
    /// task name differs from the new registration's.
    ///
    /// Returns whether the registration is confirmed gone. The
    /// applied-spec marker is dropped only then: clearing it after
    /// an unconfirmed delete (missing `crontab`, refused
    /// `schtasks /delete`, unremovable plist) destroyed the only
    /// record that the task may still be installed, so no later
    /// path could retry the removal. A platform with no backend
    /// confirms nothing — a marker recorded by another OS sharing
    /// the home directory must not be dropped here.
    fn remove_os_registration(&self, m: &ScheduledMacro, env: &SchedulerEnv) -> bool {
        let removed = self.remove_registration_confirmed(m, env);
        if removed {
            // Drop the marker too (boundary/tombstone included): a
            // re-added identical entry must not inherit stale
            // bookkeeping from the removed registration, nor look
            // "already applied" to the next `apply_all`.
            self.remove_applied_marker(&task_name(m));
        }
        removed
    }

    // ---------------- macOS: launchd ----------------

    fn plist_path(m: &ScheduledMacro, launchd_dir: &Path) -> PathBuf {
        launchd_dir.join(format!("{}.plist", task_name(m)))
    }

    /// `WriteLaunchd` — write the plist then
    /// `launchctl unload "<p>" 2>/dev/null; launchctl load "<p>"`.
    /// The binary name repeats after `;`: the runner prepends it
    /// once (`launchctl <args>` under `sh -c`), so a bare `load`
    /// second half is `load: not found` and the agent stays
    /// unloaded until the next login.
    ///
    /// Unlike the specified (which lets `Directory.CreateDirectory`/
    /// `File.WriteAllText` throw), I/O errors are returned so
    /// [`ScheduledMacros::apply`] can surface [`ApplyOutcome::Failed`];
    /// the `launchctl` call itself stays fire-and-forget like `Run`.
    fn write_launchd(
        &self,
        m: &ScheduledMacro,
        hh: i32,
        mm: i32,
        env: &SchedulerEnv,
        onetime: Option<NaiveDateTime>,
    ) -> io::Result<()> {
        // XML 1.0 cannot represent most C0 control characters at
        // all (not even as entities), and a macOS file name may
        // legally contain them: escaping would emit a plist
        // launchd rejects, yet `apply` would report `Applied` and
        // record the dedup marker, so the dead schedule would
        // never be retried or reported. Fail loudly instead, like
        // the cron backend does for newline paths.
        if ![&env.exe, &m.file, &task_name(m)]
            .iter()
            .all(|s| xml_text_is_valid(s))
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "launchd cannot schedule a macro whose path contains \
                 characters XML cannot represent",
            ));
        }
        let dir = &env.launchd_dir;
        fs::create_dir_all(dir)?;
        let plist = launchd_plist_at(m, &env.exe, hh, mm, onetime);
        let path = Self::plist_path(m, dir);
        // Skip the rewrite + `unload;load` when the on-disk plist is
        // already identical: `load` restarts the `StartInterval` clock
        // (and re-anchors `StartCalendarInterval` jobs), and `apply_all`
        // runs on EVERY app start — including inside scheduled
        // firings (`exe "file" /a /c` goes through `run_ui`) — so an
        // unconditional reload reset the Hourly cadence each time
        // (W3-M8/F4). The `TimeTrigger.Repetition` is anchored to
        // `StartBoundary` and unaffected by app restarts.
        // "Identical" is semantic ([`plist_owned_matches`]), not
        // byte-wise: a plist `plutil` reformatted or the user edited
        // (key order, indentation, entity/CDATA spellings, extra
        // keys such as `WorkingDirectory`/`RunAtLoad`/
        // `EnvironmentVariables`) whose app-owned fields still match
        // is left byte-for-byte as it stands — rewriting it would
        // silently delete the user's keys and reset the interval
        // clock for no schedule change. A `Disabled` plist is the
        // one exception: reaching `write_launchd` means an explicit
        // (re)schedule or a proven-drift heal the gate let through,
        // and the rewrite drops `Disabled` (re-enabling the agent);
        // the startup gate itself never lets a disabled agent here.
        let existing = fs::read(&path).ok();
        if existing
            .as_deref()
            .is_some_and(|bytes| bytes == plist.as_bytes())
        {
            return Ok(());
        }
        let existing_text = existing
            .as_deref()
            .filter(|bytes| bytes.len() <= LAUNCHD_PLIST_PROBE_MAX_BYTES)
            .and_then(decode_schtasks_xml);
        let existing_entries = existing_text.as_deref().and_then(parse_launchd_plist);
        let canonical_entries = parse_launchd_plist(&plist);
        if let (Some(entries), Some(canonical)) = (&existing_entries, &canonical_entries) {
            if !plist_is_disabled(entries) && plist_owned_matches(entries, canonical) {
                return Ok(());
            }
        }
        // A rewrite (proven drift, explicit re-schedule, disabled
        // agent being re-enabled) still preserves the user's extra
        // top-level keys verbatim: they are outside this app's
        // scope, and healing the schedule must not delete a
        // `WorkingDirectory`/`EnvironmentVariables`/`KeepAlive` the
        // user added on purpose. App-owned keys and `Disabled` are
        // replaced by the canonical registration. An unparseable
        // existing plist preserves nothing — there is no shape we
        // can splice into safely.
        let plist = match (&existing_text, &existing_entries) {
            (Some(text), Some(entries)) => plist_with_preserved_user_keys(&plist, text, entries),
            _ => plist,
        };
        let p = sh_single_quote(&path.to_string_lossy());
        // launchd identity is the plist `Label`, and `unload`
        // resolves it from the file at unload time. When the
        // label changes — a case-variant re-registration
        // (`X.mcr` -> `x.mcr`) is one plist file on a
        // case-insensitive volume — unloading only after the
        // replace unloads the NEW label and leaves the old-label
        // agent loaded, firing the old schedule alongside the new
        // one until logout. Unload the old plist first in that
        // case (an unparseable label counts as changed), and
        // reload it if the write then fails so a failed edit does
        // not leave the previous agent unloaded. The label is read
        // semantically, so an entity/CDATA spelling or `plutil`
        // layout of the SAME label does not read as a change.
        let label_changed = existing.is_some()
            && !existing_entries.as_deref().is_some_and(|entries| {
                let labels: Vec<&PlistValue> = entries
                    .iter()
                    .filter(|e| e.key == "Label")
                    .map(|e| &e.value)
                    .collect();
                !labels.is_empty()
                    && labels
                        .iter()
                        .all(|v| matches!(v, PlistValue::Str(label) if *label == task_name(m)))
            });
        if label_changed {
            env.runner
                .run("launchctl", &format!("unload {p} 2>/dev/null"));
        }
        // Atomic replace: a torn plist (crash/full disk mid-write)
        // would silently break the scheduled job until the next
        // apply; rename keeps either the old or the new plist whole.
        if let Err(e) = eng::write_file_atomic(&path, plist.as_bytes()) {
            if label_changed {
                env.runner.run("launchctl", &format!("load {p}"));
            }
            return Err(e);
        }
        if label_changed {
            env.runner.run("launchctl", &format!("load {p}"));
        } else {
            env.runner.run(
                "launchctl",
                &format!("unload {p} 2>/dev/null; launchctl load {p}"),
            );
        }
        Ok(())
    }

    /// `RemoveLaunchd`.
    fn remove_launchd(&self, m: &ScheduledMacro, env: &SchedulerEnv) {
        let p = Self::plist_path(m, &env.launchd_dir);
        let quoted = sh_single_quote(&p.to_string_lossy());
        env.runner
            .run("launchctl", &format!("unload {quoted} 2>/dev/null"));
        let _ = fs::remove_file(&p);
    }

    // ---------------- Windows: schtasks ----------------

    /// `WriteSchtasks`: `/create /tn "<name>" /tr "<exe>" "<file>" /a /c
    /// <freq args> /f /rl HIGHEST /it` — argv form via
    /// [`CommandRunner::run_argv`] like `ProcessStartInfo(file, args)`
    /// (no shell re-parsing of the `.mcr` path). The specified behaviour
    /// `ScheduleForm` used TaskService COM with
    /// `Principal.LogonType = InteractiveToken` + `RunLevel.Highest`;
    /// `/it` + `/rl HIGHEST` are the schtasks equivalents (cross-platform design drops
    /// both; we follow the specified behaviour reference like `/rl HIGHEST` already
    /// does). `hh`/`mm` come from [`parse_time`].
    ///
    /// Returns the child's exit status when the runner can report one
    /// ([`CommandRunner::try_run_argv`]); `None` means "unknown" and
    /// the caller treats it as failure without recording the dedup
    /// marker (APP-3), so the entry is retried on the next
    /// `apply_all`.
    ///
    /// `schtasks /create` has no description flag, so the specified
    /// `RegistrationInfo.Description` is applied afterwards with a
    /// best-effort `powershell Set-ScheduledTask` call (see
    /// [`powershell_set_description_args`]) after a confirmed create
    /// (`Some(true)`) — a missing/blocked PowerShell must never fail
    /// an otherwise-registered task, and the description is
    /// cosmetic. `apply_all` dedups on the spec fingerprint, so this
    /// second call only runs when the entry actually (re-)applies.
    fn write_schtasks(
        &self,
        m: &ScheduledMacro,
        hh: i32,
        mm: i32,
        env: &SchedulerEnv,
        onetime: Option<NaiveDateTime>,
    ) -> Option<bool> {
        let args = schtasks_create_argv_at(m, &env.exe, hh, mm, onetime);
        let status = env.runner.try_run_argv("schtasks", &args);
        if status == Some(true) {
            env.runner
                .run_argv("powershell", &powershell_set_description_args(m));
        }
        status
    }

    // ---------------- Linux: crontab ----------------
    //
    // The cron analogue of `write_launchd` / `write_schtasks`: the
    // entry becomes a marker-delimited block in the user's crontab
    // (see [`cron_upsert_script`]). `apply_all` dedup reuses the
    // same `scheduled.applied.json` sidecar as the schtasks backend
    // ([`record_cron_marker`] / [`cron_spec_is_current`]), plus a
    // `crontab -l` drift probe for a present-but-different block
    // ([`cron_os_block_mismatch`](Self::cron_os_block_mismatch)).
    //
    // Returns the child's exit status when the runner can report one
    // ([`CommandRunner::try_run_argv`]); `None` means "unknown" and
    // the caller treats it as failure without the dedup marker
    // (APP-3), so the entry is retried on the next `apply_all`.
    // `Err` means the interval cannot be expressed as a cron schedule
    // at all ([`cron_schedule_exprs`]) — nothing is run, so the
    // caller can report `Failed` instead of installing a wrong
    // cadence.
    fn write_crontab(
        &self,
        m: &ScheduledMacro,
        hh: i32,
        mm: i32,
        env: &SchedulerEnv,
        onetime: Option<NaiveDateTime>,
    ) -> Result<Option<bool>, String> {
        let script = cron_upsert_script_at(m, &env.exe, hh, mm, onetime)?;
        Ok(env
            .runner
            .try_run_argv("/bin/sh", &["-c".to_string(), script]))
    }

    // ---------------- Windows: applied-spec marker ----------------
    //
    // `apply_all` dedup is driven by a sidecar file recording WHICH
    // spec each task name was last
    // `/create`-d with — the Windows analogue of the macOS
    // identical-plist skip (b2q); a present task provably differing
    // from the entry still heals via the `/query /xml` drift probe
    // (`schtasks_os_task_mismatch`). It lives next to `scheduled.json` as
    // `scheduled.applied.json` (`{ "<task name>": "<spec fingerprint>" }`)
    // so it never pollutes the specified-shaped store schema.

    /// Sidecar path: `scheduled.json` -> `scheduled.applied.json`.
    fn applied_markers_path(&self) -> PathBuf {
        self.store_path.with_extension("applied.json")
    }

    /// Raw sidecar object, entries verbatim; missing/non-object ->
    /// empty. Kept untyped so one wrong-typed value (hand-edited or
    /// version-skewed sidecar) cannot take the whole map down with
    /// it: the previous whole-map `HashMap<String, String>`
    /// deserialize returned empty for e.g.
    /// `{"a.mcr - Macro": "<spec>", "b.mcr - Macro": 123}`, so
    /// EVERY entry looked stale — `apply_all` resurrected
    /// user-deleted tasks and reset repetition anchors, the OneTime
    /// heal lost recorded boundaries and could cancel a pending
    /// rolled-forward task, and the next record/remove overwrote
    /// the file with only its own entry, dropping the rest for
    /// good. Same per-entry blast-radius fix as
    /// [`ScheduledMacros::load`].
    fn load_applied_markers_raw(&self) -> serde_json::Map<String, serde_json::Value> {
        match eng::read_store_text(&self.applied_markers_path())
            .ok()
            .and_then(|t| eng::parse_store_value(&t))
        {
            Some(serde_json::Value::Object(map)) => map,
            _ => serde_json::Map::new(),
        }
    }

    /// task-name -> spec-fingerprint map: the string-valued entries
    /// of the sidecar (non-string values are preserved verbatim by
    /// record/remove but never consulted).
    fn load_applied_markers(&self) -> std::collections::HashMap<String, String> {
        self.load_applied_markers_raw()
            .into_iter()
            .filter_map(|(k, v)| match v {
                serde_json::Value::String(s) => Some((k, s)),
                _ => None,
            })
            .collect()
    }

    /// Generic sidecar write: record `spec` under `task`, preserving
    /// every other entry verbatim (including wrong-typed ones). A
    /// case-variant key for the same schedule slot (see
    /// [`task_names_same_slot`]) is dropped first: left behind, its
    /// stale fingerprint could later look "already applied" for a
    /// re-added entry whose OS task was overwritten in between.
    /// The load-modify-write runs under
    /// [`acquire_scheduler_lock`]: the in-process mutation
    /// lock cannot serialise the GUI's `apply_all` against the
    /// launcher's heal sweep or a second copy's register/remove,
    /// and a lost update here is not merely a redundant re-apply
    /// — a dropped expired/superseded tombstone re-arms a OneTime
    /// or makes a re-added entry look already applied while its
    /// registration is gone (so it never registers), and a dropped
    /// plain marker resurrects a user-deleted OS task and resets
    /// its repetition anchor at the next `apply_all`.
    fn record_applied_marker(&self, task: &str, spec: &str) {
        self.record_applied_marker_with_timeout(task, spec, SCHEDULER_LOCK_TIMEOUT);
    }

    /// [`record_applied_marker`](Self::record_applied_marker) with
    /// an explicit lock wait, so tests can exercise the timeout
    /// fallback without waiting out the production bound.
    fn record_applied_marker_with_timeout(
        &self,
        task: &str,
        spec: &str,
        lock_timeout: StdDuration,
    ) {
        let path = self.applied_markers_path();
        if let Some(dir) = path.parent() {
            // Before the lock: on Unix the lock flocks this
            // directory, and on Windows the lockfile lives in it.
            let _ = fs::create_dir_all(dir);
        }
        // Held across the load-modify-write below; `None` is the
        // unlocked fallback, not a failure. Nothing under the
        // lock records/removes a marker again, so there is no
        // nesting to deadlock (callers already serialise within
        // the process via `scheduler_mutation_lock`).
        let _lock = acquire_scheduler_lock(&path, lock_timeout);
        let mut map = self.load_applied_markers_raw();
        map.retain(|k, _| !task_names_same_slot(k, task));
        map.insert(
            task.to_string(),
            serde_json::Value::String(spec.to_string()),
        );
        if let Ok(json) = serde_json::to_string(&map) {
            // A sidecar that is not a JSON object at all loaded as
            // empty above; preserve its bytes before replacing it,
            // like the main store's save does.
            eng::preserve_corrupt_store(&path, eng::StoreShape::Object);
            let _ = eng::write_json_atomic(&path, &json);
        }
    }

    /// Generic sidecar delete: drop `task`'s marker (including a
    /// case-variant key for the same schedule slot); remove the
    /// file when the map empties so no empty sidecar lingers. Other
    /// entries (including wrong-typed ones) survive verbatim.
    /// Runs under the same advisory lock as
    /// [`record_applied_marker`](Self::record_applied_marker), so
    /// a concurrent record of another entry cannot be lost (or
    /// resurrect this one) through the shared load-modify-write.
    fn remove_applied_marker(&self, task: &str) {
        let path = self.applied_markers_path();
        if fs::symlink_metadata(&path).is_err() {
            // No sidecar: nothing to drop, and no lock to take
            // (on Windows that also avoids creating the lockfile
            // for a no-op). A record landing after this check
            // linearises after the remove, exactly as if it had
            // run second under the lock.
            return;
        }
        let _lock = acquire_scheduler_lock(&path, SCHEDULER_LOCK_TIMEOUT);
        let mut map = self.load_applied_markers_raw();
        let before = map.len();
        map.retain(|k, _| !task_names_same_slot(k, task));
        if map.len() == before {
            return;
        }
        if map.is_empty() {
            // Deleting the file would also destroy a shadowed
            // duplicate key the parsed map never showed; the guard
            // `.bak`-preserves that (and only that — a clean
            // single-entry sidecar preserves nothing).
            eng::preserve_corrupt_store(&path, eng::StoreShape::Object);
            let _ = fs::remove_file(&path);
            return;
        }
        if let Ok(json) = serde_json::to_string(&map) {
            eng::preserve_corrupt_store(&path, eng::StoreShape::Object);
            let _ = eng::write_json_atomic(&path, &json);
        }
    }

    /// Whether the recorded marker already covers `spec` for `task`.
    /// The comparison ignores the OneTime boundary/expired suffix
    /// ([`marker_spec_part`]): a boundary suffix is bookkeeping about
    /// the SAME spec, and an expired tombstone must keep the gate
    /// closed so the healed entry is not re-applied (and re-fired).
    /// A legacy fingerprint that still embeds unknown entry keys
    /// covers the spec when its known fields match
    /// ([`spec_keys_equivalent`]).
    fn applied_spec_is_current(&self, task: &str, spec: &str) -> bool {
        self.applied_marker(task)
            .is_some_and(|k| spec_keys_equivalent(marker_spec_part(&k), spec))
    }

    /// The recorded marker for `task`'s schedule slot, matching a
    /// case-variant key where the OS slot itself folds case (see
    /// [`task_names_same_slot`]) — a store entry whose file was
    /// renamed in case only must still find the boundary/fingerprint
    /// recorded under the previous spelling.
    fn applied_marker(&self, task: &str) -> Option<String> {
        self.load_applied_markers()
            .into_iter()
            .find(|(k, _)| task_names_same_slot(k, task))
            .map(|(_, v)| v)
    }

    /// Persist `m`'s current spec fingerprint under its task name —
    /// called after a `/create` that did not report failure, so the
    /// next `apply_all` skips the identical re-registration.
    /// `onetime` is the effective OneTime boundary the task was
    /// registered with (see [`marker_with_onetime_boundary`]).
    fn record_schtasks_marker(
        &self,
        m: &ScheduledMacro,
        env: &SchedulerEnv,
        onetime: Option<NaiveDateTime>,
    ) {
        self.record_applied_marker(
            &task_name(m),
            &marker_with_onetime_boundary(&schtasks_spec_key(m, &env.exe), onetime),
        );
    }

    /// Drop `m`'s marker on `remove` — a re-added identical entry must
    /// not look "already applied" to the next `apply_all`.
    fn remove_schtasks_marker(&self, m: &ScheduledMacro) {
        self.remove_applied_marker(&task_name(m));
    }

    /// Whether the recorded marker already covers `m`'s CURRENT spec —
    /// i.e. `/create` was already emitted for exactly this entry+exe and
    /// `apply_all` can skip it. A missing/corrupt marker file or a
    /// changed entry/exe reports `false` (register again — the heal
    /// path).
    fn schtasks_spec_is_current(&self, m: &ScheduledMacro, env: &SchedulerEnv) -> bool {
        self.applied_spec_is_current(&task_name(m), &schtasks_spec_key(m, &env.exe))
    }

    /// Linux analogue of [`record_schtasks_marker`]: persist the cron
    /// spec fingerprint after a crontab install that did not report
    /// failure. The fingerprint is prefixed `cron9:` so a home
    /// directory shared across a dual-boot (same `scheduled.json` +
    /// sidecar, different OS) cannot mistake a schtasks fingerprint
    /// for a cron one.
    fn record_cron_marker(
        &self,
        m: &ScheduledMacro,
        env: &SchedulerEnv,
        onetime: Option<NaiveDateTime>,
    ) {
        self.record_applied_marker(
            &task_name(m),
            &marker_with_onetime_boundary(&cron_spec_key(m, &env.exe), onetime),
        );
    }

    /// Linux analogue of [`schtasks_spec_is_current`].
    fn cron_spec_is_current(&self, m: &ScheduledMacro, env: &SchedulerEnv) -> bool {
        self.applied_spec_is_current(&task_name(m), &cron_spec_key(m, &env.exe))
    }

    /// The OneTime boundary recorded in `m`'s applied marker, when
    /// one is recorded — the boundary the OS registration was
    /// actually installed with (see [`marker_with_onetime_boundary`]).
    fn recorded_onetime_boundary(&self, m: &ScheduledMacro) -> Option<NaiveDateTime> {
        self.applied_marker(&task_name(m))
            .and_then(|marker| marker_onetime_stamp(&marker, ONETIME_BOUNDARY_SEP))
    }

    /// OS-side drift probe (Windows): does the installed task
    /// PROVABLY differ from `m`'s current spec? The applied marker
    /// alone cannot see a same-slot race — two processes
    /// registering the same slot interleave OS write / marker /
    /// store save, and one ordering leaves store+marker agreeing
    /// on the winner while the task still holds the loser's
    /// schedule, which the marker gate then skipped forever (the
    /// macOS plist byte-compare already healed this shape).
    /// `schtasks /query /xml` closes it: a present task whose
    /// action/trigger provably differs re-registers. Everything
    /// else trusts the marker: an ABSENT task stays deleted (the
    /// user removing it in Task Scheduler is not drift), and an
    /// unreadable/unparseable probe is unknown, not a mismatch —
    /// a false positive would `/create /f` on every launch and
    /// reset the repetition anchor the dedup exists to protect.
    fn schtasks_os_task_mismatch(&self, m: &ScheduledMacro, env: &SchedulerEnv) -> bool {
        let args = schtasks_query_xml_args(m);
        let Some((true, bytes)) = env.runner.capture_argv("schtasks", &args) else {
            return false;
        };
        let Some(xml) = decode_schtasks_xml(&bytes) else {
            return false;
        };
        schtasks_xml_mismatch(&xml, m, &env.exe, self.recorded_onetime_boundary(m))
    }

    /// The `apply_all`-shared `crontab -l` capture (see
    /// [`apply_all_gate`](Self::apply_all_gate)): the first probe
    /// of a pass runs the one `crontab -l` and every later gate
    /// judges its block in that same text, instead of spawning
    /// `crontab -l` once per entry at startup. A
    /// failed/unreadable capture is cached as `Some(None)` too —
    /// the verdict is the same trust-the-marker `false` each
    /// entry would have reached on its own failed probe, and a
    /// transient failure defers any heal to the next startup
    /// rather than risking a false one.
    fn cron_snapshot_text<'a>(
        env: &SchedulerEnv,
        snapshot: &'a mut Option<Option<String>>,
    ) -> Option<&'a str> {
        snapshot
            .get_or_insert_with(
                || match env.runner.capture_argv("crontab", &["-l".to_string()]) {
                    Some((true, bytes)) => Some(String::from_utf8_lossy(&bytes).into_owned()),
                    _ => None,
                },
            )
            .as_deref()
    }

    /// OS-side drift probe (Linux): the crontab analogue of
    /// [`schtasks_os_task_mismatch`](Self::schtasks_os_task_mismatch).
    /// A present block (current or legacy marker) whose job lines
    /// provably differ from the block this entry would install —
    /// the same-slot race loser, a hand-edited time/file/command,
    /// a duplicate block — re-registers through the idempotent
    /// upsert. An absent block stays deleted, a commented-out
    /// job line is disabled intent, serialisation variants and
    /// user comment/environment lines inside the block are not
    /// drift, and an unreadable crontab or a hand-broken
    /// unterminated block is unknown: trust the marker rather
    /// than rewrite the user's crontab on a guess (the upsert
    /// itself preserves unterminated blocks verbatim, so probing
    /// them as mismatch would rewrite every launch).
    fn cron_os_block_mismatch(
        &self,
        m: &ScheduledMacro,
        env: &SchedulerEnv,
        snapshot: &mut Option<Option<String>>,
    ) -> bool {
        let Some(text) = Self::cron_snapshot_text(env, snapshot) else {
            return false;
        };
        cron_block_mismatch(text, m, &env.exe, self.recorded_onetime_boundary(m))
    }

    /// Whether the installed block is user-disabled (a
    /// commented-out job line inside it — see
    /// [`cron_block_disabled`]). An unreadable crontab proves
    /// nothing and reports `false`, like the drift probe.
    fn cron_os_block_disabled(
        &self,
        m: &ScheduledMacro,
        env: &SchedulerEnv,
        snapshot: &mut Option<Option<String>>,
    ) -> bool {
        let Some(text) = Self::cron_snapshot_text(env, snapshot) else {
            return false;
        };
        cron_block_disabled(text, m)
    }

    /// macOS analogue of [`schtasks_spec_is_current`].
    fn launchd_spec_is_current(&self, m: &ScheduledMacro, env: &SchedulerEnv) -> bool {
        self.applied_spec_is_current(&task_name(m), &launchd_spec_key(m, &env.exe))
    }

    /// macOS analogue of [`record_schtasks_marker`]. The launchd
    /// `apply_all` gate probes the plist itself and consults this
    /// marker only for matching/unknown shapes; the
    /// marker also exists so the OneTime expiry heal
    /// ([`ScheduledMacros::heal_expired_onetime`]) knows the effective
    /// boundary the plist was registered with, exactly like the
    /// other backends. (A legacy plist without a marker is parsed
    /// instead — see [`plist_onetime_boundary`].)
    fn record_launchd_marker(
        &self,
        m: &ScheduledMacro,
        env: &SchedulerEnv,
        onetime: Option<NaiveDateTime>,
    ) {
        self.record_applied_marker(
            &task_name(m),
            &marker_with_onetime_boundary(&launchd_spec_key(m, &env.exe), onetime),
        );
    }

    /// The spec fingerprint this platform's backend records for `m`,
    /// or `None` on a platform with no backend (nothing to heal).
    fn platform_spec_key(&self, m: &ScheduledMacro, env: &SchedulerEnv) -> Option<String> {
        if cfg!(target_os = "macos") {
            Some(launchd_spec_key(m, &env.exe))
        } else if cfg!(windows) {
            Some(schtasks_spec_key(m, &env.exe))
        } else if cfg!(target_os = "linux") {
            Some(cron_spec_key(m, &env.exe))
        } else {
            None
        }
    }
}

/// Stable identity key for exact-entry multiset comparisons in
/// the [`ScheduledMacros::save`] merge. Serialising a
/// `ScheduledMacro` cannot fail in practice (plain strings and
/// integers); the empty fallback only ever compares equal to
/// another such failure.
fn entry_key(entry: &ScheduledMacro) -> String {
    serde_json::to_string(entry).unwrap_or_default()
}

/// Multiset delta `base -> current`: entries added and entries
/// removed, each in the order they appear in `current`/`base`.
/// Exact-entry identity — a changed schedule is one removal
/// plus one addition, which the save merge replays as an
/// upsert over the fresh disk state.
fn entry_delta(
    base: &[ScheduledMacro],
    current: &[ScheduledMacro],
) -> (Vec<ScheduledMacro>, Vec<ScheduledMacro>) {
    let mut base_counts: HashMap<String, usize> = HashMap::new();
    for entry in base {
        *base_counts.entry(entry_key(entry)).or_default() += 1;
    }
    let mut added = Vec::new();
    for entry in current {
        match base_counts.get_mut(&entry_key(entry)) {
            Some(count) if *count > 0 => *count -= 1,
            _ => added.push(entry.clone()),
        }
    }
    let mut current_counts: HashMap<String, usize> = HashMap::new();
    for entry in current {
        *current_counts.entry(entry_key(entry)).or_default() += 1;
    }
    let mut removed = Vec::new();
    for entry in base {
        match current_counts.get_mut(&entry_key(entry)) {
            Some(count) if *count > 0 => *count -= 1,
            _ => removed.push(entry.clone()),
        }
    }
    (added, removed)
}

/// [`entry_delta`] for the verbatim unparsed entries.
fn value_delta(
    base: &[serde_json::Value],
    current: &[serde_json::Value],
) -> (Vec<serde_json::Value>, Vec<serde_json::Value>) {
    let mut base_counts: HashMap<String, usize> = HashMap::new();
    for entry in base {
        *base_counts.entry(entry.to_string()).or_default() += 1;
    }
    let mut added = Vec::new();
    for entry in current {
        match base_counts.get_mut(&entry.to_string()) {
            Some(count) if *count > 0 => *count -= 1,
            _ => added.push(entry.clone()),
        }
    }
    let mut current_counts: HashMap<String, usize> = HashMap::new();
    for entry in current {
        *current_counts.entry(entry.to_string()).or_default() += 1;
    }
    let mut removed = Vec::new();
    for entry in base {
        match current_counts.get_mut(&entry.to_string()) {
            Some(count) if *count > 0 => *count -= 1,
            _ => removed.push(entry.clone()),
        }
    }
    (added, removed)
}

/// How long a scheduler store/marker commit waits for another
/// of this app's processes to finish its own commit before proceeding
/// without the lock (see [`acquire_scheduler_lock`]). The
/// commit is a re-read, a merge and one atomic replace of a
/// small file, so a healthy holder releases in well under this;
/// the bound only caps the delay when a holder is stopped or
/// wedged on a hung filesystem. It is shorter than the
/// `mimeapps.list` bound because `apply_all` records one marker
/// per entry: a wedged holder must not multiply a long wait by
/// the entry count at startup.
const SCHEDULER_LOCK_TIMEOUT: StdDuration = StdDuration::from_secs(2);

/// Advisory lock serialising this app's own scheduler
/// read-modify-writes across processes (GUI `apply_all`,
/// launcher heal sweep, a second copy's register/remove):
/// the `scheduled.json` merge in
/// [`ScheduledMacros::save`] and the
/// `scheduled.applied.json` commits in
/// `record_applied_marker` / `remove_applied_marker`, each
/// held only for its re-read/merge/replace. Same shape as
/// the `mimeapps.list` lock in `file_assoc`: on Unix an
/// exclusive `flock` on the directory containing the file
/// (so store and marker commits also exclude each other
/// there; no path nests one inside the other), not on the
/// file itself (the atomic replace swaps its
/// inode on every commit, so a flock on the old inode excludes
/// nobody who opens the new one) and not on a sibling lockfile
/// (nothing is left behind in the config directory, and there
/// is no lock path to swap for a FIFO or symlink). A symlinked
/// config directory still contends correctly — the flock is on
/// the resolved directory inode, re-checked after locking so a
/// directory replaced between open and flock is retried rather
/// than locking an orphaned inode. Closing the fd releases
/// the lock, so a crash mid-commit cannot leave a stale lock.
///
/// Windows cannot open a directory through `std`, so there the
/// lock sits on a sibling `<file>.lock` file
/// (`scheduled.json.lock` / `scheduled.applied.json.lock` —
/// store and marker commits do not exclude each other there,
/// which is fine: they touch different files)
/// (created empty, never deleted — unlinking it under a holder
/// would let a third process create and lock a fresh inode
/// while a waiter still holds the unlinked one). A pre-existing
/// symlink or non-file at that path is refused rather than
/// followed, and the opened handle must still be a regular
/// file; a swap in the check-to-open gap can at worst lock a
/// different regular file in the user's own config directory,
/// which every process following the same path still contends
/// on, or fail the open into the unlocked fallback.
///
/// Only this app's processes take the lock — sync tools and
/// hand edits do not, so their writes are still guarded only
/// by the atomic replace. Never fails: if the lock cannot be
/// taken — parent missing or not a directory, a filesystem
/// without `flock`, or the holder outlasting `timeout` — the
/// update proceeds unlocked at the pre-lock race exposure
/// rather than not committing at all (a missing marker
/// resurrects/re-registers and a dropped store save orphans
/// the OS task; a lost update is the rarer harm). The wait
/// is bounded polling.
fn acquire_scheduler_lock(path: &Path, timeout: StdDuration) -> Option<fs::File> {
    let deadline = Instant::now() + timeout;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let parent = match path.parent() {
            Some(p) if !p.as_os_str().is_empty() => p,
            _ => Path::new("."),
        };
        // Bounded retries for the directory being replaced under
        // us (below); contention waits on the deadline instead.
        for _ in 0..4 {
            let dir = fs::File::open(parent).ok()?;
            if !dir.metadata().ok()?.is_dir() {
                return None;
            }
            if !try_lock_bounded(&dir, deadline) {
                return None;
            }
            // The flock must sit on the directory `parent` still
            // names: if it was unlinked and recreated between
            // open and flock (config cleaner, sync tool), this
            // lock is on an orphaned inode the next process will
            // not contend on. Drop it and retry on the current
            // one.
            let current = fs::metadata(parent).ok()?;
            let locked = dir.metadata().ok()?;
            if locked.dev() == current.dev() && locked.ino() == current.ino() {
                return Some(dir);
            }
        }
        None
    }
    #[cfg(windows)]
    {
        let mut lock_name = path.as_os_str().to_os_string();
        lock_name.push(".lock");
        let lock_path = PathBuf::from(lock_name);
        match fs::symlink_metadata(&lock_path) {
            Ok(md) if md.file_type().is_symlink() || !md.is_file() => return None,
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(_) => return None,
        }
        let file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)
            .ok()?;
        if !file.metadata().ok()?.is_file() {
            return None;
        }
        try_lock_bounded(&file, deadline).then_some(file)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (path, deadline);
        None
    }
}

/// Poll `file`'s exclusive advisory lock until it is taken or
/// `deadline` passes. `false` means proceed unlocked: either
/// the holder outlasted the bound or the filesystem refused
/// the lock outright.
#[cfg(any(unix, windows))]
fn try_lock_bounded(file: &fs::File, deadline: Instant) -> bool {
    loop {
        match file.try_lock() {
            Ok(()) => return true,
            Err(fs::TryLockError::WouldBlock) => {
                if Instant::now() >= deadline {
                    return false;
                }
                std::thread::sleep(StdDuration::from_millis(10));
            }
            Err(fs::TryLockError::Error(_)) => return false,
        }
    }
}

/// Delay before the next periodic heal sweep, given how many
/// consecutive sweeps still had an unconfirmed removal: a
/// transient backend failure is retried within a minute, a
/// persistently refused removal backs off to the idle cadence
/// instead of spamming OS calls (and the log) forever. With
/// nothing pending the sweep still wakes every 15 minutes so a
/// OneTime expiring while the process stays open is healed
/// without waiting for a restart.
fn onetime_heal_retry_delay(pending_streak: u32) -> StdDuration {
    match pending_streak {
        0 => StdDuration::from_secs(15 * 60),
        1 => StdDuration::from_secs(60),
        2 => StdDuration::from_secs(2 * 60),
        3 => StdDuration::from_secs(4 * 60),
        4 => StdDuration::from_secs(8 * 60),
        _ => StdDuration::from_secs(15 * 60),
    }
}

/// The exe whose spec fingerprints the heal sweep must judge
/// against: schedules are registered by (and recorded against)
/// the recorder binary, so the launcher sweeps as its sibling
/// `openrecorder` binary — and does not sweep at all when that
/// sibling is absent, rather than misjudging markers recorded
/// for a different exe. Any other binary (the recorder itself)
/// sweeps as itself.
fn heal_retry_exe() -> Option<String> {
    let current = std::env::current_exe().ok()?;
    heal_retry_exe_for(&current, |p| p.is_file())
}

fn heal_retry_exe_for(current: &Path, exists: impl Fn(&Path) -> bool) -> Option<String> {
    let stem = current.file_stem()?.to_string_lossy();
    if stem != "openrecorder-launcher" {
        return Some(current.to_string_lossy().into_owned());
    }
    let mut sibling = current.with_file_name("openrecorder");
    if let Some(ext) = current.extension() {
        sibling.set_extension(ext);
    }
    exists(&sibling).then(|| sibling.to_string_lossy().into_owned())
}

/// The `(exe, entry)` fingerprint payload shared by every
/// backend's spec key: the KNOWN entry fields only. Unknown/
/// future keys ([`ScheduledMacro::extra`]) derive nothing on
/// the OS side, so including them made an unknown-key-only
/// edit look like a schedule change and the next `apply_all`
/// re-registered the OS task once for nothing. Clearing them
/// keeps the payload byte-identical to the legacy fingerprint
/// of an entry without unknown keys.
fn spec_key_json(m: &ScheduledMacro, exe: &str) -> String {
    // `ScheduledMacro` is `Serialize` with the specified PascalCase names;
    // serializing the (exe, entry) tuple yields a deterministic,
    // collision-free fingerprint for the marker map.
    if m.extra.is_empty() {
        return serde_json::to_string(&(exe, m)).unwrap_or_default();
    }
    let mut known = m.clone();
    known.extra.clear();
    serde_json::to_string(&(exe, &known)).unwrap_or_default()
}

/// Whether a recorded spec fingerprint covers the current one.
/// Exact equality, or — for a marker recorded before
/// [`spec_key_json`] dropped unknown keys — the same backend
/// prefix and exe with equal KNOWN entry fields, so upgrading
/// does not churn every registration that carries an unknown
/// key once. Anything unparseable (including a superseded
/// tombstone suffix, which [`marker_spec_part`] deliberately
/// leaves on) is not equivalent: the gate re-registers, as
/// before.
fn spec_keys_equivalent(recorded: &str, current: &str) -> bool {
    if recorded == current {
        return true;
    }
    fn split_prefix<'a>(spec: &'a str) -> (&'static str, &'a str) {
        for prefix in ["cron9:", "launchd:"] {
            if let Some(rest) = spec.strip_prefix(prefix) {
                return (prefix, rest);
            }
        }
        ("", spec)
    }
    let (recorded_prefix, recorded_json) = split_prefix(recorded);
    let (current_prefix, current_json) = split_prefix(current);
    if recorded_prefix != current_prefix {
        return false;
    }
    let parse = |json: &str| serde_json::from_str::<serde_json::Value>(json).ok();
    let (Some(recorded), Some(current)) = (parse(recorded_json), parse(current_json)) else {
        return false;
    };
    let (Some(recorded), Some(current)) = (recorded.as_array(), current.as_array()) else {
        return false;
    };
    if recorded.len() != 2 || current.len() != 2 || recorded[0] != current[0] {
        return false;
    }
    let (Some(recorded_entry), Some(current_entry)) =
        (recorded[1].as_object(), current[1].as_object())
    else {
        return false;
    };
    SCHEDULED_ENTRY_KEYS.iter().all(|key| {
        recorded_entry.get(*key) == current_entry.get(*key)
            && recorded_entry.contains_key(*key) == current_entry.contains_key(*key)
    })
}

/// Stable fingerprint of everything `schtasks_create_argv` derives from
/// the entry + exe — deliberately NOT the argv itself: the `/sd` date is
/// clamped to "today" for recurring entries whose `FirstRun` is past,
/// which would make an argv fingerprint drift daily and defeat the
/// apply_all dedup. The raw entry fields capture every user-visible
/// change (schedule edits, moved exe) while staying stable across
/// launches.
fn schtasks_spec_key(m: &ScheduledMacro, exe: &str) -> String {
    spec_key_json(m, exe)
}

/// Stable fingerprint of everything the cron block derives from the
/// entry + exe — same shape as [`schtasks_spec_key`] (the raw entry
/// fields, so the fingerprint stays stable across launches), prefixed
/// `cron9:` so the shared sidecar map cannot confuse it with a
/// schtasks fingerprint on a dual-booted home directory.
fn cron_spec_key(m: &ScheduledMacro, exe: &str) -> String {
    // `cron9:` — the lock warnings in [`CRON_LOCK_SETUP`]
    // changed the OneTime block's self-deletion script without
    // changing any entry field (as the read-write lockfile open
    // plus mtime refresh did at `cron8:`, the anchored "no
    // crontab yet" recognition at `cron7:`,
    // the `PATH` augmentation prefix at `cron6:`, the
    // advisory-lock prefix at `cron5:`, the checked
    // read/filter/install shape at `cron4:`, the OneTime
    // run-window bound at `cron3:` and the recurring start-date
    // guard at `cron2:`), so the fingerprint version bumps or
    // `apply_all` would dedup-skip existing blocks forever.
    format!("cron9:{}", spec_key_json(m, exe))
}

/// macOS analogue of [`cron_spec_key`] — prefixed `launchd:` for the
/// same dual-boot reason. Used for OneTime boundary bookkeeping and
/// as the trust anchor when the on-disk plist matches semantically
/// or cannot be parsed (see [`launchd_plist_drift`]).
fn launchd_spec_key(m: &ScheduledMacro, exe: &str) -> String {
    format!("launchd:{}", spec_key_json(m, exe))
}

// ---------------- OS-side drift probe (pure verdicts) ----------------
//
// The `apply_all` marker gate trusts `scheduled.applied.json`, but
// the marker and the OS registration are written by whichever
// process registers last — and "last" need not be the same process
// for both: two processes registering the same slot interleave OS
// write / marker record / store save, and one ordering settles
// store+marker on the winner while the OS task still holds the
// loser's schedule (or an external edit changes the OS side
// afterwards). The marker then matches forever and the wrong
// schedule fires forever. macOS sees the OS side directly (the
// plist probe, [`launchd_plist_drift`]); these verdicts give Windows
// and Linux the same present-but-drifted heal. All are deliberately
// conservative — only a PROVEN difference reports mismatch:
// absent (user-deleted stays deleted), unreadable, unparseable and
// hand-broken shapes all trust the marker, because a false
// positive re-registers on every launch (resetting the schtasks
// repetition anchor / rewriting the crontab) — the exact harm the
// dedup gate exists to prevent.

/// The complete marker blocks for `m` in `crontab`, as
/// `(is_current_marker, lines)` including the begin/end lines.
/// Marker lines compare ignoring trailing blanks/CR, so a block
/// saved with CRLF endings or trailing spaces is still the same
/// block (the upsert's delete filter applies the same rule —
/// otherwise a heal could never remove such a block and would
/// append a fresh copy on every launch). `None` when a block is
/// hand-broken (a second begin before the matching end, or no
/// end at all): unknown, trust the marker.
fn cron_blocks<'a>(crontab: &'a str, m: &ScheduledMacro) -> Option<Vec<(bool, Vec<&'a str>)>> {
    let current = cron_marker(m);
    let legacy = cron_marker_legacy(m);
    let mut blocks: Vec<(bool, Vec<&str>)> = Vec::new();
    let mut open: Option<(bool, Vec<&str>)> = None;
    for line in crontab.lines() {
        let trimmed = line.trim_end_matches([' ', '\t', '\r']);
        let begin = if trimmed == format!("# openrecorder-begin: {current}") {
            Some(true)
        } else if legacy != current && trimmed == format!("# openrecorder-begin: {legacy}") {
            Some(false)
        } else {
            None
        };
        if let Some(is_current) = begin {
            if open.is_some() {
                return None;
            }
            open = Some((is_current, vec![line]));
            continue;
        }
        if let Some((is_current, lines)) = &mut open {
            lines.push(line);
            let marker = if *is_current { &current } else { &legacy };
            if trimmed == format!("# openrecorder-end: {marker}") {
                blocks.push(open.take().unwrap());
            }
        }
    }
    if open.is_some() {
        return None; // unterminated: hand-broken, unknown
    }
    Some(blocks)
}

/// One line inside a managed block, judged for the drift probe.
/// The job lines are app-owned (schedule + command, like the
/// launchd `ProgramArguments`); everything else the user put
/// there is theirs.
enum CronBlockLine {
    /// Blank line: formatting only.
    Blank,
    /// A user comment or environment assignment (`NAME=value`,
    /// the crontab way to give the job e.g. `DISPLAY`): not
    /// drift, and preserved across a heal/re-schedule by the
    /// upsert script.
    Extra,
    /// A commented-out job line: the user disabled this
    /// schedule in the crontab, the analogue of a launchd
    /// `Disabled` agent / a disabled scheduled task.
    CommentedJob,
    /// An active job line, as its normalised semantic key
    /// ([`cron_job_key`]).
    Job(String),
    /// An active line that is neither an environment assignment
    /// nor a parseable job: hand-broken, proven drift (a heal
    /// drops it; preserving it could make `crontab -` reject
    /// the whole install).
    Garbage,
}

fn cron_block_line(line: &str, onetime: bool) -> CronBlockLine {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return CronBlockLine::Blank;
    }
    if let Some(rest) = trimmed.strip_prefix('#') {
        // A comment that parses as a job line is a disabled job;
        // any other comment is the user's note. (A note that
        // happens to spell a whole job line is indistinguishable
        // from a disable and is treated as one — explicit
        // re-scheduling still re-enables.)
        return if cron_job_key(rest.trim(), onetime).is_some() {
            CronBlockLine::CommentedJob
        } else {
            CronBlockLine::Extra
        };
    }
    // Environment assignment: `NAME=value` (blanks around `=`
    // are allowed by crontab(5)).
    let name_end = trimmed
        .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .unwrap_or(trimmed.len());
    if name_end > 0
        && !trimmed.as_bytes()[0].is_ascii_digit()
        && trimmed[name_end..].trim_start().starts_with('=')
    {
        return CronBlockLine::Extra;
    }
    match cron_job_key(trimmed, onetime) {
        Some(key) => CronBlockLine::Job(key),
        None => CronBlockLine::Garbage,
    }
}

/// Whether the user disabled `m`'s installed block by commenting
/// out its job line. Any commented job line inside a complete
/// block counts, even beside an active line or real drift —
/// exactly like a launchd `Disabled` key beside drifted fields.
/// An absent or hand-broken (unterminated) block proves no
/// intent and reports `false`.
fn cron_block_disabled(crontab: &str, m: &ScheduledMacro) -> bool {
    let onetime = m.frequency == Frequency::OneTime;
    let Some(blocks) = cron_blocks(crontab, m) else {
        return false;
    };
    blocks.iter().any(|(_, lines)| {
        lines[1..lines.len() - 1]
            .iter()
            .any(|line| matches!(cron_block_line(line, onetime), CronBlockLine::CommentedJob))
    })
}

/// Whether the crontab text holds a present block for `m` that
/// provably differs from the block `m` would install now: a
/// complete current/legacy block whose active job lines differ
/// semantically, a legacy block not yet migrated, or duplicate
/// blocks. Serialisation variants of the same jobs — extra
/// blanks/tabs, field spellings with the same value set
/// (`09`, `*/1`, `mon`, `1-7`), `@daily`-style specials,
/// reordered hourly lines, CRLF, trailing blanks, a trailing
/// shell comment — are the same schedule and do not rewrite.
/// User comment/environment lines inside the block are not
/// drift either, and a commented-out job line is disabled
/// intent, never drift. No block at all (deleted / never
/// installed), an unterminated block (hand-broken; the upsert
/// preserves it verbatim, so it can never converge), and a spec
/// cron cannot express all report `false`. A hand-edited
/// schedule or command with the markers left in place IS drift:
/// the job lines are app-owned, as on the other backends, and
/// the store entry is where the schedule is edited.
fn cron_block_mismatch(
    crontab: &str,
    m: &ScheduledMacro,
    exe: &str,
    onetime: Option<NaiveDateTime>,
) -> bool {
    let (hh, mm) = parse_time(&m.time);
    let Ok(expected) = cron_block_lines_at(m, exe, hh, mm, onetime) else {
        return false;
    };
    let Some(blocks) = cron_blocks(crontab, m) else {
        return false;
    };
    if blocks.is_empty() {
        return false; // absent: deleted stays deleted
    }
    if cron_block_disabled(crontab, m) {
        return false; // disabled is user intent, never drift
    }
    if blocks.len() != 1 || !blocks[0].0 {
        return true; // duplicate blocks, or legacy not yet migrated
    }
    let is_onetime = m.frequency == Frequency::OneTime;
    let mut got: Vec<String> = Vec::new();
    for line in &blocks[0].1[1..blocks[0].1.len() - 1] {
        match cron_block_line(line, is_onetime) {
            CronBlockLine::Blank | CronBlockLine::Extra => {}
            CronBlockLine::Job(key) => got.push(key),
            // CommentedJob was handled above; Garbage is proven
            // drift.
            CronBlockLine::CommentedJob | CronBlockLine::Garbage => return true,
        }
    }
    let mut want: Vec<String> = Vec::new();
    for line in &expected[1..expected.len() - 1] {
        match cron_job_key(line, is_onetime) {
            Some(key) => want.push(key),
            None => return false, // our own line unparseable: unknown
        }
    }
    got.sort();
    want.sort();
    got != want
}

/// Take the next whitespace-delimited token off `rest`.
fn cron_take_token<'a>(rest: &mut &'a str) -> Option<&'a str> {
    let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
    if end == 0 {
        return None;
    }
    let (token, tail) = rest.split_at(end);
    *rest = tail.trim_start();
    Some(token)
}

/// Normalised semantic key of one cron job line: the schedule
/// fields as value sets plus the command with whitespace
/// collapsed outside quotes. `None` when the line is not a
/// parseable job (bad fields, `@reboot`, no command).
fn cron_job_key(line: &str, onetime: bool) -> Option<String> {
    // Split the schedule tokens from the command substring; the
    // command may contain quoted blanks, so it is not tokenised
    // here.
    let mut rest = line.trim_start();
    let fields: Vec<&str> = if rest.starts_with('@') {
        let special = cron_take_token(&mut rest)?;
        // The @special spellings and their explicit fields.
        // `@reboot` has no field equivalent and never matches an
        // installed schedule.
        match special.to_ascii_lowercase().as_str() {
            "@daily" | "@midnight" => vec!["0", "0", "*", "*", "*"],
            "@weekly" => vec!["0", "0", "*", "*", "0"],
            "@monthly" => vec!["0", "0", "1", "*", "*"],
            "@yearly" | "@annually" => vec!["0", "0", "1", "1", "*"],
            "@hourly" => vec!["0", "*", "*", "*", "*"],
            _ => return None,
        }
    } else {
        let mut fields = Vec::new();
        for _ in 0..5 {
            fields.push(cron_take_token(&mut rest)?);
        }
        fields
    };
    if rest.is_empty() {
        return None; // schedule with no command runs nothing
    }
    const MONTHS: [&str; 12] = [
        "jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec",
    ];
    const DAYS: [&str; 7] = ["sun", "mon", "tue", "wed", "thu", "fri", "sat"];
    let ranges = [(0, 59), (0, 23), (1, 31), (1, 12), (0, 7)];
    let mut key = String::new();
    for (i, field) in fields.iter().enumerate() {
        let names: &[&str] = match i {
            3 => &MONTHS,
            4 => &DAYS,
            _ => &[],
        };
        key.push_str(&cron_field_key(field, ranges[i], names, i == 4)?);
        key.push('|');
    }
    key.push_str(&cron_command_key(rest, onetime)?);
    Some(key)
}

/// Normalised key of one cron schedule field: whether it is a
/// star field (matters for the day-of-month/day-of-week OR
/// rule: `*` beside a restricted weekday means that weekday
/// only, `1-31` beside it means every day) plus the sorted
/// value set, so `09`, `9`, `*/1`, `mon` and `1-7` spellings of
/// the same set compare equal. `None` for an unparseable or
/// out-of-range field.
fn cron_field_key(
    field: &str,
    (min, max): (i64, i64),
    names: &[&str],
    day_of_week: bool,
) -> Option<String> {
    let value = |token: &str| -> Option<i64> {
        if let Some(pos) = names
            .iter()
            .position(|name| token.eq_ignore_ascii_case(name))
        {
            // Month names are 1-based, weekday names 0-based;
            // both are `min`-based in their field's range.
            return Some(min + pos as i64);
        }
        if token.is_empty() || !token.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        token.parse().ok()
    };
    let star = field == "*" || field.starts_with("*/");
    let mut set = std::collections::BTreeSet::new();
    for part in field.split(',') {
        if part.is_empty() {
            return None;
        }
        let (base, step) = match part.split_once('/') {
            Some((base, step)) => {
                if step.is_empty() || !step.bytes().all(|b| b.is_ascii_digit()) {
                    return None;
                }
                let step: i64 = step.parse().ok()?;
                if step == 0 {
                    return None;
                }
                (base, step)
            }
            None => (part, 1),
        };
        let (lo, hi) = if base == "*" {
            (min, max)
        } else if let Some((a, b)) = base.split_once('-') {
            (value(a)?, value(b)?)
        } else {
            let a = value(base)?;
            // `a/step` means `a-max/step` in cron.
            (a, if part.contains('/') { max } else { a })
        };
        if lo < min || hi > max || lo > hi {
            return None;
        }
        let mut v = lo;
        while v <= hi {
            // Weekday 7 is Sunday, like 0.
            set.insert(if day_of_week && v == 7 { 0 } else { v });
            match v.checked_add(step) {
                Some(next) => v = next,
                None => break,
            }
        }
    }
    if set.is_empty() {
        return None;
    }
    let values: Vec<String> = set.iter().map(i64::to_string).collect();
    Some(format!("{}:{}", u8::from(star), values.join(",")))
}

/// Normalised key of a cron command: whitespace runs outside
/// quotes collapse to one blank, so re-indenting or tabbing a
/// job line is not drift, while blanks inside a quoted path
/// stay significant. A trailing shell comment is dropped —
/// except on a OneTime line, whose trailing marker comment is
/// what the self-deletion filter matches, so losing it is real
/// drift. `None` for an empty command.
fn cron_command_key(command: &str, onetime: bool) -> Option<String> {
    let mut tokens: Vec<String> = Vec::new();
    let mut token = String::new();
    let mut quote: Option<char> = None;
    let mut chars = command.chars().peekable();
    while let Some(c) = chars.next() {
        match quote {
            Some(q) => {
                token.push(c);
                if c == q {
                    quote = None;
                } else if c == '\\' && q == '"' {
                    if let Some(next) = chars.next() {
                        token.push(next);
                    }
                }
            }
            None if c.is_whitespace() => {
                if !token.is_empty() {
                    tokens.push(std::mem::take(&mut token));
                }
            }
            None if c == '#' && token.is_empty() && !onetime => {
                break; // trailing shell comment
            }
            None => {
                if c == '\'' || c == '"' {
                    quote = Some(c);
                }
                token.push(c);
                if c == '\\' {
                    if let Some(next) = chars.next() {
                        token.push(next);
                    }
                }
            }
        }
    }
    if !token.is_empty() {
        tokens.push(token);
    }
    if tokens.is_empty() {
        None
    } else {
        Some(tokens.join(" "))
    }
}

/// Argv for the Windows drift probe: exactly one task, by its
/// root-folder name, as XML. Deliberately never the unscoped
/// `/query /xml` form (every task on the machine — see
/// [`ScheduledMacros::apply_all_gate`]); pinned by
/// `schtasks_query_xml_args_are_scoped_to_one_root_task` and the
/// Windows `apply_all` drift test.
fn schtasks_query_xml_args(m: &ScheduledMacro) -> Vec<String> {
    vec![
        "/query".to_string(),
        "/tn".to_string(),
        task_name(m),
        "/xml".to_string(),
    ]
}

/// Decode `schtasks /query /xml` output: Task Scheduler XML is
/// commonly UTF-16LE with a BOM (the exported-task encoding), but
/// a UTF-8 capture is equally possible depending on the console
/// code page — accept both, plus UTF-16BE, UTF-32 BOMs, and
/// BOM-less UTF-16 (a console capture can drop the BOM; the NUL
/// bytes would otherwise decode as valid UTF-8 and the scanner
/// would find nothing). `None` when the bytes decode as none of
/// these (unknown probe, trust the marker).
fn decode_schtasks_xml(bytes: &[u8]) -> Option<String> {
    let decode_utf16 = |units: &[u8], big_endian: bool| -> Option<String> {
        if units.len() % 2 != 0 {
            return None;
        }
        let units: Vec<u16> = units
            .chunks_exact(2)
            .map(|c| {
                if big_endian {
                    u16::from_be_bytes([c[0], c[1]])
                } else {
                    u16::from_le_bytes([c[0], c[1]])
                }
            })
            .collect();
        String::from_utf16(&units).ok()
    };
    let decode_utf32 = |units: &[u8], big_endian: bool| -> Option<String> {
        if units.len() % 4 != 0 {
            return None;
        }
        units
            .chunks_exact(4)
            .map(|c| {
                let n = if big_endian {
                    u32::from_be_bytes([c[0], c[1], c[2], c[3]])
                } else {
                    u32::from_le_bytes([c[0], c[1], c[2], c[3]])
                };
                char::from_u32(n)
            })
            .collect()
    };
    // UTF-32 BOMs first: the LE one starts with the UTF-16LE BOM.
    let decoded = if let Some(rest) = bytes.strip_prefix(&[0xFF, 0xFE, 0x00, 0x00]) {
        decode_utf32(rest, false)
    } else if let Some(rest) = bytes.strip_prefix(&[0x00, 0x00, 0xFE, 0xFF]) {
        decode_utf32(rest, true)
    } else if let Some(rest) = bytes.strip_prefix(&[0xFF, 0xFE]) {
        decode_utf16(rest, false)
    } else if let Some(rest) = bytes.strip_prefix(&[0xFE, 0xFF]) {
        decode_utf16(rest, true)
    } else if bytes.len() >= 2 && bytes.len() % 2 == 0 && bytes.contains(&0) {
        // BOM-less UTF-16: the markup is ASCII, so one byte of
        // each early pair is NUL. Decide the endianness from
        // where the first `<` sits; anything else is not UTF-16
        // XML we recognise.
        let pairs: Vec<[u8; 2]> = bytes
            .chunks_exact(2)
            .take(16)
            .map(|c| [c[0], c[1]])
            .collect();
        if pairs.iter().any(|p| *p == [b'<', 0]) {
            decode_utf16(bytes, false)
        } else if pairs.iter().any(|p| *p == [0, b'<']) {
            decode_utf16(bytes, true)
        } else {
            None
        }
    } else {
        let rest = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes);
        String::from_utf8(rest.to_vec()).ok()
    }?;
    // A doubled BOM survives decoding as a leading U+FEFF.
    Some(decoded.trim_start_matches('\u{feff}').to_string())
}

/// One tag found by [`xml_next_tag`]: an open, self-closing or
/// close tag with its full (possibly prefixed) name.
struct XmlTag<'a> {
    name: &'a str,
    /// Byte index of the tag's `<`.
    start: usize,
    /// Byte index just past the closing `>`.
    after: usize,
    kind: XmlTagKind,
}

#[derive(Clone, Copy, PartialEq)]
enum XmlTagKind {
    Open,
    SelfClosing,
    Close,
}

impl<'a> XmlTag<'a> {
    /// Local name with any namespace prefix stripped: the Task
    /// Scheduler schema normally uses a default namespace (no
    /// prefix), but a prefixed serialisation of the same schema
    /// is equally valid XML and must not read as "unknown".
    fn local(&self) -> &'a str {
        self.name.rsplit(':').next().unwrap_or(self.name)
    }
}

/// Find the next real tag at or after `from`, skipping comments,
/// CDATA sections, processing instructions and declarations — a
/// `<Command>` inside any of those is text, not an element.
/// Attributes are skipped quote-aware (a `>` inside an attribute
/// value does not end the tag). `None` when no complete,
/// well-formed tag remains: malformed input is unknown, and the
/// caller trusts the marker.
fn xml_next_tag(xml: &str, from: usize) -> Option<XmlTag<'_>> {
    let bytes = xml.as_bytes();
    let mut i = from;
    loop {
        let lt = xml[i..].find('<')? + i;
        let rest = &xml[lt..];
        // Constructs that are not elements: skip to their end.
        let skip_to = if rest.starts_with("<!--") {
            rest.find("-->").map(|e| lt + e + 3)
        } else if rest.starts_with("<![CDATA[") {
            rest.find("]]>").map(|e| lt + e + 3)
        } else if rest.starts_with("<?") {
            rest.find("?>").map(|e| lt + e + 2)
        } else if rest.starts_with("<!") {
            rest.find('>').map(|e| lt + e + 1)
        } else {
            None
        };
        if let Some(next) = skip_to {
            i = next;
            continue;
        }
        if rest.starts_with("<!") || rest.starts_with("<?") {
            return None; // unterminated construct
        }
        let mut j = lt + 1;
        let kind_close = bytes.get(j) == Some(&b'/');
        if kind_close {
            j += 1;
        }
        let name_start = j;
        while j < bytes.len()
            && (bytes[j].is_ascii_alphanumeric() || matches!(bytes[j], b'_' | b'-' | b'.' | b':'))
        {
            j += 1;
        }
        if j == name_start
            || !(bytes[name_start].is_ascii_alphabetic() || bytes[name_start] == b'_')
        {
            return None; // `<` not starting a tag: malformed
        }
        let name = &xml[name_start..j];
        if kind_close {
            while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            if bytes.get(j) != Some(&b'>') {
                return None;
            }
            return Some(XmlTag {
                name,
                start: lt,
                after: j + 1,
                kind: XmlTagKind::Close,
            });
        }
        // Open tag: skip attributes (any order, single- or
        // double-quoted values) up to `>` or `/>`.
        loop {
            while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            match bytes.get(j) {
                Some(b'>') => {
                    return Some(XmlTag {
                        name,
                        start: lt,
                        after: j + 1,
                        kind: XmlTagKind::Open,
                    })
                }
                Some(b'/') if bytes.get(j + 1) == Some(&b'>') => {
                    return Some(XmlTag {
                        name,
                        start: lt,
                        after: j + 2,
                        kind: XmlTagKind::SelfClosing,
                    })
                }
                Some(_) => {
                    // Attribute name, `=`, quoted value.
                    let attr_start = j;
                    while j < bytes.len()
                        && (bytes[j].is_ascii_alphanumeric()
                            || matches!(bytes[j], b'_' | b'-' | b'.' | b':'))
                    {
                        j += 1;
                    }
                    if j == attr_start {
                        return None;
                    }
                    while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                        j += 1;
                    }
                    if bytes.get(j) != Some(&b'=') {
                        return None;
                    }
                    j += 1;
                    while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                        j += 1;
                    }
                    let quote = *bytes.get(j)?;
                    if quote != b'"' && quote != b'\'' {
                        return None;
                    }
                    j += 1;
                    while j < bytes.len() && bytes[j] != quote {
                        j += 1;
                    }
                    if j >= bytes.len() {
                        return None;
                    }
                    j += 1;
                }
                None => return None,
            }
        }
    }
}

/// Inner XML of the first `<tag>...</tag>` element (any namespace
/// prefix, any attributes; a self-closing element has empty
/// inner XML), untrimmed. Nested elements of the same name are
/// depth-counted. Deliberately a small scanner, not a parser:
/// the probe only reads the canonical Task Scheduler schema,
/// and anything it cannot find is unknown (trust the marker),
/// never a mismatch.
fn xml_element_inner<'a>(xml: &'a str, tag: &str) -> Option<&'a str> {
    let mut from = 0;
    loop {
        let open = xml_next_tag(xml, from)?;
        if open.kind == XmlTagKind::Close || open.local() != tag {
            from = open.after;
            continue;
        }
        if open.kind == XmlTagKind::SelfClosing {
            return Some(&xml[open.after..open.after]);
        }
        let inner_start = open.after;
        let mut depth = 1usize;
        let mut scan = inner_start;
        loop {
            let next = xml_next_tag(xml, scan)?;
            match next.kind {
                XmlTagKind::Open if next.local() == tag => depth += 1,
                XmlTagKind::Close if next.local() == tag => {
                    depth -= 1;
                    if depth == 0 {
                        // The close tag starts where its `<` is;
                        // `after` is past `>`, so walk back over
                        // `</name>` plus any whitespace before `>`.
                        let close_start = xml[..next.after - 1].rfind('<')?;
                        return Some(&xml[inner_start..close_start]);
                    }
                }
                _ => {}
            }
            scan = next.after;
        }
    }
}

/// Whether an element with this local name occurs at all (open
/// or self-closing), regardless of whether it is well-formed
/// inside.
fn xml_has_element(xml: &str, tag: &str) -> bool {
    let mut from = 0;
    while let Some(found) = xml_next_tag(xml, from) {
        if found.kind != XmlTagKind::Close && found.local() == tag {
            return true;
        }
        from = found.after;
    }
    false
}

/// Local names of the top-level child elements of `inner`, in
/// document order (duplicates kept).
fn xml_child_names<'a>(inner: &'a str) -> Vec<&'a str> {
    let mut names = Vec::new();
    let mut depth = 0usize;
    let mut from = 0;
    while let Some(found) = xml_next_tag(inner, from) {
        match found.kind {
            XmlTagKind::Open => {
                if depth == 0 {
                    names.push(found.local());
                }
                depth += 1;
            }
            XmlTagKind::SelfClosing => {
                if depth == 0 {
                    names.push(found.local());
                }
            }
            XmlTagKind::Close => depth = depth.saturating_sub(1),
        }
        from = found.after;
    }
    names
}

/// Text of the first `<tag>...</tag>` element in `xml`, XML-
/// unescaped and trimmed. CDATA sections contribute their literal
/// content; nested markup or a malformed entity makes the value
/// unknown (`None`), never a guessed string.
fn xml_element_text(xml: &str, tag: &str) -> Option<String> {
    xml_inner_text(xml_element_inner(xml, tag)?)
}

/// All `<tag>` element texts in `xml`, in document order; an
/// entry is `None` when that element's text is unknown.
fn xml_all_element_texts(xml: &str, tag: &str) -> Vec<Option<String>> {
    let mut texts = Vec::new();
    let mut rest = xml;
    while let Some(inner) = xml_element_inner(rest, tag) {
        texts.push(xml_inner_text(inner));
        // Advance past this element: its inner XML ends where
        // the close tag starts, so resume after that close tag.
        // `inner` is a subslice of `rest`; locate its end.
        let inner_end = inner.as_ptr() as usize - rest.as_ptr() as usize + inner.len();
        match xml_next_tag(rest, inner_end) {
            Some(close) if close.kind == XmlTagKind::Close && close.local() == tag => {
                rest = &rest[close.after..];
            }
            // Self-closing element (empty inner at the tag): the
            // next search must not find it again. Its `<` is the
            // last one before `inner_end`... for an empty inner
            // from `<tag/>`, inner points just past `/>` only in
            // the sense of an empty slice there; resume from
            // inner_end and rely on the scanner moving forward.
            // To guarantee progress, step one byte if needed.
            _ => {
                if inner_end >= rest.len() {
                    break;
                }
                rest = &rest[inner_end.max(1)..];
            }
        }
        if rest.is_empty() {
            break;
        }
    }
    texts
}

/// The character-data content of a leaf element's inner XML:
/// plain text (entity-unescaped) and CDATA sections (literal),
/// comments and processing instructions skipped. Any nested
/// element makes it unknown.
fn xml_inner_text(inner: &str) -> Option<String> {
    let mut out = String::new();
    let mut rest = inner;
    loop {
        let Some(lt) = rest.find('<') else {
            out.push_str(&xml_unescape(rest)?);
            break;
        };
        out.push_str(&xml_unescape(&rest[..lt])?);
        let tail = &rest[lt..];
        if let Some(cdata) = tail.strip_prefix("<![CDATA[") {
            let end = cdata.find("]]>")?;
            out.push_str(&cdata[..end]);
            rest = &cdata[end + 3..];
        } else if tail.starts_with("<!--") {
            let end = tail.find("-->")?;
            rest = &tail[end + 3..];
        } else if tail.starts_with("<?") {
            let end = tail.find("?>")?;
            rest = &tail[end + 2..];
        } else {
            return None; // nested markup in a leaf element
        }
    }
    Some(out.trim().to_string())
}

/// Undo the five predefined XML entities plus numeric character
/// references. Anything else — an unknown entity, a bare `&`, a
/// reference to a character XML cannot represent — is malformed
/// XML and makes the value unknown (`None`): a path that
/// legitimately contains `&foo;` is serialised `&amp;foo;` and
/// unescapes correctly here, so guessing at the malformed form
/// could only invent a mismatch.
fn xml_unescape(text: &str) -> Option<String> {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(idx) = rest.find('&') {
        out.push_str(&rest[..idx]);
        let tail = &rest[idx..];
        let semi = tail.find(';').filter(|&i| i <= 10)?;
        let entity = &tail[1..semi];
        let decoded = match entity {
            "amp" => Some('&'),
            "lt" => Some('<'),
            "gt" => Some('>'),
            "quot" => Some('"'),
            "apos" => Some('\''),
            _ => entity
                .strip_prefix("#x")
                .and_then(|h| u32::from_str_radix(h, 16).ok())
                .or_else(|| entity.strip_prefix('#').and_then(|d| d.parse().ok()))
                .and_then(|n| {
                    // Only characters XML 1.0 can represent.
                    matches!(n, 0x9 | 0xA | 0xD | 0x20..=0xD7FF | 0xE000..=0xFFFD | 0x10000..=0x10FFFF)
                        .then(|| char::from_u32(n))
                        .flatten()
                }),
        }?;
        out.push(decoded);
        rest = &tail[semi + 1..];
    }
    out.push_str(rest);
    Some(out)
}

/// Parse a Task Scheduler repetition interval (`PT2H30M`,
/// `PT45M`, `P1DT2H`, `PT90S`, `P1W`) into whole seconds. `None`
/// for shapes outside the week/day/hour/minute/second subset
/// (years, months, fractions, signs, empty) — unknown, not a
/// mismatch.
fn iso8601_interval_seconds(text: &str) -> Option<i64> {
    let rest = text.strip_prefix('P')?;
    if rest.is_empty() {
        return None;
    }
    let (date, time) = match rest.split_once('T') {
        Some((d, t)) => (d, Some(t)),
        None => (rest, None),
    };
    let mut seconds: i64 = 0;
    let mut components = 0usize;
    let mut date = date;
    for (suffix, scale) in [('W', 7 * 86_400i64), ('D', 86_400)] {
        if let Some(idx) = date.find(suffix) {
            let (num, tail) = date.split_at(idx);
            seconds = seconds.checked_add(num.parse::<i64>().ok()?.checked_mul(scale)?)?;
            components += 1;
            date = &tail[1..];
        }
    }
    if !date.is_empty() {
        return None;
    }
    if let Some(mut time) = time {
        if time.is_empty() && components == 0 {
            return None; // bare `PT`
        }
        for (suffix, scale) in [('H', 3600i64), ('M', 60), ('S', 1)] {
            if let Some(idx) = time.find(suffix) {
                let (num, tail) = time.split_at(idx);
                seconds = seconds.checked_add(num.parse::<i64>().ok()?.checked_mul(scale)?)?;
                components += 1;
                time = &tail[1..];
            }
        }
        if !time.is_empty() {
            return None;
        }
    }
    (components > 0).then_some(seconds)
}

/// Split a Windows command-line argument string into tokens the
/// way the receiving process would see them: whitespace
/// separates, double quotes group (and are removed), and a
/// backslash before a quote escapes it (other backslashes are
/// literal path separators). Comparing token lists instead of
/// raw strings keeps extra spaces/tabs or different quoting in
/// the stored `Arguments` from reading as drift, while a
/// different file or flag still proves a mismatch.
fn windows_arg_tokens(args: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut in_quotes = false;
    let mut has_token = false;
    let mut chars = args.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\\' => {
                // Count the backslash run: pairs collapse, and
                // an odd trailing backslash escapes a quote.
                let mut run = 1usize;
                while chars.peek() == Some(&'\\') {
                    chars.next();
                    run += 1;
                }
                if chars.peek() == Some(&'"') {
                    current.extend(std::iter::repeat_n('\\', run / 2));
                    if run % 2 == 1 {
                        current.push('"');
                        chars.next();
                    }
                    // Even run: the quote still toggles, handled
                    // by leaving it for the next iteration.
                } else {
                    current.extend(std::iter::repeat_n('\\', run));
                }
                has_token = true;
            }
            '"' => {
                in_quotes = !in_quotes;
                has_token = true;
            }
            c if c.is_whitespace() && !in_quotes => {
                if has_token {
                    tokens.push(std::mem::take(&mut current));
                    has_token = false;
                }
            }
            c => {
                current.push(c);
                has_token = true;
            }
        }
    }
    if has_token {
        tokens.push(current);
    }
    tokens
}

/// Whether the installed task's XML provably differs from `m`'s
/// current spec (see the section comment). Only fields that parse
/// cleanly can prove a difference: the action command/arguments,
/// the trigger kind, the start-boundary wall time (full date for
/// OneTime, against the recorded boundary when there is one), the
/// weekly day set and week interval, the monthly day/month sets,
/// and the hourly repetition interval. A disabled task is user
/// intent, like a deleted one, and is never drift — healing it
/// with `/create /f` would silently re-enable it.
fn schtasks_xml_mismatch(
    xml: &str,
    m: &ScheduledMacro,
    exe: &str,
    onetime: Option<NaiveDateTime>,
) -> bool {
    // Scope the searches to their schema sections when present,
    // so e.g. a `<Command>` quoted inside the description cannot
    // be mistaken for the action. Fragments without the section
    // fall back to the whole document (the old behaviour).
    let triggers = xml_element_inner(xml, "Triggers").unwrap_or(xml);
    let actions = xml_element_inner(xml, "Actions");
    let settings = xml_element_inner(xml, "Settings").unwrap_or(xml);

    // Disabled (task-level or trigger-level, `false`/`0` in the
    // schema's boolean spelling) is user intent: never drift,
    // whatever else differs.
    let disabled = |scope: &str| {
        xml_all_element_texts(scope, "Enabled")
            .into_iter()
            .flatten()
            .any(|v| v.eq_ignore_ascii_case("false") || v == "0")
    };
    if disabled(settings) || disabled(triggers) {
        return false;
    }

    // Action: `/tr "<exe>" "<file>" /a /c` lands as Command=<exe>,
    // Arguments="<file>" /a /c (quotes may or may not survive the
    // schtasks parse — compare quote-insensitively, and paths
    // case-insensitively like the Windows filesystem).
    let exec = actions.and_then(|a| xml_element_inner(a, "Exec"));
    if let Some(actions_inner) = actions {
        if exec.is_none() && !xml_child_names(actions_inner).is_empty() {
            // A present task whose action is not an Exec at all
            // (COM handler, e-mail, message box) provably does
            // not run the macro. An absent/empty Actions section
            // stays unknown.
            return true;
        }
    }
    let action_scope = exec.or(actions).unwrap_or(xml);
    let normalise_path = |s: &str| s.trim().trim_matches('"').replace('/', "\\").to_lowercase();
    match xml_element_text(action_scope, "Command") {
        Some(command) => {
            if command.is_empty() || normalise_path(&command) != normalise_path(exe) {
                return true;
            }
        }
        // An Exec without a Command cannot run anything; only
        // proven when the Exec element itself was found.
        None if exec.is_some() && !xml_has_element(action_scope, "Command") => return true,
        None => {}
    }
    match xml_element_text(action_scope, "Arguments") {
        Some(arguments) => {
            let got: Vec<String> = windows_arg_tokens(&arguments)
                .iter()
                .map(|t| t.to_lowercase())
                .collect();
            let mut want = vec![m.file.to_lowercase(), "/a".to_string(), "/c".to_string()];
            // Forward slashes in the stored file path name the
            // same file on Windows.
            if let Some(first) = got.first() {
                want[0] = want[0].replace('/', "\\");
                let got_first = first.replace('/', "\\");
                if got_first != want[0] || got[1..] != want[1..] {
                    return true;
                }
            } else {
                return true; // empty Arguments: the macro never runs
            }
        }
        None if exec.is_some() && !xml_has_element(action_scope, "Arguments") => return true,
        None => {}
    }

    // Trigger kind: a kind this frequency never registers (an
    // added logon/boot trigger, a TimeTrigger where a calendar
    // schedule belongs, …) is proven drift. No recognisable
    // trigger element at all stays unknown.
    const TRIGGER_KINDS: [&str; 8] = [
        "CalendarTrigger",
        "TimeTrigger",
        "BootTrigger",
        "LogonTrigger",
        "IdleTrigger",
        "RegistrationTrigger",
        "EventTrigger",
        "SessionStateChangeTrigger",
    ];
    let present_kinds: Vec<&str> = TRIGGER_KINDS
        .iter()
        .copied()
        .filter(|kind| xml_has_element(triggers, kind))
        .collect();
    let kind_ok = |kind: &str| match m.frequency {
        Frequency::Daily | Frequency::Weekly | Frequency::Monthly => kind == "CalendarTrigger",
        Frequency::OneTime => kind == "TimeTrigger",
        // `/sc hourly|minute` may land as a TimeTrigger or a
        // daily CalendarTrigger, both carrying the repetition.
        Frequency::Hourly => kind == "TimeTrigger" || kind == "CalendarTrigger",
    };
    if present_kinds.iter().any(|kind| !kind_ok(kind)) {
        return true;
    }
    // A repetition on a frequency that registers none fires the
    // macro extra times a day.
    if m.frequency != Frequency::Hourly && xml_has_element(triggers, "Repetition") {
        return true;
    }

    // Start boundary.
    let (hh, mm) = parse_time(&m.time);
    if let Some(boundary) = xml_element_text(triggers, "StartBoundary") {
        // `YYYY-MM-DDTHH:MM[:SS][.fff][Z|±HH:MM]`. Validate the
        // shape before trusting any of it; a malformed boundary
        // is unknown. A `Z` suffix makes the wall time UTC, not
        // local, so it cannot be compared without a timezone —
        // unknown too. A numeric offset keeps the local wall
        // time in Task Scheduler serialisations, so it compares
        // as before.
        let b = boundary.as_bytes();
        let shape_ok = b.len() >= 16
            && b[..4].iter().all(u8::is_ascii_digit)
            && b[4] == b'-'
            && b[5..7].iter().all(u8::is_ascii_digit)
            && b[7] == b'-'
            && b[8..10].iter().all(u8::is_ascii_digit)
            && b[10] == b'T'
            && b[11..13].iter().all(u8::is_ascii_digit)
            && b[13] == b':'
            && b[14..16].iter().all(u8::is_ascii_digit);
        let ranges_ok = shape_ok
            && boundary[5..7]
                .parse::<u32>()
                .is_ok_and(|mo| (1..=12).contains(&mo))
            && boundary[8..10]
                .parse::<u32>()
                .is_ok_and(|d| (1..=31).contains(&d))
            && boundary[11..13].parse::<u32>().is_ok_and(|h| h <= 23)
            && boundary[14..16].parse::<u32>().is_ok_and(|mi| mi <= 59);
        if ranges_ok && !boundary.ends_with(['Z', 'z']) {
            let date_time = &boundary[..16];
            if !date_time.ends_with(&format!("T{hh:02}:{mm:02}")) {
                return true;
            }
            // Nonzero seconds: registration only ever sets whole
            // minutes, so `:45` fires late every time.
            if b.get(16) == Some(&b':')
                && b.get(17..19)
                    .is_some_and(|s| s.iter().all(u8::is_ascii_digit))
                && &boundary[17..19] != "00"
            {
                return true;
            }
            if m.frequency == Frequency::OneTime {
                let expected = onetime.unwrap_or_else(|| onetime_candidate(m, hh, mm));
                let want = format!(
                    "{:04}-{:02}-{:02}T{:02}:{:02}",
                    expected.year(),
                    expected.month(),
                    expected.day(),
                    expected.hour(),
                    expected.minute()
                );
                if date_time != want {
                    return true;
                }
            }
        }
    }
    let has = |tag: &str| xml_has_element(triggers, tag);
    match m.frequency {
        Frequency::Daily => {
            if has("ScheduleByWeek") || has("ScheduleByMonth") || has("ScheduleByMonthDOW") {
                return true;
            }
            if let Some(days) = xml_element_text(triggers, "DaysInterval") {
                if days.parse::<i64>().is_ok_and(|d| d != 1) {
                    return true;
                }
            }
        }
        Frequency::Weekly => {
            if has("ScheduleByDay") || has("ScheduleByMonth") || has("ScheduleByMonthDOW") {
                return true;
            }
            if let Some(weeks) = xml_element_text(triggers, "WeeksInterval") {
                if weeks.parse::<i64>().is_ok_and(|w| w != 1) {
                    return true;
                }
            }
            if let Some(days) = xml_element_inner(triggers, "DaysOfWeek") {
                let mut present: Vec<&str> = xml_child_names(days);
                present.sort_unstable();
                present.dedup();
                let mut expected: Vec<&str> = if (0..=6).contains(&m.day_of_week) {
                    vec![day_name(m.day_of_week)]
                } else {
                    (0..7).map(day_name).collect()
                };
                expected.sort_unstable();
                if present != expected {
                    return true;
                }
            }
        }
        Frequency::Monthly => {
            if has("ScheduleByDay") || has("ScheduleByWeek") || has("ScheduleByMonthDOW") {
                return true;
            }
            if let Some(days) = xml_element_inner(triggers, "DaysOfMonth") {
                // `<Day>Last</Day>` and friends parse as present
                // but unequal; an empty DaysOfMonth never fires.
                let present = xml_all_element_texts(days, "Day");
                let want = i64::from(m.day_of_month.clamp(1, 31));
                let matches = present.len() == 1
                    && present[0]
                        .as_deref()
                        .is_some_and(|d| d.parse::<i64>().is_ok_and(|d| d == want));
                // A Day whose text is unknown (malformed) stays
                // unknown rather than proving drift.
                if !matches && present.iter().all(|t| t.is_some()) {
                    return true;
                }
            }
            if let Some(months) = xml_element_inner(triggers, "Months") {
                const MONTHS: [&str; 12] = [
                    "January",
                    "February",
                    "March",
                    "April",
                    "May",
                    "June",
                    "July",
                    "August",
                    "September",
                    "October",
                    "November",
                    "December",
                ];
                let mut present: Vec<&str> = xml_child_names(months);
                present.sort_unstable();
                present.dedup();
                let mut expected: Vec<&str> = MONTHS.to_vec();
                expected.sort_unstable();
                if present != expected {
                    return true;
                }
            }
        }
        Frequency::Hourly => {
            // Only the interval itself is checked (either trigger
            // kind above may carry it); a recognised trigger with
            // no repetition interval at all fires once, not
            // hourly.
            match xml_element_text(triggers, "Interval") {
                Some(interval) => {
                    let interval_hours = m.interval_hours.max(0);
                    let interval_minutes = m.interval_minutes.max(0);
                    let expected_minutes = if interval_hours > 0 && interval_minutes == 0 {
                        i64::from(interval_hours.min(23)) * 60
                    } else {
                        (i64::from(interval_hours) * 60 + i64::from(interval_minutes))
                            .clamp(1, 1439)
                    };
                    if iso8601_interval_seconds(&interval)
                        .is_some_and(|got| got != expected_minutes * 60)
                    {
                        return true;
                    }
                }
                None if !present_kinds.is_empty() && !xml_has_element(triggers, "Interval") => {
                    return true;
                }
                None => {}
            }
        }
        Frequency::OneTime => {
            if has("ScheduleByDay")
                || has("ScheduleByWeek")
                || has("ScheduleByMonth")
                || has("ScheduleByMonthDOW")
            {
                return true;
            }
            if xml_has_element(triggers, "Interval") {
                return true; // a repeating "once" is not this spec
            }
        }
    }
    false
}

// ---------------- OneTime expiry bookkeeping ----------------
//
// A OneTime entry's picked start (`onetime_candidate`) is NOT always
// the boundary the OS task was registered with: registering a past
// pick rolls the boundary forward to "now + 1 minute"
// (`onetime_start`, run-ASAP-once). The startup heal that removes an
// already-missed OneTime registration must therefore know the
// EFFECTIVE boundary, or it would cancel a just-registered
// rolled-forward task that has not fired yet. The boundary is
// recorded as a suffix on the applied-spec marker value; after the
// heal removes the OS task the suffix becomes an "expired"
// tombstone so the removal (and its log line) happens once, not on
// every app start. The store entry itself is kept — the reference
// has no store and leaves the expired task in Task Scheduler, and
// re-scheduling the same file overwrites entry, marker and OS task
// together.

/// Marker suffix: `|onetime-boundary:YYYYMMDDHHMM` — the effective
/// boundary the OS task was registered with.
const ONETIME_BOUNDARY_SEP: &str = "|onetime-boundary:";
/// Marker suffix: `|onetime-expired:YYYYMMDDHHMM` — tombstone left
/// by the expiry heal; the stamp is the boundary that expired.
const ONETIME_EXPIRED_SEP: &str = "|onetime-expired:";

/// Marker suffix: `|superseded-removed` — tombstone left after
/// `apply_all` confirms a superseded same-file entry's OS
/// registration is gone and prunes the entry from the store.
/// Deliberately NOT stripped by [`marker_spec_part`]: if an
/// identical entry is later re-added, its spec must not look
/// already applied — the registration is gone, so the gate has
/// to re-register it.
const SUPERSEDED_REMOVED_SUFFIX: &str = "|superseded-removed";

/// How long after its effective boundary a OneTime registration may
/// still legitimately fire late (cron/launchd invoking a job skipped
/// during suspend, clock jump). Matches the cron and launchd guards'
/// run window (`[boundary, boundary + 1 day]`); past it the
/// registration is dead weight — cron would only delete it at the
/// next annual invocation and the launchd guard would only refuse
/// it on wake — so `apply_all` heals it away instead of leaving it
/// installed.
const ONETIME_RUN_WINDOW_DAYS: i64 = 1;

/// Append the effective OneTime boundary to a spec fingerprint.
/// Non-OneTime registrations (`onetime == None`) keep the bare spec.
fn marker_with_onetime_boundary(spec: &str, onetime: Option<NaiveDateTime>) -> String {
    match onetime {
        Some(boundary) => format!("{spec}{ONETIME_BOUNDARY_SEP}{}", start_stamp(boundary)),
        None => spec.to_string(),
    }
}

/// The spec fingerprint part of a marker value, without any OneTime
/// boundary/expired suffix. The suffix is the LAST occurrence of its
/// separator followed by a 12-digit stamp at the very end, so a file
/// path inside the spec JSON containing the separator text cannot be
/// mistaken for it.
fn marker_spec_part(marker: &str) -> &str {
    for sep in [ONETIME_BOUNDARY_SEP, ONETIME_EXPIRED_SEP] {
        if marker_onetime_stamp(marker, sep).is_some() {
            if let Some(pos) = marker.rfind(sep) {
                return &marker[..pos];
            }
        }
    }
    marker
}

/// Parse the `YYYYMMDDHHMM` stamp after the last `sep` in a marker
/// value, when it is exactly the trailing 12 digits.
fn marker_onetime_stamp(marker: &str, sep: &str) -> Option<NaiveDateTime> {
    let pos = marker.rfind(sep)?;
    let stamp = &marker[pos + sep.len()..];
    if stamp.len() != 12 || !stamp.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    NaiveDateTime::parse_from_str(stamp, "%Y%m%d%H%M").ok()
}

/// The OneTime boundary a launchd plist was registered with, parsed
/// from its `StartCalendarInterval` Year/Month/Day/Hour/Minute
/// integer pairs. Legacy macOS registrations recorded no marker, so
/// the plist itself is the boundary record. `None` when any key is
/// missing/unparseable (a recurring plist, or a hand-edited one) —
/// the caller then falls back to the picked candidate. Parsed
/// semantically ([`parse_launchd_plist`]), so a `plutil`-reformatted
/// legacy plist (whitespace between key and value, reordered keys,
/// the array-of-one-dict calendar spelling) still yields its
/// boundary instead of falling back to a picked candidate that may
/// already be past — which would let the expiry heal remove a
/// registration that was rolled forward and has not fired yet.
fn plist_onetime_boundary(plist: &str) -> Option<NaiveDateTime> {
    let entries = parse_launchd_plist(plist)?;
    let calendar = plist_last_value(&entries, "StartCalendarInterval")?;
    let dict = match calendar {
        PlistValue::Dict(dict) => dict,
        PlistValue::Array(items) if items.len() == 1 => match &items[0] {
            PlistValue::Dict(dict) => dict,
            _ => return None,
        },
        _ => return None,
    };
    let value = |key: &str| -> Option<i64> {
        dict.iter()
            .rev()
            .find(|(k, _)| k == key)
            .and_then(|(_, v)| match v {
                PlistValue::Int(n) => Some(*n),
                _ => None,
            })
    };
    NaiveDate::from_ymd_opt(
        i32::try_from(value("Year")?).ok()?,
        u32::try_from(value("Month")?).ok()?,
        u32::try_from(value("Day")?).ok()?,
    )?
    .and_hms_opt(
        u32::try_from(value("Hour")?).ok()?,
        u32::try_from(value("Minute")?).ok()?,
        0,
    )
}

// ---------------- macOS plist semantic probe ----------------
//
// The launchd plist is a user-visible file other tools rewrite:
// `plutil -convert xml1` reindents and may reorder keys, editors
// respell entities, and users add keys this app does not own
// (`WorkingDirectory`, `EnvironmentVariables`, `RunAtLoad`,
// `KeepAlive`, `Disabled`, ...). A byte-compare against the
// canonical registration reads every one of those as drift and
// "heals" by rewriting the file — deleting the user's keys,
// re-enabling a disabled agent, and resetting the `StartInterval`
// clock. So the macOS verdict is semantic, with the same
// conservative shape as the Windows/Linux probes: only a PROVEN
// difference in a field this app owns (`Label`,
// `ProgramArguments`, `StartCalendarInterval`/`StartInterval`, and
// the absence of a competing `Program`) is drift; a disabled agent
// is user intent; anything unparseable (garbage, a binary plist,
// an oversized file) is unknown and trusts the recorded marker.

/// Largest on-disk plist the semantic probe will parse. The
/// canonical registration is ~1 KB; user extras can grow it, but a
/// multi-megabyte file is not a shape to judge at startup.
const LAUNCHD_PLIST_PROBE_MAX_BYTES: usize = 4 * 1024 * 1024;

/// Top-level keys this app owns in the LaunchAgent plist. A rewrite
/// replaces these (plus `Disabled`, whose removal is what
/// re-enabling means) and preserves every other top-level key.
const LAUNCHD_OWNED_KEYS: [&str; 6] = [
    "Label",
    "Program",
    "ProgramArguments",
    "StartCalendarInterval",
    "StartInterval",
    "Disabled",
];

/// A parsed plist value. `Other` covers `<real>`/`<date>`/`<data>`
/// and malformed integers: preserved verbatim in user keys, never
/// equal to an app-owned expectation.
#[derive(Debug, Clone, PartialEq)]
enum PlistValue {
    Str(String),
    Int(i64),
    Bool(bool),
    Array(Vec<PlistValue>),
    Dict(Vec<(String, PlistValue)>),
    Other,
}

/// One top-level `<key>`/value pair of a LaunchAgent plist, with
/// the raw source span so a rewrite can preserve user keys
/// verbatim.
#[derive(Debug)]
struct PlistEntry {
    key: String,
    value: PlistValue,
    start: usize,
    end: usize,
}

/// The semantic verdict on an on-disk LaunchAgent plist.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LaunchdPlistDrift {
    /// App-owned fields match the current spec (serialisation
    /// variants and extra user keys included).
    Match,
    /// An app-owned field provably differs.
    Mismatch,
    /// The user disabled the agent (`Disabled`): never heal it
    /// back on, whatever else differs.
    Disabled,
    /// Unparseable/oversized/binary: trust the recorded marker.
    Unknown,
}

/// Judge the on-disk plist bytes against `m`'s current spec.
/// `onetime` is the recorded effective OneTime boundary when there
/// is one (a rolled-forward registration must compare against the
/// boundary it was installed with, not a fresh roll).
fn launchd_plist_drift(
    bytes: &[u8],
    m: &ScheduledMacro,
    exe: &str,
    onetime: Option<NaiveDateTime>,
) -> LaunchdPlistDrift {
    if bytes.len() > LAUNCHD_PLIST_PROBE_MAX_BYTES {
        return LaunchdPlistDrift::Unknown;
    }
    // The XML decoder is shared with the schtasks probe: UTF-8,
    // UTF-16/32 with or without BOM. A binary plist decodes as
    // none of those (or fails the parse) and stays unknown.
    let Some(text) = decode_schtasks_xml(bytes) else {
        return LaunchdPlistDrift::Unknown;
    };
    let Some(entries) = parse_launchd_plist(&text) else {
        return LaunchdPlistDrift::Unknown;
    };
    if plist_is_disabled(&entries) {
        return LaunchdPlistDrift::Disabled;
    }
    let (hh, mm) = parse_time(&m.time);
    let canonical = launchd_plist_at(m, exe, hh, mm, onetime);
    let Some(canonical_entries) = parse_launchd_plist(&canonical) else {
        return LaunchdPlistDrift::Unknown;
    };
    if plist_owned_matches(&entries, &canonical_entries) {
        LaunchdPlistDrift::Match
    } else {
        LaunchdPlistDrift::Mismatch
    }
}

/// Whether the user disabled the agent. `Disabled` is a boolean in
/// the launchd schema; integer/string spellings a hand edit might
/// use are treated as the same intent — erring toward not
/// re-enabling. Any `Disabled` entry counts (duplicate keys are
/// not a shape to gamble a re-enable on).
fn plist_is_disabled(entries: &[PlistEntry]) -> bool {
    entries.iter().filter(|e| e.key == "Disabled").any(|e| {
        matches!(&e.value, PlistValue::Bool(true))
            || matches!(&e.value, PlistValue::Int(n) if *n != 0)
            || matches!(&e.value, PlistValue::Str(v)
            if matches!(v.trim().to_ascii_lowercase().as_str(), "true" | "yes" | "1"))
    })
}

/// The last value for `key` (plist dict semantics for duplicates),
/// or `None` when absent.
fn plist_last_value<'a>(entries: &'a [PlistEntry], key: &str) -> Option<&'a PlistValue> {
    entries
        .iter()
        .rev()
        .find(|e| e.key == key)
        .map(|e| &e.value)
}

/// Whether the app-owned fields of `entries` match the canonical
/// registration. Extra user keys are ignored; a duplicated
/// app-owned key never matches (which copy launchd honours is not
/// worth guessing — the heal normalises it, preserving user keys).
fn plist_owned_matches(entries: &[PlistEntry], canonical: &[PlistEntry]) -> bool {
    for key in LAUNCHD_OWNED_KEYS {
        if key != "Disabled" && entries.iter().filter(|e| e.key == key).count() > 1 {
            return false;
        }
    }
    // A competing `Program` is drift even beside matching
    // `ProgramArguments`: which one launchd runs is its choice,
    // not a serialisation variant.
    if plist_last_value(entries, "Program").is_some() {
        return false;
    }
    if plist_last_value(entries, "Label") != plist_last_value(canonical, "Label") {
        return false;
    }
    fn arguments<'a>(entries: &'a [PlistEntry]) -> Option<Vec<&'a str>> {
        match plist_last_value(entries, "ProgramArguments") {
            Some(PlistValue::Array(items)) => items
                .iter()
                .map(|item| match item {
                    PlistValue::Str(s) => Some(s.as_str()),
                    _ => None,
                })
                .collect(),
            _ => None,
        }
    }
    if arguments(entries) != arguments(canonical) || arguments(canonical).is_none() {
        return false;
    }
    // Exactly the canonical trigger: a calendar registration with
    // an added `StartInterval` (or vice versa) fires extra times.
    match (
        plist_last_value(canonical, "StartCalendarInterval"),
        plist_last_value(canonical, "StartInterval"),
    ) {
        (Some(want), None) => {
            plist_last_value(entries, "StartInterval").is_none()
                && plist_last_value(entries, "StartCalendarInterval")
                    .is_some_and(|got| plist_calendar_matches(got, want))
        }
        (None, Some(want)) => {
            plist_last_value(entries, "StartCalendarInterval").is_none()
                && plist_last_value(entries, "StartInterval") == Some(want)
        }
        _ => false,
    }
}

/// Calendar-interval equivalence: a single dict and an array of
/// dicts are the same launchd trigger, dict key order and array
/// order do not matter, duplicate dicts are harmless, and
/// `Weekday` 7 is Sunday just like 0. Values must be integers —
/// a `<string>14</string>` Hour is a shape launchd does not
/// honour, so it is drift to heal, not a variant to trust. Extra
/// keys inside a calendar dict (a `Month` narrowing a Daily
/// schedule) change when it fires and likewise never match.
fn plist_calendar_matches(got: &PlistValue, want: &PlistValue) -> bool {
    fn normalise(value: &PlistValue) -> Option<Vec<Vec<(String, i64)>>> {
        let dicts: Vec<&Vec<(String, PlistValue)>> = match value {
            PlistValue::Dict(dict) => vec![dict],
            PlistValue::Array(items) => items
                .iter()
                .map(|item| match item {
                    PlistValue::Dict(dict) => Some(dict),
                    _ => None,
                })
                .collect::<Option<Vec<_>>>()?,
            _ => return None,
        };
        let mut out: Vec<Vec<(String, i64)>> = Vec::new();
        for dict in dicts {
            let mut pairs: Vec<(String, i64)> = Vec::new();
            for (key, value) in dict {
                let PlistValue::Int(n) = value else {
                    return None;
                };
                let n = if key == "Weekday" && *n == 7 { 0 } else { *n };
                // Duplicate key inside one dict: last wins.
                pairs.retain(|(k, _)| k != key);
                pairs.push((key.clone(), n));
            }
            pairs.sort();
            out.push(pairs);
        }
        out.sort();
        out.dedup();
        Some(out)
    }
    match (normalise(got), normalise(want)) {
        (Some(got), Some(want)) => got == want,
        _ => false,
    }
}

/// The canonical plist with the user's extra top-level keys from
/// the existing plist spliced in verbatim (raw source spans, so
/// nested dicts/arrays, comments inside an entry and the user's
/// own formatting survive). App-owned keys and `Disabled` are not
/// preserved — the canonical registration replaces them.
fn plist_with_preserved_user_keys(
    canonical: &str,
    existing_text: &str,
    entries: &[PlistEntry],
) -> String {
    let preserved: Vec<&str> = entries
        .iter()
        .filter(|e| !LAUNCHD_OWNED_KEYS.contains(&e.key.as_str()))
        .map(|e| &existing_text[e.start..e.end])
        .collect();
    if preserved.is_empty() {
        return canonical.to_string();
    }
    let Some(head) = canonical.strip_suffix("</dict></plist>") else {
        return canonical.to_string();
    };
    format!("{head}  {}\n</dict></plist>", preserved.join("\n  "))
}

/// Parse an XML plist's top-level dict entries. Deliberately a
/// small scanner over [`xml_next_tag`] (comments, CDATA, processing
/// instructions and the DOCTYPE are skipped by it), not a general
/// XML parser: anything it cannot shape confidently is `None`
/// (unknown — trust the marker), never a guessed entry. Requires
/// the `<plist><dict>...</dict></plist>` root launchd requires; a
/// bare dict fragment is unknown, not a match. String text is NOT
/// trimmed (a path's leading/trailing spaces are significant) and
/// entities/CDATA decode to the value launchd would see.
fn parse_launchd_plist(xml: &str) -> Option<Vec<PlistEntry>> {
    let mut pos = 0usize;
    let root = plist_expect_tag(xml, &mut pos)?;
    if root.name != "plist" || root.kind != XmlTagKind::Open {
        return None;
    }
    let dict = plist_expect_tag(xml, &mut pos)?;
    if dict.name != "dict" {
        return None;
    }
    let entries = if dict.kind == XmlTagKind::SelfClosing {
        Vec::new()
    } else if dict.kind == XmlTagKind::Open {
        plist_parse_dict_entries(xml, &mut pos, 0)?
    } else {
        return None;
    };
    let close = plist_expect_tag(xml, &mut pos)?;
    if close.name != "plist" || close.kind != XmlTagKind::Close {
        return None;
    }
    // Only whitespace (and skipped comments/PIs) may follow.
    if xml_next_tag(xml, pos).is_some() || !plist_gap_is_blank(&xml[pos..]) {
        return None;
    }
    Some(entries)
}

/// The next tag, requiring only whitespace (and skipped
/// comments/PIs/DOCTYPE) before it: character data between plist
/// elements is malformed. Advances `pos` past the tag.
fn plist_expect_tag<'a>(xml: &'a str, pos: &mut usize) -> Option<XmlTag<'a>> {
    let tag = xml_next_tag(xml, *pos)?;
    if !plist_gap_is_blank(&xml[*pos..tag.start]) {
        return None;
    }
    *pos = tag.after;
    Some(tag)
}

/// Whether the text between plist elements is only whitespace and
/// the constructs `xml_next_tag` skips (comments, PIs, the
/// DOCTYPE); any other character data is malformed.
fn plist_gap_is_blank(gap: &str) -> bool {
    let mut gap = gap;
    loop {
        gap = gap.trim_start();
        let skipped = if let Some(rest) = gap.strip_prefix("<!--") {
            rest.find("-->").map(|e| &rest[e + 3..])
        } else if let Some(rest) = gap.strip_prefix("<?") {
            rest.find("?>").map(|e| &rest[e + 2..])
        } else if let Some(rest) = gap.strip_prefix("<!") {
            rest.find('>').map(|e| &rest[e + 1..])
        } else {
            None
        };
        match skipped {
            Some(rest) => gap = rest,
            None => return gap.trim().is_empty(),
        }
    }
}

/// Parse `<key>`/value pairs up to the matching `</dict>`
/// (`pos` is just past the opening `<dict>`).
fn plist_parse_dict_entries(xml: &str, pos: &mut usize, depth: usize) -> Option<Vec<PlistEntry>> {
    if depth > 64 {
        return None;
    }
    let mut entries = Vec::new();
    loop {
        let tag = plist_expect_tag(xml, pos)?;
        match (tag.name, tag.kind) {
            ("dict", XmlTagKind::Close) => return Some(entries),
            ("key", XmlTagKind::Open) => {
                let start = tag.start;
                let key = plist_leaf_text(xml, pos, "key")?;
                let value = plist_parse_value(xml, pos, depth + 1)?;
                entries.push(PlistEntry {
                    key,
                    value,
                    start,
                    end: *pos,
                });
            }
            ("key", XmlTagKind::SelfClosing) => {
                let start = tag.start;
                let value = plist_parse_value(xml, pos, depth + 1)?;
                entries.push(PlistEntry {
                    key: String::new(),
                    value,
                    start,
                    end: *pos,
                });
            }
            _ => return None,
        }
    }
}

/// Parse one plist value element at `pos`.
fn plist_parse_value(xml: &str, pos: &mut usize, depth: usize) -> Option<PlistValue> {
    if depth > 64 {
        return None;
    }
    let tag = plist_expect_tag(xml, pos)?;
    match (tag.name, tag.kind) {
        ("string", XmlTagKind::Open) => Some(PlistValue::Str(plist_leaf_text(xml, pos, "string")?)),
        ("string", XmlTagKind::SelfClosing) => Some(PlistValue::Str(String::new())),
        ("integer", XmlTagKind::Open) => {
            let text = plist_leaf_text(xml, pos, "integer")?;
            Some(match text.trim().parse::<i64>() {
                Ok(n) => PlistValue::Int(n),
                Err(_) => PlistValue::Other,
            })
        }
        ("true", XmlTagKind::SelfClosing) => Some(PlistValue::Bool(true)),
        ("false", XmlTagKind::SelfClosing) => Some(PlistValue::Bool(false)),
        ("true", XmlTagKind::Open) => {
            plist_leaf_text(xml, pos, "true")?;
            Some(PlistValue::Bool(true))
        }
        ("false", XmlTagKind::Open) => {
            plist_leaf_text(xml, pos, "false")?;
            Some(PlistValue::Bool(false))
        }
        ("array", XmlTagKind::SelfClosing) => Some(PlistValue::Array(Vec::new())),
        ("array", XmlTagKind::Open) => {
            let mut items = Vec::new();
            loop {
                // Peek: `</array>` ends it, anything else is a value.
                let save = *pos;
                let next = plist_expect_tag(xml, pos)?;
                if next.name == "array" && next.kind == XmlTagKind::Close {
                    return Some(PlistValue::Array(items));
                }
                *pos = save;
                items.push(plist_parse_value(xml, pos, depth + 1)?);
            }
        }
        ("dict", XmlTagKind::SelfClosing) => Some(PlistValue::Dict(Vec::new())),
        ("dict", XmlTagKind::Open) => {
            let entries = plist_parse_dict_entries(xml, pos, depth + 1)?;
            Some(PlistValue::Dict(
                entries.into_iter().map(|e| (e.key, e.value)).collect(),
            ))
        }
        // `<real>`/`<date>`/`<data>` and anything else leaf-shaped:
        // a value we preserve but never compare equal. A nested
        // element inside makes the whole shape unknown.
        (_, XmlTagKind::SelfClosing) => Some(PlistValue::Other),
        (name, XmlTagKind::Open) => {
            plist_leaf_text(xml, pos, name)?;
            Some(PlistValue::Other)
        }
        _ => None,
    }
}

/// Character data of a leaf element whose opening tag was just
/// consumed, up to its close tag: entities decoded, CDATA literal,
/// comments/PIs skipped, nested markup unknown. NOT trimmed —
/// unlike the schtasks probe's [`xml_inner_text`], plist string
/// whitespace is significant. Raw CR/CRLF normalise to LF as XML
/// requires (an entity `&#13;` still decodes to a real CR).
fn plist_leaf_text(xml: &str, pos: &mut usize, name: &str) -> Option<String> {
    let mut out = String::new();
    loop {
        let lt = xml[*pos..].find('<')? + *pos;
        let raw = &xml[*pos..lt];
        out.push_str(&xml_unescape(
            &raw.replace("\r\n", "\n").replace('\r', "\n"),
        )?);
        let tail = &xml[lt..];
        if let Some(cdata) = tail.strip_prefix("<![CDATA[") {
            let end = cdata.find("]]>")?;
            out.push_str(&cdata[..end].replace("\r\n", "\n").replace('\r', "\n"));
            *pos = lt + "<![CDATA[".len() + end + "]]>".len();
        } else if tail.starts_with("<!--") {
            *pos = lt + tail.find("-->")? + 3;
        } else if tail.starts_with("<?") {
            *pos = lt + tail.find("?>")? + 2;
        } else {
            let tag = xml_next_tag(xml, lt)?;
            if tag.name != name || tag.kind != XmlTagKind::Close {
                return None;
            }
            *pos = tag.after;
            return Some(out);
        }
    }
}

// ---------------- Linux: crontab ----------------

/// Marker-safe task name for the cron block delimiters. The raw task
/// name can contain spaces, slashes (legal in Unix filenames) and
/// shell/`sed`-regex metacharacters, none of which may appear in a
/// `sed '/.../,/.../d'` address or a crontab comment token — and a
/// newline in a crafted file name must never split the block.
///
/// The encoding is INJECTIVE: `[A-Za-z0-9.-]` survive verbatim, `_`
/// doubles to `__`, and every other char becomes `_u<hex>_`. The
/// previous many-to-one sanitize (everything unsafe -> `_`) made
/// `a b.mcr`, `a_b.mcr` and `a+b.mcr` share one marker, so
/// installing or removing one schedule deleted the other's crontab
/// block while the applied-spec sidecar still claimed both were
/// installed — the overwritten schedule silently never fired again.
/// [`cron_block_delete_filter`] also deletes the legacy marker's
/// block so existing installs migrate instead of orphaning.
pub fn cron_marker(m: &ScheduledMacro) -> String {
    let mut out = String::new();
    for c in task_name(m).chars() {
        if c.is_ascii_alphanumeric() || c == '.' || c == '-' {
            out.push(c);
        } else if c == '_' {
            out.push_str("__");
        } else {
            out.push_str(&format!("_u{:x}_", c as u32));
        }
    }
    out
}

/// The pre-injective-encoding marker (everything outside
/// `[A-Za-z0-9._-]` collapsed to `_`), kept only so upsert/remove
/// can delete a block installed by an older build.
fn cron_marker_legacy(m: &ScheduledMacro) -> String {
    task_name(m)
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '.' || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// Escape a marker for a `grep -E` pattern: the marker charset
/// is `[A-Za-z0-9._-]`, of which only `.` is a regex metacharacter
/// outside a bracket expression — unescaped it would match any char,
/// so `a.mcr`'s delete pattern also matched `aXmcr`'s block.
fn cron_marker_pattern(marker: &str) -> String {
    marker.replace('.', "\\.")
}

/// `awk` filter removing `m`'s crontab block — both the current
/// marker and the legacy one (migration). Whole-line equality on
/// the begin/end comments (markers are passed via `-v`, so no
/// regex escaping is involved and a marker that is a prefix of
/// another entry's cannot match its lines), ignoring trailing
/// blanks/CR so a block saved with CRLF endings or trailing
/// spaces is still removed instead of duplicated by every heal.
///
/// Deliberately NOT a `sed '/begin/,/end/d'` range delete: when
/// the end line is missing (hand-edited crontab, truncated copy)
/// a sed range runs to EOF, wiping every user job below the stray
/// begin comment on the next upsert/remove. This filter buffers a
/// candidate block and only drops it once its matching end line
/// arrives; an unterminated block is flushed back verbatim at EOF
/// (or when a second begin line shows the first was stray, with
/// the complete block after it still removed). Preserving a
/// hand-broken block may leave its job firing alongside the new
/// one — recoverable, unlike silently deleted user jobs.
///
/// With `preserve` (the upsert path), the user's own lines
/// inside a dropped block — comments and environment
/// assignments, the launchd extra-keys analogue — are appended
/// to the files named by the `xf`/`yf` environment variables
/// (lines before the first job line to `xf`, lines after it to
/// `yf`, so an environment assignment keeps its position
/// relative to the job it affects), and the upsert script
/// re-emits them inside the new block. Commented-out job lines
/// are NOT preserved: an explicit re-schedule re-enables a
/// disabled block, and keeping the comment would leave the
/// block reading as disabled. Blank lines are formatting and
/// are dropped. The remove path preserves nothing: removing
/// the schedule removes its block, user lines included.
fn cron_block_delete_filter(m: &ScheduledMacro) -> String {
    cron_block_filter(m, false)
}

fn cron_block_filter(m: &ScheduledMacro, preserve: bool) -> String {
    let mut markers = vec![cron_marker(m)];
    let legacy = cron_marker_legacy(m);
    if legacy != markers[0] {
        markers.push(legacy);
    }
    let mut vars = String::from(" -v z='' -v xk='xf' -v yk='yf'");
    let mut begin_rules = String::new();
    let mut end_conds = Vec::new();
    for (i, marker) in markers.iter().enumerate() {
        let n = i + 1;
        vars.push_str(&format!(
            " -v b{n}='# openrecorder-begin: {marker}' -v e{n}='# openrecorder-end: {marker}'"
        ));
        begin_rules.push_str(&format!(
            "norm($0) == b{n} {{ flush(); skip = 1; cur = {n}; buf[++n] = $0; next }} "
        ));
        end_conds.push(format!("(cur == {n} && norm($0) == e{n})"));
    }
    // No double quotes anywhere (the upsert script must round-trip
    // the default runner's naive quoting), and no string literals
    // in the program at all — the marker lines and the empty
    // string arrive via `-v`, the preserve-file names via the
    // environment. The `extra` classification mirrors
    // `cron_block_line` approximately: a comment spelling a job
    // line (five schedule-shaped fields plus a command, or an
    // `@special`) is a disabled job, not a note to preserve.
    let assign = if preserve { "xf=$x yf=$y " } else { "" };
    let keep = if preserve { 1 } else { 0 };
    format!(
        "{assign}awk{vars} 'BEGIN {{ keep = {keep}; xf = ENVIRON[xk]; yf = ENVIRON[yk] }} \
         function norm(s) {{ sub(/[ \\t\\r]+$/, z, s); return s }} \
         function flush(i) {{ for (i = 1; i <= n; i++) print buf[i]; \
         delete buf; n = 0; skip = 0; cur = 0 }} \
         function extra(s, t) {{ t = s; sub(/^[ \\t]+/, z, t); \
         if (t ~ /^#/) {{ sub(/^#[ \\t]*/, z, t); \
         if (t ~ /^@(daily|midnight|weekly|monthly|yearly|annually|hourly)[ \\t]/) return 0; \
         if (t ~ /^([0-9*][0-9A-Za-z*,\\/-]*|[A-Za-z][A-Za-z][A-Za-z])[ \\t]+[0-9A-Za-z*,\\/-]+[ \\t]+[0-9A-Za-z*,\\/-]+[ \\t]+[0-9A-Za-z*,\\/-]+[ \\t]+[0-9A-Za-z*,\\/-]+[ \\t]+/) return 0; \
         return 1 }} \
         if (t ~ /^[A-Za-z_][A-Za-z0-9_]*[ \\t]*=/) return 1; return 0 }} \
         function jobline(s, t) {{ t = s; sub(/^[ \\t]+/, z, t); \
         if (t == z) return 0; if (t ~ /^#/) return 1; \
         if (t ~ /^[A-Za-z_][A-Za-z0-9_]*[ \\t]*=/) return 0; return 1 }} \
         function drop(i, seen) {{ if (keep) {{ seen = 0; \
         for (i = 2; i <= n; i++) {{ if (extra(buf[i])) {{ \
         if (seen) print buf[i] >> yf; else print buf[i] >> xf }} \
         else if (jobline(buf[i])) seen = 1 }} }} \
         delete buf; n = 0; skip = 0; cur = 0 }} {begin_rules}\
         skip && ({}) {{ drop(); next }} \
         skip {{ buf[++n] = $0; next }} {{ print }} END {{ flush() }}'",
        end_conds.join(" || ")
    )
}

/// The cron schedule fields (`minute hour dom month dow`) for `m` —
/// one line per firing pattern. `hh`/`mm` come from [`parse_time`]
/// (clamped again defensively — this fn is `pub`).
///
/// - Daily: `MM HH * * *`; Weekly: `MM HH * * DOW` (0=Sunday, like
///   the stored `DayOfWeek`; out-of-range means every day, the
///   `AllDays` fallback the launchd/schtasks arms use); Monthly:
///   `MM HH DOM * *` (day clamped 1..=31); OneTime: the picked
///   date+time from [`onetime_start`] (a past pick rolls forward
///   like the other backends' run-ASAP-once).
/// - Hourly: total minutes `T = hours*60 + minutes`, floored at
///   1 and capped at 1439 like the schtasks `/mo` domain (a
///   total past the cap is an `Err` naming the real total). The
///   firing set is anchored at the picked `hh:mm` (the schtasks
///   `StartBoundary` phase) and repeats daily, which is exact
///   only when `T` divides the 1440-minute day. Sub-hour
///   divisors of 60 and whole-hour divisors of 24 collapse to
///   one line with an
///   explicit minute/hour list (`15,45 * * * *` for every 30
///   minutes from :45; `30 1,3,5,... * * *` for every 2 hours
///   from 15:30); other divisors become one line per firing
///   minute-of-day (e.g. every 90 minutes from 14:30 -> 16 lines).
///
/// `Err` when `T` does not divide 1440 (e.g. every 7 or 70
/// minutes, every 5 hours): a daily cron pattern cannot reproduce
/// that cadence — `*/7` bunches to a 4-minute gap at the hour
/// boundary, `MM */5` to a 4-hour gap at midnight, and both lose
/// the picked phase — so the caller must fail loudly instead of
/// installing a wrong cadence.
pub fn cron_schedule_exprs(m: &ScheduledMacro, hh: i32, mm: i32) -> Result<Vec<String>, String> {
    cron_schedule_exprs_at(m, hh, mm, onetime_start(m, hh, mm))
}

/// [`cron_schedule_exprs`] with the OneTime boundary supplied by the
/// caller, so [`cron_upsert_script`] can share ONE `onetime_start`
/// computation between the cron fields and the command's date guard.
/// Computing it twice could straddle a minute boundary for a past
/// pick (the roll-forward is `now + 1min`): the fields would fire at
/// minute N while the guard demanded minute N+1 on that date, and
/// the entry would never run.
fn cron_schedule_exprs_at(
    m: &ScheduledMacro,
    hh: i32,
    mm: i32,
    onetime: NaiveDateTime,
) -> Result<Vec<String>, String> {
    let (hh, mm) = (hh.clamp(0, 23), mm.clamp(0, 59));
    match m.frequency {
        Frequency::Daily => Ok(vec![format!("{mm} {hh} * * *")]),
        Frequency::Weekly => {
            let dow = if (0..=6).contains(&m.day_of_week) {
                m.day_of_week.to_string()
            } else {
                "*".to_string()
            };
            Ok(vec![format!("{mm} {hh} * * {dow}")])
        }
        Frequency::Monthly => Ok(vec![format!(
            "{mm} {hh} {} * *",
            m.day_of_month.clamp(1, 31)
        )]),
        Frequency::OneTime => Ok(vec![format!(
            "{} {} {} {} *",
            onetime.minute(),
            onetime.hour(),
            onetime.day(),
            onetime.month()
        )]),
        Frequency::Hourly => {
            // Non-negative operands, floored at 1 minute like the
            // schtasks `/mo` arm and the launchd `StartInterval`.
            // i64 math keeps a huge crafted hours value from
            // wrapping negative. A total past 1439 minutes is an
            // error naming the real total — clamping it to 1439
            // first (the old shape) reported a cadence the entry
            // never stated; `apply` rejects such entries earlier
            // via [`invalid_hourly_interval`], this keeps direct
            // callers honest too.
            let raw_total =
                i64::from(m.interval_hours.max(0)) * 60 + i64::from(m.interval_minutes.max(0));
            if raw_total > 1439 {
                return Err(format!(
                    "cron cannot express an every-{raw_total}-minute interval \
                     exactly (hourly intervals are limited to 1439 minutes \
                     and must divide the 24-hour day)"
                ));
            }
            let total = raw_total.clamp(1, 1439);
            if 1440 % total != 0 {
                return Err(format!(
                    "cron cannot express an every-{total}-minute interval \
                     exactly (the interval must divide the 24-hour day)"
                ));
            }
            if total == 1 {
                Ok(vec!["* * * * *".to_string()])
            } else if total < 60 && 60 % total == 0 {
                // Anchored minute list: every `total` minutes from
                // minute `mm` (e.g. 30 from :45 -> :15,:45, not the
                // `*/30` :00,:30 phase).
                let first = i64::from(mm) % total;
                let minutes: Vec<String> = (0..60 / total)
                    .map(|k| (first + k * total).to_string())
                    .collect();
                Ok(vec![format!("{} * * * *", minutes.join(","))])
            } else if total % 60 == 0 {
                // Anchored hour list: every `total/60` hours from
                // hour `hh` (e.g. 2h from 15:30 -> odd hours, not
                // the `*/2` even hours). `total` dividing 1440
                // makes the hour step divide 24, so the set is
                // daily-exact.
                let step = total / 60;
                if step == 1 {
                    return Ok(vec![format!("{mm} * * * *")]);
                }
                let first = i64::from(hh) % step;
                let hours: Vec<String> = (0..24 / step)
                    .map(|k| (first + k * step).to_string())
                    .collect();
                Ok(vec![format!("{mm} {} * * *", hours.join(","))])
            } else {
                // Anchored daily set: every `total` minutes starting
                // at `hh:mm`, wrapping past midnight (the pattern
                // repeats daily exactly because `total` divides 1440).
                let start = i64::from(hh) * 60 + i64::from(mm);
                let count = 1440 / total;
                Ok((0..count)
                    .map(|k| {
                        let t = (start + k * total) % 1440;
                        format!("{} {} * * *", t % 60, t / 60)
                    })
                    .collect())
            }
        }
    }
}

/// `PATH` prefix shared by every crontab script and by the
/// date-guarded cron lines: append the system directories to the
/// inherited `PATH` before any external tool runs (`id`/`flock`
/// in [`CRON_LOCK_SETUP`], `mktemp`/`rm` in [`CRON_TMP_SETUP`],
/// `crontab`/`grep`/`awk` in the read/filter/install steps,
/// `date` in the OneTime/recurring guards). The scripts are
/// spawned as `/bin/sh` (see `write_crontab`), so the shell
/// itself is found even when the GUI was launched with a
/// minimal `PATH` (desktop session, systemd unit, `env -i`) or
/// the block fires under a crontab whose own `PATH=` line omits
/// the system directories — but without this prefix every tool
/// lookup then failed: upsert/remove aborted (safely, before
/// installing anything, yet scheduling simply never worked),
/// and a OneTime line's `date` failure left `now` empty so
/// neither guard branch ran — the macro never fired and the
/// block never self-deleted. Appending, not replacing or
/// prepending, keeps the inherited entries first: a `crontab`
/// (or tool) that only exists on the inherited `PATH` — Nix/Guix
/// profiles have no `/usr/bin` at all — still resolves, and no
/// new hijack surface opens (the inherited entries were already
/// trusted by the launching process; the appended ones are the
/// root-owned system directories). `${PATH:+$PATH:}` keeps an
/// unset/empty `PATH` from producing a leading empty entry,
/// which the shell would read as the current directory.
/// `export` so child processes (the `crontab` binary's own
/// helpers) inherit the augmented value even when `PATH` was
/// not exported to begin with. No double quotes and no `%`,
/// like [`CRON_TMP_SETUP`], so the upsert script still
/// round-trips naive quoting and the cron line needs no `\%`.
const CRON_PATH_SETUP: &str =
    "PATH=${PATH:+$PATH:}/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin; \
    export PATH; ";

/// Advisory-lock prefix shared by every crontab
/// read/filter/install script (upsert, remove, OneTime
/// self-deletion): take an exclusive `flock` on
/// `/tmp/openrecorder-crontab-<uid>.lock` (fd 9, held until the
/// script exits) before reading the crontab, so two of this
/// app's processes — GUI vs launcher heal vs a OneTime firing
/// under cron — serialise their read-modify-write instead of
/// the later install silently discarding the earlier one's
/// block (or a user job added in between). The lock lives in
/// the scripts, not in Rust, because the self-deletion runs
/// under cron with no app process to hold a Rust-side lock;
/// scripts run one at a time per process, so there is no
/// nesting to deadlock (`apply_all`'s upserts are sequential,
/// and the OneTime lock is taken only around the deletion,
/// never around the macro run). The path is a fixed `/tmp`
/// name keyed by uid — NOT `TMPDIR`/`XDG_RUNTIME_DIR`/
/// `XDG_CONFIG_HOME`, which differ between a desktop session
/// and cron's sparse environment and would silently split the
/// lock in two. A manual `crontab -e` does not take this lock
/// and can still race; nothing here can change that.
///
/// Fallbacks keep scheduling working where the lock cannot be
/// taken, at the pre-lock race exposure: no `flock` binary
/// (minimal/BusyBox-without-flock systems), or a lock path that
/// is a symlink, a non-regular file, or not readable+writable
/// (planted by another user) all proceed unlocked — warned on
/// stderr, like the store lock's unlocked fallback, so the
/// re-opened race is never silent (the runner inherits stderr;
/// under cron it lands in cron's mail/journal). The
/// openability checks run BEFORE `exec 9<>...` because a failed
/// redirection on the special builtin `exec` kills a
/// non-interactive `sh` outright — there is no `||` recovery.
/// The open is `<>` (read-write, no truncation), not `>>`: the
/// checks and the open are not atomic, and if the path is
/// swapped for a FIFO in between (the name is predictable —
/// that is what makes it shared), an append open blocks forever
/// waiting for a reader, which for the OneTime self-deletion
/// (no runner timeout under cron) hangs the deletion for good;
/// a read-write open of a FIFO succeeds immediately and
/// `flock` still works on it. A swap for a directory or an
/// unopenable file instead kills the script before it touches
/// the crontab — an abort the caller retries, never a clobber.
/// When `flock` IS available but the lock stays held past the
/// wait (8s, inside the runner's 10s kill so the caller gets a
/// definitive failure and retries instead of an unknown
/// status), the script likewise aborts before touching the
/// crontab rather than clobbering the holder's update — also
/// warned on stderr, since the caller otherwise reports only a
/// generic crontab failure. Proven contention aborts instead
/// of proceeding unlocked: every caller retries (no dedup
/// marker is recorded, an unconfirmed removal is kept, the
/// expired-OneTime heal re-runs), so nothing is dropped. After
/// acquiring, `touch` refreshes the lockfile's mtime: nothing
/// ever writes to it, so without this its timestamps age until
/// a tmpfiles-style age cleanup of `/tmp` can unlink it while a
/// script holds the lock, and the next script then creates and
/// locks a fresh inode — both believing they hold the lock.
/// Best-effort: no `touch` binary just keeps the old exposure.
/// No double quotes and no `%`, like [`CRON_TMP_SETUP`], so the
/// prefix round-trips naive quoting and needs no `\%` in a cron
/// line; the warnings use the shell-builtin `echo`, so they do
/// not depend on `PATH` either.
const CRON_LOCK_SETUP: &str = "lk=/tmp/openrecorder-crontab-$(id -u 2>/dev/null).lock; \
    if command -v flock >/dev/null 2>&1 && [ ! -L $lk ] && \
    { { [ -f $lk ] && [ -r $lk ] && [ -w $lk ]; } || { [ ! -e $lk ] && [ -w /tmp ]; }; }; \
    then exec 9<>$lk; flock -w 8 9 || { echo 'openrecorder: warning: could not acquire the crontab lock; leaving the crontab untouched so the update can be retried' >&2; exit 1; }; touch $lk 2>/dev/null; \
    else echo 'openrecorder: warning: could not take the crontab lock; updating the crontab without the cross-process lock, so a concurrent schedule change may be overwritten' >&2; fi; ";

/// Temp-file setup shared by every crontab read/filter/install
/// script: `$t` = current crontab, `$u` = filtered result, `$e` =
/// `crontab -l` stderr. The steps are sequenced through files
/// instead of a pipeline because a pipeline reports only its last
/// command's status — `crontab -l 2>/dev/null | awk ... | crontab -`
/// installed the filtered remainder (or an empty crontab, on
/// remove) over every unrelated user job and exited 0 when the
/// read or the filter failed, and the caller then recorded the
/// dedup marker over the wreckage. `set -f` plus the `IFS=` in the
/// trap keep the unquoted `$t`/`$u`/`$e` expansions safe when
/// `TMPDIR` contains spaces or glob characters (redirection words
/// are not split, but the trap's `rm` arguments would be); the
/// scripts contain no intended glob. No double quotes anywhere,
/// so the default [`CommandRunner::run_argv`] naive quoting still
/// round-trips them.
const CRON_TMP_SETUP: &str = "set -f; t=$(mktemp) || exit 1; \
    trap 'IFS=; rm -f $t $u $e' EXIT; \
    u=$(mktemp) || exit 1; e=$(mktemp) || exit 1; ";

/// The stderr wordings that mean "`crontab -l` failed because
/// there is no crontab yet", as opposed to a real failure (spool
/// unreadable, user not allowed, binary broken). The exit status
/// cannot tell the two apart — every implementation exits 1 for
/// both — so the message is the only signal, and it is matched
/// anchored, never as a bare substring: the previous
/// `no crontab|no such file` also matched a *real* error whose
/// spool path merely contained those words (a user named
/// `no such file`, say, whose crontab exists but is unreadable:
/// `can't open '.../no such file': Permission denied`), and
/// treating that read as empty installed only the new block over
/// every existing job. The two anchored forms are the ones the
/// implementations in the field actually print under `LC_ALL=C`:
/// `no crontab for <user>` (Vixie/Debian cron, cronie, dcron;
/// some prefix it with `crontab: `) and BusyBox's
/// `crontab: can't open '<spool>/<user>': No such file or
/// directory`. A wording outside these forms aborts safely
/// (scheduling reports `Failed` and retries) rather than being
/// guessed at. No single quote (the `can.t` dot stands in for
/// the apostrophe) and no `%`, so the pattern survives both the
/// shell single-quoting and a cron line.
const CRON_NO_CRONTAB_PATTERN: &str =
    "(^|: )no crontab for |can.t open .*: no such file or directory$";

/// Read the current crontab into `$t`, running `no_crontab` when
/// there is none yet. `crontab -l` exits nonzero both for "no
/// crontab for this user" (the normal first-install state) and
/// for real failures — only the former may be treated as empty;
/// the latter must abort before anything is installed over the
/// existing jobs (see [`CRON_NO_CRONTAB_PATTERN`]). `LC_ALL=C`
/// on both commands keeps the message — and `grep`'s matching of
/// it, whatever bytes a username carries — in the untranslated
/// form the pattern expects. The empty-stdout guard is the
/// second half of the check: a genuine "none yet" prints
/// nothing to stdout, so a failure that still produced output
/// (a partial listing, then an error) aborts instead of having
/// that output discarded as if the crontab were empty.
fn cron_read_current(no_crontab: &str) -> String {
    format!(
        "if LC_ALL=C crontab -l >$t 2>$e; then :; \
         elif [ ! -s $t ] && LC_ALL=C grep -qiE '{CRON_NO_CRONTAB_PATTERN}' <$e; \
         then {no_crontab}; \
         else exit 1; fi; "
    )
}

/// The command a cron line runs: `<exe> '<file>' /a /c` — the same
/// shell-open autoplay+autoclose path the launchd plist and schtasks
/// `/tr` use. Both paths are single-quote escaped ([`sh_single_quote`])
/// so spaces/`$`/backticks cannot break or inject.
///
/// OneTime is wrapped in a full-date guard plus a self-deletion.
/// Cron has no year field, so the `MM HH DD MM *` line alone would
/// fire at the NEXT occurrence of that month/day — a pick more
/// than a year out (the picker allows up to 9998) would run years
/// early and then self-delete. The guard compares the local
/// wall-clock `date` stamp (the same clock cron matched on) with
/// the picked datetime and does nothing in earlier years. The
/// comparison is at-or-after, not equality: cron invokes skipped
/// jobs late (suspend/resume, wall-clock jump, daemon restart),
/// and an exact-minute guard would reject that late fire, so the
/// macro would never run and the block would leak, re-checking
/// yearly against a guard whose minute no longer matches. The
/// at-or-after side is bounded to one day past the picked minute,
/// though: a pick missed while the machine was off (or cron was
/// stopped) leaves the block installed, and the line's next
/// invocation is the same month/day a YEAR later — an unbounded
/// guard ran the "once" macro a year late. An invocation later
/// than the bound deletes the block WITHOUT running, so it
/// cannot leak and re-check yearly forever; the launchd and
/// schtasks OneTime specs are date-specific and never re-fire
/// after a missed start either. The self-deletion then removes
/// the block after the macro plays (even if the exe fails to
/// spawn: "once" still means once).
/// The `\%` escapes are crontab-level: cron turns `\%` into the
/// literal `%` the shell's `date` format needs.
///
/// The self-deletion is an end-anchored `grep -vE ': <marker>$'`,
/// NOT the block filter the upsert/remove scripts use: the cron
/// line itself would contain the `# openrecorder-end:`
/// text, and `sed` would treat that embedded text as the range end —
/// deleting only through the cron line and orphaning the real end
/// marker (caught by the stub-crontab fire simulation). A OneTime
/// block is exactly three lines and every one ENDS with
/// `: <marker>` (begin line, end line, and this line via its
/// trailing shell comment), so the anchored filter removes the
/// whole block and nothing else. The earlier bare-marker
/// `grep -v -F` also deleted any other block whose marker merely
/// CONTAINED this one as a substring.
#[cfg(test)]
fn cron_command(m: &ScheduledMacro, exe: &str, marker: &str) -> String {
    let (hh, mm) = parse_time(&m.time);
    cron_command_at(m, exe, marker, onetime_start(m, hh, mm))
}

/// [`cron_command`] with the OneTime boundary supplied by the caller
/// (see [`cron_schedule_exprs_at`] for why the upsert path shares one
/// computation between fields and guard).
fn cron_command_at(m: &ScheduledMacro, exe: &str, marker: &str, start: NaiveDateTime) -> String {
    let (hh, mm) = parse_time(&m.time);
    // crontab(5): an unescaped `%` in the command is turned into a
    // newline by cron itself (the rest becomes the command's stdin),
    // regardless of shell quoting — a macro under `100%/` would have
    // its line truncated mid-quote and never run. `\%` reaches the
    // shell as a literal `%`.
    let cron_quote = |s: &str| sh_single_quote(s).replace('%', "\\%");
    let base = format!("{} {} /a /c", cron_quote(exe), cron_quote(&m.file));
    if m.frequency == Frequency::OneTime {
        // Run window: [picked minute, picked minute + 1 day]. The
        // upper bound is what stops a missed pick from running at
        // the next annual occurrence (see the doc above); past it
        // the block deletes itself without running.
        let latest = start + Duration::days(1);
        // Checked read/filter/install in a subshell (see
        // [`CRON_TMP_SETUP`]): the old pipeline installed whatever
        // `grep` emitted — an empty crontab when `crontab -l` or
        // `grep` failed — wiping every unrelated user job after
        // the macro fired. `grep` exit 1 (no lines survive, e.g.
        // the block was the only entry) still installs; exit 2+
        // (real error) leaves the crontab untouched for the
        // startup heal to retry. No crontab at all means the
        // block is already gone.
        let delete = format!(
            "({CRON_PATH_SETUP}{CRON_LOCK_SETUP}{CRON_TMP_SETUP}if LC_ALL=C crontab -l >$t 2>$e; then \
             grep -vE ': {}$' <$t >$u; s=$?; \
             [ $s -le 1 ] && crontab - <$u; \
             elif [ ! -s $t ] && LC_ALL=C grep -qiE '{CRON_NO_CRONTAB_PATTERN}' <$e; then :; \
             else exit 1; fi)",
            cron_marker_pattern(marker)
        );
        format!(
            "{CRON_PATH_SETUP}now=$(date +\\%Y\\%m\\%d\\%H\\%M); \
             if [ \"$now\" -ge {} ] && [ \"$now\" -le {} ]; then \
             {base}; {delete}; \
             elif [ \"$now\" -gt {} ]; then {delete}; fi \
             # openrecorder-onetime: {marker}",
            start_stamp(start),
            start_stamp(latest),
            start_stamp(latest)
        )
    } else if let Some(boundary) = recurring_start_boundary(m, hh, mm) {
        // Recurring cron fields have no start date: a Daily entry
        // picked to start next month would otherwise fire tomorrow.
        // Gate on the full picked stamp (at-or-after, so a late
        // invocation after suspend still runs); once the boundary
        // passes the guard is permanently true. The `date` output
        // is unquoted so the upsert script stays double-quote-free.
        format!(
            "{CRON_PATH_SETUP}[ $(date +\\%Y\\%m\\%d\\%H\\%M) -ge {} ] && {base}",
            start_stamp(boundary)
        )
    } else {
        base
    }
}

/// The `sh -c` script installing `m`'s crontab block: read the
/// current crontab into a temp file (empty only when none exists
/// yet — any other `crontab -l` failure aborts, see
/// [`cron_read_current`]), delete any previous block for this task
/// (the block filter makes the upsert idempotent and lets a
/// re-registered entry replace the old cadence — preserving the
/// user's comment/environment lines inside it, see
/// [`cron_block_filter`]), append the new
/// block, and install the result with `crontab -`. Every step is
/// status-checked before the install, so a failed read or filter
/// leaves the existing crontab untouched and reports failure
/// instead of installing only the new block over the user's jobs.
///
/// The block lines go through `printf '%s\n'` as individually
/// single-quoted arguments (via [`sh_single_quote`]) rather than a
/// heredoc, so a `.mcr`/exe path containing quotes or `$` cannot
/// break out of the script. The script itself contains no double
/// quotes, so the default [`CommandRunner::run_argv`] naive quoting
/// round-trips it unchanged for runners without a status channel.
///
/// The block filter re-emits every surviving record
/// newline-terminated before the block is appended: a crontab
/// whose last line has no trailing newline (hand-installed via
/// `printf ... | crontab -`, an editor with no-eol set) would
/// otherwise glue the `# openrecorder-begin` line onto the user's
/// last job — corrupting that job's command, and the next
/// upsert/remove would then delete the user's line along with the
/// block. `awk` adds nothing to an already-terminated file, so no
/// blank lines accumulate across upserts.
pub fn cron_upsert_script(
    m: &ScheduledMacro,
    exe: &str,
    hh: i32,
    mm: i32,
) -> Result<String, String> {
    cron_upsert_script_at(m, exe, hh, mm, None)
}

/// [`cron_upsert_script`] with the effective OneTime boundary
/// supplied by the caller (`apply` shares one computation between
/// the block and the recorded marker; `None` computes it here).
fn cron_upsert_script_at(
    m: &ScheduledMacro,
    exe: &str,
    hh: i32,
    mm: i32,
    onetime: Option<NaiveDateTime>,
) -> Result<String, String> {
    let lines = cron_block_lines_at(m, exe, hh, mm, onetime)?;
    // The user's comment/environment lines from the block being
    // replaced are re-emitted inside the new block, before and
    // after the job lines as they stood (see
    // [`cron_block_filter`]): `$x`/`$y` carry them from the
    // filter to here. `cat <$x` (redirection, not an argument)
    // keeps a `TMPDIR` with blanks from splitting, like `$t`.
    let quoted = |lines: &[String]| {
        lines
            .iter()
            .map(|l| sh_single_quote(l))
            .collect::<Vec<_>>()
            .join(" ")
    };
    Ok(format!(
        "{CRON_PATH_SETUP}{CRON_LOCK_SETUP}{CRON_TMP_SETUP}\
         x=$(mktemp) || exit 1; y=$(mktemp) || exit 1; \
         trap 'IFS=; rm -f $t $u $e $x $y' EXIT; {}{} <$t >$u || exit 1; \
         printf '%s\\n' {} >>$u || exit 1; cat <$x >>$u || exit 1; \
         printf '%s\\n' {} >>$u || exit 1; cat <$y >>$u || exit 1; \
         printf '%s\\n' {} >>$u || exit 1; crontab - <$u",
        cron_read_current(": >$t"),
        cron_block_filter(m, true),
        quoted(&lines[..1]),
        quoted(&lines[1..lines.len() - 1]),
        quoted(&lines[lines.len() - 1..])
    ))
}

/// The exact crontab block lines installing `m` — shared by
/// [`cron_upsert_script_at`] (which installs them) and the
/// `apply_all` drift probe (which compares the installed block
/// against them), so the two can never disagree about what a
/// current block looks like.
fn cron_block_lines_at(
    m: &ScheduledMacro,
    exe: &str,
    hh: i32,
    mm: i32,
    onetime: Option<NaiveDateTime>,
) -> Result<Vec<String>, String> {
    // A newline in either path cannot be represented in a crontab
    // line at all — it would split the entry and inject the remainder
    // as further crontab lines. Fail loudly (like an inexpressible
    // interval) instead of installing a corrupt/injectable block.
    if exe.contains(['\n', '\r']) || m.file.contains(['\n', '\r']) {
        return Err("cron cannot schedule a macro whose path contains a newline".to_string());
    }
    let marker = cron_marker(m);
    // One boundary computation shared by fields + guard (see
    // `cron_schedule_exprs_at`).
    let start = onetime.unwrap_or_else(|| onetime_start(m, hh, mm));
    let exprs = cron_schedule_exprs_at(m, hh, mm, start)?;
    let cmd = cron_command_at(m, exe, &marker, start);
    let mut lines = vec![format!("# openrecorder-begin: {marker}")];
    for expr in exprs {
        lines.push(format!("{expr} {cmd}"));
    }
    lines.push(format!("# openrecorder-end: {marker}"));
    Ok(lines)
}

/// The `sh -c` script removing `m`'s crontab block (used by
/// [`ScheduledMacros::remove`]): same checked read/filter/install
/// shape as the upsert. No crontab at all is already-removed
/// success (nothing is installed); a read failure for any other
/// reason, or a filter failure, exits nonzero with the existing
/// crontab untouched, so the caller keeps the entry and marker
/// for a retry instead of confirming a removal that actually
/// wiped every user job. Installing an empty crontab when the
/// block was the only entry is harmless (Vixie cron treats it as
/// "no crontab").
pub fn cron_remove_script(m: &ScheduledMacro) -> String {
    format!(
        "{CRON_PATH_SETUP}{CRON_LOCK_SETUP}{CRON_TMP_SETUP}{}{} <$t >$u || exit 1; crontab - <$u",
        cron_read_current("exit 0"),
        cron_block_delete_filter(m)
    )
}

// ---------------- shared helpers (C# private statics) ----------------

/// `TaskName(m)` — `Path.GetFileName(m.File) + " - Macro"`.
pub fn task_name(m: &ScheduledMacro) -> String {
    // `Path.GetFileName` — platform separators only ('/' on
    // unix, '/'+'\\' on Windows); a backslash is a legal filename
    // char on unix and must NOT split there. A trailing separator
    // yields "" (unlike `Path::file_name`'s None -> whole-path
    // fallback), matching `GetFileName("/a/b/") == ""`.
    let file_name = platform_file_name(m.file.as_str());
    format!("{file_name} - Macro")
}

/// Whether two task names occupy the same OS schedule slot. The
/// task name itself ([`task_name`]) is never rewritten — only the
/// comparison folds, and only where the OS key folds: on Windows
/// the Task Scheduler task name (and the filesystem) is
/// case-insensitive, so `X.mcr - Macro` and `x.mcr - Macro` are
/// ONE task and the second `/create /f` overwrites the first; on
/// macOS the default APFS volume is case-insensitive, so the two
/// spellings name the same `<basename> - Macro.plist` file and the
/// second write overwrites the first. On Linux the crontab marker
/// ([`cron_marker`]) and the filesystem are case-sensitive, so
/// `X.mcr` and `x.mcr` are two distinct, coexisting schedules and
/// must NOT be merged or warned about. Unicode `to_lowercase`
/// folding (like the Windows path comparison in this crate) can
/// only differ from the OS case table on exotic code points,
/// where erring toward "same slot" is the safe direction for an
/// overwrite guard. Every slot-identity comparison — collision
/// confirm, store upsert, `apply_all` dedup, `remove`, applied
/// markers — goes through here so they cannot disagree.
fn task_names_same_slot(a: &str, b: &str) -> bool {
    task_names_same_slot_fold(a, b, cfg!(any(windows, target_os = "macos")))
}

/// [`task_names_same_slot`] with the platform fold made explicit,
/// so both arms are unit-testable on any host.
fn task_names_same_slot_fold(a: &str, b: &str, fold_case: bool) -> bool {
    a == b || (fold_case && a.to_lowercase() == b.to_lowercase())
}

/// Identity/presence key for one scheduled-macro spelling,
/// resolved by a single bounded filesystem probe
/// ([`sched_file_keys`]): whether it is a regular file right now,
/// its hard-link identity where the platform exposes one, and
/// its symlink-resolved normalized path (deepest existing
/// ancestor canonicalised, so a deleted file still keys by its
/// normalized spelling and a symlinked directory cannot hide an
/// alias). Two spellings are the same scheduled file when their
/// hard identities match or their resolved paths are equal under
/// the platform's case rules — the same verdict the pairwise
/// [`crate::paths_same`] gave, computed per spelling so a whole
/// store can be keyed once in one bounded batch.
#[derive(Debug, Clone, PartialEq, Eq)]
struct SchedFileKey {
    is_file: bool,
    hard: Option<(u64, u64)>,
    resolved: PathBuf,
}

/// The synchronous probe itself. Every call in here —
/// `is_file`, metadata, canonicalise — can block for the
/// filesystem's own timeout on a dead network share, so this
/// must only ever run on the bounded worker thread in
/// [`sched_file_keys_bounded`], never on a startup/dialog path.
fn probe_sched_file(spelling: &str) -> SchedFileKey {
    let path = Path::new(spelling);
    SchedFileKey {
        is_file: path.is_file(),
        hard: crate::file_hard_identity(path),
        resolved: crate::normalized_symlink_aware(path),
    }
}

/// How long one scheduler identity/presence batch (startup
/// `apply_all`, dialog prefill/collision, `register`) waits
/// without a probe completing before the in-flight spelling is
/// treated as timed out. Each completed probe renews this
/// progress budget, so a large store on a slow-but-healthy
/// share still resolves its tail spellings instead of starving
/// them behind one batch-wide deadline; only a probe that
/// stops making progress (the stored entry whose network share
/// is dead, where a synchronous canonicalise on the startup
/// path blocks for the filesystem's own timeout — tens of
/// seconds on SMB, potentially unbounded on a hard-mounted NFS
/// export) trips it. Local probes are sub-millisecond and a
/// healthy LAN share answers in a few round trips, so this
/// never bites in normal use. The shared [`crate::paths_same`]
/// deliberately does NOT gain this timeout: the compile
/// overwrite guards rely on its unbounded verdict.
const SCHED_PROBE_BUDGET: StdDuration = StdDuration::from_millis(500);

/// Hard ceiling on one whole probe batch, however steadily the
/// probes complete: renewing the progress budget per spelling
/// must not let a very large store on a very slow share block
/// startup (or a dialog) without bound. Spellings past the
/// ceiling stay unknown for this batch — conservatively
/// not-the-same / unverifiable, exactly like a timeout — but
/// they are NOT entered in the skip registry: nothing proved
/// them slow, the batch simply ran out of its total allowance.
/// Instead they are deferred to the FRONT of the next batch
/// (the probe rotation, [`SCHED_PROBE_ROTATION`]): probing in
/// store order every time would starve the same tail on every
/// startup of a store whose total probe time exceeds the
/// ceiling, leaving its double entry/registration unhealed
/// forever even though every individual probe is healthy.
const SCHED_PROBE_TOTAL_CAP: StdDuration = StdDuration::from_secs(10);

/// How long a spelling whose probe timed out is skipped
/// (treated as unknown without probing) before it is tried
/// again. Without this, every dialog open / startup would pay
/// the full budget again while the dead entry sits in the
/// store, and each attempt would leave another worker thread
/// parked inside the filesystem call. With it, at most one
/// parked worker per distinct dead spelling per TTL window; if
/// the share comes back, identity/presence checks resume on
/// their own.
const SCHED_PROBE_SKIP_TTL: StdDuration = StdDuration::from_secs(300);

/// Spellings whose probe timed out, mapped to when they may be
/// probed again. Process-wide: startup, dialog and register
/// batches share it.
static SCHED_PROBE_TIMED_OUT: Mutex<Option<HashMap<String, Instant>>> = Mutex::new(None);

/// Probe rotation: spellings a truncated batch never resolved
/// (past the total ceiling, or queued behind a stuck spelling),
/// in the order they were starved. The next batch probes them
/// FIRST, ahead of store order, so starvation rotates instead
/// of always landing on the same tail: each truncated batch
/// resolves a prefix of the deferred queue and re-defers the
/// unresolved suffix ahead of everything that did resolve, so
/// every spelling reaches the front within a bounded number
/// of batches as long as its own probe completes inside the
/// progress budget. Process-wide like the skip registry, and
/// additionally persisted next to the store by the store-backed
/// batches ([`sched_file_keys_for_store`]) so the rotation
/// survives restarts — startup `apply_all` is typically the
/// only batch per process, so in-process state alone would
/// re-starve the same tail on every launch.
static SCHED_PROBE_ROTATION: Mutex<Vec<String>> = Mutex::new(Vec::new());

enum SchedProbeMsg {
    Started(usize),
    Done(usize, SchedFileKey),
}

/// Bounded identity/presence keys for `spellings`: each distinct
/// non-empty spelling maps to its [`SchedFileKey`], or to `None`
/// when it could not be verified within the budget (timed out,
/// still in its skip window, behind a stuck spelling, or the
/// worker could not spawn). `None` is UNKNOWN, never a guess:
/// identity checks treat it as not-the-same-file and presence
/// checks as unverifiable, so a dead share can at worst leave
/// two entries/registrations in place temporarily — it can
/// never merge two distinct entries or delete another entry's
/// registration.
fn sched_file_keys(spellings: &[&str]) -> HashMap<String, Option<SchedFileKey>> {
    // Take the rotation out instead of holding its lock across
    // the batch (which can run to the total ceiling): a
    // concurrent batch then starts from whatever rotation is
    // current rather than queueing behind this one, and the
    // merge-back below unions both batches' deferred spellings.
    let mut rotation = take_probe_rotation();
    let keys = sched_file_keys_bounded(
        spellings,
        SCHED_PROBE_BUDGET,
        SCHED_PROBE_TOTAL_CAP,
        &SCHED_PROBE_TIMED_OUT,
        &mut rotation,
        probe_sched_file,
    );
    put_back_probe_rotation(rotation);
    keys
}

/// [`sched_file_keys`] for a batch covering a whole store
/// (`apply_all`, `register`): the rotation is additionally
/// loaded from — and saved back to — a sidecar next to
/// `store_path` (`scheduled.json` ->
/// `scheduled.probe-rotation.json`, a JSON array of the
/// deferred spellings), so a tail starved past the total
/// ceiling at one startup is probed first at the NEXT startup
/// instead of starving in store order forever. Only spellings
/// in this batch are persisted: the batch covers the whole
/// store, so a deferred spelling absent from it was removed
/// from the store and must not linger in the sidecar. Saving
/// is best-effort like the applied-spec markers: an unwritable
/// config dir degrades to the in-process rotation, never to a
/// failed startup.
fn sched_file_keys_for_store(
    spellings: &[&str],
    store_path: &Path,
) -> HashMap<String, Option<SchedFileKey>> {
    let persisted = load_probe_rotation(store_path);
    let mut rotation = merge_probe_rotation(take_probe_rotation(), &persisted);
    let keys = sched_file_keys_bounded(
        spellings,
        SCHED_PROBE_BUDGET,
        SCHED_PROBE_TOTAL_CAP,
        &SCHED_PROBE_TIMED_OUT,
        &mut rotation,
        probe_sched_file,
    );
    let in_batch: std::collections::HashSet<&str> = spellings.iter().copied().collect();
    let persisted: Vec<String> = rotation
        .iter()
        .filter(|s| in_batch.contains(s.as_str()))
        .cloned()
        .collect();
    save_probe_rotation(store_path, &persisted);
    put_back_probe_rotation(rotation);
    keys
}

fn take_probe_rotation() -> Vec<String> {
    let mut guard = SCHED_PROBE_ROTATION
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    std::mem::take(&mut *guard)
}

fn put_back_probe_rotation(rotation: Vec<String>) {
    let mut guard = SCHED_PROBE_ROTATION
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    // This batch's deferred spellings keep their order ahead of
    // any a concurrent batch deferred meanwhile.
    *guard = merge_probe_rotation(rotation, &guard);
}

/// `primary` in order, then any `extra` spellings not already
/// present, also in order. Duplicates and empties never enter.
/// Hash-set dedup: the persisted rotation is user-touchable
/// input, and a linear `contains` scan per spelling made a
/// bloated sidecar quadratic at startup.
fn merge_probe_rotation(primary: Vec<String>, extra: &[String]) -> Vec<String> {
    let mut seen: std::collections::HashSet<String> =
        std::collections::HashSet::with_capacity(primary.len() + extra.len());
    let mut merged: Vec<String> = Vec::with_capacity(primary.len() + extra.len());
    for spelling in primary.into_iter().chain(extra.iter().cloned()) {
        if !spelling.is_empty() && seen.insert(spelling.clone()) {
            merged.push(spelling);
        }
    }
    merged
}

/// Bounds on the persisted rotation. The sidecar is a
/// regenerable cache, not user data: retaining more than this
/// only bloats every later batch (the loaded list is merged
/// into the process-wide rotation and re-scanned per batch),
/// while dropping the tail is self-healing — the head (most
/// starved) resolves first, and whatever starves next is
/// re-derived and re-persisted by that batch. The entry cap
/// is far above any plausible schedule count; the byte cap
/// additionally stops one giant hand-mangled spelling (the
/// store read itself already caps the file, but a single
/// multi-MB string fits under that) from being retained and
/// re-serialized forever.
const MAX_PROBE_ROTATION_ENTRIES: usize = 8192;
const MAX_PROBE_ROTATION_BYTES: usize = 4 * 1024 * 1024;

/// Rotation sidecar path: `scheduled.json` ->
/// `scheduled.probe-rotation.json`, next to the store like the
/// applied-spec sidecar so it never pollutes the store schema.
fn probe_rotation_path(store_path: &Path) -> PathBuf {
    store_path.with_extension("probe-rotation.json")
}

/// Retention state for one probe-rotation load: the bounded
/// head in first-seen order, deduped. Shared by the streaming
/// parse and the salvage fallback so both retain identically:
/// empty and over-byte-budget spellings are skipped (a later,
/// smaller spelling can still fit), duplicates keep their
/// first position.
#[derive(Default)]
struct ProbeRotationCollector {
    seen: std::collections::HashSet<String>,
    rotation: Vec<String>,
    bytes: usize,
}

impl ProbeRotationCollector {
    /// Nothing further can be retained: the entry cap is hit,
    /// or the byte budget is exactly spent (every later
    /// non-empty spelling would exceed it, empties drop).
    fn full(&self) -> bool {
        self.rotation.len() >= MAX_PROBE_ROTATION_ENTRIES || self.bytes >= MAX_PROBE_ROTATION_BYTES
    }

    fn offer_str(&mut self, spelling: &str) {
        if spelling.is_empty()
            || self.bytes + spelling.len() > MAX_PROBE_ROTATION_BYTES
            || self.seen.contains(spelling)
        {
            return;
        }
        self.bytes += spelling.len();
        self.seen.insert(spelling.to_string());
        self.rotation.push(spelling.to_string());
    }

    fn offer_string(&mut self, spelling: String) {
        if spelling.is_empty()
            || self.bytes + spelling.len() > MAX_PROBE_ROTATION_BYTES
            || self.seen.contains(&spelling)
        {
            return;
        }
        self.bytes += spelling.len();
        self.seen.insert(spelling.clone());
        self.rotation.push(spelling);
    }
}

/// Salvage bound mirrored from the engine store parser
/// (`parse_store_value` refuses to repair text larger than
/// this, keeping the whole-document fallback). The streaming
/// load needs it to decide when a strict-parse failure can
/// still salvage — and, just as importantly, when it cannot,
/// so a bloated malformed sidecar is never materialized just
/// to discover the repair would have refused it. Keep in
/// sync with the engine bound.
const PROBE_ROTATION_SALVAGE_MAX_BYTES: usize = 4 * 1024 * 1024;

/// File-size cap mirrored from the engine store read: a
/// sidecar larger than this loads as empty instead of being
/// read. Keep in sync with the engine bound.
const PROBE_ROTATION_MAX_FILE_BYTES: u64 = 16 * 1024 * 1024;

/// Chunk size for every stage of the streaming load (raw
/// file reads, decoding, parsing). Peak memory tracks the
/// retained head plus a few of these buffers, never the
/// planted file size.
const PROBE_ROTATION_CHUNK_BYTES: usize = 8192;

/// Deepest container nesting the strict parse accepts,
/// matching the JSON parser the materializing load used
/// (its recursion limit rejects the 128th nested container).
const PROBE_ROTATION_MAX_DEPTH: usize = 127;

/// A source of decoded sidecar text, produced chunk by
/// chunk. `decoded_total` counts every byte produced so
/// far (including bytes still sitting in the parser's
/// buffer), which is how the load decides — after draining
/// to EOF — whether the document fits the salvage bound
/// without ever holding it.
trait ProbeRotationSource {
    /// Fill `out` with the next decoded bytes; `Ok(0)` is
    /// EOF. `Err(())` is an I/O error or the file-size cap:
    /// either way the load is empty, exactly as a failed
    /// whole-file read was.
    fn fill(&mut self, out: &mut [u8]) -> Result<usize, ()>;
    fn decoded_total(&self) -> u64;
}

/// In-memory source for the text entry point and for tests
/// that drive the parser across tiny chunk boundaries.
#[cfg(test)]
struct ProbeRotationSliceSource<'a> {
    bytes: &'a [u8],
    pos: usize,
    chunk: usize,
    produced: u64,
}

#[cfg(test)]
impl ProbeRotationSource for ProbeRotationSliceSource<'_> {
    fn fill(&mut self, out: &mut [u8]) -> Result<usize, ()> {
        let n = self.chunk.min(out.len()).min(self.bytes.len() - self.pos);
        out[..n].copy_from_slice(&self.bytes[self.pos..self.pos + n]);
        self.pos += n;
        self.produced += n as u64;
        Ok(n)
    }

    fn decoded_total(&self) -> u64 {
        self.produced
    }
}

/// Why a strict parse stopped: the document is malformed
/// (the salvage fallback may still repair it) or the
/// source failed (the load is empty, no salvage — a failed
/// whole-file read never salvaged either).
enum ProbeRotationFlow {
    Malformed,
    Source,
}

type ProbeRotationResult<T> = Result<T, ProbeRotationFlow>;

/// Streaming strict-JSON parser for the sidecar array.
/// Deliberately not `serde_json::from_reader`: that parser
/// materializes every string it walks, so one planted
/// multi-MB spelling (retained or not) would be allocated
/// whole — peak memory would still track the file. Here a
/// string is only buffered while it can still fit the
/// retention byte budget, and everything else is validated
/// byte by byte and dropped.
///
/// Validation matches the materializing parse it replaces
/// exactly, because a malformed tail must salvage or
/// refuse exactly as before, never silently accept a head:
/// grammar, string escapes and surrogate pairing, control
/// characters, string object keys, the container recursion
/// limit, and number range — including the reference
/// parser's approximate float-range check (a truncated
/// `u64` significand scaled by a power of ten), so a
/// borderline exponent accepts or refuses identically.
/// Duplicate keys in a nested object are irrelevant because
/// the element is dropped either way.
struct ProbeRotationParser<S> {
    source: S,
    buf: [u8; PROBE_ROTATION_CHUNK_BYTES],
    pos: usize,
    len: usize,
    eof: bool,
    pow10_cache: Option<(i32, f64)>,
}

impl<S: ProbeRotationSource> ProbeRotationParser<S> {
    fn new(source: S) -> Self {
        Self {
            source,
            buf: [0; PROBE_ROTATION_CHUNK_BYTES],
            pos: 0,
            len: 0,
            eof: false,
            pow10_cache: None,
        }
    }

    /// Make at least `n` bytes available (fewer at EOF) and
    /// return how many are.
    fn ensure(&mut self, n: usize) -> ProbeRotationResult<usize> {
        while self.len - self.pos < n && !self.eof {
            if self.pos > 0 {
                self.buf.copy_within(self.pos..self.len, 0);
                self.len -= self.pos;
                self.pos = 0;
            }
            match self.source.fill(&mut self.buf[self.len..]) {
                Ok(0) => self.eof = true,
                Ok(read) => self.len += read,
                Err(()) => return Err(ProbeRotationFlow::Source),
            }
        }
        Ok(self.len - self.pos)
    }

    fn peek(&mut self) -> ProbeRotationResult<Option<u8>> {
        Ok(if self.ensure(1)? > 0 {
            Some(self.buf[self.pos])
        } else {
            None
        })
    }

    fn peek_at(&mut self, offset: usize) -> ProbeRotationResult<Option<u8>> {
        Ok(if self.ensure(offset + 1)? > offset {
            Some(self.buf[self.pos + offset])
        } else {
            None
        })
    }

    fn next(&mut self) -> ProbeRotationResult<Option<u8>> {
        let byte = self.peek()?;
        if byte.is_some() {
            self.pos += 1;
        }
        Ok(byte)
    }

    fn skip_ws(&mut self) -> ProbeRotationResult<Option<u8>> {
        loop {
            match self.peek()? {
                Some(b' ' | b'\t' | b'\n' | b'\r') => self.pos += 1,
                other => return Ok(other),
            }
        }
    }

    /// Consume the rest of the document counting decoded
    /// bytes, without retaining any of it. `Ok(Some(total))`
    /// at EOF, `Ok(None)` once the total exceeds `limit`
    /// (the outcome is already decided then, so the rest
    /// need not be read), `Err(())` on a source failure.
    fn drain_total(&mut self, limit: u64) -> Result<Option<u64>, ()> {
        self.pos = self.len;
        loop {
            if self.source.decoded_total() > limit {
                return Ok(None);
            }
            if self.eof {
                return Ok(Some(self.source.decoded_total()));
            }
            match self.source.fill(&mut self.buf) {
                Ok(0) => self.eof = true,
                Ok(_) => {}
                Err(()) => return Err(()),
            }
        }
    }

    fn expect_ident(&mut self, rest: &[u8]) -> ProbeRotationResult<()> {
        for &expected in rest {
            if self.next()? != Some(expected) {
                return Err(ProbeRotationFlow::Malformed);
            }
        }
        Ok(())
    }

    /// Parse one string (the opening quote is next),
    /// validating escapes and surrogate pairing. When
    /// `store` is given, the decoded bytes are buffered
    /// only while they fit `cap`; past that the buffer is
    /// dropped and validation continues unbuffered, so a
    /// giant spelling costs no allocation. Returns whether
    /// the complete decoded string is in the buffer.
    fn parse_string(&mut self, store: Option<(&mut Vec<u8>, usize)>) -> ProbeRotationResult<bool> {
        let (mut buffer, cap) = match store {
            Some((buffer, cap)) => {
                buffer.clear();
                (Some(buffer), cap)
            }
            None => (None, 0),
        };
        let mut storing = buffer.is_some();
        let push = |buffer: &mut Option<&mut Vec<u8>>, bytes: &[u8], storing: &mut bool| {
            if *storing {
                if let Some(buffer) = buffer.as_deref_mut() {
                    if buffer.len() + bytes.len() <= cap {
                        if buffer.len() + bytes.len() > buffer.capacity() {
                            // Grow in large steps toward the
                            // cap: byte-at-a-time doubling
                            // would copy a multi-MB spelling
                            // several times over.
                            let target = cap.min(((buffer.len() + bytes.len()) * 4).max(64 * 1024));
                            buffer.reserve_exact(target - buffer.len());
                        }
                        buffer.extend_from_slice(bytes);
                    } else {
                        buffer.clear();
                        *storing = false;
                    }
                }
            }
        };
        if self.next()? != Some(b'"') {
            return Err(ProbeRotationFlow::Malformed);
        }
        loop {
            match self.next()? {
                None => return Err(ProbeRotationFlow::Malformed),
                Some(b'"') => return Ok(storing),
                Some(b'\\') => {
                    let escaped = match self.next()? {
                        Some(b'"') => '"',
                        Some(b'\\') => '\\',
                        Some(b'/') => '/',
                        Some(b'b') => '\u{0008}',
                        Some(b'f') => '\u{000c}',
                        Some(b'n') => '\n',
                        Some(b'r') => '\r',
                        Some(b't') => '\t',
                        Some(b'u') => self.parse_unicode_escape()?,
                        _ => return Err(ProbeRotationFlow::Malformed),
                    };
                    let mut encoded = [0u8; 4];
                    push(
                        &mut buffer,
                        escaped.encode_utf8(&mut encoded).as_bytes(),
                        &mut storing,
                    );
                }
                Some(0x00..=0x1f) => return Err(ProbeRotationFlow::Malformed),
                Some(byte) => push(&mut buffer, &[byte], &mut storing),
            }
        }
    }

    fn parse_hex4(&mut self) -> ProbeRotationResult<u16> {
        let mut unit = 0u16;
        for _ in 0..4 {
            let digit = match self.next()? {
                Some(byte @ b'0'..=b'9') => byte - b'0',
                Some(byte @ b'a'..=b'f') => byte - b'a' + 10,
                Some(byte @ b'A'..=b'F') => byte - b'A' + 10,
                _ => return Err(ProbeRotationFlow::Malformed),
            };
            unit = unit * 16 + digit as u16;
        }
        Ok(unit)
    }

    /// One `\uXXXX` escape (the `\u` is consumed), with
    /// surrogate pairing exactly as the reference parser:
    /// a lone half of either kind is malformed.
    fn parse_unicode_escape(&mut self) -> ProbeRotationResult<char> {
        let unit = self.parse_hex4()?;
        if (0xd800..0xdc00).contains(&unit) {
            if self.next()? != Some(b'\\') || self.next()? != Some(b'u') {
                return Err(ProbeRotationFlow::Malformed);
            }
            let low = self.parse_hex4()?;
            if !(0xdc00..0xe000).contains(&low) {
                return Err(ProbeRotationFlow::Malformed);
            }
            let code = 0x10000 + ((unit as u32 - 0xd800) << 10) + (low as u32 - 0xdc00);
            char::from_u32(code).ok_or(ProbeRotationFlow::Malformed)
        } else if (0xdc00..0xe000).contains(&unit) {
            Err(ProbeRotationFlow::Malformed)
        } else {
            char::from_u32(unit as u32).ok_or(ProbeRotationFlow::Malformed)
        }
    }

    /// The reference parser's float-range acceptance: a
    /// zero significand accepts any exponent, a negative
    /// exponent only shrinks toward zero, and a positive
    /// one rejects once the scaled value overflows `f64`
    /// (or the exponent alone exceeds the power table).
    fn number_in_range(&mut self, significand: u64, exponent: i64) -> bool {
        if significand == 0 || exponent < 0 {
            return true;
        }
        if exponent > 308 {
            return false;
        }
        let exponent = exponent as i32;
        let pow10 = match self.pow10_cache {
            Some((cached, value)) if cached == exponent => value,
            _ => {
                // The correctly rounded power of ten, as in
                // the reference parser's table; computed via
                // the literal parser rather than `powi`,
                // whose repeated squaring can differ by an
                // ulp and flip a borderline overflow.
                let value: f64 = format!("1e{exponent}").parse().unwrap_or(f64::INFINITY);
                self.pow10_cache = Some((exponent, value));
                value
            }
        };
        (significand as f64 * pow10).is_finite()
    }

    fn parse_exponent(&mut self, significand: u64, starting_exp: i64) -> ProbeRotationResult<()> {
        // The 'e'/'E' is next.
        self.pos += 1;
        let positive_exp = match self.peek()? {
            Some(b'+') => {
                self.pos += 1;
                true
            }
            Some(b'-') => {
                self.pos += 1;
                false
            }
            _ => true,
        };
        let mut exp: i64 = match self.next()? {
            Some(byte @ b'0'..=b'9') => (byte - b'0') as i64,
            _ => return Err(ProbeRotationFlow::Malformed),
        };
        while let Some(byte @ b'0'..=b'9') = self.peek()? {
            self.pos += 1;
            exp = exp * 10 + (byte - b'0') as i64;
            if exp > i32::MAX as i64 {
                // Exponent overflow: only a zero significand
                // or a negative exponent survives (as zero).
                if significand != 0 && positive_exp {
                    return Err(ProbeRotationFlow::Malformed);
                }
                while matches!(self.peek()?, Some(b'0'..=b'9')) {
                    self.pos += 1;
                }
                return Ok(());
            }
        }
        let final_exp = if positive_exp {
            starting_exp.saturating_add(exp)
        } else {
            starting_exp.saturating_sub(exp)
        }
        .clamp(i32::MIN as i64, i32::MAX as i64);
        if self.number_in_range(significand, final_exp) {
            Ok(())
        } else {
            Err(ProbeRotationFlow::Malformed)
        }
    }

    fn parse_decimal(
        &mut self,
        mut significand: u64,
        exponent_before: i64,
    ) -> ProbeRotationResult<()> {
        // The '.' is next.
        self.pos += 1;
        let mut exponent_after: i64 = 0;
        while let Some(byte @ b'0'..=b'9') = self.peek()? {
            let digit = (byte - b'0') as u64;
            if significand
                .checked_mul(10)
                .and_then(|v| v.checked_add(digit))
                .is_none()
            {
                // Further fraction digits are ignored by the
                // reference parser once the significand is
                // full; only the exponent still matters.
                while matches!(self.peek()?, Some(b'0'..=b'9')) {
                    self.pos += 1;
                }
                let exponent = exponent_before + exponent_after;
                return match self.peek()? {
                    Some(b'e' | b'E') => self.parse_exponent(significand, exponent),
                    _ if self.number_in_range(significand, exponent) => Ok(()),
                    _ => Err(ProbeRotationFlow::Malformed),
                };
            }
            self.pos += 1;
            significand = significand * 10 + digit;
            exponent_after -= 1;
        }
        if exponent_after == 0 {
            return Err(ProbeRotationFlow::Malformed);
        }
        let exponent = exponent_before + exponent_after;
        match self.peek()? {
            Some(b'e' | b'E') => self.parse_exponent(significand, exponent),
            _ if self.number_in_range(significand, exponent) => Ok(()),
            _ => Err(ProbeRotationFlow::Malformed),
        }
    }

    fn parse_long_integer(&mut self, significand: u64) -> ProbeRotationResult<()> {
        // Integer digits past a full u64 significand only
        // raise the exponent.
        let mut exponent: i64 = 0;
        loop {
            match self.peek()? {
                Some(b'0'..=b'9') => {
                    self.pos += 1;
                    exponent += 1;
                }
                Some(b'.') => return self.parse_decimal(significand, exponent),
                Some(b'e' | b'E') => return self.parse_exponent(significand, exponent),
                _ if self.number_in_range(significand, exponent) => return Ok(()),
                _ => return Err(ProbeRotationFlow::Malformed),
            }
        }
    }

    /// One number token (a leading '-' is already consumed;
    /// the first digit is next), validated with the
    /// reference parser's grammar and range rules.
    fn parse_number(&mut self) -> ProbeRotationResult<()> {
        let significand = match self.next()? {
            Some(b'0') => {
                if matches!(self.peek()?, Some(b'0'..=b'9')) {
                    return Err(ProbeRotationFlow::Malformed);
                }
                0
            }
            Some(byte @ b'1'..=b'9') => {
                let mut significand = (byte - b'0') as u64;
                loop {
                    match self.peek()? {
                        Some(digit_byte @ b'0'..=b'9') => {
                            let digit = (digit_byte - b'0') as u64;
                            if significand
                                .checked_mul(10)
                                .and_then(|v| v.checked_add(digit))
                                .is_none()
                            {
                                return self.parse_long_integer(significand);
                            }
                            self.pos += 1;
                            significand = significand * 10 + digit;
                        }
                        _ => break,
                    }
                }
                significand
            }
            _ => return Err(ProbeRotationFlow::Malformed),
        };
        match self.peek()? {
            Some(b'.') => self.parse_decimal(significand, 0),
            Some(b'e' | b'E') => self.parse_exponent(significand, 0),
            _ => Ok(()),
        }
    }

    /// One value walked only to validate it, retaining
    /// nothing: nested containers and every element past
    /// the retention caps. `depth` is the container depth
    /// of the enclosing array/object.
    fn parse_ignored_value(&mut self, depth: usize) -> ProbeRotationResult<()> {
        match self.skip_ws()? {
            Some(b'"') => {
                self.parse_string(None)?;
                Ok(())
            }
            Some(b'[') => self.parse_ignored_array(depth + 1),
            Some(b'{') => self.parse_ignored_object(depth + 1),
            Some(b't') => {
                self.pos += 1;
                self.expect_ident(b"rue")
            }
            Some(b'f') => {
                self.pos += 1;
                self.expect_ident(b"alse")
            }
            Some(b'n') => {
                self.pos += 1;
                self.expect_ident(b"ull")
            }
            Some(b'-') => {
                self.pos += 1;
                self.parse_number()
            }
            Some(b'0'..=b'9') => self.parse_number(),
            _ => Err(ProbeRotationFlow::Malformed),
        }
    }

    fn parse_ignored_array(&mut self, depth: usize) -> ProbeRotationResult<()> {
        if depth > PROBE_ROTATION_MAX_DEPTH {
            return Err(ProbeRotationFlow::Malformed);
        }
        self.pos += 1; // '['
        if self.skip_ws()? == Some(b']') {
            self.pos += 1;
            return Ok(());
        }
        loop {
            self.parse_ignored_value(depth)?;
            match self.skip_ws()? {
                Some(b',') => self.pos += 1,
                Some(b']') => {
                    self.pos += 1;
                    return Ok(());
                }
                _ => return Err(ProbeRotationFlow::Malformed),
            }
        }
    }

    fn parse_ignored_object(&mut self, depth: usize) -> ProbeRotationResult<()> {
        if depth > PROBE_ROTATION_MAX_DEPTH {
            return Err(ProbeRotationFlow::Malformed);
        }
        self.pos += 1; // '{'
        if self.skip_ws()? == Some(b'}') {
            self.pos += 1;
            return Ok(());
        }
        loop {
            if self.skip_ws()? != Some(b'"') {
                return Err(ProbeRotationFlow::Malformed);
            }
            self.parse_string(None)?;
            if self.skip_ws()? != Some(b':') {
                return Err(ProbeRotationFlow::Malformed);
            }
            self.pos += 1;
            self.parse_ignored_value(depth)?;
            match self.skip_ws()? {
                Some(b',') => self.pos += 1,
                Some(b'}') => {
                    self.pos += 1;
                    return Ok(());
                }
                _ => return Err(ProbeRotationFlow::Malformed),
            }
        }
    }

    /// The whole sidecar array (the '[' is next), streamed
    /// into the bounded collector. Once retention is full
    /// the remaining elements are still validated — the
    /// tail must validate exactly as it did when the whole
    /// document was materialized first, or a malformed tail
    /// would silently start accepting a head the old load
    /// rejected/salvaged — but no tail spelling is buffered
    /// or retained.
    fn parse_top_array(&mut self) -> ProbeRotationResult<Vec<String>> {
        self.pos += 1; // '['
        let mut collector = ProbeRotationCollector::default();
        let mut buffer: Vec<u8> = Vec::new();
        if self.skip_ws()? == Some(b']') {
            self.pos += 1;
            return Ok(collector.rotation);
        }
        loop {
            if !collector.full() && self.skip_ws()? == Some(b'"') {
                let cap = MAX_PROBE_ROTATION_BYTES - collector.bytes;
                if self.parse_string(Some((&mut buffer, cap)))? {
                    // The decoded stream is valid UTF-8 by
                    // construction (see the decoder). A large
                    // spelling moves into the collector rather
                    // than being copied a third time beside its
                    // dedup entry; small ones reuse the buffer.
                    if buffer.len() > 64 * 1024 {
                        if buffer.capacity() > buffer.len() + 64 * 1024 {
                            buffer.shrink_to_fit();
                        }
                        if let Ok(spelling) = String::from_utf8(std::mem::take(&mut buffer)) {
                            collector.offer_string(spelling);
                        }
                    } else if let Ok(spelling) = std::str::from_utf8(&buffer) {
                        collector.offer_str(spelling);
                    }
                } else if buffer.capacity() > 64 * 1024 {
                    // Over-budget spelling: do not keep its
                    // cap-sized buffer beside the retained head.
                    buffer.shrink_to_fit();
                }
            } else {
                self.parse_ignored_value(1)?;
            }
            match self.skip_ws()? {
                Some(b',') => self.pos += 1,
                Some(b']') => {
                    self.pos += 1;
                    return Ok(collector.rotation);
                }
                _ => return Err(ProbeRotationFlow::Malformed),
            }
        }
    }
}

/// Deepest container nesting the repairing parse itself
/// accepts before refusing, mirrored from the engine store
/// repair. Nesting past [`PROBE_ROTATION_MAX_DEPTH`] still
/// loads empty (the repaired document is rejected by the
/// same recursion limit the strict parse enforces); this
/// bound only caps the salvage frame stack.
const PROBE_ROTATION_SALVAGE_MAX_DEPTH: usize = 512;

#[derive(Clone, Copy, PartialEq, Eq)]
enum ProbeRotationSalvageFrameKind {
    Object,
    Array,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ProbeRotationSalvagePhase {
    /// Object: expecting a member key (or the closing brace).
    Key,
    /// Object: key read, expecting `:`.
    Colon,
    /// Expecting a value (object member value or array element).
    Value,
    /// A member/element just completed; expecting `,` or the closer.
    AfterValue,
}

struct ProbeRotationSalvageFrame {
    kind: ProbeRotationSalvageFrameKind,
    phase: ProbeRotationSalvagePhase,
    member_started: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ProbeRotationSalvageTokenPos {
    Key,
    Value,
}

/// Streaming equivalent of the repairing parse the
/// materializing salvage used (the engine store repair plus
/// a whole-value parse, keeping only the top-level array's
/// string entries through the bounded collector), for text
/// the strict streaming parse cannot accept but salvage can
/// still repair: comments, a BOM, stray leading punctuation,
/// missing commas/colons, empty slots, mismatched or torn
/// closers, damaged tokens, lone-surrogate and invalid
/// escapes, raw control characters, an unterminated tail.
///
/// Nothing is materialized beyond the retained head and the
/// one top-level string currently being examined, buffered
/// only while it can still fit the remaining retention byte
/// budget: the input text, the repaired text and the entry
/// list the old salvage held (each up to the salvage bound,
/// the entry list well past it for many small entries) are
/// never built. Nested containers, object keys, bare tokens
/// and comments are walked byte by byte and dropped; a bare
/// token needs no validation at all, because the repair
/// emits it verbatim only when it is a literal/finite number
/// and `null` otherwise — either way a dropped non-string.
///
/// Offering a completed top-level string to the collector
/// before the rest of the document is scanned is exact, not
/// speculative: the repair's member-drop truncation only
/// ever retracts the current incomplete member (an object
/// key with no value yet, or a trailing comma), which by
/// construction contains no completed top-level element and
/// no container (a container where a key belongs refuses
/// the whole salvage instead), so a completed element and
/// the observed nesting depth survive into the repaired
/// document unchanged. The two whole-document refusals are
/// still honoured after the fact: an ambiguous token
/// position (a second top-level document, a container where
/// a key belongs) and nesting past the recursion limit both
/// discard the tentatively retained head and load empty,
/// exactly as the materializing salvage did. A strict-valid
/// document repairs to itself, so simulating the repair
/// also matches the strict-first branch for every document
/// that reaches salvage.
struct ProbeRotationSalvage<S> {
    parser: ProbeRotationParser<S>,
    stack: Vec<ProbeRotationSalvageFrame>,
    top_done: bool,
    top_was_container: bool,
    top_is_array: bool,
    max_depth: usize,
    collector: ProbeRotationCollector,
    /// Reused buffer for the top-level string being examined
    /// (small spellings); a large one is moved into the
    /// collector instead of copied, so no third copy of a
    /// retained giant is ever live.
    buffer: Vec<u8>,
}

impl<S: ProbeRotationSource> ProbeRotationSalvage<S> {
    fn new(source: S) -> Self {
        Self {
            parser: ProbeRotationParser::new(source),
            stack: Vec::new(),
            top_done: false,
            top_was_container: false,
            top_is_array: false,
            max_depth: 0,
            collector: ProbeRotationCollector::default(),
            buffer: Vec::new(),
        }
    }

    /// `Err(())` is a source failure or a decoded document
    /// past the salvage bound; both load empty, as a failed
    /// or over-bound whole-text collect did. The bound is
    /// checked on bytes produced so far, which only grows,
    /// so an over-bound document is refused without reading
    /// the rest.
    fn check_bound(&self) -> Result<(), ()> {
        if self.parser.source.decoded_total() > PROBE_ROTATION_SALVAGE_MAX_BYTES as u64 {
            Err(())
        } else {
            Ok(())
        }
    }

    fn peek(&mut self) -> Result<Option<u8>, ()> {
        let byte = self.parser.peek().map_err(|_| ())?;
        self.check_bound()?;
        Ok(byte)
    }

    fn peek_at(&mut self, offset: usize) -> Result<Option<u8>, ()> {
        let byte = self.parser.peek_at(offset).map_err(|_| ())?;
        self.check_bound()?;
        Ok(byte)
    }

    fn next(&mut self) -> Result<Option<u8>, ()> {
        let byte = self.parser.next().map_err(|_| ())?;
        self.check_bound()?;
        Ok(byte)
    }

    fn consume(&mut self, count: usize) -> Result<(), ()> {
        for _ in 0..count {
            self.next()?;
        }
        Ok(())
    }

    /// Prepare to accept a string/scalar token (or, with
    /// `container`, an opening bracket): insert a missing
    /// `:`/`,` where the grammar position makes the intent
    /// unambiguous. `None` is ambiguous input — salvage
    /// refuses rather than guess.
    fn prepare_token(&mut self, container: bool) -> Option<ProbeRotationSalvageTokenPos> {
        use ProbeRotationSalvageFrameKind as Kind;
        use ProbeRotationSalvagePhase as Phase;
        use ProbeRotationSalvageTokenPos as Pos;
        let Some(top) = self.stack.last_mut() else {
            // Top level: one document only. Anything after a
            // completed top-level scalar is a splice salvage
            // refuses to guess at (a completed top-level
            // container ends the scan before this is reached).
            return if self.top_done {
                None
            } else {
                Some(Pos::Value)
            };
        };
        match (top.kind, top.phase) {
            (Kind::Object, Phase::Key) => {
                if container {
                    None
                } else {
                    top.member_started = true;
                    Some(Pos::Key)
                }
            }
            (Kind::Object, Phase::Colon) => {
                // Missing colon: `"key" value`.
                top.phase = Phase::Value;
                Some(Pos::Value)
            }
            (Kind::Object, Phase::Value) => Some(Pos::Value),
            (Kind::Object, Phase::AfterValue) => {
                // Missing comma: the next token starts a new
                // member, so it must be a key.
                if container {
                    None
                } else {
                    top.phase = Phase::Key;
                    top.member_started = true;
                    Some(Pos::Key)
                }
            }
            (Kind::Array, Phase::Value) => {
                top.member_started = true;
                Some(Pos::Value)
            }
            (Kind::Array, Phase::AfterValue) => {
                // Missing comma between elements.
                top.phase = Phase::Value;
                top.member_started = true;
                Some(Pos::Value)
            }
            (Kind::Array, Phase::Key | Phase::Colon) => None,
        }
    }

    fn complete_value(&mut self) {
        match self.stack.last_mut() {
            Some(top) => {
                top.phase = ProbeRotationSalvagePhase::AfterValue;
            }
            None => self.top_done = true,
        }
    }

    /// Close the innermost frame. The repair's output-side
    /// effects (a missing member value becomes `null`, an
    /// incomplete member or trailing comma is truncated
    /// away) are all internal to the frame being closed and
    /// cannot retract a completed top-level element, so only
    /// the state transition matters here.
    fn close_frame(&mut self) {
        if self.stack.pop().is_some() {
            self.complete_value();
        }
    }

    /// Buffer decoded string bytes while they fit `cap`; past
    /// that the buffer is dropped and the string is walked
    /// unbuffered, so an over-budget spelling costs no
    /// allocation beyond the cap it already reached.
    fn push_decoded(buffer: &mut Vec<u8>, cap: usize, storing: &mut bool, bytes: &[u8]) {
        if !*storing {
            return;
        }
        if buffer.len() + bytes.len() > cap {
            buffer.clear();
            *storing = false;
            return;
        }
        if buffer.len() + bytes.len() > buffer.capacity() {
            let target = cap.min(
                (buffer.len() + bytes.len())
                    .max(buffer.capacity() * 2)
                    .max(64),
            );
            buffer.reserve_exact(target - buffer.len());
        }
        buffer.extend_from_slice(bytes);
    }

    /// One string (the opening quote is next), decoded with
    /// the repair's leniency: invalid escapes keep the
    /// literal character, a lone surrogate half degrades to
    /// U+FFFD, raw control characters survive, and an
    /// unterminated string (including a torn final escape)
    /// ends at EOF. Only a captured top-level element is
    /// buffered (see [`ProbeRotationSalvage`]); every other
    /// string is walked and dropped.
    fn parse_string(&mut self, capture: bool) -> Result<(), ()> {
        let cap = MAX_PROBE_ROTATION_BYTES - self.collector.bytes;
        let mut buffer = std::mem::take(&mut self.buffer);
        buffer.clear();
        let mut storing = capture;
        let result = self.parse_string_body(&mut buffer, cap, &mut storing);
        if result.is_ok() && capture && storing {
            if buffer.capacity() > buffer.len() + 64 * 1024 {
                // Growth toward the cap can leave capacity
                // well past the spelling; do not retain it.
                buffer.shrink_to_fit();
            }
            if buffer.len() > 64 * 1024 {
                // Move a large spelling into the collector
                // rather than copying it a third time.
                if let Ok(spelling) = String::from_utf8(buffer) {
                    self.collector.offer_string(spelling);
                }
            } else {
                // The decoded stream is valid UTF-8 by
                // construction (see the decoder), and every
                // repair substitution above preserves that.
                if let Ok(spelling) = std::str::from_utf8(&buffer) {
                    self.collector.offer_str(spelling);
                }
                buffer.clear();
                self.buffer = buffer;
            }
        } else {
            buffer.clear();
            if buffer.capacity() > 64 * 1024 {
                buffer.shrink_to_fit();
            }
            self.buffer = buffer;
        }
        result
    }

    fn parse_string_body(
        &mut self,
        buffer: &mut Vec<u8>,
        cap: usize,
        storing: &mut bool,
    ) -> Result<(), ()> {
        self.consume(1)?; // opening quote
        loop {
            match self.peek()? {
                None => return Ok(()), // unterminated: closed at EOF
                Some(b'"') => {
                    self.consume(1)?;
                    return Ok(());
                }
                Some(b'\\') => {
                    if !self.parse_escape(buffer, cap, storing)? {
                        return Ok(()); // torn escape at EOF
                    }
                }
                Some(_) => {
                    // Raw run, control characters included:
                    // the repair escapes them into the output,
                    // which decodes back to the same bytes.
                    let start = self.parser.pos;
                    let end = self.parser.buf[start..self.parser.len]
                        .iter()
                        .position(|&byte| matches!(byte, b'"' | b'\\'))
                        .map_or(self.parser.len, |offset| start + offset);
                    Self::push_decoded(buffer, cap, storing, &self.parser.buf[start..end]);
                    self.parser.pos = end;
                }
            }
        }
    }

    /// One escape (the backslash is next). `Ok(false)` is a
    /// torn escape at EOF, truncated away before the string
    /// is closed there.
    fn parse_escape(
        &mut self,
        buffer: &mut Vec<u8>,
        cap: usize,
        storing: &mut bool,
    ) -> Result<bool, ()> {
        let Some(next) = self.peek_at(1)? else {
            self.consume(1)?;
            return Ok(false);
        };
        let simple = match next {
            b'"' => Some('"'),
            b'\\' => Some('\\'),
            b'/' => Some('/'),
            b'b' => Some('\u{0008}'),
            b'f' => Some('\u{000c}'),
            b'n' => Some('\n'),
            b'r' => Some('\r'),
            b't' => Some('\t'),
            _ => None,
        };
        if let Some(escaped) = simple {
            self.consume(2)?;
            let mut encoded = [0u8; 4];
            Self::push_decoded(
                buffer,
                cap,
                storing,
                escaped.encode_utf8(&mut encoded).as_bytes(),
            );
            return Ok(true);
        }
        if next == b'u' {
            return self.parse_unicode_escape(buffer, cap, storing);
        }
        // Invalid escape (`\m` in a hand-edited path): the
        // literal backslash and character survive. A
        // multi-byte character's lead byte is pushed here and
        // its continuation bytes follow as raw string bytes.
        self.consume(2)?;
        Self::push_decoded(buffer, cap, storing, &[b'\\', next]);
        Ok(true)
    }

    /// One `\u` escape (the backslash is next), with the
    /// repair's surrogate handling: a valid pair decodes to
    /// its code point, a lone half of either kind to U+FFFD,
    /// a non-hex digit makes the whole thing literal text,
    /// and a torn escape at EOF is truncated away.
    fn parse_unicode_escape(
        &mut self,
        buffer: &mut Vec<u8>,
        cap: usize,
        storing: &mut bool,
    ) -> Result<bool, ()> {
        let mut hex = [None; 4];
        for (index, slot) in hex.iter_mut().enumerate() {
            *slot = self.peek_at(2 + index)?;
        }
        let unit = hex.iter().try_fold(0u32, |unit, digit| {
            digit
                .and_then(|byte| (byte as char).to_digit(16))
                .map(|digit| unit * 16 + digit)
        });
        let Some(unit) = unit else {
            // Torn at EOF (every remaining byte is a hex
            // digit, but fewer than four remain) truncates;
            // anything else is literal `\u` text and the
            // following bytes are ordinary string content.
            let torn = hex
                .iter()
                .take_while(|digit| digit.is_some())
                .all(|digit| digit.is_some_and(|byte| byte.is_ascii_hexdigit()))
                && hex.iter().any(|digit| digit.is_none());
            if torn {
                while self.next()?.is_some() {}
                return Ok(false);
            }
            self.consume(2)?;
            Self::push_decoded(buffer, cap, storing, b"\\u");
            return Ok(true);
        };
        if (0xd800..0xdc00).contains(&unit) {
            // High surrogate: only valid as half of a pair.
            let pair = if self.peek_at(6)? == Some(b'\\') && self.peek_at(7)? == Some(b'u') {
                let mut low = 0u32;
                let mut valid = true;
                for index in 0..4 {
                    match self
                        .peek_at(8 + index)?
                        .and_then(|byte| (byte as char).to_digit(16))
                    {
                        Some(digit) => low = low * 16 + digit,
                        None => valid = false,
                    }
                }
                valid
                    .then_some(low)
                    .filter(|low| (0xdc00..0xe000).contains(low))
            } else {
                None
            };
            match pair {
                Some(low) => {
                    self.consume(12)?;
                    let code = 0x10000 + ((unit - 0xd800) << 10) + (low - 0xdc00);
                    if let Some(ch) = char::from_u32(code) {
                        let mut encoded = [0u8; 4];
                        Self::push_decoded(
                            buffer,
                            cap,
                            storing,
                            ch.encode_utf8(&mut encoded).as_bytes(),
                        );
                    }
                }
                None => {
                    self.consume(6)?;
                    Self::push_decoded(buffer, cap, storing, "\u{fffd}".as_bytes());
                }
            }
        } else if (0xdc00..0xe000).contains(&unit) {
            self.consume(6)?;
            Self::push_decoded(buffer, cap, storing, "\u{fffd}".as_bytes());
        } else {
            self.consume(6)?;
            if let Some(ch) = char::from_u32(unit) {
                let mut encoded = [0u8; 4];
                Self::push_decoded(
                    buffer,
                    cap,
                    storing,
                    ch.encode_utf8(&mut encoded).as_bytes(),
                );
            }
        }
        Ok(true)
    }

    /// One bare token (its first byte is next): a number,
    /// literal or garbage word, walked to its delimiter and
    /// dropped (see [`ProbeRotationSalvage`] for why its
    /// content cannot matter). A comment hugging the token
    /// ends it; a lone `/` stays in it.
    fn scan_bare_token(&mut self) -> Result<(), ()> {
        loop {
            match self.peek()? {
                None => return Ok(()),
                Some(
                    b' ' | b'\t' | b'\n' | b'\r' | b',' | b'{' | b'}' | b'[' | b']' | b':' | b'"',
                ) => return Ok(()),
                Some(b'/') if matches!(self.peek_at(1)?, Some(b'/' | b'*')) => {
                    return Ok(());
                }
                Some(_) => {
                    let start = self.parser.pos;
                    let end = self.parser.buf[start..self.parser.len]
                        .iter()
                        .position(|&byte| {
                            matches!(
                                byte,
                                b' ' | b'\t'
                                    | b'\n'
                                    | b'\r'
                                    | b','
                                    | b'{'
                                    | b'}'
                                    | b'['
                                    | b']'
                                    | b':'
                                    | b'"'
                                    | b'/'
                            )
                        })
                        .map_or(self.parser.len, |offset| start + offset);
                    // The first byte is known not to be a
                    // delimiter or comment start, so the run
                    // always advances.
                    self.parser.pos = end.max(start + 1);
                }
            }
        }
    }

    /// One comment (the opening `/` is next):
    /// whitespace-equivalent, walked and dropped. An
    /// unterminated block comment runs to EOF; block
    /// comments do not nest.
    fn scan_comment(&mut self) -> Result<(), ()> {
        let block = self.peek_at(1)? == Some(b'*');
        self.consume(2)?;
        if block {
            loop {
                match self.peek()? {
                    None => return Ok(()),
                    Some(b'*') if self.peek_at(1)? == Some(b'/') => {
                        return self.consume(2);
                    }
                    Some(_) => {
                        let start = self.parser.pos;
                        let end = self.parser.buf[start..self.parser.len]
                            .iter()
                            .position(|&byte| byte == b'*')
                            .map_or(self.parser.len, |offset| start + offset);
                        self.parser.pos = end.max(start + 1);
                    }
                }
            }
        } else {
            loop {
                match self.peek()? {
                    None | Some(b'\n') => return Ok(()),
                    Some(_) => {
                        let start = self.parser.pos;
                        let end = self.parser.buf[start..self.parser.len]
                            .iter()
                            .position(|&byte| byte == b'\n')
                            .map_or(self.parser.len, |offset| start + offset);
                        self.parser.pos = end;
                    }
                }
            }
        }
    }

    /// A comma (already consumed, with any following
    /// whitespace consumed by the caller's trailing-comma
    /// lookahead): separator, empty slot, incomplete-member
    /// drop, or stray — by frame state, as the repair does.
    fn apply_comma(&mut self) {
        use ProbeRotationSalvageFrameKind as Kind;
        use ProbeRotationSalvagePhase as Phase;
        let Some(top) = self.stack.last_mut() else {
            return; // stray top-level comma
        };
        if top.phase == Phase::AfterValue {
            top.phase = match top.kind {
                Kind::Object => Phase::Key,
                Kind::Array => Phase::Value,
            };
            top.member_started = false;
        } else if top.phase == Phase::Value && (top.kind == Kind::Object || !top.member_started) {
            // Empty slot (`{"a":,}` / `[1,,2]`): the missing
            // value defaults via `null`, a dropped non-string.
            top.phase = match top.kind {
                Kind::Object => Phase::Key,
                Kind::Array => Phase::Value,
            };
            top.member_started = false;
        } else if top.kind == Kind::Object
            && matches!(top.phase, Phase::Key | Phase::Colon)
            && top.member_started
        {
            // Incomplete member before the comma
            // (`{"a","b":2}`): drop it, keep the rest.
            top.phase = Phase::Key;
            top.member_started = false;
        }
        // Anything else is an extra comma: drop it.
    }

    /// Consume a run of JSON whitespace already buffered.
    fn consume_ws_run(&mut self) {
        let start = self.parser.pos;
        let end = self.parser.buf[start..self.parser.len]
            .iter()
            .position(|&byte| !matches!(byte, b' ' | b'\t' | b'\n' | b'\r'))
            .map_or(self.parser.len, |offset| start + offset);
        self.parser.pos = end.max(start + 1);
    }

    fn run(mut self) -> Vec<String> {
        use ProbeRotationSalvageFrameKind as Kind;
        use ProbeRotationSalvagePhase as Phase;
        use ProbeRotationSalvageTokenPos as Pos;
        // Every early return is an outcome the materializing
        // salvage also produced as empty: a source failure, an
        // over-bound document, an ambiguous token position,
        // or nesting past the repair's own bound.
        let scanned = (|| -> Result<bool, ()> {
            loop {
                if self.top_done && self.top_was_container && self.stack.is_empty() {
                    // A completed top-level container: anything
                    // after it is a spliced second document or
                    // trailing garbage and is dropped (first
                    // wins), but the whole document must still
                    // fit the salvage bound and read cleanly.
                    return Ok(true);
                }
                let Some(byte) = self.peek()? else {
                    return Ok(false);
                };
                match byte {
                    // UTF-8 BOM outside a string (an editor
                    // re-save).
                    0xef if self.peek_at(1)? == Some(0xbb) && self.peek_at(2)? == Some(0xbf) => {
                        self.consume(3)?;
                    }
                    b' ' | b'\t' | b'\n' | b'\r' => self.consume_ws_run(),
                    b'{' | b'[' => {
                        if self.stack.is_empty() {
                            self.top_was_container = true;
                            self.top_is_array = byte == b'[';
                        }
                        if self.prepare_token(true).is_none() {
                            return Err(());
                        }
                        if self.stack.len() >= PROBE_ROTATION_SALVAGE_MAX_DEPTH {
                            return Err(());
                        }
                        self.consume(1)?;
                        self.stack.push(ProbeRotationSalvageFrame {
                            kind: if byte == b'{' {
                                Kind::Object
                            } else {
                                Kind::Array
                            },
                            phase: if byte == b'{' {
                                Phase::Key
                            } else {
                                Phase::Value
                            },
                            member_started: false,
                        });
                        self.max_depth = self.max_depth.max(self.stack.len());
                    }
                    b'}' | b']' => {
                        self.consume(1)?;
                        let want = if byte == b'}' {
                            Kind::Object
                        } else {
                            Kind::Array
                        };
                        // Mismatched closer (`{"a":[1,2}`):
                        // auto-close the intervening frames,
                        // then the matching one. A closer with
                        // no matching opener is stray — drop it.
                        if let Some(idx) = self.stack.iter().rposition(|f| f.kind == want) {
                            while self.stack.len() > idx {
                                self.close_frame();
                            }
                        }
                    }
                    b',' => {
                        self.consume(1)?;
                        // Trailing comma (before a closer or
                        // EOF): drop it, the member it followed
                        // is already complete. The lookahead
                        // whitespace is consumed either way,
                        // which the repair's output makes
                        // indistinguishable.
                        while matches!(self.peek()?, Some(b' ' | b'\t' | b'\n' | b'\r')) {
                            self.consume_ws_run();
                        }
                        if !matches!(self.peek()?, None | Some(b'}' | b']')) {
                            self.apply_comma();
                        }
                    }
                    b':' => {
                        self.consume(1)?;
                        if let Some(top) = self.stack.last_mut() {
                            if top.kind == Kind::Object && top.phase == Phase::Colon {
                                top.phase = Phase::Value;
                            }
                            // Stray colon elsewhere: drop.
                        }
                    }
                    b'"' => {
                        let Some(pos) = self.prepare_token(false) else {
                            return Err(());
                        };
                        let capture = pos == Pos::Value
                            && self.stack.len() == 1
                            && self.stack[0].kind == Kind::Array
                            && !self.collector.full();
                        self.parse_string(capture)?;
                        match pos {
                            Pos::Key => {
                                if let Some(top) = self.stack.last_mut() {
                                    top.phase = Phase::Colon;
                                }
                            }
                            Pos::Value => self.complete_value(),
                        }
                    }
                    b'/' if matches!(self.peek_at(1)?, Some(b'/' | b'*')) => {
                        self.scan_comment()?;
                    }
                    _ => {
                        let Some(pos) = self.prepare_token(false) else {
                            return Err(());
                        };
                        self.scan_bare_token()?;
                        match pos {
                            Pos::Key => {
                                if let Some(top) = self.stack.last_mut() {
                                    top.phase = Phase::Colon;
                                }
                            }
                            Pos::Value => self.complete_value(),
                        }
                    }
                }
            }
        })();
        let spliced_tail = match scanned {
            Ok(spliced_tail) => spliced_tail,
            Err(()) => return Vec::new(),
        };
        if !self.top_is_array || self.max_depth > PROBE_ROTATION_MAX_DEPTH {
            return Vec::new();
        }
        if spliced_tail {
            // Prove the dropped tail still fits the salvage
            // bound and reads cleanly, counting chunks.
            match self
                .parser
                .drain_total(PROBE_ROTATION_SALVAGE_MAX_BYTES as u64)
            {
                Ok(Some(_)) => {}
                _ => return Vec::new(),
            }
        }
        // A torn tail closes every open frame at EOF; the
        // retained head is already complete.
        self.collector.rotation
    }
}

/// Salvage one sidecar document from a chunked source,
/// streaming the repairing parse (see
/// [`ProbeRotationSalvage`]). The decoded document must fit
/// [`PROBE_ROTATION_SALVAGE_MAX_BYTES`], exactly as the
/// materializing salvage required.
fn salvage_probe_rotation_stream<S: ProbeRotationSource>(source: S) -> Vec<String> {
    ProbeRotationSalvage::new(source).run()
}

/// Salvage one already-decoded sidecar document. The file
/// load streams from disk instead; this entry point keeps
/// the same semantics for text already in hand (tests pin
/// the streaming stages against it).
#[cfg(test)]
fn salvage_probe_rotation_text(text: &str) -> Vec<String> {
    salvage_probe_rotation_stream(ProbeRotationSliceSource {
        bytes: text.as_bytes(),
        pos: 0,
        chunk: PROBE_ROTATION_CHUNK_BYTES,
        produced: 0,
    })
}

/// Parse one sidecar document from a chunked source without
/// materializing it: a strict array streams into the
/// bounded collector, and only a strict failure within the
/// salvage bound falls back to the repairing parse (via
/// `salvage`, invoked at most once and only after the
/// decoded length is proven to fit the bound by draining
/// the source chunk by chunk). The outcome matches the old
/// materialize-then-retain load in every case:
///
/// - valid array: the retained head, tail validated but not
///   buffered;
/// - complete array plus trailing garbage/a spliced second
///   document: salvage keeps the first document, which is
///   exactly the streamed head — unless the text exceeds the
///   salvage bound, where salvage refuses and the load is
///   empty;
/// - malformed array within the salvage bound: the repairing
///   parse decides (missing commas inserted, torn tail
///   closed, damaged tokens dropped per-entry); beyond it,
///   empty;
/// - a leading comment/BOM/stray punctuation can still
///   salvage into an array, so those go through the
///   repairing parse; any other leading token (object,
///   string, number, literal, garbage word) can only ever
///   produce a non-array or nothing, so it is empty without
///   reading the rest — a source failure there would load
///   empty either way.
fn parse_probe_rotation_stream<S: ProbeRotationSource>(
    source: S,
    salvage: impl FnOnce() -> Vec<String>,
) -> Vec<String> {
    let mut parser = ProbeRotationParser::new(source);
    let first = match parser.skip_ws() {
        Ok(first) => first,
        Err(_) => return Vec::new(),
    };
    // Drain counting decoded bytes; salvage/keep only when
    // the whole document fits the salvage bound.
    let within_salvage_bound = |parser: &mut ProbeRotationParser<S>| {
        matches!(
            parser.drain_total(PROBE_ROTATION_SALVAGE_MAX_BYTES as u64),
            Ok(Some(_))
        )
    };
    match first {
        Some(b'[') => match parser.parse_top_array() {
            Ok(rotation) => match parser.skip_ws() {
                Ok(None) => rotation,
                Ok(Some(_)) => {
                    if within_salvage_bound(&mut parser) {
                        rotation
                    } else {
                        Vec::new()
                    }
                }
                Err(_) => Vec::new(),
            },
            Err(ProbeRotationFlow::Malformed) => {
                if within_salvage_bound(&mut parser) {
                    salvage()
                } else {
                    Vec::new()
                }
            }
            Err(ProbeRotationFlow::Source) => Vec::new(),
        },
        Some(b'/' | b',' | b']' | b'}' | b':') => {
            if within_salvage_bound(&mut parser) {
                salvage()
            } else {
                Vec::new()
            }
        }
        Some(0xef)
            if parser.peek_at(1).ok().flatten() == Some(0xbb)
                && parser.peek_at(2).ok().flatten() == Some(0xbf) =>
        {
            if within_salvage_bound(&mut parser) {
                salvage()
            } else {
                Vec::new()
            }
        }
        _ => Vec::new(),
    }
}

/// Parse one already-decoded sidecar document. The file
/// load streams from disk instead; this entry point keeps
/// the same semantics for text already in hand (tests pin
/// the streaming stages against it).
#[cfg(test)]
fn parse_probe_rotation_text(text: &str) -> Vec<String> {
    parse_probe_rotation_stream(
        ProbeRotationSliceSource {
            bytes: text.as_bytes(),
            pos: 0,
            chunk: PROBE_ROTATION_CHUNK_BYTES,
            produced: 0,
        },
        || salvage_probe_rotation_text(text),
    )
}

/// How the sidecar bytes decode, mirroring the engine store
/// read: a BOM picks UTF-16/32 or UTF-8, a BOM-less
/// UTF-16/32 is sniffed from its NUL pattern, and anything
/// else is UTF-8 with each invalid byte read as
/// Windows-1252. Decoded text additionally has U+FEFF
/// stripped at line starts, as the store read does.
#[derive(Clone, Copy)]
enum ProbeRotationEncoding {
    Legacy,
    Utf16 { little_endian: bool },
    Utf32 { little_endian: bool },
}

/// Windows-1252 byte -> char (WHATWG table; the five
/// undefined slots map to their C1 controls so no byte is
/// silently dropped). Mirrors the engine decoder.
fn probe_rotation_cp1252_char(b: u8) -> char {
    match b {
        0x80 => '\u{20ac}',
        0x82 => '\u{201a}',
        0x83 => '\u{0192}',
        0x84 => '\u{201e}',
        0x85 => '\u{2026}',
        0x86 => '\u{2020}',
        0x87 => '\u{2021}',
        0x88 => '\u{02c6}',
        0x89 => '\u{2030}',
        0x8a => '\u{0160}',
        0x8c => '\u{0152}',
        0x8e => '\u{017d}',
        0x91 => '\u{2018}',
        0x92 => '\u{2019}',
        0x93 => '\u{201c}',
        0x94 => '\u{201d}',
        0x95 => '\u{2022}',
        0x96 => '\u{2013}',
        0x97 => '\u{2014}',
        0x98 => '\u{02dc}',
        0x99 => '\u{2122}',
        0x9a => '\u{0161}',
        0x9c => '\u{0153}',
        0x9e => '\u{017e}',
        0x9f => '\u{0178}',
        _ => b as char,
    }
}

/// Chunked file source: reads the sidecar in
/// [`PROBE_ROTATION_CHUNK_BYTES`] raw chunks, decodes
/// incrementally (multi-byte sequences, surrogate pairs and
/// escapes may straddle chunk boundaries — the parser only
/// ever sees the decoded byte stream), and enforces the
/// file-size cap on the bytes actually read, so a file that
/// grows past the cap after the metadata check still loads
/// empty. The output buffer is bounded by one raw chunk's
/// worst-case expansion (a legacy byte becomes at most a
/// three-byte char).
struct ProbeRotationFileSource {
    file: fs::File,
    encoding: ProbeRotationEncoding,
    raw_total: u64,
    out: Vec<u8>,
    out_pos: usize,
    decoded_total: u64,
    raw_eof: bool,
    flushed: bool,
    at_line_start: bool,
    // Legacy UTF-8: bytes of an incomplete sequence.
    legacy_pending: [u8; 4],
    legacy_len: usize,
    legacy_expected: usize,
    // UTF-16: a split unit byte and a pending high surrogate.
    utf16_pending_byte: Option<u8>,
    utf16_high: Option<u16>,
    // UTF-32: bytes of an incomplete unit.
    utf32_pending: [u8; 4],
    utf32_len: usize,
}

impl ProbeRotationFileSource {
    fn new(file: fs::File, encoding: ProbeRotationEncoding, raw_total: u64) -> Self {
        Self {
            file,
            encoding,
            raw_total,
            out: Vec::new(),
            out_pos: 0,
            decoded_total: 0,
            raw_eof: false,
            flushed: false,
            at_line_start: true,
            legacy_pending: [0; 4],
            legacy_len: 0,
            legacy_expected: 0,
            utf16_pending_byte: None,
            utf16_high: None,
            utf32_pending: [0; 4],
            utf32_len: 0,
        }
    }

    fn emit(&mut self, ch: char) {
        if self.at_line_start && ch == '\u{feff}' {
            return;
        }
        let mut encoded = [0u8; 4];
        let bytes = ch.encode_utf8(&mut encoded).as_bytes();
        self.out.extend_from_slice(bytes);
        self.decoded_total += bytes.len() as u64;
        self.at_line_start = matches!(ch, '\r' | '\n');
    }

    fn feed_legacy(&mut self, byte: u8) {
        if self.legacy_len == 0 {
            match byte {
                0x00..=0x7f => self.emit(byte as char),
                0xc2..=0xdf => self.start_legacy(byte, 2),
                0xe0..=0xef => self.start_legacy(byte, 3),
                0xf0..=0xf4 => self.start_legacy(byte, 4),
                _ => self.emit(probe_rotation_cp1252_char(byte)),
            }
            return;
        }
        // Continuation ranges that reject overlong forms,
        // surrogates and values past U+10FFFF, matching the
        // whole-text UTF-8 validation.
        let valid = if self.legacy_len == 1 {
            match self.legacy_pending[0] {
                0xe0 => (0xa0..=0xbf).contains(&byte),
                0xed => (0x80..=0x9f).contains(&byte),
                0xf0 => (0x90..=0xbf).contains(&byte),
                0xf4 => (0x80..=0x8f).contains(&byte),
                _ => (0x80..=0xbf).contains(&byte),
            }
        } else {
            (0x80..=0xbf).contains(&byte)
        };
        if valid {
            self.legacy_pending[self.legacy_len] = byte;
            self.legacy_len += 1;
            if self.legacy_len == self.legacy_expected {
                let pending = self.legacy_pending;
                let len = self.legacy_len;
                self.legacy_len = 0;
                if let Ok(text) = std::str::from_utf8(&pending[..len]) {
                    if let Some(ch) = text.chars().next() {
                        self.emit(ch);
                    }
                }
            }
        } else {
            // Resync one byte at a time: the sequence's first
            // byte reads as Windows-1252 and the rest are
            // re-examined as fresh starts, exactly as the
            // whole-text legacy decode does.
            let pending = self.legacy_pending;
            let len = self.legacy_len;
            self.legacy_len = 0;
            self.emit(probe_rotation_cp1252_char(pending[0]));
            for &rest in &pending[1..len] {
                self.feed_legacy(rest);
            }
            self.feed_legacy(byte);
        }
    }

    fn start_legacy(&mut self, byte: u8, expected: usize) {
        self.legacy_pending[0] = byte;
        self.legacy_len = 1;
        self.legacy_expected = expected;
    }

    fn feed_utf16_unit(&mut self, unit: u16) {
        if (0xd800..0xdc00).contains(&unit) {
            if self.utf16_high.replace(unit).is_some() {
                self.emit(char::REPLACEMENT_CHARACTER);
            }
        } else if (0xdc00..0xe000).contains(&unit) {
            match self.utf16_high.take() {
                Some(high) => {
                    let code = 0x10000 + ((high as u32 - 0xd800) << 10) + (unit as u32 - 0xdc00);
                    self.emit(char::from_u32(code).unwrap_or(char::REPLACEMENT_CHARACTER));
                }
                None => self.emit(char::REPLACEMENT_CHARACTER),
            }
        } else {
            if self.utf16_high.take().is_some() {
                self.emit(char::REPLACEMENT_CHARACTER);
            }
            self.emit(char::from_u32(unit as u32).unwrap_or(char::REPLACEMENT_CHARACTER));
        }
    }

    fn feed(&mut self, byte: u8) {
        match self.encoding {
            ProbeRotationEncoding::Legacy => self.feed_legacy(byte),
            ProbeRotationEncoding::Utf16 { little_endian } => {
                match self.utf16_pending_byte.take() {
                    None => self.utf16_pending_byte = Some(byte),
                    Some(first) => {
                        let unit = if little_endian {
                            u16::from_le_bytes([first, byte])
                        } else {
                            u16::from_be_bytes([first, byte])
                        };
                        self.feed_utf16_unit(unit);
                    }
                }
            }
            ProbeRotationEncoding::Utf32 { little_endian } => {
                self.utf32_pending[self.utf32_len] = byte;
                self.utf32_len += 1;
                if self.utf32_len == 4 {
                    let pending = self.utf32_pending;
                    self.utf32_len = 0;
                    let value = if little_endian {
                        u32::from_le_bytes(pending)
                    } else {
                        u32::from_be_bytes(pending)
                    };
                    self.emit(char::from_u32(value).unwrap_or(char::REPLACEMENT_CHARACTER));
                }
            }
        }
    }

    /// EOF: a truncated legacy sequence reads byte by byte
    /// as Windows-1252 and a lone UTF-16 high surrogate as
    /// U+FFFD, while a truncated UTF-16/32 unit (a partial
    /// final unit) is dropped — all as the whole-text
    /// decoder does.
    fn flush(&mut self) {
        match self.encoding {
            ProbeRotationEncoding::Legacy => {
                let pending = self.legacy_pending;
                let len = self.legacy_len;
                self.legacy_len = 0;
                for &byte in &pending[..len] {
                    self.emit(probe_rotation_cp1252_char(byte));
                }
            }
            ProbeRotationEncoding::Utf16 { .. } => {
                if self.utf16_high.take().is_some() {
                    self.emit(char::REPLACEMENT_CHARACTER);
                }
            }
            ProbeRotationEncoding::Utf32 { .. } => {}
        }
    }
}

impl ProbeRotationSource for ProbeRotationFileSource {
    fn fill(&mut self, out: &mut [u8]) -> Result<usize, ()> {
        use std::io::Read as _;
        loop {
            if self.out_pos < self.out.len() {
                let n = (self.out.len() - self.out_pos).min(out.len());
                out[..n].copy_from_slice(&self.out[self.out_pos..self.out_pos + n]);
                self.out_pos += n;
                return Ok(n);
            }
            if self.flushed {
                return Ok(0);
            }
            self.out.clear();
            self.out_pos = 0;
            if self.raw_eof {
                self.flush();
                self.flushed = true;
                continue;
            }
            let mut chunk = [0u8; PROBE_ROTATION_CHUNK_BYTES];
            match self.file.read(&mut chunk) {
                Ok(0) => self.raw_eof = true,
                Ok(read) => {
                    self.raw_total += read as u64;
                    if self.raw_total > PROBE_ROTATION_MAX_FILE_BYTES {
                        return Err(());
                    }
                    for &byte in &chunk[..read] {
                        self.feed(byte);
                    }
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(_) => return Err(()),
            }
        }
    }

    fn decoded_total(&self) -> u64 {
        self.decoded_total
    }
}

/// Open the sidecar with the store read's guards: a
/// non-regular node (FIFO, device, directory — including
/// through a symlink) or an over-cap file fails fast
/// instead of blocking or streaming into startup. A missing
/// path falls through to the open so its error stays the OS
/// "not found" (and loads empty either way).
fn open_probe_rotation_sidecar(path: &Path) -> Option<fs::File> {
    if let Ok(md) = fs::metadata(path) {
        if !md.is_file() || md.len() > PROBE_ROTATION_MAX_FILE_BYTES {
            return None;
        }
    }
    let file = fs::File::open(path).ok()?;
    if let Ok(md) = file.metadata() {
        if !md.is_file() || md.len() > PROBE_ROTATION_MAX_FILE_BYTES {
            return None;
        }
    }
    Some(file)
}

/// NUL-pattern counts for one candidate unit size during
/// the BOM-less UTF-16/32 sniff.
#[derive(Default)]
struct ProbeRotationSniffCounts {
    units: u64,
    little_endian: u64,
    big_endian: u64,
    nul: u64,
    pending: [u8; 4],
    pending_len: usize,
}

impl ProbeRotationSniffCounts {
    fn feed(&mut self, byte: u8, unit: usize) {
        self.pending[self.pending_len] = byte;
        self.pending_len += 1;
        if self.pending_len < unit {
            return;
        }
        self.pending_len = 0;
        self.units += 1;
        let bytes = &self.pending[..unit];
        if bytes.iter().all(|&b| b == 0) {
            self.nul += 1;
        } else if bytes[0] != 0 && bytes[1..].iter().all(|&b| b == 0) {
            self.little_endian += 1;
        } else if bytes[unit - 1] != 0 && bytes[..unit - 1].iter().all(|&b| b == 0) {
            self.big_endian += 1;
        }
    }
}

/// Feed the decoded chars of one sniff candidate (whole
/// units only; a truncated final unit is dropped) to `f`,
/// reading the file in chunks. `Err(())` on an I/O failure
/// or a file that shrank under the sniff.
fn probe_rotation_candidate_chars(
    file: &mut fs::File,
    unit: usize,
    little_endian: bool,
    truncated_len: u64,
    f: &mut dyn FnMut(char),
) -> Result<(), ()> {
    use std::io::{Read as _, Seek as _};
    file.seek(io::SeekFrom::Start(0)).map_err(|_| ())?;
    let mut remaining = truncated_len;
    let mut pending = [0u8; 4];
    let mut pending_len = 0usize;
    let mut high: Option<u16> = None;
    let mut chunk = [0u8; PROBE_ROTATION_CHUNK_BYTES];
    while remaining > 0 {
        let want = (chunk.len() as u64).min(remaining) as usize;
        let read = match file.read(&mut chunk[..want]) {
            Ok(0) => return Err(()),
            Ok(read) => read,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => return Err(()),
        };
        remaining -= read as u64;
        for &byte in &chunk[..read] {
            pending[pending_len] = byte;
            pending_len += 1;
            if pending_len < unit {
                continue;
            }
            pending_len = 0;
            if unit == 2 {
                let value = if little_endian {
                    u16::from_le_bytes([pending[0], pending[1]])
                } else {
                    u16::from_be_bytes([pending[0], pending[1]])
                };
                if (0xd800..0xdc00).contains(&value) {
                    if high.replace(value).is_some() {
                        f(char::REPLACEMENT_CHARACTER);
                    }
                } else if (0xdc00..0xe000).contains(&value) {
                    match high.take() {
                        Some(high) => {
                            let code =
                                0x10000 + ((high as u32 - 0xd800) << 10) + (value as u32 - 0xdc00);
                            f(char::from_u32(code).unwrap_or(char::REPLACEMENT_CHARACTER));
                        }
                        None => f(char::REPLACEMENT_CHARACTER),
                    }
                } else {
                    if high.take().is_some() {
                        f(char::REPLACEMENT_CHARACTER);
                    }
                    f(char::from_u32(value as u32).unwrap_or(char::REPLACEMENT_CHARACTER));
                }
            } else {
                let value = if little_endian {
                    u32::from_le_bytes(pending)
                } else {
                    u32::from_be_bytes(pending)
                };
                f(char::from_u32(value).unwrap_or(char::REPLACEMENT_CHARACTER));
            }
        }
    }
    if high.is_some() {
        f(char::REPLACEMENT_CHARACTER);
    }
    Ok(())
}

/// Streaming equivalent of the engine decoder's structural
/// rescue check for BOM-less UTF-16/32 whose payload is
/// mostly above U+00FF: no NUL/replacement/control chars,
/// and the first non-blank line is a keyword line (a
/// keyword, optionally followed by ` : ` and a payload).
/// Only the verdict is kept — the line itself is reduced to
/// counters and flags as chars stream past, however long
/// it is.
#[derive(Default)]
struct ProbeRotationMacroText {
    bad: bool,
    has_break: bool,
    /// Verdict for the first non-blank line once it ends:
    /// `Some(true/false)` for a `keyword : payload` line,
    /// or the bare-keyword shape in `bare`.
    split_keyword_ok: Option<bool>,
    bare_keyword_ok: Option<bool>,
    // Current line, trimmed-stream state.
    seen_non_ws: bool,
    committed_len: usize,
    committed_all_alpha_space: bool,
    committed_keyword_all_ok: bool,
    committed_keyword_any_alnum: bool,
    last_committed: Option<char>,
    snapshot_before_last: (usize, bool, bool),
    /// A ` :` whose trailing space has not been confirmed
    /// internal to the trimmed line yet, with the keyword
    /// snapshot from before the pattern's space.
    pending_split: Option<(usize, bool, bool)>,
    split: Option<(usize, bool, bool)>,
    // Whitespace run not yet known to be internal.
    pending_ws_count: usize,
    pending_ws_all_space: bool,
    pending_ws_first_non_space: Option<usize>,
    pending_ws_last: Option<char>,
}

impl ProbeRotationMacroText {
    fn new() -> Self {
        Self {
            committed_all_alpha_space: true,
            committed_keyword_all_ok: true,
            pending_ws_all_space: true,
            ..Default::default()
        }
    }

    fn commit_char(&mut self, ch: char) {
        // A pending ` :` completes only if this char is the
        // pattern's trailing space; any other char means the
        // first ` : ` lies further on.
        if let Some(snapshot) = self.pending_split.take() {
            if ch == ' ' && self.split.is_none() {
                self.split = Some(snapshot);
            }
        }
        if ch == ':' && self.last_committed == Some(' ') && self.split.is_none() {
            self.pending_split = Some(self.snapshot_before_last);
        }
        self.snapshot_before_last = (
            self.committed_len,
            self.committed_keyword_all_ok,
            self.committed_keyword_any_alnum,
        );
        self.committed_len += 1;
        self.committed_all_alpha_space &= ch.is_ascii_alphabetic() || ch == ' ';
        self.committed_keyword_all_ok &= ch.is_ascii_alphanumeric() || ch == ' ';
        self.committed_keyword_any_alnum |= ch.is_ascii_alphanumeric();
        self.last_committed = Some(ch);
    }

    fn commit_pending_ws(&mut self) {
        if self.pending_ws_count == 0 {
            return;
        }
        // The first pending whitespace char decides a
        // pending split (it is internal now that a non-ws
        // char follows).
        if let Some(snapshot) = self.pending_split.take() {
            if self.pending_ws_first_non_space != Some(0) && self.split.is_none() {
                self.split = Some(snapshot);
            }
        }
        // Snapshot from before the run's last char, for a
        // ` :` pattern starting at that char.
        let before_last_all_ok = self.committed_keyword_all_ok
            && self
                .pending_ws_first_non_space
                .is_none_or(|index| index >= self.pending_ws_count - 1);
        self.snapshot_before_last = (
            self.committed_len + self.pending_ws_count - 1,
            before_last_all_ok,
            self.committed_keyword_any_alnum,
        );
        self.committed_len += self.pending_ws_count;
        self.committed_all_alpha_space &= self.pending_ws_all_space;
        self.committed_keyword_all_ok &= self.pending_ws_all_space;
        self.last_committed = self.pending_ws_last;
        self.pending_ws_count = 0;
        self.pending_ws_all_space = true;
        self.pending_ws_first_non_space = None;
        self.pending_ws_last = None;
    }

    fn end_line(&mut self) {
        if self.seen_non_ws && self.split_keyword_ok.is_none() && self.bare_keyword_ok.is_none() {
            match self.split {
                Some((len, all_ok, any_alnum)) => {
                    self.split_keyword_ok = Some(len > 0 && all_ok && any_alnum);
                }
                None => {
                    self.bare_keyword_ok = Some(self.committed_all_alpha_space);
                }
            }
        }
        self.seen_non_ws = false;
        self.committed_len = 0;
        self.committed_all_alpha_space = true;
        self.committed_keyword_all_ok = true;
        self.committed_keyword_any_alnum = false;
        self.last_committed = None;
        self.snapshot_before_last = (0, true, false);
        self.pending_split = None;
        self.split = None;
        self.pending_ws_count = 0;
        self.pending_ws_all_space = true;
        self.pending_ws_first_non_space = None;
        self.pending_ws_last = None;
    }

    fn feed(&mut self, ch: char) {
        if ch == '\0'
            || ch == char::REPLACEMENT_CHARACTER
            || (ch.is_control() && !matches!(ch, '\t' | '\r' | '\n'))
        {
            self.bad = true;
        }
        if matches!(ch, '\r' | '\n') {
            self.has_break = true;
            self.end_line();
        } else if ch.is_whitespace() {
            if self.seen_non_ws {
                if ch != ' ' && self.pending_ws_first_non_space.is_none() {
                    self.pending_ws_first_non_space = Some(self.pending_ws_count);
                }
                self.pending_ws_count += 1;
                self.pending_ws_all_space &= ch == ' ';
                self.pending_ws_last = Some(ch);
            }
        } else {
            self.seen_non_ws = true;
            self.commit_pending_ws();
            self.commit_char(ch);
        }
    }

    fn finish(mut self) -> bool {
        self.end_line();
        if self.bad {
            return false;
        }
        match (self.split_keyword_ok, self.bare_keyword_ok) {
            (Some(ok), _) => ok,
            (None, Some(ok)) => ok && self.has_break,
            (None, None) => false,
        }
    }
}

/// What the BOM-less sniff decided.
enum ProbeRotationSniff {
    Legacy,
    Encoding(ProbeRotationEncoding),
    /// The structural rescue matched: the decoded text is a
    /// keyword-led document whose first non-whitespace byte
    /// is alphanumeric, so the sidecar dispatch loads empty
    /// without decoding it.
    Empty,
}

/// One sniff candidate (UTF-32 first, then UTF-16, as the
/// engine decoder tries them): `Ok(Some(..))` when this
/// candidate decides the outcome, `Ok(None)` to fall
/// through to the next candidate / legacy decoding.
fn probe_rotation_sniff_candidate(
    file: &mut fs::File,
    unit: usize,
    counts: &ProbeRotationSniffCounts,
    total: u64,
    first: &[u8; 4],
) -> Result<Option<ProbeRotationSniff>, ()> {
    let truncated = total & !(unit as u64 - 1);
    if truncated < (unit * 4) as u64 || counts.nul > 0 {
        return Ok(None);
    }
    let ratio_endian = if counts.little_endian * 4 >= counts.units * 3
        && counts.little_endian > counts.big_endian * 4
    {
        Some(true)
    } else if counts.big_endian * 4 >= counts.units * 3
        && counts.big_endian > counts.little_endian * 4
    {
        Some(false)
    } else {
        None
    };
    let encoding = |little_endian| {
        if unit == 2 {
            ProbeRotationEncoding::Utf16 { little_endian }
        } else {
            ProbeRotationEncoding::Utf32 { little_endian }
        }
    };
    if let Some(little_endian) = ratio_endian {
        let mut first_char: Option<char> = None;
        let mut has_break = false;
        let mut all_printable = true;
        probe_rotation_candidate_chars(file, unit, little_endian, truncated, &mut |ch| {
            if first_char.is_none() {
                first_char = Some(ch);
            }
            has_break |= matches!(ch, '\r' | '\n');
            all_printable &= !ch.is_control() || matches!(ch, '\t' | '\r' | '\n');
        })?;
        let Some(first) = first_char else {
            return Ok(None);
        };
        if !(first.is_ascii_alphanumeric() || matches!(first, ' ' | '\t' | '\r' | '\n')) {
            return Ok(None);
        }
        return Ok(if has_break || all_printable {
            Some(ProbeRotationSniff::Encoding(encoding(little_endian)))
        } else {
            None
        });
    }
    // Structural rescue: the first unit must be a character
    // a keyword line can start with, and the decoded text
    // must look like one. Only the matching endianness can
    // produce the ASCII keyword, so trying little then big
    // is unambiguous.
    for little_endian in [true, false] {
        let head = &first[..unit];
        let value = head.iter().enumerate().fold(0u32, |acc, (i, &b)| {
            let shift = if little_endian {
                i * 8
            } else {
                (unit - 1 - i) * 8
            };
            acc | (b as u32) << shift
        });
        if !matches!(
            value,
            0x09 | 0x0a | 0x0d | 0x20 | 0x30..=0x39 | 0x41..=0x5a | 0x61..=0x7a
        ) {
            continue;
        }
        let mut text = ProbeRotationMacroText::new();
        probe_rotation_candidate_chars(file, unit, little_endian, truncated, &mut |ch| {
            text.feed(ch);
        })?;
        if text.finish() {
            return Ok(Some(ProbeRotationSniff::Empty));
        }
    }
    Ok(None)
}

/// Decide how a BOM-less sidecar decodes, scanning the raw
/// file in chunks (counts first, then at most a few
/// candidate predicate passes). The scan also enforces the
/// file-size cap and surfaces I/O failures, so a file that
/// grows past the cap after the metadata check loads empty
/// here rather than in the parse.
fn sniff_probe_rotation_encoding(file: &mut fs::File) -> Result<ProbeRotationSniff, ()> {
    use std::io::{Read as _, Seek as _};
    file.seek(io::SeekFrom::Start(0)).map_err(|_| ())?;
    let mut counts32 = ProbeRotationSniffCounts::default();
    let mut counts16 = ProbeRotationSniffCounts::default();
    let mut first = [0u8; 4];
    let mut total: u64 = 0;
    let mut chunk = [0u8; PROBE_ROTATION_CHUNK_BYTES];
    loop {
        match file.read(&mut chunk) {
            Ok(0) => break,
            Ok(read) => {
                if total < 4 {
                    let take = (4 - total as usize).min(read);
                    first[total as usize..total as usize + take].copy_from_slice(&chunk[..take]);
                }
                total += read as u64;
                if total > PROBE_ROTATION_MAX_FILE_BYTES {
                    return Err(());
                }
                for &byte in &chunk[..read] {
                    counts32.feed(byte, 4);
                    counts16.feed(byte, 2);
                }
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => return Err(()),
        }
    }
    if let Some(decided) = probe_rotation_sniff_candidate(file, 4, &counts32, total, &first)? {
        return Ok(decided);
    }
    if let Some(decided) = probe_rotation_sniff_candidate(file, 2, &counts16, total, &first)? {
        return Ok(decided);
    }
    Ok(ProbeRotationSniff::Legacy)
}

/// Open the sidecar as a decoded chunk source, or `None`
/// when it loads empty without parsing (missing,
/// non-regular, over-cap, unreadable, or a structural-sniff
/// document that cannot be an array).
fn open_probe_rotation_source(path: &Path) -> Option<ProbeRotationFileSource> {
    use std::io::{Read as _, Seek as _};
    let mut file = open_probe_rotation_sidecar(path)?;
    let mut prefix = [0u8; 4];
    let mut prefix_len = 0usize;
    while prefix_len < prefix.len() {
        match file.read(&mut prefix[prefix_len..]) {
            Ok(0) => break,
            Ok(read) => prefix_len += read,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => return None,
        }
    }
    let prefix = &prefix[..prefix_len];
    let (encoding, skip) = if prefix.starts_with(&[0xff, 0xfe, 0x00, 0x00]) {
        (
            ProbeRotationEncoding::Utf32 {
                little_endian: true,
            },
            4,
        )
    } else if prefix.starts_with(&[0x00, 0x00, 0xfe, 0xff]) {
        (
            ProbeRotationEncoding::Utf32 {
                little_endian: false,
            },
            4,
        )
    } else if prefix.starts_with(&[0xff, 0xfe]) {
        (
            ProbeRotationEncoding::Utf16 {
                little_endian: true,
            },
            2,
        )
    } else if prefix.starts_with(&[0xfe, 0xff]) {
        (
            ProbeRotationEncoding::Utf16 {
                little_endian: false,
            },
            2,
        )
    } else if prefix.starts_with(&[0xef, 0xbb, 0xbf]) {
        (ProbeRotationEncoding::Legacy, 3)
    } else {
        match sniff_probe_rotation_encoding(&mut file) {
            Ok(ProbeRotationSniff::Legacy) => (ProbeRotationEncoding::Legacy, 0),
            Ok(ProbeRotationSniff::Encoding(encoding)) => (encoding, 0),
            Ok(ProbeRotationSniff::Empty) | Err(()) => return None,
        }
    };
    file.seek(io::SeekFrom::Start(skip)).ok()?;
    Some(ProbeRotationFileSource::new(file, encoding, skip))
}

/// Second pass for the salvage fallback: stream the
/// repairing parse over a fresh chunked source. The first
/// pass already proved the document fits the salvage bound;
/// a file that changed under the load and no longer fits
/// (or cannot be re-read) salvages nothing, which the
/// streaming salvage enforces as it goes.
fn salvage_probe_rotation_file(path: &Path) -> Vec<String> {
    let Some(source) = open_probe_rotation_source(path) else {
        return Vec::new();
    };
    salvage_probe_rotation_stream(source)
}

/// Deferred spellings persisted by the last store-backed batch;
/// missing/corrupt/non-array sidecar -> empty (the batch then
/// probes in store order, exactly as before rotation existed).
/// The guarded open fails fast on a non-regular node
/// (FIFO/device/directory, including through a symlink) and
/// the streaming read caps the file size, so a planted or
/// sync-mangled sidecar cannot block or stream into startup.
/// Non-string, duplicate and empty entries are dropped
/// per-entry, so one hand-mangled element cannot take the
/// whole list down, and retention is bounded (see
/// [`MAX_PROBE_ROTATION_ENTRIES`]): an over-budget spelling
/// is skipped, not fatal to the rest. The read and parse are
/// chunked end to end (see [`parse_probe_rotation_stream`]):
/// a bloated sidecar is never held whole — peak memory
/// tracks the retained head, the one spelling being
/// examined within its remaining retention budget, and chunk
/// buffers, however large the planted file (up to the cap)
/// and whether it parses strictly or only salvages.
fn load_probe_rotation(store_path: &Path) -> Vec<String> {
    let path = probe_rotation_path(store_path);
    let Some(source) = open_probe_rotation_source(&path) else {
        return Vec::new();
    };
    parse_probe_rotation_stream(source, || salvage_probe_rotation_file(&path))
}

/// Allocation counter for the streaming-load regression test:
/// counts allocations on the calling thread only while armed,
/// so parallel tests on other threads cannot pollute a
/// measurement. Test-only; production keeps the system
/// allocator untouched.
#[cfg(test)]
mod probe_rotation_alloc_count {
    use std::alloc::{GlobalAlloc, Layout, System};
    use std::cell::Cell;
    use std::sync::atomic::{AtomicBool, Ordering};

    thread_local! {
        static COUNT: Cell<Option<usize>> = const { Cell::new(None) };
        static BYTES: Cell<Option<usize>> = const { Cell::new(None) };
        static LIVE: Cell<Option<usize>> = const { Cell::new(None) };
        static PEAK: Cell<Option<usize>> = const { Cell::new(None) };
    }

    /// Fast path so unarmed allocations (every other test)
    /// pay one relaxed atomic load, not a TLS access.
    static ARMED: AtomicBool = AtomicBool::new(false);

    fn count(size: usize) {
        if !ARMED.load(Ordering::Relaxed) {
            return;
        }
        let _ = COUNT.try_with(|c| {
            if let Some(n) = c.get() {
                c.set(Some(n + 1));
            }
        });
        let _ = BYTES.try_with(|c| {
            if let Some(n) = c.get() {
                c.set(Some(n + size));
            }
        });
        grow(size);
    }

    fn grow(size: usize) {
        let _ = LIVE.try_with(|c| {
            if let Some(n) = c.get() {
                let live = n + size;
                c.set(Some(live));
                let _ = PEAK.try_with(|p| {
                    if let Some(peak) = p.get() {
                        p.set(Some(peak.max(live)));
                    }
                });
            }
        });
    }

    fn shrink(size: usize) {
        if !ARMED.load(Ordering::Relaxed) {
            return;
        }
        let _ = LIVE.try_with(|c| {
            if let Some(n) = c.get() {
                c.set(Some(n.saturating_sub(size)));
            }
        });
    }

    pub struct CountingAllocator;

    // SAFETY: every operation forwards unchanged to `System`;
    // the only addition is a thread-local counter bump that
    // cannot allocate or panic (`try_with` + `Cell`).
    unsafe impl GlobalAlloc for CountingAllocator {
        unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
            count(layout.size());
            unsafe { System.alloc(layout) }
        }

        unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
            shrink(layout.size());
            unsafe { System.dealloc(ptr, layout) }
        }

        unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
            shrink(layout.size());
            count(new_size);
            unsafe { System.realloc(ptr, layout, new_size) }
        }

        unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
            count(layout.size());
            unsafe { System.alloc_zeroed(layout) }
        }
    }

    pub fn start() {
        COUNT.with(|c| c.set(Some(0)));
        BYTES.with(|c| c.set(Some(0)));
        LIVE.with(|c| c.set(Some(0)));
        PEAK.with(|c| c.set(Some(0)));
        ARMED.store(true, Ordering::Relaxed);
    }

    /// `(allocations, allocated bytes, peak live bytes)`
    /// since [`start`]. Bytes sum every allocation's size
    /// (a realloc counts its new size), so a load that
    /// materializes the whole document shows up however few
    /// allocations it makes; peak live bytes is the heap
    /// high-water mark of the measured stretch (frees of
    /// allocations made before it can only lower the live
    /// count, never raise the peak).
    pub fn take() -> (usize, usize, usize) {
        ARMED.store(false, Ordering::Relaxed);
        (
            COUNT.with(|c| c.take().unwrap_or(0)),
            BYTES.with(|c| c.take().unwrap_or(0)),
            PEAK.with(|c| c.take().unwrap_or(0)),
        )
    }
}

#[cfg(test)]
#[global_allocator]
static PROBE_ROTATION_COUNTING_ALLOCATOR: probe_rotation_alloc_count::CountingAllocator =
    probe_rotation_alloc_count::CountingAllocator;

/// Persist the deferred spellings for the next startup;
/// an empty rotation removes the sidecar so no stale file
/// lingers once every spelling resolves inside one batch.
/// Best-effort (see [`sched_file_keys_for_store`]) — but not
/// silent: a persistently failing save (unwritable config
/// dir, a directory/FIFO squatting on the sidecar path) would
/// otherwise re-starve the same tail on every launch with no
/// diagnostic anywhere, so failures warn once per batch.
/// Only the bounded head is written (see
/// [`MAX_PROBE_ROTATION_ENTRIES`]), matching what the next
/// load would retain anyway. The write itself is the shared
/// atomic store writer: tmp+rename (a concurrent instance's
/// save is last-writer-wins, never torn; the loser re-derives
/// its starved tail next batch), owner-only on unix, refusing
/// a non-regular destination instead of blocking on it, and
/// following a symlinked sidecar to its target like every
/// other store (a corrupt/wrong-shaped target is `.bak`-
/// preserved first by [`eng::preserve_corrupt_store`]).
fn save_probe_rotation(store_path: &Path, rotation: &[String]) {
    let path = probe_rotation_path(store_path);
    let mut bytes = 0usize;
    let bounded: Vec<&String> = rotation
        .iter()
        .filter(|spelling| {
            if bytes + spelling.len() > MAX_PROBE_ROTATION_BYTES {
                return false;
            }
            bytes += spelling.len();
            true
        })
        .take(MAX_PROBE_ROTATION_ENTRIES)
        .collect();
    if bounded.is_empty() {
        // Remove only a regular file or a symlink (the link
        // itself; its target is untouched): a FIFO/device/
        // directory squatting on the path is not ours to
        // delete, and `exists()` would also miss a dangling
        // symlink. A corrupt regular file's bytes are
        // preserved as `.bak` first, like the applied-spec
        // sidecar's empty-map delete.
        match fs::symlink_metadata(&path) {
            Ok(md) if md.file_type().is_file() || md.file_type().is_symlink() => {
                eng::preserve_corrupt_store(&path, eng::StoreShape::Array);
                if let Err(e) = fs::remove_file(&path) {
                    openrecorder_engine::err_line!(
                        "openrecorder: could not remove stale probe-rotation sidecar {}: {}",
                        crate::bounded_path_line(&path),
                        crate::bounded_error_line(&e)
                    );
                }
            }
            Ok(_) => openrecorder_engine::err_line!(
                "openrecorder: probe-rotation sidecar {} is not a regular file; leaving it in place",
                crate::bounded_path_line(&path)
            ),
            Err(_) => {}
        }
        return;
    }
    if let Ok(json) = serde_json::to_string(&bounded) {
        if let Some(dir) = path.parent() {
            let _ = fs::create_dir_all(dir);
        }
        eng::preserve_corrupt_store(&path, eng::StoreShape::Array);
        if let Err(e) = eng::write_json_atomic(&path, &json) {
            openrecorder_engine::err_line!(
                "openrecorder: could not persist probe rotation to {}: {}; \
                 starved spellings may probe last again next launch",
                crate::bounded_path_line(&path),
                crate::bounded_error_line(&e)
            );
        }
    }
}

/// [`sched_file_keys`] with the probe, the timed-out registry
/// and the probe rotation injected, so the slow-filesystem
/// behaviour is testable without a real dead share.
///
/// Probing runs on ONE worker thread for the whole batch (never
/// one thread per spelling) and results stream back as they
/// land. Two deadlines bound the wait: a progress deadline
/// (`budget` after the last completed probe, renewed by every
/// completion, so slow-but-healthy spellings ahead in the
/// batch cannot starve the tail) and a total ceiling
/// (`total_cap` from the start, so steady progress on a huge
/// store still cannot block startup without bound).
///
/// Work order is rotation-first: spellings in `rotation`
/// (starved by an earlier truncated batch) probe ahead of
/// first-seen/store order, so a store whose total probe time
/// exceeds the ceiling rotates which spellings stay unknown
/// instead of starving the same tail every batch. On return
/// `rotation` holds, in order: the spellings this batch left
/// unresolved through truncation (past the ceiling, or queued
/// behind a stuck/panicking probe — but never the stuck
/// spelling itself, which the skip registry owns), then any
/// previously deferred spelling still in its skip window, then
/// deferred spellings absent from this batch (a subset batch
/// must not drop another caller's deferred queue). Resolved
/// spellings leave the rotation.
///
/// If the progress deadline expires, the in-flight spelling is
/// the one inside the stuck filesystem call: it alone is
/// recorded as timed out (skip registry), and the spellings
/// behind it — never attempted, must not be poisoned — stay
/// unknown for this batch and head the rotation, so the next
/// batch probes them before the dead one is retried. If only
/// the total ceiling expires, the in-flight and unattempted
/// spellings likewise stay unknown and head the rotation, but
/// nothing enters the skip registry: they were not proven
/// slow. Either way, spellings already resolved keep their
/// key. The worker is detached, never joined: if the
/// filesystem call eventually returns it observes the
/// cancellation flag (or the closed channel) and exits, so a
/// hung share parks at most the one thread per distinct dead
/// spelling per skip-TTL window instead of hanging startup.
/// A zero budget or total cap (or a failed thread spawn) keys
/// everything unknown without probing and leaves `rotation`
/// untouched: nothing was proven about any spelling.
fn sched_file_keys_bounded<F>(
    spellings: &[&str],
    budget: StdDuration,
    total_cap: StdDuration,
    timed_out: &Mutex<Option<HashMap<String, Instant>>>,
    rotation: &mut Vec<String>,
    probe: F,
) -> HashMap<String, Option<SchedFileKey>>
where
    F: Fn(&str) -> SchedFileKey + Send + 'static,
{
    let mut keys: HashMap<String, Option<SchedFileKey>> = HashMap::new();
    for spelling in spellings {
        if !spelling.is_empty() {
            keys.entry((*spelling).to_string()).or_insert(None);
        }
    }
    if budget.is_zero() || total_cap.is_zero() || keys.is_empty() {
        return keys;
    }
    // Distinct spellings in this batch, first-seen order, and
    // the subset still inside their skip window (unknown
    // without probing).
    let mut batch: Vec<String> = Vec::new();
    let mut batch_seen: std::collections::HashSet<&str> = std::collections::HashSet::new();
    for spelling in spellings {
        if !spelling.is_empty() && batch_seen.insert(spelling) {
            batch.push((*spelling).to_string());
        }
    }
    let now = Instant::now();
    let skipped: std::collections::HashSet<String> = {
        let mut registry = timed_out.lock().unwrap_or_else(|e| e.into_inner());
        let registry = registry.get_or_insert_with(HashMap::new);
        registry.retain(|_, retry_at| *retry_at > now);
        batch
            .iter()
            .filter(|s| registry.contains_key(s.as_str()))
            .cloned()
            .collect()
    };
    // Work order: previously starved spellings first (rotation
    // order), then the rest in first-seen order. Skip-window
    // spellings never enter the work list.
    let batch_set: std::collections::HashSet<&str> = batch.iter().map(String::as_str).collect();
    let mut work: Vec<String> = Vec::new();
    let mut work_seen: std::collections::HashSet<&str> = std::collections::HashSet::new();
    for spelling in rotation.iter().chain(batch.iter()) {
        if batch_set.contains(spelling.as_str())
            && !skipped.contains(spelling)
            && work_seen.insert(spelling.as_str())
        {
            work.push(spelling.clone());
        }
    }
    if work.is_empty() {
        // Nothing probed (every spelling skipped): deferred
        // spellings keep their place for when their skip window
        // expires, and absent ones are not this batch's to drop.
        *rotation = next_probe_rotation(rotation, &batch, &skipped, Vec::new());
        return keys;
    }
    let work = Arc::new(work);
    let cancelled = Arc::new(AtomicBool::new(false));
    let (tx, rx) = mpsc::channel::<SchedProbeMsg>();
    let worker_work = Arc::clone(&work);
    let worker_cancelled = Arc::clone(&cancelled);
    let spawned = std::thread::Builder::new()
        .name("scheduler-probe".to_string())
        .spawn(move || {
            for (pos, spelling) in worker_work.iter().enumerate() {
                if worker_cancelled.load(Ordering::Relaxed) {
                    break;
                }
                if tx.send(SchedProbeMsg::Started(pos)).is_err() {
                    break;
                }
                let key = probe(spelling);
                if tx.send(SchedProbeMsg::Done(pos, key)).is_err() {
                    break;
                }
            }
        });
    if spawned.is_err() {
        return keys;
    }
    let started_at = Instant::now();
    let total_deadline = started_at + total_cap;
    // Renewed by every completed probe: the batch only gives
    // up on a spelling when a full budget passes with NO probe
    // completing, never merely because earlier healthy probes
    // consumed a shared batch deadline.
    let mut progress_deadline = started_at + budget;
    let mut in_flight: Option<usize> = None;
    let mut resolved = vec![false; work.len()];
    let mut done = 0usize;
    // True only when the PROGRESS deadline expired (a genuinely
    // stuck in-flight probe), as opposed to the total ceiling.
    let mut probe_timed_out = false;
    // True when the in-flight spelling must NOT head the
    // rotation: it is the stuck one (skip registry owns it) or
    // the one whose probe panicked. A ceiling expiry leaves
    // this false — the in-flight spelling was progressing
    // inside its budget and is first in line next batch.
    let mut in_flight_excluded = false;
    while done < work.len() {
        let deadline = progress_deadline.min(total_deadline);
        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            probe_timed_out = progress_deadline <= total_deadline;
            in_flight_excluded = probe_timed_out;
            break;
        };
        match rx.recv_timeout(remaining) {
            Ok(SchedProbeMsg::Started(pos)) => in_flight = Some(pos),
            Ok(SchedProbeMsg::Done(pos, key)) => {
                in_flight = None;
                done += 1;
                resolved[pos] = true;
                keys.insert(work[pos].clone(), Some(key));
                progress_deadline = Instant::now() + budget;
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                probe_timed_out = progress_deadline <= total_deadline;
                in_flight_excluded = probe_timed_out;
                break;
            }
            // Worker died (a panicking probe): whatever already
            // landed stands, the rest stays unknown and rotates
            // to the front — except the panicking spelling
            // itself, which must not block the queue head.
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                in_flight_excluded = true;
                break;
            }
        }
    }
    if probe_timed_out {
        // Only the spelling actually inside the stuck filesystem
        // call is known-slow; record just that one. (Also covers
        // the Started-arrived-just-as-the-budget-ran-out edge,
        // where no recv ever times out.) A total-ceiling expiry
        // records nothing: the in-flight spelling was making
        // progress within its budget and must not be poisoned.
        if let Some(pos) = in_flight {
            let mut registry = timed_out.lock().unwrap_or_else(|e| e.into_inner());
            registry
                .get_or_insert_with(HashMap::new)
                .insert(work[pos].clone(), Instant::now() + SCHED_PROBE_SKIP_TTL);
        }
    }
    cancelled.store(true, Ordering::Relaxed);
    // Defer everything truncation left unresolved to the front
    // of the next batch, in the order it was starved. Resolved
    // spellings drop out; the stuck/panicking in-flight
    // spelling is excluded (see `in_flight_excluded`).
    let starved: Vec<String> = work
        .iter()
        .enumerate()
        .filter(|(pos, _)| !resolved[*pos] && !(in_flight_excluded && in_flight == Some(*pos)))
        .map(|(_, spelling)| spelling.clone())
        .collect();
    *rotation = next_probe_rotation(rotation, &batch, &skipped, starved);
    keys
}

/// The rotation after a batch: this batch's `starved` spellings
/// first (starvation order), then previously deferred spellings
/// that are still in their skip window (they keep their place
/// for when the window expires), then deferred spellings
/// absent from this batch (a subset batch must not drop
/// another caller's queue). Previously deferred spellings
/// that resolved — or were proven stuck and handed to the
/// skip registry — drop out.
fn next_probe_rotation(
    previous: &[String],
    batch: &[String],
    skipped: &std::collections::HashSet<String>,
    starved: Vec<String>,
) -> Vec<String> {
    let batch_set: std::collections::HashSet<&str> = batch.iter().map(String::as_str).collect();
    let mut seen: std::collections::HashSet<String> = starved.iter().cloned().collect();
    let mut next = starved;
    for spelling in previous {
        let retain = !batch_set.contains(spelling.as_str()) || skipped.contains(spelling);
        if retain && seen.insert(spelling.clone()) {
            next.push(spelling.clone());
        }
    }
    next
}

/// Presence of `spelling` from a probed batch: `Some(true)`
/// regular file, `Some(false)` proven missing/not-a-file,
/// `None` unknown (unverifiable within the budget, or never
/// probed). Callers must not collapse `None` into either
/// verdict where the distinction is user-visible.
fn sched_presence(keys: &HashMap<String, Option<SchedFileKey>>, spelling: &str) -> Option<bool> {
    keys.get(spelling)
        .and_then(|key| key.as_ref().map(|k| k.is_file))
}

/// Whether two spellings name the same scheduled file, given a
/// probed batch. An identical non-empty spelling is the same
/// file by construction and needs no probe (so an exact-match
/// prefill still hits while its share is dead). Any other pair
/// needs BOTH keys: hard-link identity, or equal resolved
/// paths under the platform's case rules. An unknown key on
/// either side is conservatively NOT the same file — never a
/// lexical guess, which could merge two distinct entries (a
/// `..` detour across a symlink does not collapse lexically)
/// or delete another entry's registration. The cost of a
/// timeout is a possible temporary double entry/registration
/// for one file, healed by the next batch that can probe the
/// share. Empty spellings never match (an empty path normalizes
/// to the cwd, which is not a macro file).
fn same_sched_file_with_keys(
    keys: &HashMap<String, Option<SchedFileKey>>,
    a: &str,
    b: &str,
) -> bool {
    if a.is_empty() || b.is_empty() {
        return false;
    }
    if a == b {
        return true;
    }
    match (keys.get(a), keys.get(b)) {
        (Some(Some(x)), Some(Some(y))) => {
            (x.hard.is_some() && x.hard == y.hard) || crate::paths_eq(&x.resolved, &y.resolved)
        }
        _ => false,
    }
}

/// Whether `stored` is the healed twin of `verbatim`: the
/// spelling an older build stored for this macro when it ran
/// the seeded path through single-line healing (CR dropped, LF
/// to a space) and then stripped paste padding / one wrapping
/// quote pair — or kept the single-line spelling when that
/// literal name existed at the time, so both spellings count.
/// Registering (or removing) the verbatim macro must replace
/// (or remove) that twin instead of leaving a second entry and
/// OS registration behind, the schedule dialog must prefill
/// from it (opening on fresh defaults would let an unchanged
/// OK silently reset the twin's schedule when register
/// replaces it), and `apply_all` must collapse a store already
/// carrying both spellings to the verbatim entry alone instead
/// of keeping the twin's registration alive at every startup.
///
/// The healed spelling can equally be a real, different macro,
/// so this only fires when it cannot be one right now: the
/// verbatim macro is proven present and the healed spelling is
/// proven not a regular file, both from the caller's bounded
/// probe batch. A namesake file that exists, a verbatim macro
/// that is missing, or either side unverifiable keeps the
/// stored entry — at worst the duplicate stays until a later
/// register/remove can prove the same, and a genuine namesake
/// schedule is never silently unscheduled. The accepted
/// residual is a genuine schedule for a since-deleted namesake
/// being replaced by the verbatim macro's registration, the
/// same class as the same-basename slot replacement in
/// [`ScheduledMacros::register`].
fn healed_schedule_twin(
    keys: &HashMap<String, Option<SchedFileKey>>,
    stored: &str,
    verbatim: &str,
) -> bool {
    if stored.is_empty() || verbatim.is_empty() || stored == verbatim {
        return false;
    }
    if sched_presence(keys, verbatim) != Some(true) || sched_presence(keys, stored) != Some(false) {
        return false;
    }
    let single: String = verbatim
        .chars()
        .filter_map(|c| match c {
            '\r' => None,
            '\n' => Some(' '),
            _ => Some(c),
        })
        .collect();
    stored == single || stored == openrecorder_engine::unquote_pasted_path(&single).as_ref()
}

/// Whether two stored/opened spellings name the same macro file:
/// exact match, or bounded-probe identity — symlink, hard-link,
/// `./`/`../` detour, relative-vs-absolute and (where the
/// filesystem folds case) case-variant spellings of one file
/// all match, while a deleted file falls back to normalized
/// spelling comparison instead of failing. A stored spelling
/// that is the opened macro's healed twin ([`healed_schedule_twin`],
/// proof included, stored spelling first) also matches: it is
/// that macro's schedule, however the older build spelled it.
/// Every schedule-identity comparison — dialog prefill,
/// collision confirm, store upsert, `apply_all` superseded
/// check — goes through this identity so
/// they cannot disagree: an exact-string compare let a
/// differently-spelled symlink open the dialog on fresh defaults
/// and register a second OS task that ran the same macro twice.
///
/// The probe is bounded ([`sched_file_keys`]): a spelling on a
/// dead network share cannot hang the caller, and an
/// unverifiable pair is conservatively NOT the same file (see
/// [`same_sched_file_with_keys`]). Callers comparing one spelling
/// against many — dialog prefill ([`matching_scheduled_entry`]),
/// collision confirm ([`colliding_schedule_entry`]) — use the
/// batch form ([`scheduled_files_match`]) so the whole comparison
/// set probes once instead of pairwise. Empty spellings never
/// match.
pub fn same_scheduled_file(a: &str, b: &str) -> bool {
    if a.is_empty() || b.is_empty() {
        return false;
    }
    if a == b {
        return true;
    }
    let keys = sched_file_keys(&[a, b]);
    same_sched_file_with_keys(&keys, a, b) || healed_schedule_twin(&keys, a, b)
}

/// Batch form of [`same_scheduled_file`]: whether each stored
/// spelling in `spellings` names the same file as `candidate`
/// (or is its proven healed twin), in input order. Every
/// spelling that needs identity probing — distinct,
/// non-empty, not already the candidate's exact spelling — plus
/// the candidate itself goes through ONE bounded probe batch
/// ([`sched_file_keys`]: one worker, progress deadline, total
/// ceiling, skip registry and rotation shared with every other
/// scheduler batch), instead of one pairwise batch per spelling
/// re-probing the candidate every time: on a slow share the
/// pairwise form paid the candidate probe (and a fresh progress
/// budget) per distinct spelling, with no total ceiling across
/// the set. Exact spellings match and empty spellings (or an
/// empty candidate) never match, both without probing, exactly
/// as [`same_scheduled_file`]. A spelling the batch could not
/// verify is conservatively NOT the same file. Nothing is
/// cached across calls — verdicts live only in the returned
/// vector, so the next dialog open re-probes (the skip registry
/// alone remembers a spelling proven stuck, as for every batch).
/// Input order is the probe priority (subject to the rotation
/// putting previously starved spellings first), so callers that
/// prefer one end of the set under truncation order it first.
pub fn scheduled_files_match(candidate: &str, spellings: &[&str]) -> Vec<bool> {
    scheduled_files_match_with(candidate, spellings, sched_file_keys, true)
}

/// [`scheduled_files_match`] with the probe batch injected, so
/// the one-batch behaviour is testable without a slow filesystem.
/// `include_twin` is `false` only for the prefill lookup when an
/// exact-spelling entry exists: that entry outranks its healed
/// twin wherever the twin sits (see
/// [`matching_scheduled_entry`]), so the twin must not match.
fn scheduled_files_match_with<F>(
    candidate: &str,
    spellings: &[&str],
    batch: F,
    include_twin: bool,
) -> Vec<bool>
where
    F: FnOnce(&[&str]) -> HashMap<String, Option<SchedFileKey>>,
{
    if candidate.is_empty() {
        return vec![false; spellings.len()];
    }
    // Distinct spellings needing a probe, first-seen order, the
    // candidate first: every verdict needs its key, and if its
    // share is the dead one the batch gives up at the progress
    // deadline without probing spellings whose verdicts are
    // already decided (unknown candidate = not-the-same). Exact
    // and empty spellings never enter the batch.
    let mut probe: Vec<&str> = vec![candidate];
    let mut seen: std::collections::HashSet<&str> = std::collections::HashSet::new();
    seen.insert(candidate);
    for spelling in spellings {
        if !spelling.is_empty() && seen.insert(spelling) {
            probe.push(spelling);
        }
    }
    if probe.len() == 1 {
        // Every spelling is the exact candidate or empty.
        return spellings.iter().map(|s| *s == candidate).collect();
    }
    let keys = batch(&probe);
    spellings
        .iter()
        .map(|s| {
            same_sched_file_with_keys(&keys, s, candidate)
                // The candidate's healed twin is its schedule
                // too (see [`healed_schedule_twin`]): prefill
                // surfaces it instead of fresh defaults an
                // unchanged OK would write over it, and the
                // collision confirm does not ask about replacing
                // the macro's own entry. Proof rides the same
                // batch — a real namesake at the healed spelling
                // stays a different file.
                || (include_twin && healed_schedule_twin(&keys, s, candidate))
        })
        .collect()
}

/// The stored entry scheduling `candidate` would edit — the
/// schedule-dialog prefill lookup. Matching is by file identity
/// ([`scheduled_files_match`]), not task name and not exact
/// spelling: a symlink/`./`/case-variant spelling of a stored
/// file IS that file and must prefill its schedule, as must a
/// proven healed twin of the candidate (the spelling an older
/// build stored for it), while a same-basename macro in
/// another folder is a different file.
/// With duplicate entries for the file (hand-edited store) the
/// last one wins, matching `apply_all` — except a proven healed
/// twin, which never outranks an exact-spelling entry wherever
/// it sits, also matching `apply_all`: the exact entry is the
/// schedule startup keeps, so it is the one the dialog edits.
/// An unverifiable entry is conservatively not the same file,
/// so it never prefills on a guess.
///
/// Identity for every spelling that can still win is probed as
/// ONE bounded batch. Entries before the last exact-spelling
/// entry can never win (the exact entry beats them whatever
/// their identity), so they are not probed at all — with the
/// exact entry last, prefill probes nothing and still hits
/// while its share is dead. The remaining spellings probe
/// latest-first, so a batch truncated at the total ceiling
/// starves the earliest (lowest-priority) entries, never the
/// effective last one.
pub fn matching_scheduled_entry<'a>(
    entries: &'a [ScheduledMacro],
    candidate: &str,
) -> Option<&'a ScheduledMacro> {
    matching_scheduled_entry_with(entries, candidate, sched_file_keys)
}

/// [`matching_scheduled_entry`] with the probe batch injected.
fn matching_scheduled_entry_with<'a, F>(
    entries: &'a [ScheduledMacro],
    candidate: &str,
    batch: F,
) -> Option<&'a ScheduledMacro>
where
    F: FnOnce(&[&str]) -> HashMap<String, Option<SchedFileKey>>,
{
    if candidate.is_empty() {
        return None;
    }
    let exact = entries.iter().rposition(|e| e.file == candidate);
    let start = exact.unwrap_or(0);
    let considered = &entries[start..];
    let spellings: Vec<&str> = considered.iter().rev().map(|e| e.file.as_str()).collect();
    // An exact entry outranks its healed twin in either order
    // (see above), so with one present the twin does not match
    // at all; a later same-file alias still wins by identity.
    let verdicts = scheduled_files_match_with(candidate, &spellings, batch, exact.is_none());
    considered
        .iter()
        .rev()
        .zip(verdicts)
        .find(|(_, same)| *same)
        .map(|(entry, _)| entry)
}

/// The stored entry that registering `macro_file_path` would silently
/// replace: OS task names (and the store upsert key) derive from the
/// file's basename only ([`task_name`]), so a same-basename macro in
/// another folder shares one task/plist/cron block — registering it
/// overwrites the other file's schedule with no trace. Where the OS
/// slot folds case ([`task_names_same_slot`]) a basename differing
/// only in letter case (`X.mcr` vs `x.mcr`, same folder or another)
/// collides the same way. Callers must confirm with the user before
/// [`ScheduledMacros::register`] when this returns `Some`.
/// Re-scheduling the same file edits its own entry and is not a
/// collision, however the path is spelled ([`same_scheduled_file`],
/// like the dialog prefill): a symlink/`./`/case-variant spelling
/// of the stored file — or its proven healed twin — prefills
/// its schedule, so an unchanged OK rewrites that schedule
/// instead of replacing it with fresh
/// defaults. With duplicate entries (hand-edited store)
/// the last one is the effective registration, so it is the one
/// returned.
///
/// Identity is probed as ONE bounded batch
/// ([`scheduled_files_match`]) over the candidate plus the
/// same-slot entries — the only spellings whose identity can
/// change the verdict — latest first, so truncation starves
/// the earliest entries: an unverifiable entry is
/// conservatively not the same file, so a same-slot entry still
/// surfaces for the confirm instead of being silently
/// overwritten on a guess.
pub fn colliding_schedule_entry<'a>(
    entries: &'a [ScheduledMacro],
    macro_file_path: &str,
) -> Option<&'a ScheduledMacro> {
    let probe = ScheduledMacro {
        file: macro_file_path.to_string(),
        ..ScheduledMacro::default()
    };
    let name = task_name(&probe);
    let considered: Vec<&ScheduledMacro> = entries
        .iter()
        .rev()
        .filter(|e| task_names_same_slot(&task_name(e), &name))
        .collect();
    let spellings: Vec<&str> = considered.iter().map(|e| e.file.as_str()).collect();
    let verdicts = scheduled_files_match(macro_file_path, &spellings);
    considered
        .into_iter()
        .zip(verdicts)
        .find(|(_, same)| !same)
        .map(|(entry, _)| entry)
}

/// `Path.GetFileName` equivalent: substring after the last platform
/// directory separator, or the whole string when there is none. Unix
/// treats `\\` as a filename char; Windows accepts both separators.
/// Trailing separators produce an empty name like the specified API.
pub fn platform_file_name(path: &str) -> &str {
    let seps: &[char] = if cfg!(windows) { &['/', '\\'] } else { &['/'] };
    match path.rfind(seps) {
        Some(i) => &path[i + 1..],
        None => path,
    }
}

/// POSIX single-quote escaping for `sh -c` command strings: wrap in
/// `'...'` and turn each embedded `'` into `'\''`. Used for the launchctl
/// plist path — a `~/Library` path containing spaces, `$`, backticks or
/// quotes would break out of the specified's bare `"..."` under a real shell.
fn sh_single_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// `ParseTime` — split `"HH:mm"`, default 9:00 on garbage, clamp
/// hours to 0..=23 and minutes to 0..=59.
pub fn parse_time(t: &str) -> (i32, i32) {
    let parts: Vec<&str> = (if t.is_empty() { "09:00" } else { t })
        .split(':')
        .collect();
    // `int.TryParse` allows surrounding whitespace — trim first.
    let h = parts
        .first()
        .and_then(|s| s.trim().parse::<i32>().ok())
        .unwrap_or(9);
    let m = parts
        .get(1)
        .and_then(|s| s.trim().parse::<i32>().ok())
        .unwrap_or(0);
    (h.clamp(0, 23), m.clamp(0, 59))
}

/// `FirstRunDate(m)` — parse `FirstRun` (ISO), falling back to
/// `DateTime.Now.AddMinutes(5)`.
fn first_run_date(m: &ScheduledMacro) -> NaiveDateTime {
    first_run_parsed(m).unwrap_or_else(|| {
        // `DateTime.Now.AddMinutes(5)` truncated to seconds (chrono
        // has no sub-second need here — the specified `ToString("o")`
        // round-trips anyway).
        Local::now().naive_local() + Duration::minutes(5)
    })
}

/// The `FirstRun` parse WITHOUT the now+5min fallback — `None` when
/// the string is unparseable or the year is outside .NET `DateTime`'s
/// 1..=9999 range. [`onetime_candidate`] needs the distinction: a
/// garbage `FirstRun` must roll to the WHOLE now+5min fallback, not
/// just its date (F5 — see below).
fn first_run_parsed(m: &ScheduledMacro) -> Option<NaiveDateTime> {
    // .NET `DateTime.TryParse` honours ISO-8601 zone offsets and `Z`,
    // converting them to local time — cross-platform design persists `FirstRun` via
    // `picked.ToString("o")`, which round-trips e.g.
    // `2025-06-10T09:15:00.0000000+07:00`. chrono's RFC3339 parser
    // covers the `T`-separated `±HH:MM`/`Z` forms; the suffix parser
    // below adds the compact `±HHMM`/`±HH`/`Z` and space-separated
    // variants .NET also accepts.
    //
    // A fraction longer than 9 digits (`.1234567890`) is truncated
    // to nanoseconds by every path here, and that is deliberately
    // kept rather than rejected like the spellings
    // [`invalid_first_run`] refuses: those are declined by the
    // parser, so accepting them would mean the fallback day,
    // whereas a long fraction parses to the stated instant within
    // a nanosecond. Truncation never rounds, so it stays inside
    // the stated second (`.9999999999` does not become the next
    // day, `.0000000001` does not leave its second), whole-minute
    // zone offsets preserve that under local conversion, and every
    // consumer derives only the calendar date from `FirstRun` —
    // the wall clock comes from `Time` — so the firing minute
    // cannot move. Rejecting would instead break entries that
    // currently apply on the correct day.
    let parsed = DateTime::parse_from_rfc3339(m.first_run.trim())
        .ok()
        // .NET offsets are bounded to ±14:00 (`DateTimeOffset`
        // range); chrono accepts up to ±23:59, so a crafted
        // `+15:00` must fall through to the TryParse-failure
        // fallback like the suffix parser below, not convert.
        .filter(|dt| dt.offset().local_minus_utc().abs() <= 14 * 3600)
        .map(|dt| dt.with_timezone(&Local).naive_local())
        .or_else(|| parse_offset_datetime(&m.first_run))
        .or_else(|| parse_naive_first_run(&m.first_run));
    match parsed {
        // .NET `DateTime` spans years 1..=9999; chrono's NaiveDateTime
        // accepts a wider range (year 0, negatives, >9999), so a crafted
        // `scheduled.json` could otherwise emit invalid native scheduler
        // data (launchd `<integer>` year / schtasks `/sd yyyy/MM/dd`).
        // Chrono likewise accepts a second of 60 as a leap second on
        // any date (stored as 59 plus a whole extra second of
        // nanoseconds), where `TryParse` rejects it. Treat both
        // like a `TryParse` failure.
        Some(dt) if (1..=9999).contains(&dt.year()) && dt.nanosecond() < 1_000_000_000 => Some(dt),
        _ => None,
    }
}

/// Local calendar date of a stored `FirstRun` string, parsed
/// exactly as the backends parse it ([`first_run_parsed`]:
/// zone-offset/`Z` forms convert to local time, garbage and
/// out-of-range years are `None`). The schedule dialog's
/// prefill must use this rather than slicing the date text off
/// the front of the string: for an offset form whose local
/// conversion crosses midnight (`2099-06-10T00:30:00+14:00`
/// read west of +14) the naive slice names the following day,
/// so merely opening the dialog and clicking OK rewrote the
/// entry a day later than the boundary every backend had been
/// firing on. `None` likewise matches the backend's
/// no-picked-boundary fallback instead of resurrecting a date
/// from a string whose time part is garbage.
pub fn first_run_local_date(first_run: &str) -> Option<(i32, u32, u32)> {
    let entry = ScheduledMacro {
        first_run: first_run.to_string(),
        ..ScheduledMacro::default()
    };
    first_run_parsed(&entry).map(|dt| (dt.year(), dt.month(), dt.day()))
}

/// Naive `FirstRun` forms — `DateTime.TryParse` also accepts
/// seconds-less ISO forms (`2025-06-10T09:15`, `2025-06-10 09:15`) and
/// date-only (midnight); without them a hand-edited store silently
/// degrades to now+5min.
fn parse_naive_first_run(s: &str) -> Option<NaiveDateTime> {
    // `DateTime.TryParse` ignores surrounding whitespace — a
    // hand-edited `" 2025-06-10T09:15:00 "` must not degrade to
    // the now+5min fallback.
    let s = s.trim();
    for fmt in [
        "%Y-%m-%dT%H:%M:%S%.f",
        "%Y-%m-%d %H:%M:%S%.f",
        "%Y-%m-%dT%H:%M",
        "%Y-%m-%d %H:%M",
    ] {
        if let Ok(dt) = NaiveDateTime::parse_from_str(s, fmt) {
            return Some(dt);
        }
    }
    NaiveDate::parse_from_str(s, "%Y-%m-%d")
        .ok()?
        .and_hms_opt(0, 0, 0)
}

/// ISO-8601 zone-offset suffixes `.NET DateTime.TryParse` accepts but
/// chrono's RFC3339 parser misses: `±HHMM`, `±HH`, and a trailing
/// `Z`/`z` or offset on a space-separated body
/// (`2025-06-10 09:15:00+07:00`). Returns the equivalent *local* naive
/// datetime — `TryParse` converts offset forms to local time, matching
/// the naive fallback's `Local::now()` convention.
fn parse_offset_datetime(s: &str) -> Option<NaiveDateTime> {
    let t = s.trim();
    let b = t.as_bytes();
    // The zone marker is the LAST '+'/'-'/Z/z; earlier '-' are date
    // separators. Require it past the date part (index >= 10).
    let pos = b
        .iter()
        .rposition(|&c| c == b'+' || c == b'-' || c == b'Z' || c == b'z')?;
    if pos < 10 {
        return None;
    }
    let (body, offset_secs) = match b[pos] {
        b'Z' | b'z' if pos == b.len() - 1 => (&t[..pos], 0i64),
        b'+' | b'-' => {
            let zone = &t[pos + 1..];
            // Exactly `±HH`, `±HHMM` or `±HH:MM` at end of string.
            let digits: String = zone.chars().filter(|c| c.is_ascii_digit()).collect();
            let (hh, mm) = match (zone.len(), digits.len()) {
                (2, 2) => (&digits[..2], "00"),
                (4, 4) => (&digits[..2], &digits[2..]),
                (5, 4) if zone.as_bytes()[2] == b':' => (&digits[..2], &digits[2..]),
                _ => return None,
            };
            let (hh, mm): (i64, i64) = (hh.parse().ok()?, mm.parse().ok()?);
            // .NET offset range is ±14:00 at most.
            if mm > 59 || hh > 14 || (hh == 14 && mm > 0) {
                return None;
            }
            let secs = hh * 3600 + mm * 60;
            (&t[..pos], if b[pos] == b'-' { -secs } else { secs })
        }
        _ => return None,
    };
    let naive = parse_naive_first_run(body.trim_end())?;
    // Wall time at `offset_secs` -> UTC instant -> local wall time.
    let utc_naive = naive - Duration::seconds(offset_secs);
    Some(
        DateTime::<Utc>::from_naive_utc_and_offset(utc_naive, Utc)
            .with_timezone(&Local)
            .naive_local(),
    )
}

/// The un-rolled OneTime boundary: `FirstRun`'s date at the wall-clock
/// `hh:mm` from `Time` (same `unwrap_or(first)` fallback as
/// [`onetime_start`]). This is the datetime the user actually picked —
/// [`onetime_start`] only deviates from it by rolling a *past* pick
/// forward to "now + 1 minute".
///
/// EXCEPTION (F5): when `FirstRun` is garbage/unparseable there IS no
/// picked date — the specified `FirstRunDate` fallback is now+5min as a WHOLE
/// datetime, so return it whole instead of taking only its date and
/// re-applying `Time`'s hh:mm. The old code did the latter: with
/// `Time` earlier than now the candidate landed in the past and
/// `onetime_start` rolled it to now+1min instead of now+5min.
/// Start boundary for a recurring entry: the picked `FirstRun` date
/// at the wall-clock `hh:mm` from `Time` (the same split
/// [`onetime_candidate`] uses). Windows expresses this natively via
/// schtasks `/sd`+`/st`; cron fields and launchd
/// `StartCalendarInterval`/`StartInterval` have no start-date field,
/// so those backends gate the command on this stamp instead —
/// without it a Daily entry picked to start next month fires
/// tomorrow. `None` when `FirstRun` is unparseable: there is no
/// picked boundary (the fallback is now+5min as a whole) and the
/// schtasks arm clamps `/sd` to today, so no guard either.
fn recurring_start_boundary(m: &ScheduledMacro, hh: i32, mm: i32) -> Option<NaiveDateTime> {
    if m.frequency == Frequency::OneTime {
        return None;
    }
    let first = first_run_parsed(m)?;
    NaiveDate::from_ymd_opt(first.year(), first.month(), first.day())
        .and_then(|d| d.and_hms_opt(hh.clamp(0, 23) as u32, mm.clamp(0, 59) as u32, 0))
}

/// `YYYYMMDDHHMM` numeric stamp for shell start-date guards —
/// lexicographically/numerically ordered like the wall clock.
fn start_stamp(dt: NaiveDateTime) -> String {
    format!(
        "{:04}{:02}{:02}{:02}{:02}",
        dt.year(),
        dt.month(),
        dt.day(),
        dt.hour(),
        dt.minute()
    )
}

fn onetime_candidate(m: &ScheduledMacro, hh: i32, mm: i32) -> NaiveDateTime {
    let Some(first) = first_run_parsed(m) else {
        return first_run_date(m);
    };
    NaiveDate::from_ymd_opt(first.year(), first.month(), first.day())
        .and_then(|d| d.and_hms_opt(hh.clamp(0, 23) as u32, mm.clamp(0, 59) as u32, 0))
        .unwrap_or(first)
}

/// Whether a OneTime entry's picked start has already passed — i.e.
/// [`onetime_start`] would roll forward to a fresh "now+1min" boundary
/// instead of reproducing a stable spec. [`ScheduledMacros::apply_all`]
/// skips these entries: re-applying would rewrite the plist/schtasks
/// task with a NEW future date and fire the "once" macro again ~1
/// minute after every app start, forever (w10-registry-equiv). The
/// reference behaviour never re-registers at startup — a fired
/// Once-task stays fired.
fn onetime_pick_passed(m: &ScheduledMacro) -> bool {
    let (hh, mm) = parse_time(&m.time);
    onetime_candidate(m, hh, mm) <= Local::now().naive_local()
}

/// Effective OneTime fire datetime (date + wall-clock `hh:mm`).
///
/// The specified behaviour sets `trigger.StartBoundary = dateTimePicker1.Value` on
/// a `TimeTrigger`; Task Scheduler treats a StartBoundary in the past
/// as "run as soon as possible after a scheduled start is missed", so
/// the dialog's now()-defaulted picker still fires once even when the
/// user clicks OK within the same minute. Neither backend reproduces
/// that natively: launchd `StartCalendarInterval` with a past
/// Year/Month/Day NEVER fires, and schtasks `/sc once` rejects a past
/// `/sd`+`/st` pair. A missed start therefore rolls forward to the next
/// whole minute — the closest faithful "run once soon" (always
/// strictly in the future: `now + 1min` truncated to the minute still
/// lands ahead of `now`).
fn onetime_start(m: &ScheduledMacro, hh: i32, mm: i32) -> NaiveDateTime {
    let dt = onetime_candidate(m, hh, mm);
    let now = Local::now().naive_local();
    if dt > now {
        return resolve_wall_time(dt);
    }
    let rolled = now + Duration::minutes(1);
    resolve_wall_time(
        rolled
            .date()
            .and_hms_opt(rolled.hour() as u32, rolled.minute() as u32, 0)
            .unwrap_or(rolled),
    )
}

/// A picked wall time can fall in a DST spring-forward gap (02:30 on
/// the day clocks jump 02:00 -> 03:00): that local minute never
/// occurs, so every backend would be handed a boundary that cannot
/// fire — worst on cron, whose fields would name the gap minute
/// itself (cron's run-skipped-jobs-immediately behaviour invokes
/// the command at 03:00, and the at-or-after guard would accept
/// it, but launchd/schtasks get no such late invocation for a
/// boundary that never exists). The
/// roll-forward above can land in a gap too (registered at 01:59:30,
/// `now + 1min` truncates to the nonexistent 02:00). Shift such a
/// boundary forward to the first minute that exists — the gap end,
/// which is when cron/launchd/Task Scheduler run a job whose start
/// was skipped by the jump. An ambiguous fall-back minute exists
/// (twice) and is left alone: the cron block self-deletes after the
/// first firing, and the other backends apply their own
/// repeated-hour rule. Recurring frequencies keep their wall-clock
/// spec untouched for the same reason — only the OneTime boundary,
/// which this code computes as a concrete datetime, is resolved.
fn resolve_wall_time(dt: NaiveDateTime) -> NaiveDateTime {
    if matches!(Local.from_local_datetime(&dt), LocalResult::None) {
        shift_forward_out_of_gap(dt, |t| {
            !matches!(Local.from_local_datetime(&t), LocalResult::None)
        })
    } else {
        dt
    }
}

/// First minute at or after `dt` for which `is_valid` holds, stepping
/// one minute at a time. Gaps are usually 30-60 minutes but a zone
/// can skip a whole day (a dateline move), so the search covers
/// three days before giving up and returning `dt` unchanged — a
/// boundary that far out is a broken tz database, not a DST gap,
/// and looping forever would hang registration.
fn shift_forward_out_of_gap(
    dt: NaiveDateTime,
    mut is_valid: impl FnMut(NaiveDateTime) -> bool,
) -> NaiveDateTime {
    let mut t = dt;
    for _ in 0..(3 * 24 * 60) {
        if is_valid(t) {
            return t;
        }
        t += Duration::minutes(1);
    }
    dt
}

/// schtasks `/sd`+`/st` pair. OneTime uses [`onetime_start`] (the whole
/// picked datetime is the boundary, so a past one rolls forward). For
/// the recurring frequencies the wall-clock time stays `hh:mm` from
/// `Time`; only the `/sd` date is clamped to today when `FirstRun` is
/// already past — the recurrence itself is unaffected, and a past
/// start date can't make the task never-fire.
/// The effective OneTime boundary may be supplied by the caller
/// (see [`cron_upsert_script_at`]); `None` computes it here.
fn schtasks_start_at(
    m: &ScheduledMacro,
    hh: i32,
    mm: i32,
    onetime: Option<NaiveDateTime>,
) -> (String, String) {
    if m.frequency == Frequency::OneTime {
        let s = onetime.unwrap_or_else(|| onetime_start(m, hh, mm));
        return (
            format!("{:04}/{:02}/{:02}", s.year(), s.month(), s.day()),
            format!("{:02}:{:02}", s.hour(), s.minute()),
        );
    }
    let first = first_run_date(m);
    let today = Local::now().naive_local().date();
    let date = if first.date() < today {
        today
    } else {
        first.date()
    };
    (
        format!("{:04}/{:02}/{:02}", date.year(), date.month(), date.day()),
        // Clamp like `cron_schedule_exprs`: `schtasks_create_argv`
        // is `pub`, and an out-of-range `/st 25:99` makes schtasks
        // reject the create (Failed, retried forever).
        format!("{:02}:{:02}", hh.clamp(0, 23), mm.clamp(0, 59)),
    )
}

/// `DayName(d)` — 0 (and anything unexpected) -> Sunday.
pub fn day_name(d: i32) -> &'static str {
    match d {
        1 => "Monday",
        2 => "Tuesday",
        3 => "Wednesday",
        4 => "Thursday",
        5 => "Friday",
        6 => "Saturday",
        _ => "Sunday",
    }
}

/// `Describe(m)` — one-line summary for UI/logging.
pub fn describe(m: &ScheduledMacro) -> String {
    let when = match m.frequency {
        // Out-of-range crafted `DayOfWeek` fires every day on
        // every backend (the all-days fallback) — the summary
        // must not claim Sunday (`day_name`'s fallback).
        Frequency::Weekly if (0..=6).contains(&m.day_of_week) => {
            format!("Weekly on {} at {}", day_name(m.day_of_week), m.time)
        }
        Frequency::Weekly => format!("Weekly on every day at {}", m.time),
        // Backends clamp the monthly day into 1..=31.
        Frequency::Monthly => format!(
            "Monthly on day {} at {}",
            m.day_of_month.clamp(1, 31),
            m.time
        ),
        Frequency::OneTime => format!("Once at {}", m.time),
        Frequency::Hourly => format!("Every {}h {}m", m.interval_hours, m.interval_minutes),
        Frequency::Daily => format!("Daily at {}", m.time),
    };
    let file_name = platform_file_name(m.file.as_str());
    // `m.time`/`m.file` come from the store: one bounded escaped
    // line for the UI/log summary, ordinary entries unchanged.
    crate::bounded_display_line(&format!("{when}  →  {file_name}"))
}

// ---------------- launchd plist ----------------

/// `ScheduleKeys(m, hh, mm)` — the `<key>StartCalendarInterval</key>`
/// dict or `<key>StartInterval</key>` integer, verbatim whitespace.
/// The effective OneTime boundary may be supplied by the caller
/// (see [`cron_upsert_script_at`]); `None` computes it here.
fn schedule_keys_at(
    m: &ScheduledMacro,
    hh: i32,
    mm: i32,
    onetime: Option<NaiveDateTime>,
) -> String {
    // `hh`/`mm` come from `parse_time` (already clamped), but
    // `launchd_plist` is `pub` — clamp defensively like
    // `cron_schedule_exprs` does, so a direct caller cannot emit
    // an Hour/Minute launchd rejects.
    let (hh, mm) = (hh.clamp(0, 23), mm.clamp(0, 59));
    // `Cal(params string[] kv)` — alternating key/value pairs.
    let cal = |pairs: &[(&str, String)]| {
        let mut s = String::from("          <key>StartCalendarInterval</key><dict>\n");
        for (k, v) in pairs {
            s.push_str(&format!(
                "            <key>{k}</key><integer>{v}</integer>\n"
            ));
        }
        s.push_str("          </dict>");
        s
    };
    match m.frequency {
        Frequency::Weekly => {
            // Reference `ScheduleForm.ConvertDayOfWeek`: a `DayOfWeek`
            // outside the seven known values maps to
            // `DaysOfTheWeek.AllDays` (127) — EVERY day of the week.
            // Crafted `scheduled.json` only (the UI picker can't
            // produce it). launchd expresses "every day" by OMITTING
            // the `Weekday` key — `StartCalendarInterval` with only
            // Hour/Minute fires daily, matching AllDays.
            if (0..=6).contains(&m.day_of_week) {
                cal(&[
                    ("Weekday", m.day_of_week.to_string()),
                    ("Hour", hh.to_string()),
                    ("Minute", mm.to_string()),
                ])
            } else {
                cal(&[("Hour", hh.to_string()), ("Minute", mm.to_string())])
            }
        }
        Frequency::Monthly => cal(&[
            ("Day", m.day_of_month.clamp(1, 31).to_string()),
            ("Hour", hh.to_string()),
            ("Minute", mm.to_string()),
        ]),
        // A past StartBoundary rolls forward via `onetime_start` — see
        // its doc for the specified behaviour TimeTrigger "run ASAP once" semantics.
        Frequency::OneTime => {
            let start = onetime.unwrap_or_else(|| onetime_start(m, hh, mm));
            cal(&[
                ("Year", start.year().to_string()),
                ("Month", start.month().to_string()),
                ("Day", start.day().to_string()),
                ("Hour", start.hour().to_string()),
                ("Minute", start.minute().to_string()),
            ])
        }
        Frequency::Hourly => {
            // Total interval minutes, operands clamped at 0, i64
            // math so a crafted huge value cannot wrap small.
            let total =
                i64::from(m.interval_hours.max(0)) * 60 + i64::from(m.interval_minutes.max(0));
            if (1..=1439).contains(&total) && 1440 % total == 0 {
                // The interval divides the day, so the firing set
                // anchored at the picked hh:mm repeats daily
                // exactly — express it as a StartCalendarInterval
                // array (launchd fires when ANY dict matches), the
                // same anchored set the cron backend emits. A bare
                // StartInterval would anchor the phase at plist
                // load time instead of the picked start.
                let (hh, mm) = (i64::from(hh.clamp(0, 23)), i64::from(mm.clamp(0, 59)));
                let dicts: Vec<String> = if total == 1 {
                    // Empty dict matches every minute.
                    vec!["<dict></dict>".to_string()]
                } else if total < 60 && 60 % total == 0 {
                    let first = mm % total;
                    (0..60 / total)
                        .map(|k| {
                            format!(
                                "<dict>\n            <key>Minute</key><integer>{}</integer>\n          </dict>",
                                first + k * total
                            )
                        })
                        .collect()
                } else if total % 60 == 0 {
                    let step = total / 60;
                    let first = hh % step;
                    (0..24 / step)
                        .map(|k| {
                            format!(
                                "<dict>\n            <key>Hour</key><integer>{}</integer>\n            <key>Minute</key><integer>{mm}</integer>\n          </dict>",
                                first + k * step
                            )
                        })
                        .collect()
                } else {
                    let start = hh * 60 + mm;
                    (0..1440 / total)
                        .map(|k| {
                            let t = (start + k * total) % 1440;
                            format!(
                                "<dict>\n            <key>Hour</key><integer>{}</integer>\n            <key>Minute</key><integer>{}</integer>\n          </dict>",
                                t / 60,
                                t % 60
                            )
                        })
                        .collect()
                };
                format!(
                    "          <key>StartCalendarInterval</key><array>\n          {}\n          </array>",
                    dicts.join("\n          ")
                )
            } else {
                format!(
                    "          <key>StartInterval</key><integer>{}</integer>",
                    // Interval does not divide the day (or is the
                    // degenerate 0/huge crafted case): StartInterval
                    // keeps the cadence exact; phase is load-anchored.
                    // Clamp each operand at 0 and do the math in i64
                    // so a crafted value cannot wrap into a small
                    // StartInterval (596524h wrapped to the 60s floor
                    // — firing every minute instead of effectively
                    // never). The upper clamp keeps the plist integer
                    // in the i32 range the other backends assume.
                    (i64::from(m.interval_hours.max(0)) * 3600
                        + i64::from(m.interval_minutes.max(0)) * 60)
                        .clamp(60, i64::from(i32::MAX))
                )
            }
        }
        Frequency::Daily => cal(&[("Hour", hh.to_string()), ("Minute", mm.to_string())]),
    }
}

/// Minimal XML escaping for plist `<string>` element text (`&`, `<`,
/// `>` — the only chars that can break element content; `"`/`'` are
/// literal in element text). The reference implementation interpolated values raw,
/// so a path containing `&` produced a plist `plutil`/launchd rejects;
/// the the desktop UI specified has no plist, so escaping is a strict fix.
/// Whether `s` can appear as XML 1.0 element text: tab/LF/CR and
/// everything from U+0020 up except the noncharacters U+FFFE/U+FFFF
/// (surrogates cannot occur in a Rust `str`).
fn xml_text_is_valid(s: &str) -> bool {
    s.chars().all(|c| {
        matches!(c, '\t' | '\n' | '\r') || (c >= '\u{20}' && !matches!(c, '\u{fffe}' | '\u{ffff}'))
    })
}

fn xml_escape(s: &str) -> String {
    // `&` must be replaced FIRST so the entities we introduce are not
    // re-escaped.
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// `WriteLaunchd` plist body. `ProgramArguments` =
/// `[exe, file, "/a", "/c"]` — the cross-platform design `DotnetHost`+`AppDll` pair
/// collapses to our single binary. No `RunAtLoad`/`KeepAlive` keys (the
/// C# omits them; absent means false). `<string>` element text is
/// [`xml_escape`]d — see the module docs.
pub fn launchd_plist(m: &ScheduledMacro, exe: &str, hh: i32, mm: i32) -> String {
    launchd_plist_at(m, exe, hh, mm, None)
}

/// [`launchd_plist`] with the effective OneTime boundary supplied
/// by the caller (see [`cron_upsert_script_at`]).
fn launchd_plist_at(
    m: &ScheduledMacro,
    exe: &str,
    hh: i32,
    mm: i32,
    onetime: Option<NaiveDateTime>,
) -> String {
    // One effective OneTime boundary shared by the guard below and
    // the calendar keys (see [`cron_upsert_script_at`] for why two
    // computations could straddle a minute boundary).
    let onetime = if m.frequency == Frequency::OneTime {
        Some(onetime.unwrap_or_else(|| onetime_start(m, hh, mm)))
    } else {
        onetime
    };
    // Recurring launchd specs have no start-date field (see
    // [`recurring_start_boundary`]): gate through `/bin/sh` so a
    // future-picked start is honoured instead of firing at the
    // next matching slot. `$0`/`$@` are the real exe/file/`/a`/`/c`
    // argv, `exec`ed unchanged once the boundary passes; before it
    // the shell exits 0 having done nothing.
    //
    // OneTime needs the mirror-image gate: its calendar keys carry
    // the full date, so it cannot fire early, but launchd runs a
    // calendar job missed while the machine was asleep/off once on
    // wake/login however late that is — a pick slept through for a
    // week would still play the macro on wake, where the cron
    // guard deletes a block missed by more than
    // [`ONETIME_RUN_WINDOW_DAYS`] without running and the startup
    // heal cannot intervene (the wake fire itself is what launches
    // the app). Bound the late fire to the same window; past it
    // the shell exits 0 and the heal removes the plist at the next
    // app start.
    let guard = match recurring_start_boundary(m, hh, mm) {
        Some(boundary) => format!(
            "   <string>/bin/sh</string>\n\
             \x20   <string>-c</string>\n\
             \x20   <string>{}</string>\n",
            xml_escape(&format!(
                "[ \"$(date +%Y%m%d%H%M)\" -ge {} ] && exec \"$0\" \"$@\"",
                start_stamp(boundary)
            ))
        ),
        None => match onetime {
            Some(start) => format!(
                "   <string>/bin/sh</string>\n\
                 \x20   <string>-c</string>\n\
                 \x20   <string>{}</string>\n",
                xml_escape(&format!(
                    "[ \"$(date +%Y%m%d%H%M)\" -le {} ] && exec \"$0\" \"$@\"",
                    start_stamp(start + Duration::days(ONETIME_RUN_WINDOW_DAYS))
                ))
            ),
            None => String::new(),
        },
    };
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
         <plist version=\"1.0\"><dict>\n\
         \x20 <key>Label</key><string>{label}</string>\n\
         \x20 <key>ProgramArguments</key><array>\n\
         {guard}\
         \x20   <string>{exe}</string>\n\
         \x20   <string>{file}</string>\n\
         \x20   <string>/a</string>\n\
         \x20   <string>/c</string>\n\
         \x20 </array>\n\
         \x20 {keys}\n\
         </dict></plist>",
        label = xml_escape(&task_name(m)),
        exe = xml_escape(exe),
        file = xml_escape(&m.file),
        keys = schedule_keys_at(m, hh, mm, onetime),
    )
}

// ---------------- schtasks args ----------------

/// `WriteSchtasks` argument tokens (everything after `schtasks`),
/// argv form for [`CommandRunner::run_argv`]. Same schedule dialect as
/// [`schtasks_create_args`] — lowercase `/sc`, `/d SUN|MON|...`,
/// `/sd yyyy/MM/dd`, `/f`, plus `/rl HIGHEST` + `/it` for the specified
/// `RunLevel.Highest` + `LogonType.InteractiveToken`. `hh`/`mm` come
/// from [`parse_time`].
pub fn schtasks_create_argv(m: &ScheduledMacro, exe: &str, hh: i32, mm: i32) -> Vec<String> {
    schtasks_create_argv_at(m, exe, hh, mm, None)
}

/// [`schtasks_create_argv`] with the effective OneTime boundary
/// supplied by the caller (see [`cron_upsert_script_at`]).
fn schtasks_create_argv_at(
    m: &ScheduledMacro,
    exe: &str,
    hh: i32,
    mm: i32,
    onetime: Option<NaiveDateTime>,
) -> Vec<String> {
    // The `/tr` VALUE keeps the inner quotes verbatim — `tr` is
    // `"exe" "file" /a /c` and schtasks re-parses it as the action line.
    let tr = format!("\"{exe}\" \"{}\" /a /c", m.file);
    // `/sd`+`/st`: OneTime rolls a missed StartBoundary forward like the
    // specified TimeTrigger's run-ASAP-once; recurring frequencies keep
    // `hh:mm` and only clamp a past `/sd` date to today.
    let (sd, st) = schtasks_start_at(m, hh, mm, onetime);
    // Hand-edited scheduled.json can carry out-of-range intervals —
    // clamp at 0 so `/mo` and the hourly-vs-minute arm choice stay sane
    // (same clamp as the launchd StartInterval in `schedule_keys`);
    // the `/mo` emissions below additionally clamp to the schtasks
    // domains (hourly 1..=23, minute 1..=1439). The reference implementation
    // passes raw values through, but wave-41 established the
    // crafted-input-clamp policy for this file's OS-task outputs, so
    // the upper bounds clamp the same way. The operands stay unclamped
    // here so the minute-arm total still sees the real hours value.
    let interval_hours = m.interval_hours.max(0);
    let interval_minutes = m.interval_minutes.max(0);
    let mut args = vec![
        "/create".to_string(),
        "/tn".to_string(),
        task_name(m),
        "/tr".to_string(),
        tr,
    ];
    match m.frequency {
        Frequency::Weekly => args.extend([
            "/sc".into(),
            "weekly".into(),
            "/d".into(),
            // Reference `ConvertDayOfWeek(_) => DaysOfTheWeek.AllDays`:
            // an out-of-range crafted `DayOfWeek` means EVERY day —
            // schtasks spells that as the full day list (a single
            // `/d SUN` fallback would silently narrow it to Sundays).
            if (0..=6).contains(&m.day_of_week) {
                day_name(m.day_of_week)[..3].to_uppercase()
            } else {
                "SUN,MON,TUE,WED,THU,FRI,SAT".to_string()
            },
            "/st".into(),
            st,
            "/sd".into(),
            sd,
        ]),
        Frequency::Monthly => args.extend([
            "/sc".into(),
            "monthly".into(),
            "/d".into(),
            m.day_of_month.clamp(1, 31).to_string(),
            // MS docs: `/m` omitted defaults to `*` (every month), so
            // the bare `/d` this implementation used to emit was already
            // all-months — but emit `/m *` explicitly so the
            // all-months semantics of the specified
            // `MonthlyTrigger{DaysOfMonth={picker.Day}}`
            // is visible in the argv and no
            // longer depends on the schtasks default (Windows smoke checklist
            // §2). `*` is the documented wildcard for "all months".
            "/m".into(),
            "*".into(),
            "/st".into(),
            st,
            "/sd".into(),
            sd,
        ]),
        Frequency::OneTime => args.extend([
            "/sc".into(),
            "once".into(),
            "/st".into(),
            st,
            "/sd".into(),
            sd,
        ]),
        // cross-platform design emits ONLY `/sc` + `/mo` for Hourly, but schtasks accepts
        // `/st` and `/sd` on MINUTE/HOURLY schedules (MS docs: "/st ...
        // valid with MINUTE, HOURLY, DAILY, WEEKLY, MONTHLY, and ONCE",
        // "/sd ... valid and optional for all schedule types"). The
        // reference behaviour sets `trigger.StartBoundary =
        // dateTimePicker1.Value` unconditionally — including the Hourly
        // TimeTrigger — so `/st`/`/sd` here restore that first-run
        // boundary (cross-platform design approximation corrected toward the specified behaviour;
        // see docs/internal design notes E4/I22(e)).
        Frequency::Hourly if interval_hours > 0 && interval_minutes == 0 => args.extend([
            "/sc".into(),
            "hourly".into(),
            "/mo".into(),
            // schtasks `/mo` for /sc hourly is 1..=23.
            interval_hours.min(23).to_string(),
            "/st".into(),
            st,
            "/sd".into(),
            sd,
        ]),
        Frequency::Hourly => args.extend([
            "/sc".into(),
            "minute".into(),
            "/mo".into(),
            // Same release-wrap semantics as the launchd StartInterval
            // above (unchecked C# int math; internal notes AC26) — on the
            // already-clamped non-negative operands — then clamped into
            // the schtasks `/mo` minute domain 1..=1439. i64 math keeps
            // a huge crafted hours value from wrapping negative before
            // the clamp.
            (i64::from(interval_hours) * 60 + i64::from(interval_minutes))
                .clamp(1, 1439)
                .to_string(),
            "/st".into(),
            st,
            "/sd".into(),
            sd,
        ]),
        Frequency::Daily => args.extend([
            "/sc".into(),
            "daily".into(),
            "/st".into(),
            st,
            "/sd".into(),
            sd,
        ]),
    }
    // The specified behaviour the desktop UI `ScheduleForm` also sets
    // `RegistrationInfo.Description = "Launch macro - <file>"` —
    // schtasks `/create` has NO description option (`/d` is the day(s)
    // parameter, already used by Weekly/Monthly), so the description
    // is stamped afterwards by [`write_schtasks`] via a best-effort
    // `powershell Set-ScheduledTask` call
    // ([`powershell_set_description_args`], internal design notes I22(e)).
    // `/it` = InteractiveToken (run only while the user is logged on),
    // the schtasks spelling of the specified
    // `taskDefinition.Principal.LogonType = TaskLogonType.InteractiveToken`.
    // `/f` force-overwrites an existing task of the same name — a
    // duplicate schedule for the same file silently replaces it; the
    // flag is inherited from the reference implementation's `WriteSchtasks`.
    args.extend([
        "/f".to_string(),
        "/rl".to_string(),
        "HIGHEST".to_string(),
        "/it".to_string(),
    ]);
    args
}

/// `WriteSchtasks` argument string (everything after `schtasks`) —
/// the quoted-command-line rendering of [`schtasks_create_argv`], kept
/// for tests and any shell-based caller. `/tn`/`/tr` values are wrapped
/// in quotes verbatim exactly like the specified interpolated string (inner
/// quotes are NOT escaped — `/tr ""exe" "file" /a /c"`). `/rl HIGHEST`
/// + `/it` match the specified behaviour `RunLevel.Highest` + `InteractiveToken`.
pub fn schtasks_create_args(m: &ScheduledMacro, exe: &str, hh: i32, mm: i32) -> String {
    let argv = schtasks_create_argv(m, exe, hh, mm);
    let mut out = String::new();
    let mut i = 0;
    while i < argv.len() {
        if i > 0 {
            out.push(' ');
        }
        let a = &argv[i];
        if (a == "/tn" || a == "/tr") && i + 1 < argv.len() {
            out.push_str(a);
            out.push_str(" \"");
            out.push_str(&argv[i + 1]);
            out.push('"');
            i += 2;
            continue;
        }
        if a.contains(char::is_whitespace) {
            out.push('"');
            out.push_str(a);
            out.push('"');
        } else {
            out.push_str(a);
        }
        i += 1;
    }
    out
}

/// Delete args — `Remove` Windows branch.
pub fn schtasks_delete_args(m: &ScheduledMacro) -> String {
    format!("/delete /tn \"{}\" /f", task_name(m))
}

/// `RegistrationInfo.Description` value — `ScheduleForm` sets
/// `"Launch macro - <file>"` on the `TaskService` registration
/// (internal design notes I22(e), DEFECT-INDEX M2).
pub fn schtasks_description(m: &ScheduledMacro) -> String {
    format!("Launch macro - {}", m.file)
}

/// PowerShell single-quoted literal: `'` is escaped by doubling
/// (`''`), which PowerShell treats as one literal quote inside a
/// `'...'` string. Task names and file paths can both contain quotes
/// (a `.mcr` basename with an apostrophe, a path under `O'Brien/`).
fn ps_single_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

/// `powershell` argv that stamps the specified description onto an
/// already-registered task — `schtasks /create` has NO description
/// option (`/d` is the day(s) parameter), so the description is
/// applied afterwards with the TaskScheduler cmdlet instead of an
/// `/xml` import (which would have to reproduce the whole trigger +
/// principal + repetition definition). Direct-spawn argv form (no
/// shell): the `-Command` string reaches PowerShell verbatim.
/// `-NoProfile -NonInteractive` keeps it from hanging on profile
/// prompts; `-Command` strings are not subject to the execution
/// policy. Best-effort only — a missing/blocked PowerShell leaves
/// the task registered without a description, exactly the old
/// behaviour.
pub fn powershell_set_description_args(m: &ScheduledMacro) -> Vec<String> {
    vec![
        "-NoProfile".to_string(),
        "-NonInteractive".to_string(),
        "-Command".to_string(),
        format!(
            "Set-ScheduledTask -TaskName {} -Description {}",
            ps_single_quote(&task_name(m)),
            ps_single_quote(&schtasks_description(m)),
        ),
    ]
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::rc::Rc;

    /// Injected command runner — records `(program, args)` instead of
    /// spawning, so schtasks/launchctl never run in tests.
    #[derive(Clone, Default)]
    struct Rec(Rc<RefCell<Vec<(String, String)>>>);

    impl Rec {
        fn calls(&self) -> Vec<(String, String)> {
            self.0.borrow().clone()
        }
    }

    impl CommandRunner for Rec {
        fn run(&self, program: &str, args: &str) {
            self.0
                .borrow_mut()
                .push((program.to_string(), args.to_string()));
        }

        /// Record argv calls the way tests assert on them: a
        /// `sh -c <script>` call records the bare script (the
        /// crontab install/remove assertions compare against
        /// `cron_*_script` verbatim); anything else keeps the
        /// trait default's naive quoting (`/create /tn "name"`).
        fn run_argv(&self, program: &str, args: &[String]) {
            if args.len() == 2 && args[0] == "-c" {
                self.run(program, &args[1]);
                return;
            }
            let quoted = args
                .iter()
                .map(|a| {
                    if a.contains(char::is_whitespace) || a.contains('"') {
                        format!("\"{}\"", a.replace('"', "\\\""))
                    } else {
                        a.clone()
                    }
                })
                .collect::<Vec<_>>()
                .join(" ");
            self.run(program, &quoted);
        }

        /// `Rec` simulates a successful spawn: report `Some(true)` so
        /// status-gated backends (schtasks/crontab) take the `Applied`
        /// path. Status-less/failed runners are `StatusRec`.
        fn try_run_argv(&self, program: &str, args: &[String]) -> Option<bool> {
            self.run_argv(program, args);
            Some(true)
        }
    }

    /// Runner that records calls like [`Rec`] AND reports a scripted
    /// exit status from [`CommandRunner::try_run_argv`] — the b2q
    /// schtasks / APP-3 crontab failure-channel tests.
    #[cfg(any(windows, target_os = "linux"))]
    #[derive(Clone, Default)]
    struct StatusRec {
        rec: Rec,
        /// `None` = status unknown (default `try_run_argv` behaviour);
        /// `Some(false)` = nonzero exit / spawn failure.
        status: Option<bool>,
    }

    #[cfg(any(windows, target_os = "linux"))]
    impl StatusRec {
        fn calls(&self) -> Vec<(String, String)> {
            self.rec.calls()
        }
    }

    #[cfg(any(windows, target_os = "linux"))]
    impl CommandRunner for StatusRec {
        fn run(&self, program: &str, args: &str) {
            self.rec.run(program, args);
        }

        fn run_argv(&self, program: &str, args: &[String]) {
            self.rec.run_argv(program, args);
        }

        fn try_run_argv(&self, program: &str, args: &[String]) -> Option<bool> {
            // Record the call exactly like `Rec`, then report the status.
            self.run_argv(program, args);
            self.status
        }
    }

    /// Runner that succeeds except for one exact `sh -c` script,
    /// which reports failure — a backend that installs the new
    /// registration but refuses the displaced entry's removal.
    #[cfg(target_os = "linux")]
    #[derive(Clone)]
    struct FailScriptRec {
        rec: Rec,
        fail_script: String,
    }

    #[cfg(target_os = "linux")]
    impl CommandRunner for FailScriptRec {
        fn run(&self, program: &str, args: &str) {
            self.rec.run(program, args);
        }

        fn run_argv(&self, program: &str, args: &[String]) {
            self.rec.run_argv(program, args);
        }

        fn try_run_argv(&self, program: &str, args: &[String]) -> Option<bool> {
            self.run_argv(program, args);
            Some(!(args.len() == 2 && args[1] == self.fail_script))
        }
    }

    fn test_env<R: CommandRunner + 'static>(rec: R, launchd_dir: PathBuf) -> SchedulerEnv {
        SchedulerEnv {
            exe: "/usr/local/bin/openrecorder".into(),
            launchd_dir,
            runner: Box::new(rec),
        }
    }

    fn tmpdir(tag: &str) -> PathBuf {
        std::env::temp_dir().join(format!("or_sched_{tag}_{}", std::process::id()))
    }

    fn entry(frequency: Frequency) -> ScheduledMacro {
        ScheduledMacro {
            file: "/tmp/macros/test.mcr".into(),
            time: "14:30".into(),
            frequency,
            day_of_week: 3, // Wednesday (0=Sunday)
            day_of_month: 15,
            interval_hours: 2,
            interval_minutes: 30,
            // Far-future FirstRun: a past boundary now rolls forward
            // (specified TimeTrigger run-ASAP-once semantics), so the
            // deterministic fixture date must stay in the future.
            first_run: "2099-06-10T09:15:00".into(),
            extra: serde_json::Map::new(),
        }
    }

    fn file_entry(path: &str, frequency: Frequency) -> ScheduledMacro {
        let mut m = entry(frequency);
        m.file = path.to_string();
        m
    }

    // ---------- store round-trip ----------

    #[test]
    fn bom_store_loads_instead_of_being_wiped_on_next_save() {
        // A scheduled.json saved by a Windows editor with a UTF-8 BOM
        // (or as UTF-16) failed the JSON parse, load() left `all`
        // empty, and the next register+save overwrote the file with
        // only the new entry — every existing schedule lost.
        let dir = tmpdir("bom");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("scheduled.json");
        let mut store = ScheduledMacros::at_path(path.clone());
        store.all.push(entry(Frequency::Weekly));
        store.save().unwrap();
        let mut bom = vec![0xEF, 0xBB, 0xBF];
        bom.extend_from_slice(&fs::read(&path).unwrap());
        fs::write(&path, &bom).unwrap();

        let mut loaded = ScheduledMacros::at_path(path.clone());
        loaded.load();
        assert_eq!(loaded.all.len(), 1);
        assert_eq!(loaded.all[0].file, "/tmp/macros/test.mcr");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn store_round_trip_preserves_csharp_field_names() {
        let dir = tmpdir("rt");
        let path = dir.join("scheduled.json");
        let mut store = ScheduledMacros::at_path(path.clone());
        store.all.push(entry(Frequency::Weekly));
        store.save().unwrap();

        let text = fs::read_to_string(&path).unwrap();
        // PascalCase CLR property names, compact JSON (Avalonia variant).
        for key in [
            "\"File\"",
            "\"Time\"",
            "\"Frequency\"",
            "\"DayOfWeek\"",
            "\"DayOfMonth\"",
            "\"IntervalHours\"",
            "\"IntervalMinutes\"",
            "\"FirstRun\"",
        ] {
            assert!(text.contains(key), "missing {key} in {text}");
        }
        assert!(text.contains("\"Weekly\""));

        let mut loaded = ScheduledMacros::at_path(path);
        loaded.load();
        assert_eq!(loaded.all, vec![entry(Frequency::Weekly)]);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_missing_and_corrupt_are_swallowed() {
        let dir = tmpdir("bad");
        let path = dir.join("scheduled.json");
        let mut store = ScheduledMacros::at_path(path.clone());
        store.load(); // missing file -> no-op
        assert!(store.all.is_empty());

        fs::create_dir_all(&dir).unwrap();
        fs::write(&path, "{not json").unwrap();
        store.load();
        assert!(store.all.is_empty());

        // Saving over the corrupt store preserves its bytes as .bak
        // instead of destroying them silently.
        store.save().unwrap();
        assert_eq!(
            fs::read(dir.join("scheduled.json.bak")).unwrap(),
            b"{not json"
        );

        // STJ accepts any Frequency string (the specified field is a plain
        // string) — an unknown value falls through to Daily, so the
        // entry still loads.
        fs::write(&path, r#"[{"File":"x","Frequency":"Fortnightly"}]"#).unwrap();
        store.load();
        assert_eq!(store.all.len(), 1);
        assert_eq!(store.all[0].frequency, Frequency::Daily);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn salvage_truncated_schedule_keeps_entries() {
        // Torn write missing the final `]`: intact entries load
        // instead of the whole schedule being dropped.
        let dir = tmpdir("salvage");
        let path = dir.join("scheduled.json");
        fs::create_dir_all(&dir).unwrap();
        fs::write(&path, r#"[{"File":"x.mcr","Frequency":"Daily"}"#).unwrap();
        let mut store = ScheduledMacros::at_path(path.clone());
        store.load();
        assert_eq!(store.all.len(), 1);
        assert_eq!(store.all[0].file, "x.mcr");
        // Still corrupt on disk: save preserves the original as .bak.
        store.save().unwrap();
        assert_eq!(
            fs::read(dir.join("scheduled.json.bak")).unwrap(),
            br#"[{"File":"x.mcr","Frequency":"Daily"}"#
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_does_not_clear_existing_entries() {
        // Avalonia `Load` quirk: `All.AddRange` without `Clear`.
        let dir = tmpdir("dup");
        let path = dir.join("scheduled.json");
        let mut store = ScheduledMacros::at_path(path.clone());
        store.all.push(entry(Frequency::Daily));
        store.save().unwrap();

        store.load();
        store.load();
        assert_eq!(store.all.len(), 3);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_one_bad_entry_keeps_valid_entries_and_preserves_bad_on_save() {
        // One wrong-typed entry (hand-edited / version-skewed
        // scheduled.json) must not discard every other schedule, and
        // the next save must not silently delete the bad entry either.
        let dir = tmpdir("badentry");
        let path = dir.join("scheduled.json");
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            &path,
            r#"[{"File":"/tmp/a.mcr","Frequency":"Weekly","DayOfWeek":2},
                {"File":"/tmp/b.mcr","Frequency":"Daily","DayOfWeek":"Mon"},
                {"File":"/tmp/c.mcr","Frequency":"Monthly","DayOfMonth":15}]"#,
        )
        .unwrap();
        let mut store = ScheduledMacros::at_path(path.clone());
        store.load();
        assert_eq!(store.all.len(), 2, "valid entries survive a bad sibling");
        assert_eq!(store.all[0].file, "/tmp/a.mcr");
        assert_eq!(store.all[1].file, "/tmp/c.mcr");

        store.save().unwrap();
        let disk = fs::read_to_string(&path).unwrap();
        assert!(disk.contains("/tmp/a.mcr"), "{disk}");
        assert!(disk.contains("/tmp/c.mcr"), "{disk}");
        assert!(
            disk.contains("/tmp/b.mcr") && disk.contains("\"Mon\""),
            "unparsed entry preserved verbatim on save: {disk}"
        );
        // And a reload of the saved file still yields the two valid ones.
        let mut reloaded = ScheduledMacros::at_path(path);
        reloaded.load();
        assert_eq!(reloaded.all.len(), 2);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn unknown_future_entry_keys_survive_save_merge_and_reregister() {
        // A newer build's entry keys (or a hand-added note) parse
        // fine today, so the entry is not `unparsed` — but the
        // typed re-serialize used to drop them on the next save,
        // leaving only the `.bak`. They must ride along verbatim,
        // like foreign settings keys: across a plain save, a
        // foreign edit merged at save time, and a re-registration
        // of the same macro from a fresh dialog entry.
        let dir = tmpdir("futurekeys");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("scheduled.json");
        fs::write(
            &path,
            r#"[{"File":"/tmp/a.mcr","Time":"09:00","Frequency":"Weekly","DayOfWeek":2,"FutureOption":{"nested":[1,true]},"Note":"keep me"}]"#,
        )
        .unwrap();
        let mut store = ScheduledMacros::at_path(path.clone());
        store.load();
        assert_eq!(store.all.len(), 1);
        store.save().unwrap();
        let disk = fs::read_to_string(&path).unwrap();
        assert!(
            disk.contains(r#""FutureOption":{"nested":[1,true]}"#),
            "{disk}"
        );
        assert!(disk.contains(r#""Note":"keep me""#), "{disk}");

        // Foreign edit after load: another process changes the
        // unknown value; this object's save must merge, not
        // resurrect its stale copy or drop the key.
        fs::write(
            &path,
            r#"[{"File":"/tmp/a.mcr","Time":"09:00","Frequency":"Weekly","DayOfWeek":2,"FutureOption":{"nested":[2]},"Note":"edited"}]"#,
        )
        .unwrap();
        store.save().unwrap();
        let disk = fs::read_to_string(&path).unwrap();
        assert!(disk.contains(r#""FutureOption":{"nested":[2]}"#), "{disk}");
        assert!(disk.contains(r#""Note":"edited""#), "{disk}");

        // Re-registering the same macro replaces the schedule but
        // keeps the unknown keys the fresh entry does not carry.
        let mut fresh = entry(Frequency::Monthly);
        fresh.file = "/tmp/a.mcr".into();
        let env = test_env(Rec::default(), dir.join("LaunchAgents"));
        store.register(&fresh, &env);
        let disk = fs::read_to_string(&path).unwrap();
        assert!(disk.contains(r#""Frequency":"Monthly""#), "{disk}");
        assert!(disk.contains(r#""FutureOption":{"nested":[2]}"#), "{disk}");
        assert!(disk.contains(r#""Note":"edited""#), "{disk}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn case_variant_known_entry_fields_load_and_heal_on_save() {
        // Hand-edited spellings like `file`/`frequency` were
        // silently ignored as unknown keys: the entry loaded with
        // an empty file and Daily frequency, so the schedule the
        // user plainly wrote never ran, and the next save dropped
        // their values. Recognize known fields (and the frequency
        // value) case-insensitively, heal to the canonical
        // spelling on save, and keep the original as `.bak`.
        let dir = tmpdir("casevariant");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("scheduled.json");
        let original = r#"[{"file":"/tmp/a.mcr","time":"07:30","frequency":"weekly","dayofweek":3,"dayofmonth":9,"intervalhours":4,"intervalminutes":5,"firstrun":"2099-01-01T07:30:00"}]"#;
        fs::write(&path, original).unwrap();
        let mut store = ScheduledMacros::at_path(path.clone());
        store.load();
        assert_eq!(store.all.len(), 1);
        assert_eq!(store.all[0].file, "/tmp/a.mcr");
        assert_eq!(store.all[0].time, "07:30");
        assert_eq!(store.all[0].frequency, Frequency::Weekly);
        assert_eq!(store.all[0].day_of_week, 3);
        assert_eq!(store.all[0].day_of_month, 9);
        assert_eq!(store.all[0].interval_hours, 4);
        assert_eq!(store.all[0].interval_minutes, 5);
        assert_eq!(store.all[0].first_run, "2099-01-01T07:30:00");
        store.save().unwrap();
        let disk = fs::read_to_string(&path).unwrap();
        assert!(disk.contains(r#""File":"/tmp/a.mcr""#), "{disk}");
        assert!(disk.contains(r#""Frequency":"Weekly""#), "{disk}");
        assert!(!disk.contains(r#""file":"#), "variant shadow left: {disk}");
        assert_eq!(
            fs::read(dir.join("scheduled.json.bak")).unwrap(),
            original.as_bytes(),
            "lossy spelling preserved as .bak"
        );

        // An exact canonical key in the same entry is
        // authoritative over a variant shadow.
        fs::write(
            &path,
            r#"[{"File":"/tmp/exact.mcr","file":"/tmp/shadow.mcr","Frequency":"Daily","frequency":"Weekly"}]"#,
        )
        .unwrap();
        let mut store = ScheduledMacros::at_path(path.clone());
        store.load();
        assert_eq!(store.all.len(), 1);
        assert_eq!(store.all[0].file, "/tmp/exact.mcr");
        assert_eq!(store.all[0].frequency, Frequency::Daily);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn wrapped_and_single_entry_store_shapes_load_and_save() {
        // A hand edit that wraps the array (`{"entries":[...]}`) or
        // drops the brackets around a lone entry used to load as
        // empty, and the next save `.bak`-overwrote the schedules
        // out of the live store. Both shapes are unambiguous:
        // load the entries; the wrapper (key spelling and
        // sibling keys) is kept verbatim on save, while the
        // lone entry heals to the bare array with the original
        // document kept as `.bak`.
        let dir = tmpdir("wrappedshape");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("scheduled.json");
        let wrapped = r#"{"entries":[{"File":"/tmp/a.mcr","Frequency":"Weekly","DayOfWeek":2},{"File":"/tmp/b.mcr","Frequency":"Daily"}],"Note":"keep me"}"#;
        fs::write(&path, wrapped).unwrap();
        // A clean wrapper save loses nothing, so it must not
        // churn the `.bak` slot either.
        fs::write(dir.join("scheduled.json.bak"), "sentinel").unwrap();
        let mut store = ScheduledMacros::at_path(path.clone());
        store.load();
        assert_eq!(store.all.len(), 2, "wrapped entries load");
        assert_eq!(store.all[0].file, "/tmp/a.mcr");
        assert_eq!(store.all[1].file, "/tmp/b.mcr");
        store.save().unwrap();
        let disk = fs::read_to_string(&path).unwrap();
        let doc: serde_json::Value = serde_json::from_str(&disk).unwrap();
        assert_eq!(doc["entries"].as_array().unwrap().len(), 2, "{disk}");
        assert_eq!(doc["Note"], "keep me", "sibling kept live: {disk}");
        assert_eq!(
            fs::read(dir.join("scheduled.json.bak")).unwrap(),
            b"sentinel",
            "clean wrapper save leaves .bak alone"
        );

        // A lossy entry inside a wrapper (case-variant field
        // spelling healing to canonical) still `.bak`-preserves
        // the original document, siblings and all.
        let lossy_wrapped = r#"{"entries":[{"file":"/tmp/a.mcr"}],"Note":"keep me"}"#;
        fs::write(&path, lossy_wrapped).unwrap();
        let mut store = ScheduledMacros::at_path(path.clone());
        store.load();
        store.save().unwrap();
        let disk = fs::read_to_string(&path).unwrap();
        assert!(disk.contains(r#""File":"/tmp/a.mcr""#), "{disk}");
        assert!(disk.contains(r#""Note":"keep me""#), "{disk}");
        assert_eq!(
            fs::read(dir.join("scheduled.json.bak")).unwrap(),
            lossy_wrapped.as_bytes(),
            "lossy wrapper preserved as .bak"
        );

        let single = r#"{"File":"/tmp/only.mcr","Time":"07:30","Frequency":"Weekly","DayOfWeek":3,"Note":"mine"}"#;
        fs::write(&path, single).unwrap();
        let mut store = ScheduledMacros::at_path(path.clone());
        store.load();
        assert_eq!(store.all.len(), 1, "lone entry object loads");
        assert_eq!(store.all[0].file, "/tmp/only.mcr");
        assert_eq!(store.all[0].time, "07:30");
        store.save().unwrap();
        let disk = fs::read_to_string(&path).unwrap();
        assert!(disk.starts_with('['), "healed to bare array: {disk}");
        assert!(
            disk.contains(r#""Note":"mine""#),
            "unknown key kept: {disk}"
        );
        assert_eq!(
            fs::read(dir.join("scheduled.json.bak")).unwrap(),
            single.as_bytes(),
            "original single-entry document preserved as .bak"
        );

        // Case-variant wrapper key and entry fields rescue the
        // same way; a wrong-typed lone entry is kept verbatim
        // as unparsed instead of vanishing.
        fs::write(&path, r#"{"Entries":[{"file":"/tmp/c.mcr"}]}"#).unwrap();
        let mut store = ScheduledMacros::at_path(path.clone());
        store.load();
        assert_eq!(store.all.len(), 1);
        assert_eq!(store.all[0].file, "/tmp/c.mcr");
        store.save().unwrap();
        let disk = fs::read_to_string(&path).unwrap();
        assert!(disk.contains(r#""Entries":["#), "key spelling kept: {disk}");
        assert!(disk.contains(r#""File":"/tmp/c.mcr""#), "{disk}");

        fs::write(&path, r#"{"File":"/tmp/d.mcr","DayOfWeek":"Mon"}"#).unwrap();
        let mut store = ScheduledMacros::at_path(path.clone());
        store.load();
        assert!(store.all.is_empty());
        assert_eq!(store.unparsed.len(), 1, "wrong-typed lone entry kept");
        store.save().unwrap();
        let disk = fs::read_to_string(&path).unwrap();
        assert!(
            disk.contains("/tmp/d.mcr") && disk.contains(r#""Mon""#),
            "{disk}"
        );

        // A foreign edit into a wrapped document after load
        // merges at save time instead of being snapshot-clobbered.
        fs::write(&path, r#"[{"File":"/tmp/a.mcr","Frequency":"Daily"}]"#).unwrap();
        let mut store = ScheduledMacros::at_path(path.clone());
        store.load();
        fs::write(
            &path,
            r#"{"entries":[{"File":"/tmp/a.mcr","Frequency":"Daily"},{"File":"/tmp/b.mcr","Frequency":"Weekly"}]}"#,
        )
        .unwrap();
        store.save().unwrap();
        let disk = fs::read_to_string(&path).unwrap();
        assert!(
            disk.contains("/tmp/a.mcr") && disk.contains("/tmp/b.mcr"),
            "{disk}"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn wrapped_store_siblings_survive_save_and_foreign_edits() {
        // Wrapper sibling keys (unknown/future top-level content
        // beside the entry array) must stay in the live store
        // across load -> save, not only in the `.bak`: entries
        // changing or being deleted entirely must not take the
        // siblings with them, a bare array must stay bare, and
        // a foreign sibling edit after load must win over the
        // loaded snapshot.
        let dir = tmpdir("wrapsiblings");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("scheduled.json");
        let read_doc = |path: &Path| -> serde_json::Value {
            serde_json::from_str(&fs::read_to_string(path).unwrap()).unwrap()
        };

        // Case-variant wrapper key spelling and every sibling
        // survive, including nested/future values.
        fs::write(
            &path,
            r#"{"Entries":[{"File":"/tmp/a.mcr","Frequency":"Weekly","DayOfWeek":2},{"File":"/tmp/b.mcr","Frequency":"Daily"}],"note":"x","future":123,"Nested":{"Flag":true,"None":null}}"#,
        )
        .unwrap();
        let mut store = ScheduledMacros::at_path(path.clone());
        store.load();
        assert_eq!(store.all.len(), 2);
        store.all.remove(0);
        store.save().unwrap();
        let doc = read_doc(&path);
        assert_eq!(doc["note"], "x", "sibling kept in live store: {doc}");
        assert_eq!(doc["future"], 123, "{doc}");
        assert_eq!(doc["Nested"]["Flag"], true, "{doc}");
        assert!(doc["Nested"]["None"].is_null(), "{doc}");
        assert!(
            doc.get("Entries").is_some_and(|v| v.is_array()),
            "wrapper key spelling kept: {doc}"
        );
        assert_eq!(doc["Entries"].as_array().unwrap().len(), 1, "{doc}");
        assert_eq!(doc["Entries"][0]["File"], "/tmp/b.mcr", "{doc}");

        // Deleting every entry keeps the wrapper and siblings.
        store.all.clear();
        store.save().unwrap();
        let doc = read_doc(&path);
        assert_eq!(doc["Entries"].as_array().unwrap().len(), 0, "{doc}");
        assert_eq!(doc["note"], "x", "{doc}");
        assert_eq!(doc["future"], 123, "{doc}");

        // A foreign sibling edit after load (change one, add
        // one, delete one) is not overwritten by the session's
        // own entry change at save time.
        fs::write(
            &path,
            r#"{"entries":[{"File":"/tmp/a.mcr","Frequency":"Daily"}],"note":"loaded","gone":1}"#,
        )
        .unwrap();
        let mut store = ScheduledMacros::at_path(path.clone());
        store.load();
        fs::write(
            &path,
            r#"{"entries":[{"File":"/tmp/a.mcr","Frequency":"Daily"}],"note":"foreign","added":[1,2]}"#,
        )
        .unwrap();
        store.all.push(file_entry("/tmp/c.mcr", Frequency::Weekly));
        store.save().unwrap();
        let doc = read_doc(&path);
        assert_eq!(doc["note"], "foreign", "foreign edit wins: {doc}");
        assert_eq!(doc["added"], serde_json::json!([1, 2]), "{doc}");
        assert!(doc.get("gone").is_none(), "foreign deletion kept: {doc}");
        assert_eq!(doc["entries"].as_array().unwrap().len(), 2, "{doc}");

        // A bare array stays bare: no wrapper is invented.
        fs::write(&path, r#"[{"File":"/tmp/a.mcr","Frequency":"Daily"}]"#).unwrap();
        let mut store = ScheduledMacros::at_path(path.clone());
        store.load();
        store.save().unwrap();
        assert!(read_doc(&path).is_array(), "bare array stays bare");

        // A foreign wrap of a loaded bare array keeps its
        // siblings; a foreign unwrap of a loaded wrapper is
        // respected instead of resurrecting the loaded siblings.
        fs::write(&path, r#"[{"File":"/tmp/a.mcr","Frequency":"Daily"}]"#).unwrap();
        let mut store = ScheduledMacros::at_path(path.clone());
        store.load();
        fs::write(
            &path,
            r#"{"entries":[{"File":"/tmp/a.mcr","Frequency":"Daily"}],"note":"wrapped later"}"#,
        )
        .unwrap();
        store.save().unwrap();
        assert_eq!(read_doc(&path)["note"], "wrapped later");

        fs::write(
            &path,
            r#"{"entries":[{"File":"/tmp/a.mcr","Frequency":"Daily"}],"note":"loaded"}"#,
        )
        .unwrap();
        let mut store = ScheduledMacros::at_path(path.clone());
        store.load();
        fs::write(&path, r#"[{"File":"/tmp/a.mcr","Frequency":"Daily"}]"#).unwrap();
        store.save().unwrap();
        assert!(read_doc(&path).is_array(), "foreign unwrap respected");

        // A case-variant (or alias) wrapper name holding a
        // non-array beside the one wrapper array is a sibling,
        // not a second schedule list: it is preserved too.
        // Two wrapper arrays stay ambiguous and refused (see
        // the unrecognized-shape test).
        fs::write(
            &path,
            r#"{"entries":[{"File":"/tmp/a.mcr","Frequency":"Daily"}],"Entries":123,"macros":"note"}"#,
        )
        .unwrap();
        let mut store = ScheduledMacros::at_path(path.clone());
        store.load();
        assert_eq!(store.all.len(), 1);
        store.save().unwrap();
        let doc = read_doc(&path);
        assert_eq!(doc["Entries"], 123, "{doc}");
        assert_eq!(doc["macros"], "note", "{doc}");
        assert_eq!(doc["entries"].as_array().unwrap().len(), 1, "{doc}");

        // A corrupt document after load falls back to the
        // loaded wrapper (the corrupt bytes are `.bak`-kept),
        // so the siblings survive that save too.
        fs::write(
            &path,
            r#"{"entries":[{"File":"/tmp/a.mcr","Frequency":"Daily"}],"note":"loaded"}"#,
        )
        .unwrap();
        let mut store = ScheduledMacros::at_path(path.clone());
        store.load();
        fs::write(&path, "{not json").unwrap();
        store.save().unwrap();
        assert_eq!(read_doc(&path)["note"], "loaded");
        assert_eq!(
            fs::read(dir.join("scheduled.json.bak")).unwrap(),
            b"{not json"
        );

        // Saving without a prior load over a wrapper on disk
        // keeps its siblings too.
        fs::write(
            &path,
            r#"{"entries":[{"File":"/tmp/a.mcr","Frequency":"Daily"}],"note":"unloaded"}"#,
        )
        .unwrap();
        let mut store = ScheduledMacros::at_path(path.clone());
        store.all.push(file_entry("/tmp/c.mcr", Frequency::Weekly));
        store.save().unwrap();
        let doc = read_doc(&path);
        assert_eq!(doc["note"], "unloaded", "{doc}");
        assert_eq!(doc["entries"].as_array().unwrap().len(), 2, "{doc}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn unrecognized_store_shape_refuses_save_instead_of_overwriting() {
        // A parseable document that is neither the entry array nor
        // an unambiguous wrapper/single entry carries content this
        // build does not understand. `.bak`+overwrite dropped it
        // from the live store on the next save; refuse the save
        // (surfaced via `RegisterOutcome::save_error`) and leave
        // the file exactly as it was until the user fixes it.
        // Empty shapes (`null`, `{}`, `""`) carry nothing and keep
        // the old `.bak`+overwrite recovery, like a corrupt file.
        let dir = tmpdir("strangeshape");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("scheduled.json");
        for text in [
            r#"{"FutureOption":{"nested":true}}"#,
            r#""just a note""#,
            "42",
            "true",
            r#"{"entries":"not an array"}"#,
            r#"{"entries":[{"File":"/tmp/a.mcr"}],"File":"/tmp/b.mcr"}"#,
            r#"{"entries":[],"macros":[]}"#,
        ] {
            fs::write(&path, text).unwrap();
            let mut store = ScheduledMacros::at_path(path.clone());
            store.load();
            assert!(store.all.is_empty(), "nothing guessed from {text}");
            store.all.push(entry(Frequency::Daily));
            let err = store.save().expect_err("save must refuse");
            assert!(
                err.to_string().contains("not a JSON array"),
                "error names the shape problem for {text}: {err}"
            );
            assert_eq!(
                fs::read_to_string(&path).unwrap(),
                text,
                "file left untouched for {text}"
            );
        }
        // A foreign edit into an unrecognized shape after a
        // clean load is refused too: the guard judges the disk
        // bytes at save time, not the load-time state.
        fs::write(&path, r#"[{"File":"/tmp/a.mcr","Frequency":"Daily"}]"#).unwrap();
        let mut store = ScheduledMacros::at_path(path.clone());
        store.load();
        assert_eq!(store.all.len(), 1);
        fs::write(&path, r#"{"FutureOption":1}"#).unwrap();
        assert!(store.save().is_err(), "foreign strange shape refused");
        assert_eq!(fs::read_to_string(&path).unwrap(), r#"{"FutureOption":1}"#);

        // Fixing the file unblocks the very next save.
        fs::write(&path, "[]").unwrap();
        let mut store = ScheduledMacros::at_path(path.clone());
        store.all.push(entry(Frequency::Daily));
        store.save().unwrap();
        assert!(fs::read_to_string(&path).unwrap().contains("test.mcr"));

        // Corrupt documents the salvage repair can only guess at
        // are not intentional shapes: `.bak` + overwrite, as
        // before, so a torn write never bricks scheduling.
        fs::write(&path, "{not json").unwrap();
        let mut store = ScheduledMacros::at_path(path.clone());
        store.load();
        store.all.push(entry(Frequency::Daily));
        store.save().unwrap();
        assert_eq!(
            fs::read(dir.join("scheduled.json.bak")).unwrap(),
            b"{not json"
        );

        for text in ["null", "{}", r#""""#] {
            fs::write(&path, text).unwrap();
            let mut store = ScheduledMacros::at_path(path.clone());
            store.load();
            store.all.push(entry(Frequency::Daily));
            store
                .save()
                .unwrap_or_else(|e| panic!("empty shape {text} saves: {e}"));
            assert!(fs::read_to_string(&path).unwrap().contains("test.mcr"));
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn register_upserts_by_file_and_saves() {
        let dir = tmpdir("reg");
        let path = dir.join("scheduled.json");
        let mut store = ScheduledMacros::at_path(path.clone());
        let mut other = entry(Frequency::Daily);
        other.file = "/tmp/other.mcr".into();
        store.all.push(other);

        let env = test_env(Rec::default(), dir.join("LaunchAgents"));
        // Missing .mcr -> SkippedMissingFile but still stored (C# Apply
        // returns early yet SchedulerDialog still adds the entry).
        let outcome = store.register(&entry(Frequency::Hourly), &env);
        assert_eq!(outcome.apply, ApplyOutcome::SkippedMissingFile);
        assert_eq!(outcome.save_error, None);
        assert_eq!(store.all.len(), 2);

        // Re-register same file replaces, doesn't duplicate.
        let mut again = entry(Frequency::Monthly);
        again.time = "08:00".into();
        store.register(&again, &env);
        assert_eq!(store.all.len(), 2);
        assert_eq!(store.all[1].frequency, Frequency::Monthly);

        let disk = fs::read_to_string(&path).unwrap();
        assert!(disk.contains("Monthly"));
        let _ = fs::remove_dir_all(&dir);
    }

    // ---------- helpers ----------

    #[test]
    fn task_name_matches_csharp() {
        let mut m = entry(Frequency::Daily);
        m.file = "/a/b/my macro.mcr".into();
        assert_eq!(task_name(&m), "my macro.mcr - Macro");
        m.file = "C:\\x\\y.mcr".into();
        // `Path.GetFileName` is platform-aware: on unix a backslash
        // is a legal filename char, not a separator.
        #[cfg(windows)]
        assert_eq!(task_name(&m), "y.mcr - Macro");
        #[cfg(not(windows))]
        assert_eq!(task_name(&m), "C:\\x\\y.mcr - Macro");
    }

    #[test]
    fn parse_time_clamps_and_defaults() {
        assert_eq!(parse_time("14:30"), (14, 30));
        assert_eq!(parse_time(""), (9, 0));
        assert_eq!(parse_time("garbage"), (9, 0));
        assert_eq!(parse_time("99:99"), (23, 59));
        assert_eq!(parse_time("7"), (7, 0));
    }

    #[test]
    fn day_name_zero_is_sunday() {
        assert_eq!(day_name(0), "Sunday");
        assert_eq!(day_name(1), "Monday");
        assert_eq!(day_name(6), "Saturday");
        assert_eq!(day_name(9), "Sunday");
    }

    #[test]
    fn describe_matches_csharp_format() {
        assert_eq!(
            describe(&entry(Frequency::Weekly)),
            "Weekly on Wednesday at 14:30  →  test.mcr"
        );
        assert_eq!(
            describe(&entry(Frequency::Hourly)),
            "Every 2h 30m  →  test.mcr"
        );
        assert_eq!(
            describe(&entry(Frequency::OneTime)),
            "Once at 14:30  →  test.mcr"
        );
        assert_eq!(
            describe(&entry(Frequency::Monthly)),
            "Monthly on day 15 at 14:30  →  test.mcr"
        );
        assert_eq!(
            describe(&entry(Frequency::Daily)),
            "Daily at 14:30  →  test.mcr"
        );
        // Crafted values describe the cadence the backends
        // actually fire: out-of-range DayOfWeek is every day
        // (not Sunday), monthly day clamps into 1..=31.
        let mut m = entry(Frequency::Weekly);
        m.day_of_week = 9;
        assert_eq!(describe(&m), "Weekly on every day at 14:30  →  test.mcr");
        let mut m = entry(Frequency::Monthly);
        m.day_of_month = 40;
        assert_eq!(describe(&m), "Monthly on day 31 at 14:30  →  test.mcr");
    }

    #[test]
    fn first_run_parses_iso_offsets_as_local_instants() {
        use chrono::TimeZone;
        // .NET `DateTime.TryParse` converts zone-offset forms to local
        // time; verify the *instant* is preserved regardless of the
        // machine's timezone by mapping the result back through Local.
        let instant_utc = |first_run: &str| {
            let mut m = entry(Frequency::OneTime);
            m.first_run = first_run.into();
            let local = first_run_date(&m);
            Local
                .from_local_datetime(&local)
                .single()
                .unwrap()
                .with_timezone(&Utc)
        };
        // cross-platform design `picked.ToString("o")` round-trip form (audit: this
        // previously fell through to now+5min).
        assert_eq!(
            instant_utc("2025-06-10T09:15:00.0000000+07:00").to_rfc3339(),
            "2025-06-10T02:15:00+00:00"
        );
        // `Z`, compact `±HHMM`, bare `±HH`, space-separated body.
        assert_eq!(
            instant_utc("2025-06-10T09:15:00Z").to_rfc3339(),
            "2025-06-10T09:15:00+00:00"
        );
        assert_eq!(
            instant_utc("2025-06-10T09:15:00+0700").to_rfc3339(),
            "2025-06-10T02:15:00+00:00"
        );
        assert_eq!(
            instant_utc("2025-06-10T09:15:00-05").to_rfc3339(),
            "2025-06-10T14:15:00+00:00"
        );
        assert_eq!(
            instant_utc("2025-06-10 09:15:00+07:00").to_rfc3339(),
            "2025-06-10T02:15:00+00:00"
        );
    }

    #[test]
    fn first_run_rejects_bad_offsets() {
        // Out-of-range/garbage zones fall through to the now+5min
        // fallback — assert the parser itself declines them.
        assert!(parse_offset_datetime("2025-06-10T09:15:00+99:99").is_none());
        assert!(parse_offset_datetime("2025-06-10T09:15:00+07:60").is_none());
        assert!(parse_offset_datetime("2025-06-10").is_none());
        assert!(parse_offset_datetime("garbage").is_none());
        // .NET offsets stop at ±14:00 — beyond that TryParse fails
        // (both the RFC3339 path and the suffix parser).
        assert!(parse_offset_datetime("2025-06-10T09:15:00+14:01").is_none());
        assert!(parse_offset_datetime("2025-06-10T09:15:00+1400").is_some());
        let mut m = entry(Frequency::OneTime);
        m.first_run = "2099-06-10T09:15:00+15:00".into();
        assert!(first_run_parsed(&m).is_none());
        m.first_run = "2099-06-10T09:15:00+14:00".into();
        assert!(first_run_parsed(&m).is_some());
        // Naive forms still parse as before (no zone -> no conversion).
        assert_eq!(
            parse_naive_first_run("2025-06-10T09:15:00")
                .unwrap()
                .to_string(),
            "2025-06-10 09:15:00"
        );
        assert!(parse_naive_first_run("2025-06-10").is_some());
        // TryParse trims surrounding whitespace and accepts a
        // fractional space-separated form — neither may degrade to
        // the now+5min fallback.
        assert_eq!(
            parse_naive_first_run(" 2025-06-10T09:15:00 ")
                .unwrap()
                .to_string(),
            "2025-06-10 09:15:00"
        );
        assert_eq!(
            parse_naive_first_run("2025-06-10 09:15:00.5")
                .unwrap()
                .to_string(),
            "2025-06-10 09:15:00.500"
        );
        // Invalid calendar dates stay rejected (2025/2100 not leap).
        assert!(parse_naive_first_run("2025-02-29T09:15:00").is_none());
        assert!(parse_naive_first_run("2100-02-29T09:15:00").is_none());
        assert!(parse_naive_first_run("2024-02-29T09:15:00").is_some());
        assert!(parse_naive_first_run("2025-13-01T09:15:00").is_none());
        assert!(parse_naive_first_run("2025-06-10T25:15:00").is_none());
    }

    /// A `FirstRun` fraction longer than 9 digits is truncated
    /// to nanoseconds on every parse path (naive, space-separated,
    /// `Z`, colon/compact/bare offsets), not rejected like the
    /// spellings the parser declines. That is the correct side of
    /// the rejection policy: the stated instant is represented
    /// within a nanosecond, truncation never rounds into the next
    /// second, and consumers take only the calendar date from
    /// `FirstRun` (the wall clock is `Time`), so no firing minute
    /// or day can move — while rejecting would break entries that
    /// currently apply on the correct day. The neighbouring
    /// spellings that do state a different or nonexistent time
    /// (a fraction of a minute, a comma fraction, a leap second,
    /// Feb 30, an extra component) stay rejected even with a
    /// long fraction attached.
    #[test]
    fn first_run_fraction_beyond_nanoseconds_truncates_without_moving_day() {
        // Each long fraction parses exactly like its 9-digit
        // truncation, with the same prefill date and the same
        // OneTime/recurring boundaries.
        let long_zero = format!("2099-06-10T09:15:00.{}", "0".repeat(5000));
        let long_nine = format!("2099-06-10T09:15:00.{}", "9".repeat(5000));
        for (long, truncated) in [
            (
                "2099-06-10T09:15:00.1234567890",
                "2099-06-10T09:15:00.123456789",
            ),
            (
                "2099-06-10T09:15:00.1234567899",
                "2099-06-10T09:15:00.123456789",
            ),
            ("2099-06-10T09:15:00.0000000001", "2099-06-10T09:15:00"),
            ("2099-06-10T09:15:00.0000000000", "2099-06-10T09:15:00"),
            // No rounding up across the day boundary.
            (
                "2099-06-10T23:59:59.9999999999",
                "2099-06-10T23:59:59.999999999",
            ),
            (
                "2099-06-10 09:15:00.1234567890",
                "2099-06-10 09:15:00.123456789",
            ),
            (
                "2099-06-10T09:15:00.1234567890Z",
                "2099-06-10T09:15:00.123456789Z",
            ),
            (
                "2099-06-10T09:15:00.1234567890+07:00",
                "2099-06-10T09:15:00.123456789+07:00",
            ),
            (
                "2099-06-10T09:15:00.1234567890+0700",
                "2099-06-10T09:15:00.123456789+0700",
            ),
            (
                "2099-06-10T09:15:00.1234567890+07",
                "2099-06-10T09:15:00.123456789+07",
            ),
            (
                "2099-06-10 09:15:00.1234567890+07:00",
                "2099-06-10 09:15:00.123456789+07:00",
            ),
            ("2099-06-10T9:5:3.1234567890", "2099-06-10T9:5:3.123456789"),
            // A sub-nanosecond past midnight at the largest offset
            // keeps the local date of the truncated instant.
            (
                "2099-06-10T00:00:00.0000000001+14:00",
                "2099-06-10T00:00:00+14:00",
            ),
            (long_zero.as_str(), "2099-06-10T09:15:00"),
            (long_nine.as_str(), "2099-06-10T09:15:00.999999999"),
        ] {
            let mut m = entry(Frequency::Daily);
            m.first_run = long.into();
            let mut want = entry(Frequency::Daily);
            want.first_run = truncated.into();
            assert_eq!(first_run_parsed(&m), first_run_parsed(&want), "{long:.60}");
            assert!(first_run_parsed(&m).is_some(), "{long:.60}");
            assert_eq!(invalid_first_run(&m), None, "{long:.60}");
            assert_eq!(
                first_run_local_date(long),
                first_run_local_date(truncated),
                "{long:.60}"
            );
            assert_eq!(
                onetime_candidate(&m, 14, 30),
                onetime_candidate(&want, 14, 30),
                "{long:.60}"
            );
            assert_eq!(
                recurring_start_boundary(&m, 14, 30),
                recurring_start_boundary(&want, 14, 30),
                "{long:.60}"
            );
        }
        // The truncation itself, stated plainly.
        let mut m = entry(Frequency::OneTime);
        m.first_run = "2099-06-10T09:15:00.1234567899".into();
        assert_eq!(
            first_run_parsed(&m).unwrap().to_string(),
            "2099-06-10 09:15:00.123456789"
        );
        m.first_run = "2099-06-10T09:15:00.0000000001".into();
        assert_eq!(
            first_run_parsed(&m).unwrap().to_string(),
            "2099-06-10 09:15:00"
        );
        assert_eq!(
            first_run_local_date("2099-06-10T23:59:59.9999999999"),
            Some((2099, 6, 10))
        );

        // Such an entry still applies, on both a recurring and a
        // OneTime registration.
        let dir = tmpdir("first_run_long_fraction");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let mcr = dir.join("dated.mcr");
        fs::write(&mcr, "DELAY : 1\n").unwrap();
        let rec = Rec::default();
        let env = test_env(rec.clone(), dir.join("LaunchAgents"));
        let store = ScheduledMacros::at_path(dir.join("scheduled.json"));
        for frequency in [Frequency::Daily, Frequency::OneTime] {
            let mut valid = file_entry(&mcr.to_string_lossy(), frequency);
            valid.first_run = "2099-06-10T09:15:00.1234567890".into();
            assert_eq!(store.apply(&valid, &env), ApplyOutcome::Applied);
        }
        let _ = fs::remove_dir_all(&dir);

        // A long fraction does not rescue a spelling that states
        // a different or nonexistent time.
        for first_run in [
            "2099-06-10T09:15.1234567890",
            "2099-06-10T09:15:00,1234567890",
            "2099-06-10T09:15:60.1234567890",
            "2099-02-30T09:15:00.1234567890",
            "2099-06-10T09:15:00.1234567890.456",
        ] {
            let mut m = entry(Frequency::OneTime);
            m.first_run = first_run.into();
            assert_eq!(first_run_parsed(&m), None, "{first_run}");
            assert!(invalid_first_run(&m).is_some(), "{first_run}");
            assert_eq!(first_run_local_date(first_run), None, "{first_run}");
        }
    }

    #[test]
    fn first_run_local_date_matches_backend_parse() {
        // The dialog prefill date must be the date the backends
        // derive from the same string. For zone-offset forms
        // that is the LOCAL date of the instant — which can be
        // the day before/after the date text when the
        // conversion crosses midnight — not the naive slice.
        // Expected values go through chrono's Local conversion
        // so the test holds in any machine timezone.
        for text in [
            "2099-06-10T00:30:00+14:00",
            "2099-06-10T23:30:00-12:00",
            "2099-06-10T09:15:00Z",
            "2099-06-10 09:15:00+0700",
        ] {
            let mut m = entry(Frequency::OneTime);
            m.first_run = text.into();
            let backend = first_run_parsed(&m).unwrap();
            assert_eq!(
                first_run_local_date(text),
                Some((backend.year(), backend.month(), backend.day())),
                "{text}"
            );
        }
        // Naive and date-only forms keep their written date.
        assert_eq!(
            first_run_local_date("2099-06-10T09:15:00"),
            Some((2099, 6, 10))
        );
        assert_eq!(first_run_local_date("2099-06-10"), Some((2099, 6, 10)));
        // Garbage, a garbage time part, a bad offset and an
        // out-of-range year have no picked date — the backend
        // fallback — instead of a date sliced off the front.
        for text in [
            "garbage",
            "2099-06-10T25:15:00",
            "2099-06-10T09:15:00+15:00",
            "10000-06-10T09:15:00",
            "",
        ] {
            assert_eq!(first_run_local_date(text), None, "{text}");
        }
    }

    #[test]
    fn sh_single_quote_produces_valid_sh_quoting() {
        assert_eq!(sh_single_quote("/a/b"), "'/a/b'");
        assert_eq!(sh_single_quote("/a b/c"), "'/a b/c'");
        // `$`, backticks, `"` are literal inside single quotes.
        assert_eq!(sh_single_quote("/a$HOME`id`\"x\""), "'/a$HOME`id`\"x\"'");
        // Embedded `'` becomes `'\''`.
        assert_eq!(sh_single_quote("/it's"), "'/it'\\''s'");
        #[cfg(unix)]
        {
            // Round-trip through a real shell.
            let tricky = "a'b$c`d` e\"f";
            let out = std::process::Command::new("sh")
                .args(["-c", &format!("printf %s {}", sh_single_quote(tricky))])
                .output()
                .unwrap();
            assert_eq!(String::from_utf8(out.stdout).unwrap(), tricky);
        }
    }

    // ---------- launchd plist ----------

    #[test]
    fn plist_daily_has_calendar_interval() {
        let plist = launchd_plist(
            &entry(Frequency::Daily),
            "/usr/local/bin/openrecorder",
            14,
            30,
        );
        assert!(plist.contains("<key>Label</key><string>test.mcr - Macro</string>"));
        assert!(plist.contains("<key>ProgramArguments</key><array>"));
        assert!(plist.contains("<string>/usr/local/bin/openrecorder</string>"));
        assert!(plist.contains("<string>/tmp/macros/test.mcr</string>"));
        assert!(plist.contains("<string>/a</string>"));
        assert!(plist.contains("<string>/c</string>"));
        assert!(plist.contains("<key>StartCalendarInterval</key><dict>"));
        assert!(plist.contains("<key>Hour</key><integer>14</integer>"));
        assert!(plist.contains("<key>Minute</key><integer>30</integer>"));
        assert!(!plist.contains("StartInterval"));
        // No RunAtLoad/KeepAlive keys — absent means false in launchd.
        assert!(!plist.contains("RunAtLoad"));
        assert!(!plist.contains("KeepAlive"));
        assert!(plist.starts_with("<?xml version=\"1.0\" encoding=\"UTF-8\"?>"));
        assert!(plist.contains("<!DOCTYPE plist PUBLIC"));
        assert!(plist.trim_end().ends_with("</dict></plist>"));
    }

    #[test]
    fn plist_weekly_maps_day_of_week() {
        let plist = launchd_plist(&entry(Frequency::Weekly), "exe", 9, 5);
        assert!(plist.contains("<key>Weekday</key><integer>3</integer>"));
        assert!(plist.contains("<key>Hour</key><integer>9</integer>"));
        assert!(plist.contains("<key>Minute</key><integer>5</integer>"));
    }

    #[test]
    fn plist_monthly_maps_day_of_month() {
        let plist = launchd_plist(&entry(Frequency::Monthly), "exe", 9, 5);
        assert!(plist.contains("<key>Day</key><integer>15</integer>"));
        assert!(!plist.contains("Weekday"));
    }

    #[test]
    fn plist_onetime_includes_full_date() {
        let plist = launchd_plist(&entry(Frequency::OneTime), "exe", 9, 5);
        // FirstRun "2099-06-10T09:15:00" -> Year/Month/Day keys.
        assert!(plist.contains("<key>Year</key><integer>2099</integer>"));
        assert!(plist.contains("<key>Month</key><integer>6</integer>"));
        assert!(plist.contains("<key>Day</key><integer>10</integer>"));
        assert!(plist.contains("<key>Hour</key><integer>9</integer>"));
        assert!(plist.contains("<key>Minute</key><integer>5</integer>"));
    }

    /// xv3: `<string>` element text must be XML-escaped — a path with
    /// `&`/`<`/`>` produced invalid XML the reference implementation wrote raw.
    #[test]
    fn plist_xml_escapes_string_values() {
        let mut m = entry(Frequency::Daily);
        m.file = "/tmp/a&b<c>.mcr".into();
        let plist = launchd_plist(&m, "/opt/open&rec", 9, 5);
        assert!(
            plist.contains("<string>/tmp/a&amp;b&lt;c&gt;.mcr</string>"),
            "{plist}"
        );
        assert!(
            plist.contains("<string>/opt/open&amp;rec</string>"),
            "{plist}"
        );
        // The Label derives from the same file name -> also escaped.
        assert!(
            plist.contains("<string>a&amp;b&lt;c&gt;.mcr - Macro</string>"),
            "{plist}"
        );
        // `&` is escaped before the entities it introduces are seen.
        assert!(!plist.contains("&amp;lt;"), "{plist}");
        assert!(!plist.contains("a&b"), "{plist}");
    }

    #[test]
    fn plist_hourly_uses_start_interval_seconds() {
        // 2h30m -> 9000s.
        let plist = launchd_plist(&entry(Frequency::Hourly), "exe", 9, 5);
        assert!(plist.contains("<key>StartInterval</key><integer>9000</integer>"));
        assert!(!plist.contains("StartCalendarInterval"));

        // Below the 60s floor clamps to 60 (C# Math.Max(60, ...)).
        let mut m = entry(Frequency::Hourly);
        m.interval_hours = 0;
        m.interval_minutes = 0;
        let plist = launchd_plist(&m, "exe", 9, 5);
        assert!(plist.contains("<key>StartInterval</key><integer>60</integer>"));

        // A huge crafted interval must clamp, not wrap: 596524h
        // in i32 wrapping math landed on the 60s floor (firing
        // every minute instead of effectively never).
        m.interval_hours = 596_524;
        let plist = launchd_plist(&m, "exe", 9, 5);
        assert!(
            plist.contains(&format!(
                "<key>StartInterval</key><integer>{}</integer>",
                i32::MAX
            )),
            "{plist}"
        );
    }

    #[test]
    fn onetime_first_run_fallback_is_future() {
        let mut m = entry(Frequency::OneTime);
        m.first_run = "not-a-date".into();
        // Fallback: now + 5min — just assert it doesn't panic and Year is sane.
        let plist = launchd_plist(&m, "exe", 0, 0);
        let year: i32 = plist
            .split("<key>Year</key><integer>")
            .nth(1)
            .and_then(|s| s.split("</integer>").next())
            .and_then(|s| s.parse().ok())
            .unwrap();
        assert!((2024..=2100).contains(&year));
    }

    /// Parse the OneTime `StartCalendarInterval` Y/M/D/H/M integers out
    /// of a plist into a `NaiveDateTime`.
    fn plist_onetime_datetime(plist: &str) -> NaiveDateTime {
        let get = |key: &str| -> i32 {
            plist
                .split(&format!("<key>{key}</key><integer>"))
                .nth(1)
                .and_then(|s| s.split("</integer>").next())
                .and_then(|s| s.parse().ok())
                .unwrap_or_else(|| panic!("missing {key} in {plist}"))
        };
        NaiveDate::from_ymd_opt(get("Year"), get("Month") as u32, get("Day") as u32)
            .unwrap()
            .and_hms_opt(get("Hour") as u32, get("Minute") as u32, 0)
            .unwrap()
    }

    #[test]
    fn onetime_past_start_rolls_forward_to_fire_once() {
        // Specified TimeTrigger semantics: a StartBoundary in the past
        // runs ASAP once. launchd can't express that, so the calendar
        // interval rolls to the next minute — a near-future datetime.
        let mut m = entry(Frequency::OneTime);
        m.first_run = "2020-01-01T00:00:00".into(); // long past
        let plist = launchd_plist(&m, "exe", 9, 5);
        let start = plist_onetime_datetime(&plist);
        let now = Local::now().naive_local();
        assert!(
            start > now,
            "rolled start {start} not in future (now {now})"
        );
        assert!(
            start <= now + Duration::minutes(2),
            "rolled start {start} too far ahead (now {now})"
        );
    }

    #[test]
    fn onetime_future_start_is_not_rolled() {
        // entry() first_run is 2099 — far future, must pass through.
        let plist = launchd_plist(&entry(Frequency::OneTime), "exe", 9, 5);
        let start = plist_onetime_datetime(&plist);
        assert_eq!(start.to_string(), "2099-06-10 09:05:00");
    }

    #[test]
    fn dst_gap_boundary_shifts_to_first_existing_minute() {
        // Synthetic spring-forward gap 02:00..=02:59 on 2027-03-14
        // (the America/New_York shape) via the validity predicate, so
        // the test does not depend on the host timezone. A OneTime
        // pick inside the gap must move to the gap end 03:00 — left
        // at 02:30, the cron date guard would compare against a
        // minute that never occurs and the macro would never run.
        let gap_day = NaiveDate::from_ymd_opt(2027, 3, 14).unwrap();
        let valid = |t: NaiveDateTime| !(t.date() == gap_day && t.hour() == 2);
        let pick = gap_day.and_hms_opt(2, 30, 0).unwrap();
        assert_eq!(
            shift_forward_out_of_gap(pick, valid),
            gap_day.and_hms_opt(3, 0, 0).unwrap()
        );
        // The roll-forward landing exactly on the gap start shifts
        // the same way; minutes outside the gap pass through.
        assert_eq!(
            shift_forward_out_of_gap(gap_day.and_hms_opt(2, 0, 0).unwrap(), valid),
            gap_day.and_hms_opt(3, 0, 0).unwrap()
        );
        let before = gap_day.and_hms_opt(1, 59, 0).unwrap();
        assert_eq!(shift_forward_out_of_gap(before, valid), before);
        // A whole skipped day (dateline move) resolves to the next
        // day's first minute.
        let skipped = NaiveDate::from_ymd_opt(2011, 12, 30).unwrap();
        assert_eq!(
            shift_forward_out_of_gap(skipped.and_hms_opt(9, 0, 0).unwrap(), |t| t.date()
                != skipped),
            NaiveDate::from_ymd_opt(2011, 12, 31)
                .unwrap()
                .and_hms_opt(0, 0, 0)
                .unwrap()
        );
        // A validity predicate that never holds (broken tz data)
        // gives up and returns the input instead of looping.
        assert_eq!(shift_forward_out_of_gap(pick, |_| false), pick);
    }

    #[test]
    fn schtasks_onetime_past_start_rolls_forward() {
        let mut m = entry(Frequency::OneTime);
        m.first_run = "2020-01-01T00:00:00".into();
        let args = schtasks_create_argv(&m, "exe", 14, 30);
        let sd = args.iter().position(|a| a == "/sd").unwrap();
        let st = args.iter().position(|a| a == "/st").unwrap();
        let sd_parts: Vec<i32> = args[sd + 1]
            .split('/')
            .map(|p| p.parse().unwrap())
            .collect();
        let st_parts: Vec<u32> = args[st + 1]
            .split(':')
            .map(|p| p.parse().unwrap())
            .collect();
        let start = NaiveDate::from_ymd_opt(sd_parts[0], sd_parts[1] as u32, sd_parts[2] as u32)
            .unwrap()
            .and_hms_opt(st_parts[0], st_parts[1], 0)
            .unwrap();
        let now = Local::now().naive_local();
        assert!(
            start > now,
            "schtasks /sd//st {start} not in future (now {now})"
        );
        assert!(
            start <= now + Duration::minutes(2),
            "schtasks start {start} too far ahead (now {now})"
        );
    }

    #[test]
    fn schtasks_recurring_past_first_run_clamps_sd_but_keeps_time() {
        // Recurring frequencies keep the wall-clock `hh:mm` from `Time`;
        // only a past `/sd` date clamps to today so the task can't
        // never-fire.
        let today = Local::now().naive_local().date();
        let expected_sd = format!(
            "{:04}/{:02}/{:02}",
            today.year(),
            today.month(),
            today.day()
        );
        for freq in [
            Frequency::Daily,
            Frequency::Weekly,
            Frequency::Monthly,
            Frequency::Hourly,
        ] {
            let mut m = entry(freq);
            m.first_run = "2020-06-01T09:00:00".into();
            let args = schtasks_create_argv(&m, "exe", 14, 30);
            let sd = args.iter().position(|a| a == "/sd").unwrap();
            let st = args.iter().position(|a| a == "/st").unwrap();
            assert_eq!(args[sd + 1], expected_sd, "{freq:?}: {args:?}");
            assert_eq!(args[st + 1], "14:30", "{freq:?}: {args:?}");
        }
    }

    // ---------- schtasks args (cross-platform design dialect) ----------

    #[test]
    fn schtasks_args_per_frequency() {
        let m = entry(Frequency::Daily);
        assert_eq!(
            schtasks_create_args(&m, "/opt/openrecorder", 14, 30),
            "/create /tn \"test.mcr - Macro\" /tr \"\"/opt/openrecorder\" \"/tmp/macros/test.mcr\" /a /c\" \
             /sc daily /st 14:30 /sd 2099/06/10 /f /rl HIGHEST /it"
        );

        let m = entry(Frequency::Weekly); // Wednesday -> WED
        assert!(schtasks_create_args(&m, "exe", 14, 30)
            .contains("/sc weekly /d WED /st 14:30 /sd 2099/06/10 /f"));

        let m = entry(Frequency::Monthly);
        assert!(schtasks_create_args(&m, "exe", 14, 30)
            .contains("/sc monthly /d 15 /m * /st 14:30 /sd 2099/06/10 /f"));

        let m = entry(Frequency::OneTime);
        assert!(schtasks_create_args(&m, "exe", 14, 30)
            .contains("/sc once /st 14:30 /sd 2099/06/10 /f"));

        // Hourly with only hours -> /sc hourly /mo <h> + /st//sd
        // (the specified StartBoundary applies to Hourly too).
        let mut m = entry(Frequency::Hourly);
        m.interval_hours = 3;
        m.interval_minutes = 0;
        let args = schtasks_create_args(&m, "exe", 14, 30);
        assert!(
            args.contains("/sc hourly /mo 3 /st 14:30 /sd 2099/06/10 /f"),
            "{args}"
        );

        // Hourly with minutes (or mixed) -> /sc minute /mo <total> + /st//sd.
        let m = entry(Frequency::Hourly); // 2h30m -> 150
        let args = schtasks_create_args(&m, "exe", 14, 30);
        assert!(
            args.contains("/sc minute /mo 150 /st 14:30 /sd 2099/06/10 /f"),
            "{args}"
        );

        // 0h0m -> /mo 1 floor.
        let mut m = entry(Frequency::Hourly);
        m.interval_hours = 0;
        m.interval_minutes = 0;
        let args = schtasks_create_args(&m, "exe", 14, 30);
        assert!(
            args.contains("/sc minute /mo 1 /st 14:30 /sd 2099/06/10 /f"),
            "{args}"
        );

        // `/it` (InteractiveToken) + `/rl HIGHEST` — the specified
        // Principal.LogonType/RunLevel, appended to every create.
        assert!(args.ends_with("/f /rl HIGHEST /it"), "{args}");
    }

    #[test]
    fn schtasks_delete_args_match_csharp() {
        assert_eq!(
            schtasks_delete_args(&entry(Frequency::Daily)),
            "/delete /tn \"test.mcr - Macro\" /f"
        );
    }

    // ---------- task Description (DOC-8 / I22(e) / DEFECT-INDEX M2) ----------

    /// Runner that records calls like [`Rec`] but reports a failed
    /// `schtasks /create` (`Some(false)`) from `try_run_argv` — the
    /// status channel only affects the Windows branch, but
    /// [`write_schtasks`] itself is platform-independent, so this
    /// runs on every platform.
    #[derive(Clone, Default)]
    struct FailRec {
        rec: Rec,
    }

    impl FailRec {
        fn calls(&self) -> Vec<(String, String)> {
            self.rec.calls()
        }
    }

    impl CommandRunner for FailRec {
        fn run(&self, program: &str, args: &str) {
            self.rec.run(program, args);
        }

        fn run_argv(&self, program: &str, args: &[String]) {
            self.rec.run_argv(program, args);
        }

        fn try_run_argv(&self, program: &str, args: &[String]) -> Option<bool> {
            self.run_argv(program, args);
            Some(false)
        }
    }

    #[test]
    fn schtasks_description_is_launch_macro_plus_file() {
        assert_eq!(
            schtasks_description(&entry(Frequency::Daily)),
            "Launch macro - /tmp/macros/test.mcr"
        );
    }

    #[test]
    fn powershell_set_description_args_quote_correctly() {
        let args = powershell_set_description_args(&entry(Frequency::Daily));
        assert_eq!(args[0], "-NoProfile");
        assert_eq!(args[1], "-NonInteractive");
        assert_eq!(args[2], "-Command");
        assert_eq!(
            args[3],
            "Set-ScheduledTask -TaskName 'test.mcr - Macro' \
             -Description 'Launch macro - /tmp/macros/test.mcr'"
        );
    }

    #[test]
    fn powershell_set_description_escapes_single_quotes() {
        let mut m = entry(Frequency::Daily);
        m.file = "/tmp/O'Brien's/test's.mcr".into();
        let args = powershell_set_description_args(&m);
        // PowerShell '' doubling inside a '...' literal, in both the
        // task name (from the basename) and the description (full path).
        assert!(
            args[3].contains("-TaskName 'test''s.mcr - Macro'"),
            "{}",
            args[3]
        );
        assert!(
            args[3].contains("-Description 'Launch macro - /tmp/O''Brien''s/test''s.mcr'"),
            "{}",
            args[3]
        );
    }

    #[test]
    fn write_schtasks_sets_description_after_create() {
        let rec = Rec::default();
        let env = test_env(rec.clone(), tmpdir("desc").join("LaunchAgents"));
        let store = ScheduledMacros::at_path(tmpdir("desc").join("scheduled.json"));
        let status = store.write_schtasks(&entry(Frequency::Daily), 14, 30, &env, None);
        // `Rec` simulates a successful create (`Some(true)`), so the
        // description stamp runs.
        assert_eq!(status, Some(true));
        let calls = rec.calls();
        assert_eq!(calls.len(), 2, "{calls:?}");
        assert_eq!(calls[0].0, "schtasks");
        assert!(calls[0].1.starts_with("/create /tn"), "{}", calls[0].1);
        assert_eq!(calls[1].0, "powershell");
        assert!(calls[1].1.contains("Set-ScheduledTask"), "{}", calls[1].1);
        assert!(
            calls[1].1.contains("Launch macro - /tmp/macros/test.mcr"),
            "{}",
            calls[1].1
        );
    }

    #[test]
    fn write_schtasks_failure_skips_description() {
        let rec = FailRec::default();
        let env = test_env(rec.clone(), tmpdir("descfail").join("LaunchAgents"));
        let store = ScheduledMacros::at_path(tmpdir("descfail").join("scheduled.json"));
        let status = store.write_schtasks(&entry(Frequency::Daily), 14, 30, &env, None);
        assert_eq!(status, Some(false));
        // Only the failed create was attempted — no point stamping a
        // description onto a task that was never registered.
        let calls = rec.calls();
        assert_eq!(calls.len(), 1, "{calls:?}");
        assert_eq!(calls[0].0, "schtasks");
    }

    // ---------- backend dispatch (mocked runner, platform-gated) ----------

    #[test]
    fn apply_skips_missing_file() {
        let m = entry(Frequency::Daily); // /tmp/macros/test.mcr doesn't exist
        let env = test_env(Rec::default(), PathBuf::from("/tmp/nope"));
        let store = ScheduledMacros::at_path(PathBuf::from("/tmp/nope.json"));
        assert_eq!(store.apply(&m, &env), ApplyOutcome::SkippedMissingFile);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn apply_macos_writes_plist_and_loads_agent() {
        let dir = tmpdir("apply_mac");
        let launchd = dir.join("LaunchAgents");
        let mcr = dir.join("test.mcr");
        fs::create_dir_all(&dir).unwrap();
        fs::write(&mcr, "DELAY : 1\n").unwrap();

        let rec = Rec::default();
        let env = test_env(rec.clone(), launchd.clone());
        let mut m = entry(Frequency::Daily);
        m.file = mcr.to_string_lossy().into_owned();

        let store = ScheduledMacros::at_path(dir.join("scheduled.json"));
        assert_eq!(store.apply(&m, &env), ApplyOutcome::Applied);

        // launchctl unload;load compound command, one call — plist path
        // single-quote escaped for `sh -c`.
        let calls = rec.calls();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0, "launchctl");
        let plist_path = launchd.join("test.mcr - Macro.plist");
        let p = plist_path.to_string_lossy();
        assert!(calls[0]
            .1
            .contains(&format!("unload '{p}' 2>/dev/null; launchctl load '{p}'")));

        // Plist written with real ProgramArguments pointing at the exe.
        let plist = fs::read_to_string(&plist_path).unwrap();
        assert!(plist.contains("<string>/usr/local/bin/openrecorder</string>"));
        assert!(plist.contains(&mcr.to_string_lossy().into_owned()));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn write_launchd_reloads_agent_with_launchctl_load() {
        // The reload compound command runs under `sh -c` with the
        // program name prepended ONCE (`launchctl <args>`), so the
        // second half must repeat the binary: a bare `load '<plist>'`
        // is `load: not found` (exit 127) in every POSIX shell, which
        // left a newly written/changed agent unloaded — the schedule
        // silently never fired until the next login, and editing an
        // existing schedule unloaded the working agent for good.
        // Not macOS-gated: `write_launchd` itself is platform-free
        // (only `apply`'s dispatch is), so the pin runs everywhere.
        let dir = tmpdir("launchd_reload");
        let _ = fs::remove_dir_all(&dir);
        let launchd = dir.join("LaunchAgents");
        let rec = Rec::default();
        let env = test_env(rec.clone(), launchd.clone());
        let m = entry(Frequency::Daily);
        let store = ScheduledMacros::at_path(dir.join("scheduled.json"));
        store.write_launchd(&m, 14, 30, &env, None).unwrap();
        let calls = rec.calls();
        assert_eq!(calls.len(), 1, "{calls:?}");
        assert_eq!(calls[0].0, "launchctl");
        let p = launchd.join("test.mcr - Macro.plist");
        let p = p.to_string_lossy();
        assert_eq!(
            calls[0].1,
            format!("unload '{p}' 2>/dev/null; launchctl load '{p}'")
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn apply_macos_write_failure_returns_failed() {
        // Audit M1: an unwritable launchd dir must surface Failed, not
        // Applied. A regular file where a directory is expected makes
        // `create_dir_all` fail with NotADirectory on every platform.
        let dir = tmpdir("apply_mac_fail");
        fs::create_dir_all(&dir).unwrap();
        let blocker = dir.join("blocker");
        fs::write(&blocker, "x").unwrap();
        let launchd = blocker.join("LaunchAgents"); // file-as-dir -> create_dir_all fails
        let mcr = dir.join("test.mcr");
        fs::write(&mcr, "DELAY : 1\n").unwrap();

        let rec = Rec::default();
        let env = test_env(rec.clone(), launchd);
        let mut m = entry(Frequency::Daily);
        m.file = mcr.to_string_lossy().into_owned();

        let store = ScheduledMacros::at_path(dir.join("scheduled.json"));
        match store.apply(&m, &env) {
            ApplyOutcome::Failed(e) => assert!(e.contains("cannot write launchd plist"), "{e}"),
            other => panic!("expected Failed, got {other:?}"),
        }
        // launchctl must NOT run when the plist write failed.
        assert!(rec.calls().is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    /// W3-M8: startup `apply_all` must not resurrect a deleted
    /// LaunchAgent, and an unchanged plist must not be `unload;load`ed
    /// (that restarts the `StartInterval` clock on every app start and
    /// every scheduled firing).
    #[cfg(target_os = "macos")]
    #[test]
    fn apply_all_no_resurrect_and_no_clock_reset() {
        let dir = tmpdir("apply_all_heal");
        let launchd = dir.join("LaunchAgents");
        let mcr = dir.join("test.mcr");
        fs::create_dir_all(&dir).unwrap();
        fs::write(&mcr, "DELAY : 1\n").unwrap();

        let rec = Rec::default();
        let env = test_env(rec.clone(), launchd.clone());
        let mut m = entry(Frequency::Hourly); // StartInterval — clock matters
        m.file = mcr.to_string_lossy().into_owned();
        let plist_path = launchd.join("test.mcr - Macro.plist");

        let mut store = ScheduledMacros::at_path(dir.join("scheduled.json"));
        store.all.push(m.clone());

        // Never registered (or user-deleted): startup apply_all must NOT
        // recreate the agent — the specified behaviour never re-registers at
        // startup, and unelevated Windows re-/create fails silently.
        store.apply_all(&env);
        assert!(!plist_path.exists());
        assert!(rec.calls().is_empty());

        // Explicit apply (register path) still creates it.
        assert_eq!(store.apply(&m, &env), ApplyOutcome::Applied);
        assert!(plist_path.exists());
        assert_eq!(rec.calls().len(), 1);

        // Identical re-apply (next app start / next firing): plist
        // unchanged -> no rewrite, no unload;load -> interval clock
        // keeps running.
        assert_eq!(store.apply(&m, &env), ApplyOutcome::Applied);
        assert_eq!(rec.calls().len(), 1);
        store.apply_all(&env);
        assert_eq!(rec.calls().len(), 1);

        // A changed schedule still rewrites + reloads (heal path).
        let mut changed = m.clone();
        changed.interval_minutes = 45; // 2h45m != 2h30m -> new plist
        assert_eq!(store.apply(&changed, &env), ApplyOutcome::Applied);
        assert_eq!(rec.calls().len(), 2);

        let _ = fs::remove_dir_all(&dir);
    }

    /// w10-registry-equiv: a fired/missed OneTime must NOT be re-armed
    /// by startup `apply_all`. `onetime_start` rolls a past pick forward
    /// to "now+1min"; before the fix every apply_all rewrote the plist
    /// with a NEW rolled date -> `unload;load` -> the "once" macro fired
    /// again ~1min after every app start, forever. Now apply_all skips
    /// past-OneTime entries entirely; explicit `apply`/`register` still
    /// re-arms (the specified CreateOrUpdate on OK click).
    #[cfg(target_os = "macos")]
    #[test]
    fn apply_all_does_not_rearm_past_onetime() {
        let dir = tmpdir("onetime_no_rearm");
        let launchd = dir.join("LaunchAgents");
        let mcr = dir.join("test.mcr");
        fs::create_dir_all(&dir).unwrap();
        fs::write(&mcr, "DELAY : 1\n").unwrap();

        let rec = Rec::default();
        let env = test_env(rec.clone(), launchd.clone());
        let mut m = entry(Frequency::OneTime);
        m.file = mcr.to_string_lossy().into_owned();
        m.first_run = "2020-01-01T00:00:00".into(); // long past -> rolls
        let plist_path = launchd.join("test.mcr - Macro.plist");

        let mut store = ScheduledMacros::at_path(dir.join("scheduled.json"));
        store.all.push(m.clone());

        // Explicit apply registers the rolled-forward "run once soon"
        // spec (register() path — unaffected by the apply_all skip).
        assert_eq!(store.apply(&m, &env), ApplyOutcome::Applied);
        assert_eq!(rec.calls().len(), 1);
        let plist_v1 = fs::read(&plist_path).unwrap();

        // Startup apply_all rounds: the pick is past -> skip entirely.
        // No rewrite, no unload;load -> the Once-task cannot re-fire.
        for round in 0..3 {
            store.apply_all(&env);
            assert_eq!(
                rec.calls().len(),
                1,
                "apply_all round {round} re-armed a past OneTime"
            );
            assert_eq!(
                fs::read(&plist_path).unwrap(),
                plist_v1,
                "apply_all round {round} churned the plist"
            );
        }

        // Explicit re-apply still works (user re-schedules via the
        // dialog): Applied, plist present. Whether launchctl re-runs
        // depends on the minute boundary of the rolled date, so only
        // the outcome is pinned here.
        assert_eq!(store.apply(&m, &env), ApplyOutcome::Applied);
        assert!(plist_path.exists());
        let _ = fs::remove_dir_all(&dir);
    }

    /// Companion pin: a OneTime whose pick is still in the FUTURE is
    /// NOT skipped — apply_all keeps healing it (here: a changed
    /// schedule rewrites + reloads like any other entry).
    #[cfg(target_os = "macos")]
    #[test]
    fn apply_all_still_heals_future_onetime() {
        let dir = tmpdir("onetime_future_heal");
        let launchd = dir.join("LaunchAgents");
        let mcr = dir.join("test.mcr");
        fs::create_dir_all(&dir).unwrap();
        fs::write(&mcr, "DELAY : 1\n").unwrap();

        let rec = Rec::default();
        let env = test_env(rec.clone(), launchd.clone());
        let mut m = entry(Frequency::OneTime); // first_run 2099 — future
        m.file = mcr.to_string_lossy().into_owned();
        m.time = "10:00".into();

        let mut store = ScheduledMacros::at_path(dir.join("scheduled.json"));
        store.all.push(m.clone());

        assert_eq!(store.apply(&m, &env), ApplyOutcome::Applied);
        assert_eq!(rec.calls().len(), 1);

        // Identical spec -> no reload; changed Time -> heal reload.
        store.apply_all(&env);
        assert_eq!(rec.calls().len(), 1);
        store.all[0].time = "11:00".into();
        store.apply_all(&env);
        assert_eq!(rec.calls().len(), 2, "future OneTime lost its heal path");
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(windows)]
    #[test]
    fn apply_windows_runs_schtasks_create() {
        let dir = tmpdir("apply_win");
        fs::create_dir_all(&dir).unwrap();
        let mcr = dir.join("test.mcr");
        fs::write(&mcr, "DELAY : 1\n").unwrap();

        let rec = Rec::default();
        let env = test_env(rec.clone(), dir.join("LaunchAgents"));
        let mut m = entry(Frequency::Daily);
        m.file = mcr.to_string_lossy().into_owned();

        let store = ScheduledMacros::at_path(dir.join("scheduled.json"));
        assert_eq!(store.apply(&m, &env), ApplyOutcome::Applied);

        let calls = rec.calls();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0, "schtasks");
        assert!(calls[0].1.starts_with("/create /tn \"test.mcr - Macro\""));
        assert!(calls[0].1.contains("/sc daily"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(not(any(target_os = "macos", windows, target_os = "linux")))]
    #[test]
    fn apply_other_platform_is_unsupported() {
        let dir = tmpdir("apply_other");
        fs::create_dir_all(&dir).unwrap();
        let mcr = dir.join("test.mcr");
        fs::write(&mcr, "DELAY : 1\n").unwrap();

        let rec = Rec::default();
        let env = test_env(rec.clone(), dir.join("LaunchAgents"));
        let mut m = entry(Frequency::Daily);
        m.file = mcr.to_string_lossy().into_owned();

        let store = ScheduledMacros::at_path(dir.join("scheduled.json"));
        assert_eq!(store.apply(&m, &env), ApplyOutcome::UnsupportedPlatform);
        assert!(rec.calls().is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    // ---------- Linux: crontab backend (APP-2) ----------

    #[test]
    fn cron_exprs_recurring_frequencies() {
        let m = entry(Frequency::Daily);
        assert_eq!(cron_schedule_exprs(&m, 14, 30).unwrap(), ["30 14 * * *"]);

        let m = entry(Frequency::Weekly);
        assert_eq!(cron_schedule_exprs(&m, 14, 30).unwrap(), ["30 14 * * 3"]);

        let mut m = entry(Frequency::Weekly);
        m.day_of_week = 9; // out-of-range -> AllDays -> every day
        assert_eq!(cron_schedule_exprs(&m, 14, 30).unwrap(), ["30 14 * * *"]);

        let m = entry(Frequency::Monthly);
        assert_eq!(cron_schedule_exprs(&m, 14, 30).unwrap(), ["30 14 15 * *"]);
    }

    #[test]
    fn cron_exprs_onetime_uses_picked_date() {
        // entry() has FirstRun 2099-06-10T09:15; Time 14:30 -> the
        // OneTime line fires 2099-06-10 14:30.
        let m = entry(Frequency::OneTime);
        assert_eq!(cron_schedule_exprs(&m, 14, 30).unwrap(), ["30 14 10 6 *"]);
    }

    #[test]
    fn cron_exprs_hourly_arms() {
        // Sub-hour divisor of 60: anchored minute list — every 30
        // minutes from 14:45 fires :15/:45 (the old `*/30` fired
        // :00/:30, losing the picked phase).
        let mut m = entry(Frequency::Hourly);
        m.interval_hours = 0;
        m.interval_minutes = 30;
        assert_eq!(cron_schedule_exprs(&m, 14, 45).unwrap(), ["15,45 * * * *"]);
        m.interval_minutes = 1;
        assert_eq!(cron_schedule_exprs(&m, 14, 45).unwrap(), ["* * * * *"]);

        // Whole hours: anchored hour list — every 2 hours from
        // 15:30 fires odd hours (the old `30 */2` fired even).
        m.interval_hours = 2;
        m.interval_minutes = 0;
        assert_eq!(
            cron_schedule_exprs(&m, 15, 30).unwrap(),
            ["30 1,3,5,7,9,11,13,15,17,19,21,23 * * *"]
        );
        m.interval_hours = 1;
        assert_eq!(cron_schedule_exprs(&m, 15, 30).unwrap(), ["30 * * * *"]);

        // Divides the day (90 min): one line per firing minute-of-day
        // anchored at 14:30 — 16 lines, first/last spot-checked.
        m.interval_hours = 1;
        m.interval_minutes = 30;
        let lines = cron_schedule_exprs(&m, 14, 30).unwrap();
        assert_eq!(lines.len(), 16);
        assert_eq!(lines[0], "30 14 * * *");
        assert_eq!(lines[1], "0 16 * * *");
        assert_eq!(lines[15], "0 13 * * *");

        // Inexpressible exactly: loud error, no silent wrong
        // cadence. 70 min never divided 1440; 7 min (`*/7` bunched
        // to a 4-minute gap each hour) and 5 h (`MM */5` bunched
        // to 4 hours at midnight) used to install wrong cadences.
        for (h, min) in [(1, 10), (0, 7), (5, 0), (0, 49)] {
            m.interval_hours = h;
            m.interval_minutes = min;
            assert!(
                cron_schedule_exprs(&m, 14, 30).is_err(),
                "every {h}h{min}m must be inexpressible"
            );
        }
        // 45 min divides 1440 but not 60: anchored daily set.
        m.interval_hours = 0;
        m.interval_minutes = 45;
        let lines = cron_schedule_exprs(&m, 14, 30).unwrap();
        assert_eq!(lines.len(), 32);
        assert_eq!(lines[0], "30 14 * * *");
        assert_eq!(lines[1], "15 15 * * *");
    }

    #[test]
    fn cron_marker_sanitizes_task_name() {
        let m = file_entry("/tmp/my macro (1).mcr", Frequency::Daily);
        assert_eq!(
            cron_marker(&m),
            "my_u20_macro_u20__u28_1_u29_.mcr_u20_-_u20_Macro"
        );
    }

    #[test]
    fn cron_onetime_command_self_removes_after_firing() {
        // entry() picks 2099-06-10 14:30 — cron has no year field,
        // so the command must guard on the full local date or it
        // would fire (and self-delete) next June, decades early.
        let m = entry(Frequency::OneTime);
        // The self-deletion is the checked read/filter/install
        // subshell, not a pipeline whose last command masks a
        // failed read/filter (see `CRON_TMP_SETUP`).
        let delete = format!(
            "({CRON_PATH_SETUP}{CRON_LOCK_SETUP}{CRON_TMP_SETUP}if LC_ALL=C crontab -l >$t 2>$e; then \
             grep -vE ': test\\.mcr_u20_-_u20_Macro$' <$t >$u; s=$?; \
             [ $s -le 1 ] && crontab - <$u; \
             elif [ ! -s $t ] && LC_ALL=C grep -qiE '{CRON_NO_CRONTAB_PATTERN}' <$e; then :; \
             else exit 1; fi)"
        );
        assert_eq!(
            cron_command(
                &m,
                "/usr/local/bin/openrecorder",
                "test.mcr_u20_-_u20_Macro"
            ),
            format!(
                "{CRON_PATH_SETUP}now=$(date +\\%Y\\%m\\%d\\%H\\%M); \
                 if [ \"$now\" -ge 209906101430 ] && [ \"$now\" -le 209906111430 ]; then \
                 '/usr/local/bin/openrecorder' '/tmp/macros/test.mcr' /a /c; \
                 {delete}; \
                 elif [ \"$now\" -gt 209906111430 ]; then \
                 {delete}; fi \
                 # openrecorder-onetime: test.mcr_u20_-_u20_Macro"
            )
        );
        // Recurring entries carry the start-date guard (entry()
        // picks 2099-06-10 14:30) — cron fields alone would fire
        // tomorrow.
        let m = entry(Frequency::Daily);
        assert_eq!(
            cron_command(&m, "/usr/local/bin/openrecorder", "x"),
            format!(
                "{CRON_PATH_SETUP}[ $(date +\\%Y\\%m\\%d\\%H\\%M) -ge 209906101430 ] && \
                 '/usr/local/bin/openrecorder' '/tmp/macros/test.mcr' /a /c"
            )
        );
    }

    #[test]
    fn cron_onetime_guard_accepts_late_fire() {
        // Cron invokes skipped jobs late (suspend/resume, wall-clock
        // jump, daemon restart): the guard must accept stamps after
        // the picked minute, not only the exact minute, or a late
        // fire neither runs the macro nor self-deletes and the
        // block leaks, re-checking yearly forever. The acceptance
        // window is bounded to one day past the pick, though: a
        // pick missed while the machine was off would otherwise
        // run at the next annual occurrence (see
        // `cron_onetime_missed_by_more_than_a_day_deletes_without_running`).
        // Earlier years (cron has no year field) must still be
        // rejected without deleting.
        let m = entry(Frequency::OneTime);
        let cmd = cron_command(&m, "/usr/local/bin/openrecorder", "x");
        assert!(
            cmd.contains("[ \"$now\" -ge 209906101430 ] && [ \"$now\" -le 209906111430 ]"),
            "{cmd}"
        );
        assert!(cmd.contains("elif [ \"$now\" -gt 209906111430 ]"), "{cmd}");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn cron_onetime_missed_by_more_than_a_day_deletes_without_running() {
        // A OneTime block whose picked minute passed while the
        // machine was off (or cron was stopped) stays in the
        // crontab: cron fields have no year, so the line's next
        // invocation is the SAME month/day a year later. The
        // at-or-after guard alone accepted that invocation and ran
        // the "once" macro a year late. A late invocation within a
        // day (suspend/clock jump) must still run; one later than
        // that must delete the block WITHOUT running, so it cannot
        // leak and re-check yearly forever; an early invocation
        // (picked year not reached) must keep the block.
        let dir = tmpdir("cron_onetime_late");
        let _ = fs::remove_dir_all(&dir);
        let bin = dir.join("bin");
        fs::create_dir_all(&bin).unwrap();
        let cron_file = dir.join("crontab.txt");
        let ran_file = dir.join("ran.txt");
        let stub = bin.join("crontab");
        fs::write(
            &stub,
            "#!/bin/sh\nif [ \"$1\" = \"-l\" ]; then cat \"$CRON_FILE\" 2>/dev/null || exit 1; else cat > \"$CRON_FILE.tmp\" && mv \"$CRON_FILE.tmp\" \"$CRON_FILE\"; fi\n",
        )
        .unwrap();
        let exe = bin.join("openrecorder-stub");
        fs::write(&exe, "#!/bin/sh\ntouch \"$RAN_FILE\"\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&stub, fs::Permissions::from_mode(0o755)).unwrap();
            fs::set_permissions(&exe, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let m = entry(Frequency::OneTime);
        let marker = cron_marker(&m);
        let seed = format!(
            "# unrelated\n0 0 * * * /bin/true\n\
             # openrecorder-begin: {marker}\n\
             30 14 10 6 * placeholder # openrecorder-onetime: {marker}\n\
             # openrecorder-end: {marker}\n"
        );
        let fire = |start: NaiveDateTime| {
            fs::write(&cron_file, &seed).unwrap();
            let _ = fs::remove_file(&ran_file);
            let cmd = cron_command_at(&m, &exe.to_string_lossy(), &marker, start);
            let path = format!(
                "{}:{}",
                bin.display(),
                std::env::var("PATH").unwrap_or_default()
            );
            let status = std::process::Command::new("sh")
                .args(["-c", &cmd])
                .env("PATH", path)
                .env("CRON_FILE", &cron_file)
                .env("RAN_FILE", &ran_file)
                .status()
                .unwrap();
            assert!(status.success(), "command failed: {cmd}");
            fs::read_to_string(&cron_file).unwrap_or_default()
        };
        let now = Local::now().naive_local();

        // Missed by two days (the annual-invocation shape): delete
        // the block, do NOT run the macro, keep unrelated lines.
        let text = fire(now - Duration::days(2));
        assert!(!ran_file.exists(), "macro must not run a year late: {text}");
        assert!(!text.contains("openrecorder-begin"), "{text}");
        assert!(text.contains("# unrelated"), "{text}");

        // Late by an hour (suspend/clock jump): run, then delete.
        let text = fire(now - Duration::hours(1));
        assert!(ran_file.exists(), "late fire within a day must run");
        assert!(!text.contains("openrecorder-begin"), "{text}");

        // Early (picked year not reached): keep the block, no run.
        let text = fire(now + Duration::days(1));
        assert!(!ran_file.exists(), "early fire must not run: {text}");
        assert!(text.contains("openrecorder-begin"), "{text}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn cron_command_escapes_percent_and_rejects_newline_paths() {
        // crontab(5) turns an unescaped `%` into a newline (rest =
        // stdin) before the shell ever sees the line, so a macro in a
        // `100%/` directory must be written `100\%/`.
        let m = file_entry("/tmp/100% done/test.mcr", Frequency::Daily);
        assert_eq!(
            cron_command(&m, "/opt/50%/openrecorder", "x"),
            format!(
                "{CRON_PATH_SETUP}[ $(date +\\%Y\\%m\\%d\\%H\\%M) -ge 209906101430 ] && \
                 '/opt/50\\%/openrecorder' '/tmp/100\\% done/test.mcr' /a /c"
            )
        );
        // A newline in the path would split the crontab entry and
        // inject the remainder as extra lines — refuse instead.
        let m = file_entry("/tmp/a\n* * * * * evil.mcr", Frequency::Daily);
        assert!(cron_upsert_script(&m, "/usr/local/bin/openrecorder", 14, 30).is_err());
        let m = entry(Frequency::Daily);
        assert!(cron_upsert_script(&m, "/opt/a\nb/openrecorder", 14, 30).is_err());
    }

    #[test]
    fn cron_scripts_share_one_advisory_lock() {
        // Upsert, remove and the OneTime self-deletion must all
        // serialise on the SAME lockfile, taken before the
        // crontab is read — a lock on only some paths (or after
        // the read) leaves the lost-update race open between the
        // others. The self-deletion lock must wrap only the
        // deletion, not the macro run before it.
        let m = entry(Frequency::Daily);
        let upsert = cron_upsert_script(&m, "/usr/local/bin/openrecorder", 14, 30).unwrap();
        let remove = cron_remove_script(&m);
        let onetime = entry(Frequency::OneTime);
        let cmd = cron_command(
            &onetime,
            "/usr/local/bin/openrecorder",
            &cron_marker(&onetime),
        );
        for script in [&upsert, &remove, &cmd] {
            assert!(
                script.contains("lk=/tmp/openrecorder-crontab-$(id -u"),
                "{script}"
            );
            assert!(script.contains("flock -w 8 9 || { echo"), "{script}");
            // Both lock failure modes warn on stderr instead of
            // silently re-opening the race / aborting unexplained.
            assert!(
                script.contains("could not acquire the crontab lock"),
                "{script}"
            );
            assert!(
                script.contains("updating the crontab without the cross-process lock"),
                "{script}"
            );
            // Read-write open, never append: a FIFO swapped in
            // between the checks and the open must not block the
            // script forever (see `CRON_LOCK_SETUP`), and the
            // mtime refresh keeps age-based /tmp cleanup from
            // unlinking the lockfile under its holder.
            assert!(script.contains("exec 9<>$lk"), "{script}");
            assert!(!script.contains("9>>"), "{script}");
            assert!(script.contains("touch $lk"), "{script}");
            // OneTime embeds the deletion twice (run window and
            // missed window); upsert/remove lock once.
            let want = if script.contains("openrecorder-onetime") {
                2
            } else {
                1
            };
            assert_eq!(script.matches("flock -w").count(), want, "{script}");
            assert!(
                script.find("flock -w").unwrap() < script.find("crontab -l").unwrap(),
                "lock must precede the read: {script}"
            );
        }
        // Upsert/remove keep the no-double-quotes invariant the
        // default runner's naive quoting relies on.
        assert!(!upsert.contains('"'), "{upsert}");
        assert!(!remove.contains('"'), "{remove}");
        // In the OneTime line the macro invocation comes first;
        // the lock is inside the deletion subshell after it.
        assert!(
            cmd.find("/a /c").unwrap() < cmd.find("flock -w").unwrap(),
            "macro run must not hold the crontab lock: {cmd}"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn cron_concurrent_upserts_do_not_lose_each_other() {
        // Two processes upserting different schedules at once:
        // the stub's slow `crontab -l` widens the read-modify-
        // write window so both read the seed before either
        // installs. Without the shared flock the second install
        // silently discards the first block; with it, both land
        // and the unrelated user job survives.
        if !std::process::Command::new("sh")
            .args(["-c", "command -v flock && command -v id"])
            .stdout(std::process::Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
        {
            return; // no flock on this host: fallback path, nothing to pin
        }
        let dir = tmpdir("cron_concurrent");
        let _ = fs::remove_dir_all(&dir);
        let bin = dir.join("bin");
        fs::create_dir_all(&bin).unwrap();
        let cron_file = dir.join("crontab.txt");
        let stub = bin.join("crontab");
        fs::write(
            &stub,
            "#!/bin/sh\nif [ \"$1\" = \"-l\" ]; then cat \"$CRON_FILE\" 2>/dev/null; sleep 0.3; else cat > \"$CRON_FILE.tmp.$$\" && mv \"$CRON_FILE.tmp.$$\" \"$CRON_FILE\"; fi\n",
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&stub, fs::Permissions::from_mode(0o755)).unwrap();
        }
        fs::write(&cron_file, "0 0 * * * /usr/bin/user-backup\n").unwrap();
        let path = format!(
            "{}:{}",
            bin.display(),
            std::env::var("PATH").unwrap_or_default()
        );
        let run = |script: String| {
            let path = path.clone();
            let cron_file = cron_file.clone();
            std::thread::spawn(move || {
                std::process::Command::new("sh")
                    .args(["-c", &script])
                    .env("PATH", path)
                    .env("CRON_FILE", &cron_file)
                    .status()
                    .unwrap()
            })
        };
        let a = file_entry("/tmp/concurrent-a.mcr", Frequency::Daily);
        let mut b = file_entry("/tmp/concurrent-b.mcr", Frequency::Daily);
        b.time = "15:45".into();
        let ha = run(cron_upsert_script(&a, "/usr/local/bin/openrecorder", 14, 30).unwrap());
        let hb = run(cron_upsert_script(&b, "/usr/local/bin/openrecorder", 15, 45).unwrap());
        assert!(ha.join().unwrap().success());
        assert!(hb.join().unwrap().success());
        let text = fs::read_to_string(&cron_file).unwrap();
        assert!(text.contains("/usr/bin/user-backup"), "{text}");
        assert!(text.contains("'/tmp/concurrent-a.mcr'"), "{text}");
        assert!(text.contains("'/tmp/concurrent-b.mcr'"), "{text}");
        assert_eq!(text.matches("openrecorder-begin").count(), 2, "{text}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn cron_upsert_waits_for_lock_holder_and_works_without_flock() {
        // While another process holds the crontab lock the
        // upsert must wait (not read/install over it); once
        // released it completes. And on a host without `flock`
        // the script must still install (unlocked fallback)
        // instead of failing scheduling outright.
        let uid = std::process::Command::new("id")
            .arg("-u")
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string());
        let Some(uid) = uid.filter(|u| !u.is_empty()) else {
            return;
        };
        if !std::process::Command::new("sh")
            .args(["-c", "command -v flock"])
            .stdout(std::process::Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
        {
            return;
        }
        let dir = tmpdir("cron_lockwait");
        let _ = fs::remove_dir_all(&dir);
        let bin = dir.join("bin");
        fs::create_dir_all(&bin).unwrap();
        let cron_file = dir.join("crontab.txt");
        let stub = bin.join("crontab");
        fs::write(
            &stub,
            "#!/bin/sh\nif [ \"$1\" = \"-l\" ]; then cat \"$CRON_FILE\" 2>/dev/null || { echo \"no crontab for user\" >&2; exit 1; }; else cat > \"$CRON_FILE.tmp.$$\" && mv \"$CRON_FILE.tmp.$$\" \"$CRON_FILE\"; fi\n",
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&stub, fs::Permissions::from_mode(0o755)).unwrap();
        }
        fs::write(&cron_file, "0 0 * * * /usr/bin/user-backup\n").unwrap();
        let path = format!(
            "{}:{}",
            bin.display(),
            std::env::var("PATH").unwrap_or_default()
        );
        let m = entry(Frequency::Daily);
        let script = cron_upsert_script(&m, "/usr/local/bin/openrecorder", 14, 30).unwrap();

        // Hold the shared lock from another process.
        let lock_path = format!("/tmp/openrecorder-crontab-{uid}.lock");
        let mut holder = std::process::Command::new("sh")
            .args(["-c", "exec 9>>$1; flock 9; exec sleep 30", "sh", &lock_path])
            .spawn()
            .unwrap();
        std::thread::sleep(StdDuration::from_millis(300));
        let (tx, rx) = mpsc::channel();
        {
            let script = script.clone();
            let path = path.clone();
            let cron_file = cron_file.clone();
            std::thread::spawn(move || {
                let status = std::process::Command::new("sh")
                    .args(["-c", &script])
                    .env("PATH", path)
                    .env("CRON_FILE", &cron_file)
                    .status()
                    .unwrap();
                let _ = tx.send(status);
            });
        }
        // Still blocked after 500ms, crontab untouched.
        assert!(
            rx.recv_timeout(StdDuration::from_millis(500)).is_err(),
            "upsert must wait for the lock holder"
        );
        assert_eq!(
            fs::read_to_string(&cron_file).unwrap(),
            "0 0 * * * /usr/bin/user-backup\n"
        );
        holder.kill().unwrap();
        let _ = holder.wait();
        let status = rx
            .recv_timeout(StdDuration::from_secs(10))
            .expect("upsert must complete once the lock is released");
        assert!(status.success());
        let text = fs::read_to_string(&cron_file).unwrap();
        assert!(text.contains("/usr/bin/user-backup"), "{text}");
        assert!(text.contains("openrecorder-begin"), "{text}");

        // No flock on PATH: unlocked fallback still installs.
        let bin2 = dir.join("bin2");
        fs::create_dir_all(&bin2).unwrap();
        let mut linked_all = true;
        for tool in ["sh", "id", "mktemp", "rm", "grep", "awk", "cat", "mv"] {
            let src = ["/usr/bin", "/bin"]
                .iter()
                .map(|d| Path::new(d).join(tool))
                .find(|p| p.exists());
            match src {
                Some(src) => {
                    #[cfg(unix)]
                    std::os::unix::fs::symlink(&src, bin2.join(tool)).unwrap();
                }
                None => linked_all = false,
            }
        }
        if linked_all {
            fs::copy(&stub, bin2.join("crontab")).unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(bin2.join("crontab"), fs::Permissions::from_mode(0o755))
                    .unwrap();
            }
            let remove = cron_remove_script(&m);
            let status = std::process::Command::new(bin2.join("sh"))
                .args(["-c", &remove])
                .env("PATH", bin2.to_string_lossy().into_owned())
                .env("CRON_FILE", &cron_file)
                .status()
                .unwrap();
            assert!(status.success(), "remove without flock must still work");
            let text = fs::read_to_string(&cron_file).unwrap();
            assert_eq!(text, "0 0 * * * /usr/bin/user-backup\n", "{text}");
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn cron_concurrent_remove_and_upsert_do_not_resurrect_or_lose() {
        // A remove racing an upsert of a different schedule: the
        // stub's slow `crontab -l` widens the read-modify-write
        // window so, unlocked, whichever installs second would
        // resurrect the removed block or discard the new one.
        // With the shared flock the remove stays removed, the
        // upsert lands, and the unrelated jobs survive.
        if !std::process::Command::new("sh")
            .args(["-c", "command -v flock && command -v id"])
            .stdout(std::process::Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
        {
            return; // no flock on this host: fallback path, nothing to pin
        }
        let dir = tmpdir("cron_concurrent_remove");
        let _ = fs::remove_dir_all(&dir);
        let bin = dir.join("bin");
        fs::create_dir_all(&bin).unwrap();
        let cron_file = dir.join("crontab.txt");
        let stub = bin.join("crontab");
        fs::write(
            &stub,
            "#!/bin/sh\nif [ \"$1\" = \"-l\" ]; then cat \"$CRON_FILE\" 2>/dev/null; sleep 0.3; else cat > \"$CRON_FILE.tmp.$$\" && mv \"$CRON_FILE.tmp.$$\" \"$CRON_FILE\"; fi\n",
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&stub, fs::Permissions::from_mode(0o755)).unwrap();
        }
        fs::write(&cron_file, "0 0 * * * /usr/bin/user-backup\n").unwrap();
        let path = format!(
            "{}:{}",
            bin.display(),
            std::env::var("PATH").unwrap_or_default()
        );
        let run = |script: String| {
            let path = path.clone();
            let cron_file = cron_file.clone();
            std::thread::spawn(move || {
                std::process::Command::new("sh")
                    .args(["-c", &script])
                    .env("PATH", path)
                    .env("CRON_FILE", &cron_file)
                    .status()
                    .unwrap()
            })
        };
        let a = file_entry("/tmp/concurrent-remove-a.mcr", Frequency::Daily);
        let b = file_entry("/tmp/concurrent-remove-b.mcr", Frequency::Daily);
        assert!(
            run(cron_upsert_script(&a, "/usr/local/bin/openrecorder", 14, 30).unwrap())
                .join()
                .unwrap()
                .success()
        );
        assert!(
            run(cron_upsert_script(&b, "/usr/local/bin/openrecorder", 14, 30).unwrap())
                .join()
                .unwrap()
                .success()
        );
        let mut c = file_entry("/tmp/concurrent-remove-c.mcr", Frequency::Daily);
        c.time = "16:20".into();
        let h_remove = run(cron_remove_script(&a));
        let h_upsert = run(cron_upsert_script(&c, "/usr/local/bin/openrecorder", 16, 20).unwrap());
        assert!(h_remove.join().unwrap().success());
        assert!(h_upsert.join().unwrap().success());
        let text = fs::read_to_string(&cron_file).unwrap();
        assert!(text.contains("/usr/bin/user-backup"), "{text}");
        assert!(!text.contains("concurrent-remove-a.mcr"), "{text}");
        assert!(text.contains("'/tmp/concurrent-remove-b.mcr'"), "{text}");
        assert!(text.contains("'/tmp/concurrent-remove-c.mcr'"), "{text}");
        assert_eq!(text.matches("openrecorder-begin").count(), 2, "{text}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn cron_lock_timeout_aborts_without_touching_crontab() {
        // A lock held past the wait must abort the script BEFORE
        // it reads/installs — proceeding unlocked would clobber
        // the holder's update, and hanging would stall the GUI
        // past the runner's kill. The wait is shortened to 1s in
        // the script copy under test (the real 8s is pinned by
        // `cron_scripts_share_one_advisory_lock`) so this test
        // neither takes 8s nor starves parallel cron tests that
        // share the real lockfile past their own wait.
        let uid = std::process::Command::new("id")
            .arg("-u")
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string());
        let Some(uid) = uid.filter(|u| !u.is_empty()) else {
            return;
        };
        if !std::process::Command::new("sh")
            .args(["-c", "command -v flock"])
            .stdout(std::process::Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
        {
            return;
        }
        let dir = tmpdir("cron_locktimeout");
        let _ = fs::remove_dir_all(&dir);
        let bin = dir.join("bin");
        fs::create_dir_all(&bin).unwrap();
        let cron_file = dir.join("crontab.txt");
        let stub = bin.join("crontab");
        fs::write(
            &stub,
            "#!/bin/sh\nif [ \"$1\" = \"-l\" ]; then cat \"$CRON_FILE\" 2>/dev/null || { echo \"no crontab for user\" >&2; exit 1; }; else cat > \"$CRON_FILE.tmp.$$\" && mv \"$CRON_FILE.tmp.$$\" \"$CRON_FILE\"; fi\n",
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&stub, fs::Permissions::from_mode(0o755)).unwrap();
        }
        fs::write(&cron_file, "0 0 * * * /usr/bin/user-backup\n").unwrap();
        let path = format!(
            "{}:{}",
            bin.display(),
            std::env::var("PATH").unwrap_or_default()
        );
        let m = entry(Frequency::Daily);
        let script = cron_remove_script(&m).replace("flock -w 8", "flock -w 1");
        assert!(script.contains("flock -w 1 9 || { echo"), "{script}");

        let lock_path = format!("/tmp/openrecorder-crontab-{uid}.lock");
        let mut holder = std::process::Command::new("sh")
            .args(["-c", "exec 9<>$1; flock 9; exec sleep 30", "sh", &lock_path])
            .spawn()
            .unwrap();
        std::thread::sleep(StdDuration::from_millis(300));
        let started = std::time::Instant::now();
        let output = std::process::Command::new("sh")
            .args(["-c", &script])
            .env("PATH", &path)
            .env("CRON_FILE", &cron_file)
            .output()
            .unwrap();
        assert!(!output.status.success(), "timed-out lock wait must abort");
        // The abort must say why on stderr: the caller otherwise
        // reports a generic crontab failure and the lock
        // contention behind the retry is invisible.
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("could not acquire the crontab lock"),
            "lock timeout must warn: {stderr}"
        );
        assert!(
            started.elapsed() >= StdDuration::from_millis(900),
            "script must actually wait for the holder, not fail fast"
        );
        assert_eq!(
            fs::read_to_string(&cron_file).unwrap(),
            "0 0 * * * /usr/bin/user-backup\n",
            "aborted script must not touch the crontab"
        );
        holder.kill().unwrap();
        let _ = holder.wait();
        // Once released, the same remove succeeds.
        let status = std::process::Command::new("sh")
            .args(["-c", &cron_remove_script(&m)])
            .env("PATH", &path)
            .env("CRON_FILE", &cron_file)
            .status()
            .unwrap();
        assert!(status.success());
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn cron_unlocked_fallback_warns_and_still_installs() {
        // When the advisory lock cannot be taken at all (here:
        // a symlink planted at the lock path, the same fallback
        // a missing `flock` takes) the script proceeds unlocked
        // so scheduling keeps working — but it must warn on
        // stderr, like the store lock's unlocked fallback,
        // instead of silently re-opening the lost-update race.
        // A stub `id` reporting a private uid keeps the planted
        // lock path clear of the real one parallel tests share.
        let dir = tmpdir("cron_lockfallback");
        let _ = fs::remove_dir_all(&dir);
        let bin = dir.join("bin");
        fs::create_dir_all(&bin).unwrap();
        let cron_file = dir.join("crontab.txt");
        let stub = bin.join("crontab");
        fs::write(
            &stub,
            "#!/bin/sh\nif [ \"$1\" = \"-l\" ]; then cat \"$CRON_FILE\" 2>/dev/null || { echo \"no crontab for user\" >&2; exit 1; }; else cat > \"$CRON_FILE.tmp.$$\" && mv \"$CRON_FILE.tmp.$$\" \"$CRON_FILE\"; fi\n",
        )
        .unwrap();
        let id_stub = bin.join("id");
        fs::write(&id_stub, "#!/bin/sh\necho 999999001\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&stub, fs::Permissions::from_mode(0o755)).unwrap();
            fs::set_permissions(&id_stub, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let lock_path = Path::new("/tmp/openrecorder-crontab-999999001.lock");
        let _ = fs::remove_file(lock_path);
        #[cfg(unix)]
        std::os::unix::fs::symlink("/dev/null", lock_path).unwrap();
        fs::write(&cron_file, "0 0 * * * /usr/bin/user-backup\n").unwrap();
        let path = format!(
            "{}:{}",
            bin.display(),
            std::env::var("PATH").unwrap_or_default()
        );
        let m = entry(Frequency::Daily);
        let script = cron_upsert_script(&m, "/usr/local/bin/openrecorder", 14, 30).unwrap();
        let output = std::process::Command::new("sh")
            .args(["-c", &script])
            .env("PATH", &path)
            .env("CRON_FILE", &cron_file)
            .output()
            .unwrap();
        let _ = fs::remove_file(lock_path);
        assert!(
            output.status.success(),
            "unlocked fallback must still install: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("updating the crontab without the cross-process lock"),
            "unlocked fallback must warn: {stderr}"
        );
        let text = fs::read_to_string(&cron_file).unwrap();
        assert!(text.contains("/usr/bin/user-backup"), "{text}");
        assert!(text.contains("openrecorder-begin"), "{text}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn cron_upsert_script_installs_marker_block() {
        let m = entry(Frequency::Daily);
        let script = cron_upsert_script(&m, "/usr/local/bin/openrecorder", 14, 30).unwrap();
        assert!(
            script.contains("# openrecorder-begin: test.mcr_u20_-_u20_Macro"),
            "{script}"
        );
        assert!(
            script.contains("# openrecorder-end: test.mcr_u20_-_u20_Macro"),
            "{script}"
        );
        assert!(script.contains("30 14 * * *"), "{script}");
        assert!(script.contains("/usr/local/bin/openrecorder"), "{script}");
        assert!(script.contains("/tmp/macros/test.mcr"), "{script}");
        assert!(script.contains("/a /c"), "{script}");
        assert!(script.starts_with(CRON_PATH_SETUP), "{script}");
        assert!(
            script[CRON_PATH_SETUP.len()..].starts_with("lk=/tmp/openrecorder-crontab-"),
            "{script}"
        );
        assert!(script.ends_with("crontab - <$u"), "{script}");
        // No double quotes anywhere in the script — the default
        // `run_argv` naive quoting round-trips it unchanged.
        assert!(!script.contains('"'), "{script}");

        // OneTime installs the self-removal too (three `crontab -l`s:
        // the outer upsert read + the firing line's run-window
        // and missed-window cleanups).
        let m = entry(Frequency::OneTime);
        let script = cron_upsert_script(&m, "/usr/local/bin/openrecorder", 14, 30).unwrap();
        assert!(script.contains("30 14 10 6 *"), "{script}");
        assert_eq!(script.matches("crontab -l").count(), 3, "{script}");
    }

    #[test]
    fn cron_marker_is_injective_over_similar_file_names() {
        // The marker delimits ONE entry's crontab block: two macros
        // whose names differ only in characters the old sanitize map
        // collapsed to `_` (space/underscore/`+`/unicode/double-space)
        // must not share a marker, or installing/removing one
        // schedule deletes the other's block while the applied-spec
        // sidecar still claims both are installed.
        let names = [
            "/tmp/a b.mcr",
            "/tmp/a_b.mcr",
            "/tmp/a+b.mcr",
            "/tmp/a  b.mcr",
            "/tmp/caf\u{e9}.mcr",
            "/tmp/caf_.mcr",
        ];
        let markers: Vec<String> = names
            .iter()
            .map(|n| cron_marker(&file_entry(n, Frequency::Daily)))
            .collect();
        let mut deduped = markers.clone();
        deduped.sort();
        deduped.dedup();
        assert_eq!(deduped.len(), names.len(), "markers collide: {markers:?}");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn cron_blocks_for_similar_names_coexist_and_migrate_legacy() {
        // Functional check with a stub `crontab`: install two
        // schedules whose names used to sanitize to the same marker,
        // confirm both blocks coexist, removing one keeps the other,
        // and a pre-existing legacy-marker block is migrated (not
        // orphaned) on re-install.
        let dir = tmpdir("cron_coexist");
        let _ = fs::remove_dir_all(&dir);
        let bin = dir.join("bin");
        fs::create_dir_all(&bin).unwrap();
        let cron_file = dir.join("crontab.txt");
        let stub = bin.join("crontab");
        fs::write(
            &stub,
            "#!/bin/sh\nif [ \"$1\" = \"-l\" ]; then cat \"$CRON_FILE\" 2>/dev/null || exit 1; else cat > \"$CRON_FILE.tmp\" && mv \"$CRON_FILE.tmp\" \"$CRON_FILE\"; fi\n",
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&stub, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let run_script = |script: &str| {
            let path = format!(
                "{}:{}",
                bin.display(),
                std::env::var("PATH").unwrap_or_default()
            );
            let status = std::process::Command::new("sh")
                .args(["-c", script])
                .env("PATH", path)
                .env("CRON_FILE", &cron_file)
                .status()
                .unwrap();
            assert!(status.success(), "script failed: {script}");
            fs::read_to_string(&cron_file).unwrap_or_default()
        };

        let a = file_entry("/tmp/a b.mcr", Frequency::Daily);
        let mut b = file_entry("/tmp/a_b.mcr", Frequency::Daily);
        b.time = "15:45".into();
        // Seed a legacy-format block for `a` plus an unrelated line.
        fs::write(
            &cron_file,
            "# unrelated\n30 14 * * * '/bin/true'\n\
             # openrecorder-begin: a_b.mcr_-_Macro\n\
             30 14 * * * '/usr/local/bin/openrecorder' '/tmp/a b.mcr' /a /c\n\
             # openrecorder-end: a_b.mcr_-_Macro\n",
        )
        .unwrap();

        let text =
            run_script(&cron_upsert_script(&a, "/usr/local/bin/openrecorder", 14, 30).unwrap());
        assert!(text.contains("# unrelated"), "{text}");
        assert_eq!(text.matches("openrecorder-begin").count(), 1, "{text}");
        assert!(
            !text.contains("a_b.mcr_-_Macro"),
            "legacy block must be migrated, not orphaned: {text}"
        );

        let text =
            run_script(&cron_upsert_script(&b, "/usr/local/bin/openrecorder", 15, 45).unwrap());
        assert_eq!(
            text.matches("openrecorder-begin").count(),
            2,
            "both schedules must coexist: {text}"
        );
        assert!(text.contains("'/tmp/a b.mcr'"), "{text}");
        assert!(text.contains("'/tmp/a_b.mcr'"), "{text}");

        let text = run_script(&cron_remove_script(&a));
        assert_eq!(text.matches("openrecorder-begin").count(), 1, "{text}");
        assert!(!text.contains("'/tmp/a b.mcr'"), "{text}");
        assert!(text.contains("'/tmp/a_b.mcr'"), "{text}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn cron_upsert_does_not_glue_block_onto_unterminated_last_line() {
        // A crontab whose last line lacks a trailing newline (e.g.
        // installed by `printf ... | crontab -`) must survive an
        // upsert intact: without newline normalisation the begin
        // marker glued onto the user's last job line, corrupting
        // its command, and the next upsert/remove range-delete then
        // deleted the user's job along with the block.
        let dir = tmpdir("cron_noeol");
        let _ = fs::remove_dir_all(&dir);
        let bin = dir.join("bin");
        fs::create_dir_all(&bin).unwrap();
        let cron_file = dir.join("crontab.txt");
        let stub = bin.join("crontab");
        fs::write(
            &stub,
            "#!/bin/sh\nif [ \"$1\" = \"-l\" ]; then cat \"$CRON_FILE\" 2>/dev/null || exit 1; else cat > \"$CRON_FILE.tmp\" && mv \"$CRON_FILE.tmp\" \"$CRON_FILE\"; fi\n",
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&stub, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let run_script = |script: &str| {
            let path = format!(
                "{}:{}",
                bin.display(),
                std::env::var("PATH").unwrap_or_default()
            );
            let status = std::process::Command::new("sh")
                .args(["-c", script])
                .env("PATH", path)
                .env("CRON_FILE", &cron_file)
                .status()
                .unwrap();
            assert!(status.success(), "script failed: {script}");
            fs::read_to_string(&cron_file).unwrap_or_default()
        };

        // No trailing newline after the user's only job.
        fs::write(&cron_file, "0 0 * * * /bin/true").unwrap();
        let m = entry(Frequency::Daily);
        let text =
            run_script(&cron_upsert_script(&m, "/usr/local/bin/openrecorder", 14, 30).unwrap());
        assert!(
            text.starts_with("0 0 * * * /bin/true\n# openrecorder-begin: "),
            "user line must stay intact on its own line: {text:?}"
        );
        assert_eq!(text.matches("openrecorder-begin").count(), 1, "{text}");

        // Re-upsert (heal path) and remove must both leave the
        // user's job in place — the range delete may only eat the
        // marker block.
        let text =
            run_script(&cron_upsert_script(&m, "/usr/local/bin/openrecorder", 14, 30).unwrap());
        assert!(text.contains("0 0 * * * /bin/true\n"), "{text:?}");
        assert_eq!(text.matches("openrecorder-begin").count(), 1, "{text}");
        let text = run_script(&cron_remove_script(&m));
        assert_eq!(text, "0 0 * * * /bin/true\n", "{text:?}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn cron_upsert_remove_preserve_lines_after_unterminated_block() {
        // A block whose end marker is missing (hand-edited crontab,
        // truncated copy) must not take the rest of the file with
        // it: the old `sed '/begin/,/end/d'` range delete runs to
        // EOF when no end line exists, so one stray begin comment
        // wiped every user job below it on the next upsert/remove.
        // An unterminated block is preserved verbatim instead —
        // duplicate firing from a hand-broken block is recoverable,
        // silently deleted user jobs are not. A stray begin above a
        // complete block likewise preserves the lines between them
        // while the complete block is still replaced.
        let dir = tmpdir("cron_unterminated");
        let _ = fs::remove_dir_all(&dir);
        let bin = dir.join("bin");
        fs::create_dir_all(&bin).unwrap();
        let cron_file = dir.join("crontab.txt");
        let stub = bin.join("crontab");
        fs::write(
            &stub,
            "#!/bin/sh\nif [ \"$1\" = \"-l\" ]; then cat \"$CRON_FILE\" 2>/dev/null || exit 1; else cat > \"$CRON_FILE.tmp\" && mv \"$CRON_FILE.tmp\" \"$CRON_FILE\"; fi\n",
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&stub, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let run_script = |script: &str| {
            let path = format!(
                "{}:{}",
                bin.display(),
                std::env::var("PATH").unwrap_or_default()
            );
            let status = std::process::Command::new("sh")
                .args(["-c", script])
                .env("PATH", path)
                .env("CRON_FILE", &cron_file)
                .status()
                .unwrap();
            assert!(status.success(), "script failed: {script}");
            fs::read_to_string(&cron_file).unwrap_or_default()
        };
        let m = entry(Frequency::Daily);
        let marker = cron_marker(&m);

        // Unterminated block, user jobs below it: upsert and remove
        // both keep the user jobs.
        fs::write(
            &cron_file,
            format!(
                "# openrecorder-begin: {marker}\n\
                 30 14 * * * '/bin/old'\n\
                 0 0 * * * /usr/bin/user-backup\n\
                 15 3 * * * /usr/bin/user-job2\n"
            ),
        )
        .unwrap();
        let text =
            run_script(&cron_upsert_script(&m, "/usr/local/bin/openrecorder", 14, 30).unwrap());
        assert!(text.contains("0 0 * * * /usr/bin/user-backup\n"), "{text}");
        assert!(text.contains("15 3 * * * /usr/bin/user-job2\n"), "{text}");
        assert!(text.contains("'/tmp/macros/test.mcr'"), "{text}");

        fs::write(
            &cron_file,
            format!(
                "# openrecorder-begin: {marker}\n\
                 0 0 * * * /usr/bin/user-backup\n"
            ),
        )
        .unwrap();
        let text = run_script(&cron_remove_script(&m));
        assert!(text.contains("0 0 * * * /usr/bin/user-backup\n"), "{text}");

        // Stray begin, user job, then a complete block: the user
        // job survives and the complete (stale) block is replaced.
        fs::write(
            &cron_file,
            format!(
                "# openrecorder-begin: {marker}\n\
                 0 0 * * * /usr/bin/user-backup\n\
                 # openrecorder-begin: {marker}\n\
                 30 14 * * * '/bin/old'\n\
                 # openrecorder-end: {marker}\n\
                 15 3 * * * /usr/bin/user-job2\n"
            ),
        )
        .unwrap();
        let text =
            run_script(&cron_upsert_script(&m, "/usr/local/bin/openrecorder", 14, 30).unwrap());
        assert!(text.contains("0 0 * * * /usr/bin/user-backup\n"), "{text}");
        assert!(text.contains("15 3 * * * /usr/bin/user-job2\n"), "{text}");
        assert!(!text.contains("'/bin/old'"), "stale block replaced: {text}");
        assert!(text.contains("'/tmp/macros/test.mcr'"), "{text}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn cron_upsert_preserves_user_lines_inside_block() {
        // A heal/re-schedule replaces the app-owned job lines,
        // but the user's comment/environment lines inside the
        // block (e.g. `DISPLAY` for the macro) survive in place
        // relative to the job, other entries' blocks and user
        // jobs outside the block are untouched, and re-upserting
        // does not duplicate the preserved lines. A commented-out
        // job line is not preserved: explicit upsert re-enables.
        // A block saved with CRLF endings / trailing blanks on
        // the markers is still replaced, not duplicated.
        let dir = tmpdir("cron_preserve_extras");
        let _ = fs::remove_dir_all(&dir);
        let bin = dir.join("bin");
        fs::create_dir_all(&bin).unwrap();
        let cron_file = dir.join("crontab.txt");
        let stub = bin.join("crontab");
        fs::write(
            &stub,
            "#!/bin/sh\nif [ \"$1\" = \"-l\" ]; then cat \"$CRON_FILE\" 2>/dev/null || exit 1; else cat > \"$CRON_FILE.tmp\" && mv \"$CRON_FILE.tmp\" \"$CRON_FILE\"; fi\n",
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&stub, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let run_script = |script: &str| {
            let path = format!(
                "{}:{}",
                bin.display(),
                std::env::var("PATH").unwrap_or_default()
            );
            let status = std::process::Command::new("sh")
                .args(["-c", script])
                .env("PATH", path)
                .env("CRON_FILE", &cron_file)
                .status()
                .unwrap();
            assert!(status.success(), "script failed: {script}");
            fs::read_to_string(&cron_file).unwrap_or_default()
        };
        let m = entry(Frequency::Daily);
        let marker = cron_marker(&m);
        let other = file_entry("/tmp/other.mcr", Frequency::Daily);
        let other_marker = cron_marker(&other);
        fs::write(
            &cron_file,
            format!(
                "0 0 * * * /usr/bin/user-backup\n\
                 # openrecorder-begin: {marker}\n\
                 # my note\n\
                 DISPLAY=:0\n\
                 30 14 * * * '/bin/old'\n\
                 # after note\n\
                 FOO=bar\n\
                 # openrecorder-end: {marker}\n\
                 15 3 * * * /usr/bin/user-job2\n\
                 # openrecorder-begin: {other_marker}\n\
                 30 14 * * * '/bin/other'\n\
                 # openrecorder-end: {other_marker}\n"
            ),
        )
        .unwrap();
        let script = cron_upsert_script(&m, "/usr/local/bin/openrecorder", 14, 30).unwrap();
        let text = run_script(&script);
        assert!(text.contains("0 0 * * * /usr/bin/user-backup\n"), "{text}");
        assert!(text.contains("15 3 * * * /usr/bin/user-job2\n"), "{text}");
        assert!(text.contains("'/bin/other'"), "other block touched: {text}");
        assert!(!text.contains("'/bin/old'"), "stale job kept: {text}");
        let pos = |needle: &str| {
            text.find(needle)
                .unwrap_or_else(|| panic!("{needle} in {text}"))
        };
        assert!(pos("# my note") < pos("DISPLAY=:0"), "{text}");
        assert!(pos("DISPLAY=:0") < pos("'/tmp/macros/test.mcr'"), "{text}");
        assert!(
            pos("'/tmp/macros/test.mcr'") < pos("# after note"),
            "{text}"
        );
        assert!(pos("# after note") < pos("FOO=bar"), "{text}");
        assert!(
            pos("FOO=bar") < pos(&format!("# openrecorder-end: {marker}")),
            "{text}"
        );
        // Re-upsert: preserved lines appear exactly once.
        let text = run_script(&script);
        assert_eq!(text.matches("# my note").count(), 1, "{text}");
        assert_eq!(text.matches("DISPLAY=:0").count(), 1, "{text}");
        assert_eq!(text.matches("openrecorder-begin").count(), 2, "{text}");

        // Disabled block: explicit upsert re-enables, drops the
        // commented job, keeps the note/environment lines.
        fs::write(
            &cron_file,
            format!(
                "# openrecorder-begin: {marker}\n\
                 # my note\n\
                 DISPLAY=:0\n\
                 # 30 14 * * * '/bin/old'\n\
                 # openrecorder-end: {marker}\n"
            ),
        )
        .unwrap();
        let text = run_script(&script);
        assert!(text.contains("'/tmp/macros/test.mcr'"), "{text}");
        assert!(!text.contains("'/bin/old'"), "commented job kept: {text}");
        assert!(text.contains("# my note"), "{text}");
        assert!(text.contains("DISPLAY=:0"), "{text}");
        assert!(!cron_block_disabled(&text, &m), "{text}");

        // CRLF + trailing blanks on the markers: replaced once,
        // not duplicated, user job kept.
        fs::write(
            &cron_file,
            format!(
                "0 0 * * * /usr/bin/user-backup\r\n\
                 # openrecorder-begin: {marker}  \r\n\
                 30 14 * * * '/bin/old'\r\n\
                 # openrecorder-end: {marker}\t\r\n"
            ),
        )
        .unwrap();
        let text = run_script(&script);
        assert_eq!(text.matches("openrecorder-begin").count(), 1, "{text:?}");
        assert!(!text.contains("'/bin/old'"), "{text:?}");
        assert!(text.contains("/usr/bin/user-backup"), "{text:?}");
        let text = run_script(&script);
        assert_eq!(text.matches("openrecorder-begin").count(), 1, "{text:?}");

        // Remove deletes the whole block, user lines included,
        // and leaves outside jobs alone.
        fs::write(
            &cron_file,
            format!(
                "0 0 * * * /usr/bin/user-backup\n\
                 # openrecorder-begin: {marker}\n\
                 # my note\n\
                 DISPLAY=:0\n\
                 30 14 * * * '/bin/old'\n\
                 # openrecorder-end: {marker}\n"
            ),
        )
        .unwrap();
        let text = run_script(&cron_remove_script(&m));
        assert_eq!(text, "0 0 * * * /usr/bin/user-backup\n", "{text:?}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn cron_scripts_abort_instead_of_clobbering_on_read_or_filter_failure() {
        // The read/filter/install steps used to be one pipeline
        // (`crontab -l 2>/dev/null | awk ... | crontab -`), whose
        // exit status is the install's alone: a `crontab -l`
        // failure other than "no crontab yet" (spool unreadable)
        // or an `awk`/`grep` failure installed only the new block
        // — or an empty crontab, on remove/self-delete — over
        // every unrelated user job, and still reported success.
        // Each step is now checked before anything is installed.
        let dir = tmpdir("cron_clobber");
        let _ = fs::remove_dir_all(&dir);
        let bin = dir.join("bin");
        fs::create_dir_all(&bin).unwrap();
        let cron_file = dir.join("crontab.txt");
        let stub = bin.join("crontab");
        fs::write(
            &stub,
            "#!/bin/sh\n\
             if [ \"$1\" = \"-l\" ]; then\n\
             case \"$CRON_MODE\" in\n\
             none) echo \"no crontab for tester\" >&2; exit 1 ;;\n\
             prefixed) echo \"crontab: no crontab for tester\" >&2; exit 1 ;;\n\
             busybox) echo \"crontab: can't open '/var/spool/cron/crontabs/tester': No such file or directory\" >&2; exit 1 ;;\n\
             denied) echo \"crontab: can't open '/var/spool/cron/crontabs/tester': Permission denied\" >&2; exit 1 ;;\n\
             perror) echo \"/var/spool/cron/crontabs/tester: Permission denied\" >&2; exit 1 ;;\n\
             notallowed) echo \"You (tester) are not allowed to use this program (crontab)\" >&2; exit 1 ;;\n\
             trickypath) echo \"crontab: can't open '/var/spool/cron/crontabs/no such file': Permission denied\" >&2; exit 1 ;;\n\
             trickyuser) echo \"/var/spool/cron/no crontab for tester: Permission denied\" >&2; exit 1 ;;\n\
             partial) cat \"$CRON_FILE\"; echo \"no crontab for tester\" >&2; exit 1 ;;\n\
             *) cat \"$CRON_FILE\" ;;\n\
             esac\n\
             else cat > \"$CRON_FILE.tmp\" && mv \"$CRON_FILE.tmp\" \"$CRON_FILE\"; fi\n",
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&stub, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let run = |script: &str, mode: &str| {
            let path = format!(
                "{}:{}",
                bin.display(),
                std::env::var("PATH").unwrap_or_default()
            );
            let status = std::process::Command::new("sh")
                .args(["-c", script])
                .env("PATH", path)
                .env("CRON_FILE", &cron_file)
                .env("CRON_MODE", mode)
                .status()
                .unwrap();
            (
                status.success(),
                fs::read_to_string(&cron_file).unwrap_or_default(),
            )
        };
        let m = entry(Frequency::Daily);
        let upsert = cron_upsert_script(&m, "/usr/local/bin/openrecorder", 14, 30).unwrap();
        let remove = cron_remove_script(&m);
        let seed = "0 0 * * * /usr/bin/user-backup\n";

        // Unreadable existing crontab: upsert and remove both
        // fail and leave the user's jobs exactly as they were.
        // Every real-failure wording aborts, including the ones
        // whose spool path merely contains the "none yet" words
        // (`trickypath`/`trickyuser` — the old unanchored
        // substring match treated those as empty and clobbered)
        // and a failure that still printed a partial listing
        // (`partial` — the empty-stdout guard).
        for mode in [
            "denied",
            "perror",
            "notallowed",
            "trickypath",
            "trickyuser",
            "partial",
        ] {
            for script in [&upsert, &remove] {
                fs::write(&cron_file, seed).unwrap();
                let (ok, text) = run(script, mode);
                assert!(!ok, "{mode} read must fail: {script}");
                assert_eq!(text, seed, "user jobs must survive {mode}: {script}");
            }
        }

        // Filter failure: same, for both scripts.
        let awk_stub = bin.join("awk");
        fs::write(&awk_stub, "#!/bin/sh\nexit 2\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&awk_stub, fs::Permissions::from_mode(0o755)).unwrap();
        }
        for script in [&upsert, &remove] {
            fs::write(&cron_file, seed).unwrap();
            let (ok, text) = run(script, "ok");
            assert!(!ok, "failed filter must fail: {script}");
            assert_eq!(text, seed, "user jobs must survive: {script}");
        }
        let _ = fs::remove_file(&awk_stub);

        // No crontab yet is the one empty-read case, in each
        // wording the field prints (bare, `crontab: `-prefixed,
        // BusyBox can't-open): upsert installs the block, remove
        // succeeds without installing an empty crontab over
        // anything.
        for mode in ["none", "prefixed", "busybox"] {
            fs::write(&cron_file, seed).unwrap();
            let (ok, text) = run(&upsert, mode);
            assert!(ok, "first install ({mode}) must succeed");
            assert!(text.contains("openrecorder-begin"), "{text}");
            fs::write(&cron_file, seed).unwrap();
            let (ok, text) = run(&remove, mode);
            assert!(ok, "removing with no crontab ({mode}) is already-removed");
            assert_eq!(text, seed, "nothing may be installed ({mode}): {text}");
        }

        // OneTime self-deletion: a `grep` error (exit 2, not the
        // exit-1 "no lines survive") leaves the whole crontab —
        // block and user job — untouched for the heal to retry;
        // with a working grep the block goes and the job stays.
        let once = entry(Frequency::OneTime);
        let marker = cron_marker(&once);
        let block_seed = format!(
            "{seed}# openrecorder-begin: {marker}\n\
             30 14 10 6 * placeholder # openrecorder-onetime: {marker}\n\
             # openrecorder-end: {marker}\n"
        );
        let cmd = cron_command_at(
            &once,
            "/bin/true",
            &marker,
            Local::now().naive_local() - Duration::days(2),
        );
        let grep_stub = bin.join("grep");
        fs::write(&grep_stub, "#!/bin/sh\nexit 2\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&grep_stub, fs::Permissions::from_mode(0o755)).unwrap();
        }
        fs::write(&cron_file, &block_seed).unwrap();
        let (_, text) = run(&cmd, "ok");
        assert_eq!(text, block_seed, "grep failure must not clobber");
        let _ = fs::remove_file(&grep_stub);
        let (ok, text) = run(&cmd, "ok");
        assert!(ok, "self-delete must succeed: {cmd}");
        assert_eq!(text, seed, "block gone, user job kept: {text}");

        // The self-deletion's own "none yet" recognition: the
        // BusyBox wording means the block is already gone
        // (success, nothing installed), while a real read
        // failure leaves the crontab untouched and reports
        // failure instead of installing the filtered remainder
        // over the user's jobs.
        fs::write(&cron_file, &block_seed).unwrap();
        let (ok, text) = run(&cmd, "busybox");
        assert!(ok, "self-delete with no crontab is already-gone: {cmd}");
        assert_eq!(text, block_seed, "nothing may be installed: {text}");
        fs::write(&cron_file, &block_seed).unwrap();
        let (ok, text) = run(&cmd, "denied");
        assert!(!ok, "self-delete denied read must fail: {cmd}");
        assert_eq!(text, block_seed, "user jobs must survive: {text}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn cron_scripts_work_with_minimal_path() {
        // The scripts shell out to `id`/`flock`/`mktemp`/`rm`/
        // `crontab`/`grep`/`awk` (and the guarded cron lines to
        // `date`), all resolved through the inherited `PATH`. A
        // GUI launched with a minimal `PATH` (desktop session,
        // systemd unit) or a crontab whose own `PATH=` line omits
        // the system directories made every lookup fail: upsert/
        // remove aborted before installing (safe, but scheduling
        // never worked), and a OneTime line's failed `date` left
        // `now` empty so neither guard branch ran — no fire, no
        // self-deletion, block leaked. `CRON_PATH_SETUP` appends
        // the system directories (inherited entries stay first,
        // so a profile-only `crontab` still resolves) and the
        // scripts are spawned as `/bin/sh`.
        let m = entry(Frequency::Daily);
        let upsert = cron_upsert_script(&m, "/usr/local/bin/openrecorder", 14, 30).unwrap();
        let remove = cron_remove_script(&m);
        for script in [&upsert, &remove] {
            assert!(script.starts_with(CRON_PATH_SETUP), "{script}");
            assert!(!script.contains('"'), "naive quoting: {script}");
        }
        // An unset/empty PATH must not yield a leading empty
        // entry (the shell reads it as the current directory).
        assert!(
            CRON_PATH_SETUP.contains("${PATH:+$PATH:}"),
            "{CRON_PATH_SETUP}"
        );
        assert!(!CRON_PATH_SETUP.contains("PATH=:"), "{CRON_PATH_SETUP}");
        let once_cmd = cron_command(&entry(Frequency::OneTime), "/bin/true", "x");
        assert!(once_cmd.starts_with(CRON_PATH_SETUP), "{once_cmd}");
        let daily_cmd = cron_command(&m, "/bin/true", "x");
        assert!(daily_cmd.starts_with(CRON_PATH_SETUP), "{daily_cmd}");

        // Behaviour: PATH contains ONLY the stub directory — no
        // system directories at all. The stub `crontab` itself
        // needs `cat`/`mv`, so this also pins the `export`.
        let in_system_dirs = |tool: &str| {
            ["/usr/local/bin", "/usr/bin", "/bin"]
                .iter()
                .any(|d| Path::new(d).join(tool).exists())
        };
        if !["mktemp", "grep", "awk", "date"]
            .iter()
            .all(|t| in_system_dirs(t))
        {
            return; // tools live outside the system dirs on this host
        }
        let dir = tmpdir("cron_minpath");
        let _ = fs::remove_dir_all(&dir);
        let bin = dir.join("bin");
        fs::create_dir_all(&bin).unwrap();
        let cron_file = dir.join("crontab.txt");
        let ran_file = dir.join("ran.txt");
        let stub = bin.join("crontab");
        fs::write(
            &stub,
            "#!/bin/sh\n\
             if [ \"$1\" = \"-l\" ]; then\n\
             case \"$CRON_MODE\" in\n\
             none) echo \"no crontab for tester\" >&2; exit 1 ;;\n\
             *) cat \"$CRON_FILE\" ;;\n\
             esac\n\
             else cat > \"$CRON_FILE.tmp\" && mv \"$CRON_FILE.tmp\" \"$CRON_FILE\"; fi\n",
        )
        .unwrap();
        let exe = bin.join("openrecorder-stub");
        fs::write(&exe, "#!/bin/sh\ntouch \"$RAN_FILE\"\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&stub, fs::Permissions::from_mode(0o755)).unwrap();
            fs::set_permissions(&exe, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let run = |script: &str, mode: &str| {
            let status = std::process::Command::new("/bin/sh")
                .args(["-c", script])
                .env("PATH", &bin)
                .env("CRON_FILE", &cron_file)
                .env("CRON_MODE", mode)
                .env("RAN_FILE", &ran_file)
                .status()
                .unwrap();
            (
                status.success(),
                fs::read_to_string(&cron_file).unwrap_or_default(),
            )
        };
        let seed = "0 0 * * * /usr/bin/user-backup\n";

        // Upsert then remove, existing user job preserved both ways.
        fs::write(&cron_file, seed).unwrap();
        let (ok, text) = run(&upsert, "ok");
        assert!(ok, "upsert with minimal PATH must succeed: {text}");
        assert!(text.contains(seed), "user job kept: {text}");
        assert!(text.contains("openrecorder-begin"), "{text}");
        let (ok, text) = run(&remove, "ok");
        assert!(ok, "remove with minimal PATH must succeed: {text}");
        assert_eq!(text, seed, "block gone, user job kept: {text}");

        // First install (the `grep` "no crontab" check included)
        // and already-removed, still with minimal PATH.
        fs::write(&cron_file, seed).unwrap();
        let (ok, text) = run(&upsert, "none");
        assert!(ok, "first install with minimal PATH: {text}");
        assert!(text.contains("openrecorder-begin"), "{text}");
        fs::write(&cron_file, seed).unwrap();
        let (ok, text) = run(&remove, "none");
        assert!(ok, "remove with no crontab, minimal PATH");
        assert_eq!(text, seed, "nothing may be installed: {text}");

        // OneTime fire under cron's sparse PATH: `date` guard
        // runs the macro, then the self-deletion removes only
        // the block.
        let once = entry(Frequency::OneTime);
        let marker = cron_marker(&once);
        fs::write(
            &cron_file,
            format!(
                "{seed}# openrecorder-begin: {marker}\n\
                 30 14 10 6 * placeholder # openrecorder-onetime: {marker}\n\
                 # openrecorder-end: {marker}\n"
            ),
        )
        .unwrap();
        let cmd = cron_command_at(
            &once,
            &exe.to_string_lossy(),
            &marker,
            Local::now().naive_local() - Duration::hours(1),
        );
        let (ok, text) = run(&cmd, "ok");
        assert!(ok, "OneTime fire with minimal PATH: {cmd}");
        assert!(ran_file.exists(), "macro must run: {text}");
        assert_eq!(text, seed, "block gone, user job kept: {text}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn register_drops_duplicate_task_entries() {
        // A store carrying duplicate task-name entries (hand-edited,
        // or written before the upsert key became the task name) must
        // not keep a stale duplicate behind a re-registration: the
        // duplicate's spec differs from the applied marker, so the
        // next apply_all would re-apply the OLD schedule over the new
        // one on every startup.
        let dir = tmpdir("reg_dup");
        let path = dir.join("scheduled.json");
        let mut store = ScheduledMacros::at_path(path);
        let mut stale = file_entry("/tmp/old/test.mcr", Frequency::Daily);
        stale.time = "08:00".into();
        store
            .all
            .push(file_entry("/tmp/other.mcr", Frequency::Daily));
        store.all.push(stale);
        let mut stale2 = file_entry("/tmp/older/test.mcr", Frequency::Weekly);
        stale2.time = "07:00".into();
        store.all.push(stale2);

        let env = test_env(Rec::default(), dir.join("LaunchAgents"));
        let mut fresh = file_entry("/tmp/new/test.mcr", Frequency::Monthly);
        fresh.time = "09:30".into();
        store.register(&fresh, &env);

        let same_task: Vec<_> = store
            .all
            .iter()
            .filter(|e| task_name(e) == task_name(&fresh))
            .collect();
        assert_eq!(same_task.len(), 1, "{:?}", store.all);
        assert_eq!(same_task[0].time, "09:30");
        assert_eq!(store.all.len(), 2, "unrelated entry kept: {:?}", store.all);
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn apply_all_skips_superseded_duplicate_entries() {
        // Duplicate task-name entries already on disk: only the last
        // one may apply. Applying both flip-flops the applied-spec
        // marker, so every startup re-installs both and the stale
        // first entry wins over a fresh re-registration.
        let dir = tmpdir("apply_all_dup");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("a")).unwrap();
        fs::create_dir_all(dir.join("b")).unwrap();
        let fa = dir.join("a").join("test.mcr");
        let fb = dir.join("b").join("test.mcr");
        fs::write(&fa, "DELAY : 1\n").unwrap();
        fs::write(&fb, "DELAY : 1\n").unwrap();

        let rec = Rec::default();
        let env = test_env(rec.clone(), dir.join("LaunchAgents"));
        let mut store = ScheduledMacros::at_path(dir.join("scheduled.json"));
        let mut stale = file_entry(&fa.to_string_lossy(), Frequency::Daily);
        stale.time = "08:00".into();
        let mut fresh = file_entry(&fb.to_string_lossy(), Frequency::Daily);
        fresh.time = "09:30".into();
        store.all.push(stale);
        store.all.push(fresh);

        store.apply_all(&env);
        assert_eq!(rec.calls().len(), 1, "only the last duplicate applies");
        assert!(rec.calls()[0].1.contains("30 9 * * *"), "{:?}", rec.calls());
        // The displaced duplicate is pruned from the store (and
        // the saved file), not just skipped: leaving it behind
        // resurrected its stale schedule if the winner ever left
        // the store.
        assert_eq!(store.all.len(), 1, "duplicate pruned: {:?}", store.all);
        assert_eq!(store.all[0].file, fb.to_string_lossy());
        let disk = fs::read_to_string(dir.join("scheduled.json")).unwrap();
        assert!(
            disk.contains("09:30") && !disk.contains("08:00"),
            "saved store keeps only the winner: {disk}"
        );
        // Second startup: marker already covers the winner and no
        // duplicate remains — no flip-flop re-installs.
        store.apply_all(&env);
        assert_eq!(rec.calls().len(), 1, "no flip-flop on later startups");
        let _ = fs::remove_dir_all(&dir);
    }

    /// A store already carrying the same file under two spellings
    /// (registered before same-file identity, or hand-edited):
    /// only the last entry applies at startup, even though the
    /// basenames — and thus the OS task names — differ.
    #[cfg(target_os = "linux")]
    #[test]
    fn apply_all_skips_superseded_same_file_spellings() {
        let dir = tmpdir("apply_all_same_file");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let real = dir.join("real.mcr");
        fs::write(&real, "DELAY : 1\n").unwrap();
        let alias = dir.join("alias.mcr");
        std::os::unix::fs::symlink(&real, &alias).unwrap();

        let rec = Rec::default();
        let env = test_env(rec.clone(), dir.join("LaunchAgents"));
        let mut store = ScheduledMacros::at_path(dir.join("scheduled.json"));
        let mut stale = file_entry(&real.to_string_lossy(), Frequency::Daily);
        stale.time = "08:00".into();
        let mut fresh = file_entry(&alias.to_string_lossy(), Frequency::Daily);
        fresh.time = "09:30".into();
        store.all.push(stale.clone());
        store.all.push(fresh.clone());

        store.apply_all(&env);
        // Only the last spelling applies; the superseded spelling
        // is never installed, only removed (it may carry a legacy
        // registration with no marker — see the removal tests).
        assert_eq!(rec.calls().len(), 2, "{:?}", rec.calls());
        assert!(rec.calls()[0].1.contains("30 9 * * *"), "{:?}", rec.calls());
        assert_eq!(rec.calls()[1].1, cron_remove_script(&stale));
        assert_eq!(store.all.len(), 1, "superseded spelling pruned");
        assert_eq!(store.all[0].file, alias.to_string_lossy());
        let _ = fs::remove_dir_all(&dir);
    }

    /// The superseded spelling above may already have its OWN OS
    /// task installed (both spellings registered before same-file
    /// identity): skipping it in `apply_all` left that task firing
    /// at the stale schedule alongside the winner's. Startup must
    /// remove the stale registration — exactly once (removal
    /// leaves a tombstone marker, so later startups stay quiet)
    /// — while
    /// leaving the winner's registration untouched.
    #[cfg(target_os = "linux")]
    #[test]
    fn apply_all_removes_superseded_same_file_registration_once() {
        let dir = tmpdir("apply_all_same_file_remove");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let real = dir.join("real.mcr");
        fs::write(&real, "DELAY : 1\n").unwrap();
        let alias = dir.join("alias.mcr");
        std::os::unix::fs::symlink(&real, &alias).unwrap();

        let rec = Rec::default();
        let env = test_env(rec.clone(), dir.join("LaunchAgents"));
        let mut store = ScheduledMacros::at_path(dir.join("scheduled.json"));
        let mut stale = file_entry(&real.to_string_lossy(), Frequency::Daily);
        stale.time = "08:00".into();
        let mut fresh = file_entry(&alias.to_string_lossy(), Frequency::Daily);
        fresh.time = "09:30".into();
        // Both registrations installed (block + marker each), as a
        // pre-identity build left them.
        assert_eq!(store.apply(&stale, &env), ApplyOutcome::Applied);
        assert_eq!(store.apply(&fresh, &env), ApplyOutcome::Applied);
        store.all.push(stale.clone());
        store.all.push(fresh.clone());
        let before = rec.calls().len();

        store.apply_all(&env);
        let calls = rec.calls();
        assert_eq!(
            calls.len(),
            before + 1,
            "exactly the stale removal runs: {:?}",
            &calls[before..]
        );
        assert_eq!(calls[before].1, cron_remove_script(&stale));
        assert_eq!(store.all.len(), 1, "superseded entry pruned");
        assert_eq!(store.all[0].file, fresh.file);
        // Second startup: no duplicate remains and the winner's
        // spec is current — no repeat delete, no re-install.
        store.apply_all(&env);
        assert_eq!(rec.calls().len(), before + 1, "{:?}", rec.calls());
        let _ = fs::remove_dir_all(&dir);
    }

    /// Legacy variant of the removal above: the superseded
    /// spelling's registration predates the applied-spec marker,
    /// so no marker exists for it. Startup must still remove it
    /// (once — the entry is pruned from the store), and the
    /// tombstone left behind must not make an identical entry
    /// re-added later look already applied.
    #[cfg(target_os = "linux")]
    #[test]
    fn apply_all_removes_legacy_superseded_registration_without_marker_once() {
        let dir = tmpdir("apply_all_same_file_legacy");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let real = dir.join("real.mcr");
        fs::write(&real, "DELAY : 1\n").unwrap();
        let alias = dir.join("alias.mcr");
        std::os::unix::fs::symlink(&real, &alias).unwrap();

        let rec = Rec::default();
        let env = test_env(rec.clone(), dir.join("LaunchAgents"));
        let mut store = ScheduledMacros::at_path(dir.join("scheduled.json"));
        let mut stale = file_entry(&real.to_string_lossy(), Frequency::Daily);
        stale.time = "08:00".into();
        let mut fresh = file_entry(&alias.to_string_lossy(), Frequency::Daily);
        fresh.time = "09:30".into();
        // Only the winner was ever applied by a marker-recording
        // build; the stale registration is legacy (block installed,
        // no marker). The stub runner cannot show the block, so
        // the removal call itself is the observable.
        assert_eq!(store.apply(&fresh, &env), ApplyOutcome::Applied);
        assert!(store.applied_marker(&task_name(&stale)).is_none());
        store.all.push(stale.clone());
        store.all.push(fresh.clone());
        let before = rec.calls().len();

        store.apply_all(&env);
        let calls = rec.calls();
        assert_eq!(
            calls.len(),
            before + 1,
            "exactly the legacy removal runs: {:?}",
            &calls[before..]
        );
        assert_eq!(calls[before].1, cron_remove_script(&stale));
        // The superseded entry is pruned from the store and the
        // saved file, so it cannot resurrect at its stale
        // schedule if the winner later leaves the store; the
        // tombstone marker remains so an identical entry re-added
        // by hand is not dedup-skipped behind it.
        assert_eq!(store.all.len(), 1, "superseded entry pruned");
        assert_eq!(store.all[0].file, fresh.file);
        let disk = fs::read_to_string(dir.join("scheduled.json")).unwrap();
        assert!(
            disk.contains("alias.mcr") && !disk.contains("real.mcr"),
            "saved store keeps only the winner: {disk}"
        );
        assert!(
            store
                .applied_marker(&task_name(&stale))
                .is_some_and(|m| m.ends_with(SUPERSEDED_REMOVED_SUFFIX)),
            "tombstone recorded"
        );
        // Second startup: no duplicate remains, winner current —
        // no repeat delete, no re-install.
        store.apply_all(&env);
        assert_eq!(rec.calls().len(), before + 1, "{:?}", rec.calls());
        let _ = fs::remove_dir_all(&dir);
    }

    /// A superseded removal the backend cannot confirm (no
    /// `crontab` binary) must not tombstone: the stale block may
    /// still be installed, so the next startup retries instead
    /// of leaving it firing alongside the winner forever.
    #[cfg(target_os = "linux")]
    #[test]
    fn apply_all_retries_failed_superseded_removal() {
        let dir = tmpdir("apply_all_same_file_retry");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let real = dir.join("real.mcr");
        fs::write(&real, "DELAY : 1\n").unwrap();
        let alias = dir.join("alias.mcr");
        std::os::unix::fs::symlink(&real, &alias).unwrap();

        let rec = Rec::default();
        let env = test_env(rec.clone(), dir.join("LaunchAgents"));
        let mut store = ScheduledMacros::at_path(dir.join("scheduled.json"));
        let stale = file_entry(&real.to_string_lossy(), Frequency::Daily);
        let fresh = file_entry(&alias.to_string_lossy(), Frequency::Daily);
        // Winner current, so the failing runner below only ever
        // sees the superseded removal.
        assert_eq!(store.apply(&fresh, &env), ApplyOutcome::Applied);
        store.all.push(stale.clone());
        store.all.push(fresh.clone());

        let failing = StatusRec {
            rec: Rec::default(),
            status: Some(false),
        };
        let failing_env = test_env(failing.clone(), dir.join("LaunchAgents"));
        store.apply_all(&failing_env);
        store.apply_all(&failing_env);
        let calls = failing.calls();
        assert_eq!(calls.len(), 2, "removal retried each startup: {calls:?}");
        assert!(calls.iter().all(|c| c.1 == cron_remove_script(&stale)));
        assert!(
            store.applied_marker(&task_name(&stale)).is_none(),
            "no tombstone for an unconfirmed removal"
        );
        assert_eq!(
            store.all.len(),
            2,
            "unconfirmed removal keeps the duplicate entry for retry"
        );
        // A later startup with a working backend completes the
        // removal and prunes the duplicate.
        store.apply_all(&env);
        assert_eq!(store.all.len(), 1, "duplicate pruned after retry");
        assert_eq!(store.all[0].file, fresh.file);
        let _ = fs::remove_dir_all(&dir);
    }

    /// A recorded registration whose macro file was renamed /
    /// deleted: the dedup gate skips the unchanged entry before
    /// `apply` can warn, so the gate-skip warning is the only
    /// startup signal that the OS task now fires at a dead path.
    /// No registration on record, or the file present, stays quiet.
    #[cfg(target_os = "linux")]
    #[test]
    fn apply_all_gate_skip_warns_for_missing_file_with_registration() {
        let dir = tmpdir("apply_all_missing_file");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let mcr = dir.join("test.mcr");
        fs::write(&mcr, "DELAY : 1\n").unwrap();

        let rec = Rec::default();
        let env = test_env(rec.clone(), dir.join("LaunchAgents"));
        let store = ScheduledMacros::at_path(dir.join("scheduled.json"));
        let m = file_entry(&mcr.to_string_lossy(), Frequency::Daily);
        assert_eq!(store.apply(&m, &env), ApplyOutcome::Applied);
        assert!(
            store
                .apply_all_gate_skip_warning(&m, &env, Some(true))
                .is_none(),
            "file present: quiet"
        );

        fs::remove_file(&mcr).unwrap();
        let warning = store
            .apply_all_gate_skip_warning(&m, &env, Some(false))
            .expect("missing file with a recorded registration warns");
        assert!(warning.contains("macro file not found"), "{warning}");
        // The startup path itself neither re-registers nor removes
        // the registration — the file may only be temporarily gone.
        let mut loaded = ScheduledMacros::at_path(dir.join("scheduled.json"));
        loaded.all.push(m.clone());
        let before = rec.calls().len();
        loaded.apply_all(&env);
        assert_eq!(rec.calls().len(), before, "{:?}", rec.calls());

        // Never registered: nothing fires at the dead path, quiet.
        let unregistered = ScheduledMacros::at_path(dir.join("other.json"));
        assert!(unregistered
            .apply_all_gate_skip_warning(&m, &env, Some(false))
            .is_none());
        // Unverifiable presence (dead share / probe budget) is
        // not a proven-missing file: no "not found" guess.
        assert!(store.apply_all_gate_skip_warning(&m, &env, None).is_none());
        let _ = fs::remove_dir_all(&dir);
    }

    /// Slot guard for the removal above: when a later entry shares
    /// the superseded entry's task name (same basename, different
    /// file), that task is the later entry's registration and must
    /// NOT be removed, even though an even later entry also
    /// supersedes the stale one by file identity.
    #[cfg(target_os = "linux")]
    #[test]
    fn apply_all_keeps_superseded_registration_whose_slot_was_taken() {
        let dir = tmpdir("apply_all_same_file_slot");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("other")).unwrap();
        let real = dir.join("real.mcr");
        fs::write(&real, "DELAY : 1\n").unwrap();
        let alias = dir.join("alias.mcr");
        std::os::unix::fs::symlink(&real, &alias).unwrap();
        let other_alias = dir.join("other").join("alias.mcr");
        fs::write(&other_alias, "DELAY : 1\n").unwrap();

        let rec = Rec::default();
        let env = test_env(rec.clone(), dir.join("LaunchAgents"));
        let mut store = ScheduledMacros::at_path(dir.join("scheduled.json"));
        // Stale: same file as `fresh`, same task name as `other`.
        let stale = file_entry(&alias.to_string_lossy(), Frequency::Daily);
        let fresh = file_entry(&real.to_string_lossy(), Frequency::Daily);
        let other = file_entry(&other_alias.to_string_lossy(), Frequency::Weekly);
        for e in [&stale, &fresh, &other] {
            assert_eq!(store.apply(e, &env), ApplyOutcome::Applied);
        }
        let (fresh_file, other_file) = (fresh.file.clone(), other.file.clone());
        store.all = vec![stale, fresh, other];
        let before = rec.calls().len();

        store.apply_all(&env);
        assert_eq!(
            rec.calls().len(),
            before,
            "no removal or re-install: {:?}",
            &rec.calls()[before..]
        );
        // The stale entry is still pruned from the store: the
        // later same-slot entry owns that registration, and the
        // even later same-file entry owns the macro's schedule.
        assert_eq!(store.all.len(), 2, "stale entry pruned: {:?}", store.all);
        assert_eq!(store.all[0].file, fresh_file);
        assert_eq!(store.all[1].file, other_file);
        let _ = fs::remove_dir_all(&dir);
    }

    /// Slot chain: two spellings of one file share a task slot
    /// and a third spelling (different slot) wins by identity.
    /// The shared-slot task belongs to neither winner, so the
    /// sweep must remove it exactly once (through the later
    /// slot-sharer) and prune both displaced entries.
    #[cfg(target_os = "linux")]
    #[test]
    fn apply_all_prunes_same_slot_same_file_chain() {
        let dir = tmpdir("apply_all_same_file_chain");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("other")).unwrap();
        let real = dir.join("real.mcr");
        fs::write(&real, "DELAY : 1\n").unwrap();
        let alias = dir.join("alias.mcr");
        std::os::unix::fs::symlink(&real, &alias).unwrap();
        let other_alias = dir.join("other").join("alias.mcr");
        std::os::unix::fs::symlink(&real, &other_alias).unwrap();

        let rec = Rec::default();
        let env = test_env(rec.clone(), dir.join("LaunchAgents"));
        let mut store = ScheduledMacros::at_path(dir.join("scheduled.json"));
        let stale = file_entry(&alias.to_string_lossy(), Frequency::Daily);
        let middle = file_entry(&other_alias.to_string_lossy(), Frequency::Weekly);
        let fresh = file_entry(&real.to_string_lossy(), Frequency::Monthly);
        for e in [&stale, &middle, &fresh] {
            assert_eq!(store.apply(e, &env), ApplyOutcome::Applied);
        }
        store.all = vec![stale, middle.clone(), fresh.clone()];
        let before = rec.calls().len();

        store.apply_all(&env);
        let calls = rec.calls();
        assert_eq!(
            calls.len(),
            before + 1,
            "exactly the shared-slot removal runs: {:?}",
            &calls[before..]
        );
        assert_eq!(calls[before].1, cron_remove_script(&middle));
        assert_eq!(store.all.len(), 1, "both displaced entries pruned");
        assert_eq!(store.all[0].file, fresh.file);
        store.apply_all(&env);
        assert_eq!(rec.calls().len(), before + 1, "quiet afterwards");
        let _ = fs::remove_dir_all(&dir);
    }

    /// Slot-taken prune must wait until the winner's registration
    /// is actually in place: when the later same-slot entry cannot
    /// apply yet (its macro file is missing), the OS slot still
    /// holds the earlier entry's registration, so pruning the
    /// earlier entry orphaned that registration firing a schedule
    /// nothing lists. Keep it (superseded, never applied) until a
    /// startup where the winner applies, then prune as usual.
    #[cfg(target_os = "linux")]
    #[test]
    fn apply_all_keeps_slot_duplicate_until_winner_applies() {
        let dir = tmpdir("apply_all_slot_winner_missing");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("a")).unwrap();
        fs::create_dir_all(dir.join("b")).unwrap();
        let fa = dir.join("a").join("test.mcr");
        let fb = dir.join("b").join("test.mcr");
        fs::write(&fa, "DELAY : 1\n").unwrap();
        // Winner file deliberately absent for the first startup.

        let rec = Rec::default();
        let env = test_env(rec.clone(), dir.join("LaunchAgents"));
        let mut store = ScheduledMacros::at_path(dir.join("scheduled.json"));
        let mut stale = file_entry(&fa.to_string_lossy(), Frequency::Daily);
        stale.time = "08:00".into();
        let mut fresh = file_entry(&fb.to_string_lossy(), Frequency::Daily);
        fresh.time = "09:30".into();
        // The slot registration on record is the stale entry's.
        assert_eq!(store.apply(&stale, &env), ApplyOutcome::Applied);
        store.all = vec![stale.clone(), fresh.clone()];
        let before = rec.calls().len();

        store.apply_all(&env);
        assert_eq!(
            rec.calls().len(),
            before,
            "winner missing: nothing applied or removed: {:?}",
            &rec.calls()[before..]
        );
        assert_eq!(
            store.all.len(),
            2,
            "stale entry kept while its registration may still fire: {:?}",
            store.all
        );

        // Once the winner file appears it applies over the slot and
        // the stale duplicate is pruned.
        fs::write(&fb, "DELAY : 1\n").unwrap();
        store.apply_all(&env);
        assert_eq!(store.all.len(), 1, "duplicate pruned: {:?}", store.all);
        assert_eq!(store.all[0].file, fresh.file);
        let _ = fs::remove_dir_all(&dir);
    }

    /// `register`'s displaced-entry removal needs the same slot
    /// guard as the `apply_all` sweep: when a kept entry shares
    /// the displaced entry's task slot (same basename, different
    /// file), that slot registration is the kept entry's — deleting
    /// it (and its marker) silently unscheduled the kept macro
    /// until a later startup happened to heal it.
    #[cfg(target_os = "linux")]
    #[test]
    fn register_displaced_removal_skips_slot_owned_by_kept_entry() {
        let dir = tmpdir("reg_displaced_slot_kept");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("other")).unwrap();
        let real = dir.join("real.mcr");
        fs::write(&real, "DELAY : 1\n").unwrap();
        let alias = dir.join("alias.mcr");
        std::os::unix::fs::symlink(&real, &alias).unwrap();
        let other_alias = dir.join("other").join("alias.mcr");
        fs::write(&other_alias, "DELAY : 1\n").unwrap();

        let rec = Rec::default();
        let env = test_env(rec.clone(), dir.join("LaunchAgents"));
        let mut store = ScheduledMacros::at_path(dir.join("scheduled.json"));
        // Displaced: same file as the fresh entry, same slot as
        // the kept entry. The kept entry applied last, so the
        // slot registration + marker are its.
        let old = file_entry(&alias.to_string_lossy(), Frequency::Daily);
        let kept = file_entry(&other_alias.to_string_lossy(), Frequency::Weekly);
        assert_eq!(store.apply(&old, &env), ApplyOutcome::Applied);
        assert_eq!(store.apply(&kept, &env), ApplyOutcome::Applied);
        store.all = vec![old.clone(), kept.clone()];
        let before = rec.calls().len();

        let fresh = file_entry(&real.to_string_lossy(), Frequency::Monthly);
        let outcome = store.register(&fresh, &env);
        assert_eq!(outcome.apply, ApplyOutcome::Applied);
        assert!(
            !rec.calls()[before..]
                .iter()
                .any(|(_, args)| *args == cron_remove_script(&old)),
            "kept entry's slot registration must not be removed: {:?}",
            &rec.calls()[before..]
        );
        assert_eq!(store.all.len(), 2, "kept + fresh: {:?}", store.all);
        assert!(store.all.iter().any(|e| e.file == kept.file));
        assert!(store.all.iter().any(|e| e.file == fresh.file));
        let marker = store.applied_marker(&task_name(&kept)).unwrap();
        assert_eq!(
            marker_spec_part(&marker),
            cron_spec_key(&kept, &env.exe),
            "kept entry's marker untouched"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// `remove` must take every registration of the macro with
    /// it: a same-file alias entry (different basename, its own OS
    /// task) left behind kept firing the macro after removal.
    /// An alias whose removal cannot be confirmed stays in the
    /// store and the failure surfaces, like the main entry.
    #[cfg(target_os = "linux")]
    #[test]
    fn remove_also_removes_same_file_alias_registration() {
        let dir = tmpdir("remove_alias");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let real = dir.join("real.mcr");
        fs::write(&real, "DELAY : 1\n").unwrap();
        let alias = dir.join("alias.mcr");
        std::os::unix::fs::symlink(&real, &alias).unwrap();
        let main = file_entry(&real.to_string_lossy(), Frequency::Daily);
        let alias_entry = file_entry(&alias.to_string_lossy(), Frequency::Weekly);

        let rec = Rec::default();
        let env = test_env(rec.clone(), dir.join("LaunchAgents"));
        let mut store = ScheduledMacros::at_path(dir.join("scheduled.json"));
        assert_eq!(store.apply(&main, &env), ApplyOutcome::Applied);
        assert_eq!(store.apply(&alias_entry, &env), ApplyOutcome::Applied);
        store.all = vec![main.clone(), alias_entry.clone()];
        store.save().unwrap();
        let before = rec.calls().len();

        store.remove(&main, &env).unwrap();
        assert!(store.all.is_empty(), "both entries gone: {:?}", store.all);
        let calls = rec.calls();
        assert!(
            calls[before..]
                .iter()
                .any(|(_, args)| *args == cron_remove_script(&main)),
            "main block removed: {:?}",
            &calls[before..]
        );
        assert!(
            calls[before..]
                .iter()
                .any(|(_, args)| *args == cron_remove_script(&alias_entry)),
            "alias block removed: {:?}",
            &calls[before..]
        );
        assert!(store.applied_marker(&task_name(&main)).is_none());
        assert!(store.applied_marker(&task_name(&alias_entry)).is_none());

        // Unconfirmed alias removal: entry + marker kept, error.
        assert_eq!(store.apply(&main, &env), ApplyOutcome::Applied);
        assert_eq!(store.apply(&alias_entry, &env), ApplyOutcome::Applied);
        store.all = vec![main.clone(), alias_entry.clone()];
        store.save().unwrap();
        let failing = FailScriptRec {
            rec: Rec::default(),
            fail_script: cron_remove_script(&alias_entry),
        };
        let failing_env = test_env(failing, dir.join("LaunchAgents"));
        assert!(store.remove(&main, &failing_env).is_err());
        assert_eq!(
            store.all.len(),
            1,
            "only the unconfirmed alias stays: {:?}",
            store.all
        );
        assert_eq!(store.all[0].file, alias_entry.file);
        assert!(store.applied_marker(&task_name(&alias_entry)).is_some());
        let _ = fs::remove_dir_all(&dir);
    }

    /// Registering a proven-missing file over a same-slot schedule
    /// (confirmed replace in the dialog) must not leave the old
    /// registration firing the replaced macro while the dialog
    /// reports no task was created. The slot registration is
    /// removed with its marker, so the saved entry heals at the
    /// next startup once the file appears. (Windows/Linux: the
    /// marker gate re-registers; macOS plist-existence gate would
    /// not, so the plist is left there — see `register`.)
    #[cfg(target_os = "linux")]
    #[test]
    fn register_missing_file_replacing_same_slot_removes_stale_registration() {
        let dir = tmpdir("reg_missing_same_slot");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("a")).unwrap();
        fs::create_dir_all(dir.join("b")).unwrap();
        let fa = dir.join("a").join("test.mcr");
        let fb = dir.join("b").join("test.mcr");
        fs::write(&fa, "DELAY : 1\n").unwrap();

        let rec = Rec::default();
        let env = test_env(rec.clone(), dir.join("LaunchAgents"));
        let mut store = ScheduledMacros::at_path(dir.join("scheduled.json"));
        let old = file_entry(&fa.to_string_lossy(), Frequency::Daily);
        assert_eq!(store.register(&old, &env).apply, ApplyOutcome::Applied);
        let before = rec.calls().len();

        let fresh = file_entry(&fb.to_string_lossy(), Frequency::Weekly);
        let outcome = store.register(&fresh, &env);
        assert_eq!(outcome.apply, ApplyOutcome::SkippedMissingFile);
        assert_eq!(store.all.len(), 1);
        assert_eq!(store.all[0].file, fresh.file);
        assert!(
            rec.calls()[before..]
                .iter()
                .any(|(_, args)| *args == cron_remove_script(&fresh)),
            "stale slot block removed: {:?}",
            &rec.calls()[before..]
        );
        assert!(
            store.applied_marker(&task_name(&fresh)).is_none(),
            "marker dropped so the entry can heal"
        );

        // File appears: startup heal installs the saved schedule.
        fs::write(&fb, "DELAY : 1\n").unwrap();
        store.apply_all(&env);
        assert!(store.applied_marker(&task_name(&fresh)).is_some());
        let _ = fs::remove_dir_all(&dir);
    }

    /// launchd identity is the plist `Label`, not just the file:
    /// a case-variant re-registration (`X.mcr` -> `x.mcr`, one
    /// plist file on a case-insensitive volume) that unloads only
    /// AFTER replacing the plist unloads the NEW label, leaving
    /// the old-label agent loaded and firing the old schedule
    /// alongside the new one until logout. The old plist must be
    /// unloaded while it still carries the old label.
    #[test]
    fn write_launchd_unloads_old_label_before_replacing_plist() {
        #[derive(Clone)]
        struct SnapshotRec {
            calls: Rc<RefCell<Vec<(String, String)>>>,
            plist: PathBuf,
        }
        impl CommandRunner for SnapshotRec {
            fn run(&self, program: &str, args: &str) {
                let content = fs::read_to_string(&self.plist).unwrap_or_default();
                self.calls
                    .borrow_mut()
                    .push((format!("{program} {args}"), content));
            }
        }

        let dir = tmpdir("launchd_label_change");
        let _ = fs::remove_dir_all(&dir);
        let launchd = dir.join("LaunchAgents");
        fs::create_dir_all(&launchd).unwrap();
        let mut fresh = entry(Frequency::Weekly);
        fresh.file = "/tmp/macros/x.mcr".into();
        let plist_path = launchd.join("x.mcr - Macro.plist");
        // Existing plist at the same path carrying the old-case
        // label, as a case-insensitive volume presents it.
        let mut old = entry(Frequency::Daily);
        old.file = "/tmp/macros/X.mcr".into();
        fs::write(
            &plist_path,
            launchd_plist(&old, "/usr/local/bin/openrecorder", 14, 30),
        )
        .unwrap();

        let rec = SnapshotRec {
            calls: Rc::new(RefCell::new(Vec::new())),
            plist: plist_path.clone(),
        };
        let env = test_env(rec.clone(), launchd.clone());
        let store = ScheduledMacros::at_path(dir.join("scheduled.json"));
        store.write_launchd(&fresh, 14, 30, &env, None).unwrap();

        let calls = rec.calls.borrow().clone();
        assert_eq!(calls.len(), 2, "unload old, then load new: {calls:?}");
        let p = plist_path.to_string_lossy();
        assert_eq!(calls[0].0, format!("launchctl unload '{p}' 2>/dev/null"));
        assert!(
            calls[0].1.contains("<string>X.mcr - Macro</string>"),
            "unload ran while the plist still carried the old label: {}",
            calls[0].1
        );
        assert_eq!(calls[1].0, format!("launchctl load '{p}'"));
        assert!(
            calls[1].1.contains("<string>x.mcr - Macro</string>"),
            "load ran on the new plist: {}",
            calls[1].1
        );

        // Same-label rewrite keeps the single compound reload.
        rec.calls.borrow_mut().clear();
        let mut edited = fresh.clone();
        edited.time = "08:00".into();
        store.write_launchd(&edited, 8, 0, &env, None).unwrap();
        let calls = rec.calls.borrow().clone();
        assert_eq!(calls.len(), 1, "same label: compound reload: {calls:?}");
        assert_eq!(
            calls[0].0,
            format!("launchctl unload '{p}' 2>/dev/null; launchctl load '{p}'")
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// Windows: a superseded task that still exists but whose
    /// delete is refused must not be tombstoned/pruned — the
    /// entry stays so the next startup retries, instead of the
    /// task firing alongside the winner forever. A task already
    /// gone is confirmed by the existence probe with no delete.
    #[cfg(windows)]
    #[test]
    fn apply_all_windows_superseded_delete_refused_retries() {
        #[derive(Clone)]
        struct QueryRec {
            rec: Rec,
            exists: bool,
            delete_ok: bool,
        }
        impl CommandRunner for QueryRec {
            fn run(&self, program: &str, args: &str) {
                self.rec.run(program, args);
            }
            fn run_argv(&self, program: &str, args: &[String]) {
                self.rec.run_argv(program, args);
            }
            fn try_run_argv(&self, program: &str, args: &[String]) -> Option<bool> {
                self.run_argv(program, args);
                match args.first().map(String::as_str) {
                    Some("/query") => Some(self.exists),
                    Some("/delete") => Some(self.delete_ok),
                    _ => Some(true),
                }
            }
        }

        let dir = tmpdir("apply_all_win_superseded");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let real = dir.join("real.mcr");
        fs::write(&real, "DELAY : 1\n").unwrap();
        let alias = dir.join("alias.mcr");
        fs::hard_link(&real, &alias).unwrap();
        let stale = file_entry(&real.to_string_lossy(), Frequency::Daily);
        let fresh = file_entry(&alias.to_string_lossy(), Frequency::Weekly);

        let rec = Rec::default();
        let env = test_env(rec.clone(), dir.join("LaunchAgents"));
        let mut store = ScheduledMacros::at_path(dir.join("scheduled.json"));
        assert_eq!(store.apply(&fresh, &env), ApplyOutcome::Applied);
        store.all = vec![stale.clone(), fresh.clone()];

        // Task exists, delete refused: entry kept, no tombstone.
        let refused = QueryRec {
            rec: Rec::default(),
            exists: true,
            delete_ok: false,
        };
        let refused_env = test_env(refused.clone(), dir.join("LaunchAgents"));
        store.apply_all(&refused_env);
        assert_eq!(store.all.len(), 2, "refused delete keeps the entry");
        assert!(
            store.applied_marker(&task_name(&stale)).is_none(),
            "no tombstone for a refused delete"
        );
        assert!(
            refused
                .rec
                .calls()
                .iter()
                .any(|(_, a)| a.contains("/delete")),
            "delete attempted: {:?}",
            refused.rec.calls()
        );

        // Task already gone: probe confirms, no delete, pruned.
        let gone = QueryRec {
            rec: Rec::default(),
            exists: false,
            delete_ok: false,
        };
        let gone_env = test_env(gone.clone(), dir.join("LaunchAgents"));
        store.apply_all(&gone_env);
        assert_eq!(store.all.len(), 1, "gone task prunes the duplicate");
        assert!(
            !gone.rec.calls().iter().any(|(_, a)| a.contains("/delete")),
            "no delete for an absent task: {:?}",
            gone.rec.calls()
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn apply_linux_registers_crontab_and_records_marker() {
        let dir = tmpdir("apply_linux");
        fs::create_dir_all(&dir).unwrap();
        let mcr = dir.join("test.mcr");
        fs::write(&mcr, "DELAY : 1\n").unwrap();

        let rec = Rec::default();
        let env = test_env(rec.clone(), dir.join("LaunchAgents"));
        let mut m = entry(Frequency::Daily);
        m.file = mcr.to_string_lossy().into_owned();

        let store = ScheduledMacros::at_path(dir.join("scheduled.json"));
        assert_eq!(store.apply(&m, &env), ApplyOutcome::Applied);
        let calls = rec.calls();
        assert_eq!(calls.len(), 1, "{calls:?}");
        assert_eq!(calls[0].0, "/bin/sh");
        assert!(calls[0].1.contains("crontab"), "{}", calls[0].1);
        assert!(calls[0].1.contains("30 14 * * *"), "{}", calls[0].1);
        // Marker sidecar recorded with the cron9: prefix (v9 =
        // lock warnings in the OneTime self-deletion, see
        // `CRON_LOCK_SETUP`).
        let markers = fs::read_to_string(dir.join("scheduled.applied.json")).unwrap();
        assert!(markers.contains("cron9:"), "{markers}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn apply_all_linux_unknown_key_edit_does_not_reinstall() {
        // End-to-end form of the fingerprint pin: an entry whose
        // only change is an unknown/future key must not churn
        // the crontab at startup, while a known-field edit
        // still heals.
        let dir = tmpdir("apply_all_extrakey");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let mcr = dir.join("test.mcr");
        fs::write(&mcr, "DELAY : 1\n").unwrap();

        let rec = Rec::default();
        let env = test_env(rec.clone(), dir.join("LaunchAgents"));
        let mut m = entry(Frequency::Daily);
        m.file = mcr.to_string_lossy().into_owned();
        m.extra.insert("Note".into(), serde_json::json!("first"));

        let store = ScheduledMacros::at_path(dir.join("scheduled.json"));
        assert_eq!(store.apply(&m, &env), ApplyOutcome::Applied);
        assert_eq!(rec.calls().len(), 1);

        let mut renoted = m.clone();
        renoted
            .extra
            .insert("Note".into(), serde_json::json!("edited"));
        let mut loaded = ScheduledMacros::at_path(dir.join("scheduled.json"));
        loaded.all.push(renoted.clone());
        loaded.apply_all(&env);
        assert_eq!(
            rec.calls().len(),
            1,
            "unknown-key-only edit must not re-install: {:?}",
            rec.calls()
        );

        let mut edited = renoted;
        edited.time = "15:30".into();
        loaded.all[0] = edited;
        loaded.apply_all(&env);
        assert_eq!(rec.calls().len(), 2, "known-field edit must re-install");
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn apply_all_linux_skips_unchanged_but_heals_edited() {
        let dir = tmpdir("apply_all_linux");
        fs::create_dir_all(&dir).unwrap();
        let mcr = dir.join("test.mcr");
        fs::write(&mcr, "DELAY : 1\n").unwrap();

        let rec = Rec::default();
        let env = test_env(rec.clone(), dir.join("LaunchAgents"));
        let mut m = entry(Frequency::Daily);
        m.file = mcr.to_string_lossy().into_owned();

        let store = ScheduledMacros::at_path(dir.join("scheduled.json"));
        assert_eq!(store.apply(&m, &env), ApplyOutcome::Applied);
        assert_eq!(rec.calls().len(), 1);

        // Startup heal path: identical spec is skipped — no second
        // crontab install, no re-report.
        let mut loaded = ScheduledMacros::at_path(dir.join("scheduled.json"));
        loaded.all.push(m.clone());
        loaded.apply_all(&env);
        assert_eq!(rec.calls().len(), 1, "unchanged spec must not re-install");

        // An edited entry heals: the marker no longer matches.
        let mut edited = m.clone();
        edited.time = "15:30".into();
        loaded.all[0] = edited;
        loaded.apply_all(&env);
        assert_eq!(rec.calls().len(), 2, "edited spec must re-install");
        assert!(
            rec.calls()[1].1.contains("30 15 * * *"),
            "{:?}",
            rec.calls()
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// Already-missed OneTime heal (Linux): a legacy registration
    /// (marker without a recorded boundary — e.g. a pre-bound
    /// `cron2:` block) whose pick is long past must be REMOVED by
    /// startup `apply_all`, without running the macro and without
    /// re-arming it. Before the heal, the dedup gate + past-OneTime
    /// skip left the block installed until its next annual cron
    /// invocation — which, for a pre-bound block, ran the macro a
    /// year late. The tombstone makes the removal happen once.
    #[cfg(target_os = "linux")]
    #[test]
    fn apply_all_linux_heals_already_missed_onetime_block_once() {
        let dir = tmpdir("onetime_heal_linux");
        fs::create_dir_all(&dir).unwrap();
        let mcr = dir.join("test.mcr");
        fs::write(&mcr, "DELAY : 1\n").unwrap();

        let rec = Rec::default();
        let env = test_env(rec.clone(), dir.join("LaunchAgents"));
        let mut m = entry(Frequency::OneTime);
        m.file = mcr.to_string_lossy().into_owned();
        m.first_run = "2020-01-01T00:00:00".into(); // candidate 2020-01-01 14:30
        let mut store = ScheduledMacros::at_path(dir.join("scheduled.json"));
        store.all.push(m.clone());
        // Legacy registration: spec marker, no boundary suffix.
        store.record_cron_marker(&m, &env, None);

        store.apply_all(&env);
        let calls = rec.calls();
        assert_eq!(calls.len(), 1, "missed block must be removed: {calls:?}");
        assert_eq!(calls[0].0, "/bin/sh");
        assert_eq!(calls[0].1, cron_remove_script(&m));
        assert!(
            !calls[0].1.contains("/a /c"),
            "heal must not run the macro: {}",
            calls[0].1
        );
        let markers = fs::read_to_string(dir.join("scheduled.applied.json")).unwrap();
        assert!(
            markers.contains("onetime-expired:202001011430"),
            "tombstone with the expired boundary: {markers}"
        );
        // The store entry is kept (history; re-scheduling overwrites).
        assert_eq!(store.all.len(), 1);

        // Tombstoned: later starts neither re-delete nor re-arm.
        store.apply_all(&env);
        store.apply_all(&env);
        assert_eq!(rec.calls().len(), 1, "heal must happen once");
        let _ = fs::remove_dir_all(&dir);
    }

    /// An expired OneTime whose removal cannot be confirmed (the
    /// crontab backend fails, or its status is unknown) must not
    /// be tombstoned: the block may still be installed and fire
    /// late, so the marker stays untouched and the next startup
    /// retries — while still never re-arming the overdue entry.
    /// A later startup with a working backend completes the heal
    /// and tombstones it once.
    #[cfg(target_os = "linux")]
    #[test]
    fn apply_all_linux_retries_unconfirmed_expired_onetime_removal() {
        let dir = tmpdir("onetime_heal_retry_linux");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let mcr = dir.join("test.mcr");
        fs::write(&mcr, "DELAY : 1\n").unwrap();

        let rec = Rec::default();
        let env = test_env(rec.clone(), dir.join("LaunchAgents"));
        let mut m = entry(Frequency::OneTime);
        m.file = mcr.to_string_lossy().into_owned();
        m.first_run = "2020-01-01T00:00:00".into();
        let mut store = ScheduledMacros::at_path(dir.join("scheduled.json"));
        store.all.push(m.clone());
        store.record_cron_marker(&m, &env, None);
        let marker_before = store.applied_marker(&task_name(&m)).unwrap();

        for status in [Some(false), None] {
            let failing = StatusRec {
                rec: Rec::default(),
                status,
            };
            let failing_env = test_env(failing.clone(), dir.join("LaunchAgents"));
            store.apply_all(&failing_env);
            let calls = failing.calls();
            assert_eq!(calls.len(), 1, "removal attempted: {calls:?}");
            assert_eq!(calls[0].1, cron_remove_script(&m), "no re-arm: {calls:?}");
            assert_eq!(
                store.applied_marker(&task_name(&m)).as_deref(),
                Some(marker_before.as_str()),
                "no tombstone for an unconfirmed removal"
            );
            assert_eq!(store.all.len(), 1, "entry kept for retry");
        }

        // Working backend: removal confirmed, tombstoned, then quiet.
        store.apply_all(&env);
        assert_eq!(rec.calls().len(), 1, "{:?}", rec.calls());
        assert!(
            store
                .applied_marker(&task_name(&m))
                .is_some_and(|marker| marker.contains("onetime-expired:202001011430")),
            "tombstone after confirmed removal"
        );
        store.apply_all(&env);
        assert_eq!(rec.calls().len(), 1, "heal must happen once");
        let _ = fs::remove_dir_all(&dir);
    }

    /// In-process retry (Linux): a long-lived process must not
    /// wait for the next startup to finish an expired-OneTime
    /// heal. The periodic sweep retries an unconfirmed removal
    /// (pending count drives its backoff), tombstones only once
    /// removal is confirmed, then goes quiet — and never touches
    /// a future OneTime or a recurring entry, registers nothing,
    /// and runs nothing.
    #[cfg(target_os = "linux")]
    #[test]
    fn heal_sweep_linux_retries_unconfirmed_removal_in_process() {
        let dir = tmpdir("onetime_heal_sweep_linux");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let make = |name: &str| {
            let path = dir.join(name);
            fs::write(&path, "DELAY : 1\n").unwrap();
            path.to_string_lossy().into_owned()
        };

        let rec = Rec::default();
        let env = test_env(rec.clone(), dir.join("LaunchAgents"));
        let mut store = ScheduledMacros::at_path(dir.join("scheduled.json"));

        let mut missed = entry(Frequency::OneTime);
        missed.file = make("missed.mcr");
        missed.first_run = "2020-01-01T00:00:00".into();
        store.record_cron_marker(&missed, &env, None);
        let marker_before = store.applied_marker(&task_name(&missed)).unwrap();

        let mut future = entry(Frequency::OneTime);
        future.file = make("future.mcr");
        let future_boundary = NaiveDate::from_ymd_opt(2099, 6, 10)
            .unwrap()
            .and_hms_opt(14, 30, 0)
            .unwrap();
        store.record_cron_marker(&future, &env, Some(future_boundary));

        let mut daily = entry(Frequency::Daily);
        daily.file = make("daily.mcr");
        daily.first_run = "2020-01-01T00:00:00".into();
        store.record_cron_marker(&daily, &env, None);

        store.all = vec![missed.clone(), future.clone(), daily.clone()];

        // Backend down: sweep reports the entry pending, attempts
        // only the removal, and records no tombstone.
        let failing = StatusRec {
            rec: Rec::default(),
            status: Some(false),
        };
        let failing_env = test_env(failing.clone(), dir.join("LaunchAgents"));
        assert_eq!(store.heal_expired_onetime_entries(&failing_env), 1);
        assert_eq!(store.heal_expired_onetime_entries(&failing_env), 1);
        let calls = failing.calls();
        assert_eq!(calls.len(), 2, "one removal attempt per sweep: {calls:?}");
        assert!(
            calls.iter().all(|(_, a)| a == &cron_remove_script(&missed)),
            "sweep must only remove, never register/run: {calls:?}"
        );
        assert_eq!(
            store.applied_marker(&task_name(&missed)).as_deref(),
            Some(marker_before.as_str()),
            "no tombstone for an unconfirmed removal"
        );

        // Backend back: the same process completes the heal.
        assert_eq!(store.heal_expired_onetime_entries(&env), 0);
        assert_eq!(rec.calls().len(), 1, "{:?}", rec.calls());
        assert_eq!(rec.calls()[0].1, cron_remove_script(&missed));
        assert!(
            store
                .applied_marker(&task_name(&missed))
                .is_some_and(|marker| marker.contains("onetime-expired:202001011430")),
            "tombstone after confirmed removal"
        );
        assert!(
            store
                .applied_marker(&task_name(&future))
                .is_some_and(|marker| marker.contains("onetime-boundary:209906101430")),
            "future OneTime marker untouched"
        );
        assert!(
            store
                .applied_marker(&task_name(&daily))
                .is_some_and(|marker| !marker.contains("onetime-")),
            "recurring marker untouched"
        );

        // Tombstoned: later sweeps make no OS calls at all.
        assert_eq!(store.heal_expired_onetime_entries(&env), 0);
        assert_eq!(rec.calls().len(), 1, "heal must happen once");
        let _ = fs::remove_dir_all(&dir);
    }

    /// The sweep must not delete a live registration it does not
    /// own: an expired OneTime superseded by a later entry for
    /// the same slot/file is skipped (the later entry owns the
    /// OS task), and a marker recorded for a different exe is
    /// left for startup `apply_all` instead of falling back to
    /// the picked candidate unattended — that fallback could
    /// cancel a pending rolled-forward registration.
    #[cfg(target_os = "linux")]
    #[test]
    fn heal_sweep_linux_skips_superseded_and_untrusted_marker() {
        let dir = tmpdir("onetime_heal_sweep_skip_linux");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let mcr = dir.join("test.mcr");
        fs::write(&mcr, "DELAY : 1\n").unwrap();

        let rec = Rec::default();
        let env = test_env(rec.clone(), dir.join("LaunchAgents"));
        let mut missed = entry(Frequency::OneTime);
        missed.file = mcr.to_string_lossy().into_owned();
        missed.first_run = "2020-01-01T00:00:00".into();
        let mut store = ScheduledMacros::at_path(dir.join("scheduled.json"));
        store.record_cron_marker(&missed, &env, None);

        // Later Daily entry for the same file owns the slot.
        let mut daily = missed.clone();
        daily.frequency = Frequency::Daily;
        store.all = vec![missed.clone(), daily];
        assert_eq!(store.heal_expired_onetime_entries(&env), 0);
        assert!(rec.calls().is_empty(), "superseded: {:?}", rec.calls());

        // Marker recorded for another exe: not judged by sweep.
        store.all = vec![missed.clone()];
        let mut other_env = test_env(rec.clone(), dir.join("LaunchAgents"));
        other_env.exe = "/opt/other/openrecorder".into();
        assert_eq!(store.heal_expired_onetime_entries(&other_env), 0);
        assert!(
            rec.calls().is_empty(),
            "untrusted marker: {:?}",
            rec.calls()
        );

        // The recording exe heals it.
        assert_eq!(store.heal_expired_onetime_entries(&env), 0);
        assert_eq!(rec.calls().len(), 1, "{:?}", rec.calls());
        assert_eq!(rec.calls()[0].1, cron_remove_script(&missed));
        let _ = fs::remove_dir_all(&dir);
    }

    /// Retry cadence: transient failure retries within a minute,
    /// a persistently refused removal backs off to the idle
    /// 15-minute cadence (no OS-call/log spam), and the idle
    /// sweep still wakes so a OneTime expiring mid-process heals.
    #[test]
    fn onetime_heal_retry_delay_backs_off_to_idle_cadence() {
        let secs = |streak| onetime_heal_retry_delay(streak).as_secs();
        assert_eq!(secs(0), 15 * 60);
        assert_eq!(secs(1), 60);
        assert_eq!(secs(2), 2 * 60);
        assert_eq!(secs(3), 4 * 60);
        assert_eq!(secs(4), 8 * 60);
        assert_eq!(secs(5), 15 * 60);
        assert_eq!(secs(u32::MAX), 15 * 60);
    }

    /// The launcher sweeps as its sibling recorder binary (the
    /// exe schedules were recorded against), or not at all when
    /// the sibling is absent; the recorder sweeps as itself.
    #[test]
    fn heal_retry_exe_uses_sibling_recorder_for_launcher() {
        let launcher = Path::new("/opt/app/openrecorder-launcher");
        assert_eq!(
            heal_retry_exe_for(launcher, |_| true).as_deref(),
            Some("/opt/app/openrecorder")
        );
        assert_eq!(heal_retry_exe_for(launcher, |_| false), None);
        #[cfg(windows)]
        let launcher_exe = Path::new(r"C:\app\openrecorder-launcher.exe");
        #[cfg(windows)]
        assert_eq!(
            heal_retry_exe_for(launcher_exe, |p| p
                .to_string_lossy()
                .ends_with("openrecorder.exe"))
            .as_deref(),
            Some(r"C:\app\openrecorder.exe")
        );
        let recorder = Path::new("/opt/app/openrecorder");
        assert_eq!(
            heal_retry_exe_for(recorder, |_| false).as_deref(),
            Some("/opt/app/openrecorder")
        );
    }

    /// The heal must NOT cancel a rolled-forward OneTime that is
    /// still pending: registering a past pick rolls the boundary to
    /// "now + 1 minute" (run-ASAP-once), and that effective boundary
    /// is recorded in the marker. An app restart inside that minute
    /// sees a long-past pick but a future boundary — no delete, no
    /// re-arm. Once the recorded boundary itself is more than the
    /// run window past, the same entry heals away.
    #[cfg(target_os = "linux")]
    #[test]
    fn apply_all_linux_keeps_rolled_forward_onetime_until_boundary_expires() {
        let dir = tmpdir("onetime_rolled_linux");
        fs::create_dir_all(&dir).unwrap();
        let mcr = dir.join("test.mcr");
        fs::write(&mcr, "DELAY : 1\n").unwrap();

        let rec = Rec::default();
        let env = test_env(rec.clone(), dir.join("LaunchAgents"));
        let mut m = entry(Frequency::OneTime);
        m.file = mcr.to_string_lossy().into_owned();
        m.first_run = "2020-01-01T00:00:00".into();
        let mut store = ScheduledMacros::at_path(dir.join("scheduled.json"));
        store.all.push(m.clone());

        // Explicit register/apply rolls the boundary forward and
        // records it in the marker.
        assert_eq!(store.apply(&m, &env), ApplyOutcome::Applied);
        assert_eq!(rec.calls().len(), 1);
        let marker_path = dir.join("scheduled.applied.json");
        let markers = fs::read_to_string(&marker_path).unwrap();
        assert!(
            markers.contains("onetime-boundary:"),
            "effective boundary recorded: {markers}"
        );

        // Restart inside the rolled minute: nothing happens.
        store.apply_all(&env);
        assert_eq!(
            rec.calls().len(),
            1,
            "pending rolled-forward OneTime must not be healed away"
        );

        // Simulate the boundary expiring (machine off past the run
        // window): rewrite the recorded stamp to a long-past one.
        let mut aged = markers.clone();
        aged.replace_range(aged.len() - 14..aged.len() - 2, "202001011430");
        fs::write(&marker_path, aged).unwrap();
        store.apply_all(&env);
        let calls = rec.calls();
        assert_eq!(calls.len(), 2, "expired boundary must heal: {calls:?}");
        assert_eq!(calls[1].1, cron_remove_script(&m));
        store.apply_all(&env);
        assert_eq!(rec.calls().len(), 2, "heal must happen once");
        let _ = fs::remove_dir_all(&dir);
    }

    /// Inside the run window a missed pick may still fire late
    /// (cron invoking a job skipped during suspend), so `apply_all`
    /// neither deletes nor re-arms it; past the window it heals.
    #[cfg(target_os = "linux")]
    #[test]
    fn apply_all_linux_onetime_run_window_boundary() {
        let dir = tmpdir("onetime_window_linux");
        fs::create_dir_all(&dir).unwrap();
        let mcr = dir.join("test.mcr");
        fs::write(&mcr, "DELAY : 1\n").unwrap();

        let rec = Rec::default();
        let env = test_env(rec.clone(), dir.join("LaunchAgents"));
        let mut store = ScheduledMacros::at_path(dir.join("scheduled.json"));

        let pick = |ago: Duration| {
            let dt = Local::now().naive_local() - ago;
            let mut m = entry(Frequency::OneTime);
            m.file = mcr.to_string_lossy().into_owned();
            m.time = format!("{:02}:{:02}", dt.hour(), dt.minute());
            m.first_run = dt.format("%Y-%m-%dT%H:%M:%S").to_string();
            m
        };

        // Picked 12h ago: inside the 1-day window — untouched.
        store.all = vec![pick(Duration::hours(12))];
        store.apply_all(&env);
        assert!(rec.calls().is_empty(), "in-window pick: {:?}", rec.calls());

        // Picked 2 days ago with no marker at all (never registered
        // here, or the marker was lost): healed away, once.
        store.all = vec![pick(Duration::days(2))];
        store.apply_all(&env);
        assert_eq!(rec.calls().len(), 1, "past-window pick must heal");
        store.apply_all(&env);
        assert_eq!(rec.calls().len(), 1, "heal must happen once");
        let _ = fs::remove_dir_all(&dir);
    }

    /// Combined pin for the startup heal's selectivity: in ONE
    /// `apply_all`, an already-missed OneTime block is removed (and
    /// tombstoned) while a future OneTime and a long-running
    /// recurring entry — both with current markers — are left
    /// completely untouched: no delete, no re-install, markers
    /// unchanged. The recurring entry's first run being long past is
    /// normal and must never be mistaken for an expired OneTime.
    #[cfg(target_os = "linux")]
    #[test]
    fn apply_all_linux_heal_touches_only_the_missed_onetime() {
        let dir = tmpdir("onetime_heal_selective_linux");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let make = |name: &str| {
            let p = dir.join(name);
            fs::write(&p, "DELAY : 1\n").unwrap();
            p.to_string_lossy().into_owned()
        };

        let rec = Rec::default();
        let env = test_env(rec.clone(), dir.join("LaunchAgents"));
        let mut store = ScheduledMacros::at_path(dir.join("scheduled.json"));

        let mut missed = entry(Frequency::OneTime);
        missed.file = make("missed.mcr");
        missed.first_run = "2020-01-01T00:00:00".into();
        store.record_cron_marker(&missed, &env, None); // legacy block

        let mut future = entry(Frequency::OneTime); // pick 2099-06-10 14:30
        future.file = make("future.mcr");
        let future_boundary = NaiveDate::from_ymd_opt(2099, 6, 10)
            .unwrap()
            .and_hms_opt(14, 30, 0)
            .unwrap();
        store.record_cron_marker(&future, &env, Some(future_boundary));

        let mut daily = entry(Frequency::Daily);
        daily.file = make("daily.mcr");
        daily.first_run = "2020-01-01T00:00:00".into(); // long-running
        store.record_cron_marker(&daily, &env, None);

        store.all = vec![missed.clone(), future.clone(), daily.clone()];
        store.apply_all(&env);

        let calls = rec.calls();
        assert_eq!(
            calls.len(),
            1,
            "only the missed block is touched: {calls:?}"
        );
        assert_eq!(calls[0].1, cron_remove_script(&missed));

        let markers = store.load_applied_markers();
        assert!(
            markers[&task_name(&missed)].contains("onetime-expired:202001011430"),
            "missed entry tombstoned: {markers:?}"
        );
        assert!(
            markers[&task_name(&future)].contains("onetime-boundary:209906101430"),
            "future OneTime marker kept: {markers:?}"
        );
        assert!(
            !markers[&task_name(&daily)].contains("onetime-"),
            "recurring marker kept bare: {markers:?}"
        );

        // Later starts: still nothing — no re-delete, no re-arm, and
        // the future/recurring registrations stay as they are.
        store.apply_all(&env);
        assert_eq!(rec.calls().len(), 1, "heal stays selective and one-shot");
        let _ = fs::remove_dir_all(&dir);
    }

    /// Concurrent marker read-modify-writes (GUI `apply_all` vs
    /// launcher heal sweep vs dialog register/remove — separate
    /// processes, so the in-process mutation lock cannot help)
    /// must not lose each other's entries: a lost expired/
    /// superseded tombstone re-arms a OneTime or makes a re-added
    /// entry look already applied while its registration is gone,
    /// and a lost plain marker resurrects a user-deleted OS task
    /// / resets its repetition anchor on the next `apply_all`.
    /// Threads here stand in for processes: each marker update
    /// opens its own lock handle, and the advisory lock conflicts
    /// across open descriptions just as it does across processes.
    #[test]
    fn applied_marker_concurrent_updates_do_not_lose_entries() {
        let dir = tmpdir("applied_marker_concurrent");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let store_path = dir.join("scheduled.json");
        // Seed entries the remove half will drop concurrently.
        let seed = ScheduledMacros::at_path(store_path.clone());
        for i in 0..8 {
            seed.record_applied_marker(&format!("drop{i}.mcr - Macro"), "spec");
        }
        let barrier = Arc::new(std::sync::Barrier::new(16));
        let mut handles = Vec::new();
        for t in 0..16 {
            let barrier = Arc::clone(&barrier);
            let store_path = store_path.clone();
            handles.push(std::thread::spawn(move || {
                let store = ScheduledMacros::at_path(store_path);
                barrier.wait();
                for round in 0..12 {
                    store.record_applied_marker(&format!("keep{t}_{round}.mcr - Macro"), "spec");
                }
                if t < 8 {
                    store.remove_applied_marker(&format!("drop{t}.mcr - Macro"));
                }
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        let markers = seed.load_applied_markers();
        for t in 0..16 {
            for round in 0..12 {
                assert!(
                    markers.contains_key(&format!("keep{t}_{round}.mcr - Macro")),
                    "lost keep{t}_{round}: {} entries survived",
                    markers.len()
                );
            }
        }
        for i in 0..8 {
            assert!(
                !markers.contains_key(&format!("drop{i}.mcr - Macro")),
                "drop{i} resurrected"
            );
        }
        assert_eq!(markers.len(), 16 * 12);
        let _ = fs::remove_dir_all(&dir);
    }

    /// A holder that outlasts the lock wait (stopped/wedged
    /// process) must not block marker recording: the update
    /// proceeds unlocked after the bound and still lands, and
    /// recording works normally again once the holder releases.
    /// On Unix the lock also leaves nothing behind in the config
    /// directory — no lockfile next to the sidecar.
    #[cfg(any(unix, windows))]
    #[test]
    fn applied_marker_lock_timeout_falls_back_unlocked() {
        let dir = tmpdir("applied_marker_lock_timeout");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let store = ScheduledMacros::at_path(dir.join("scheduled.json"));
        let marker_path = dir.join("scheduled.applied.json");
        let holder = acquire_scheduler_lock(&marker_path, StdDuration::from_secs(1))
            .expect("lock must be takeable on this platform");
        let started = Instant::now();
        store.record_applied_marker_with_timeout(
            "a.mcr - Macro",
            "spec",
            StdDuration::from_millis(50),
        );
        assert!(
            started.elapsed() < StdDuration::from_secs(2),
            "timeout fallback must be bounded"
        );
        assert_eq!(
            store.applied_marker("a.mcr - Macro").as_deref(),
            Some("spec"),
            "unlocked fallback still records"
        );
        drop(holder);
        store.record_applied_marker("b.mcr - Macro", "spec");
        assert_eq!(store.load_applied_markers().len(), 2);
        #[cfg(unix)]
        {
            let mut names: Vec<String> = fs::read_dir(&dir)
                .unwrap()
                .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            names.sort();
            assert_eq!(names, ["scheduled.applied.json"], "no lockfile litter");
        }
        let _ = fs::remove_dir_all(&dir);
    }

    /// A store object saves from the snapshot it loaded, which
    /// may be stale by save time: the dialog loads, the user
    /// thinks, and meanwhile another process registers or
    /// removes an entry. The save must replay only its own
    /// delta onto the fresh disk state — overwriting with the
    /// stale snapshot lost the other process's entry (orphaned
    /// OS task) or resurrected its removal.
    #[test]
    fn stale_snapshot_save_merges_concurrent_store_updates() {
        let dir = tmpdir("store_stale_merge");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("scheduled.json");
        let env = test_env(Rec::default(), dir.join("LaunchAgents"));
        let a = file_entry("/tmp/a.mcr", Frequency::Daily);
        let b = file_entry("/tmp/b.mcr", Frequency::Daily);
        let c = file_entry("/tmp/c.mcr", Frequency::Daily);
        let mut seed = ScheduledMacros::at_path(path.clone());
        seed.all.push(a.clone());
        seed.save().unwrap();

        // Both processes load [a]; the second registers b, then
        // the first — still holding [a] — registers c. Both
        // registrations must survive.
        let mut first = ScheduledMacros::at_path(path.clone());
        first.load();
        let mut second = ScheduledMacros::at_path(path.clone());
        second.load();
        second.register(&b, &env);
        first.register(&c, &env);
        let mut reloaded = ScheduledMacros::at_path(path.clone());
        reloaded.load();
        let files: Vec<&str> = reloaded.all.iter().map(|e| e.file.as_str()).collect();
        assert_eq!(
            files,
            ["/tmp/a.mcr", "/tmp/b.mcr", "/tmp/c.mcr"],
            "{files:?}"
        );
        assert_eq!(first.all.len(), 3, "merged state adopted: {:?}", first.all);

        // Removal from a stale snapshot drops only the removed
        // entry: a concurrent registration survives, and a
        // concurrent re-registration of the removed slot (a
        // different schedule, not the entry removed) survives
        // too instead of being orphaned.
        let mut remover = ScheduledMacros::at_path(path.clone());
        remover.load();
        let mut other = ScheduledMacros::at_path(path.clone());
        other.load();
        let mut a_new = a.clone();
        a_new.time = "18:45".into();
        other.register(&a_new, &env);
        let d = file_entry("/tmp/d.mcr", Frequency::Daily);
        other.register(&d, &env);
        remover.all.retain(|e| e.file != "/tmp/a.mcr");
        remover.save().unwrap();
        let mut reloaded = ScheduledMacros::at_path(path.clone());
        reloaded.load();
        let files: Vec<&str> = reloaded.all.iter().map(|e| e.file.as_str()).collect();
        assert_eq!(
            files,
            ["/tmp/a.mcr", "/tmp/b.mcr", "/tmp/c.mcr", "/tmp/d.mcr"],
            "{files:?}"
        );
        assert_eq!(reloaded.all[0].time, "18:45", "re-registration kept");
        let _ = fs::remove_dir_all(&dir);
    }

    /// Concurrent store saves (separate processes in
    /// production; threads here, each opening its own lock
    /// handle so the advisory lock conflicts exactly as it
    /// does across processes) must not lose each other's
    /// entries through the shared read-modify-write.
    #[test]
    fn concurrent_store_saves_do_not_lose_entries() {
        let dir = tmpdir("store_concurrent");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("scheduled.json");
        let barrier = Arc::new(std::sync::Barrier::new(16));
        let mut handles = Vec::new();
        for t in 0..16 {
            let barrier = Arc::clone(&barrier);
            let path = path.clone();
            handles.push(std::thread::spawn(move || {
                let mut store = ScheduledMacros::at_path(path);
                store.load();
                store
                    .all
                    .push(file_entry(&format!("/tmp/keep{t}.mcr"), Frequency::Daily));
                barrier.wait();
                store.save().unwrap();
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        let mut reloaded = ScheduledMacros::at_path(path);
        reloaded.load();
        assert_eq!(reloaded.all.len(), 16, "{:?}", reloaded.all);
        for t in 0..16 {
            assert!(
                reloaded
                    .all
                    .iter()
                    .any(|e| e.file == format!("/tmp/keep{t}.mcr")),
                "lost keep{t}"
            );
        }
        let _ = fs::remove_dir_all(&dir);
    }

    /// A holder that outlasts the lock wait (stopped/wedged
    /// process) must not block the store save: it proceeds
    /// unlocked after the bound and still lands. On Unix the
    /// lock also leaves nothing behind in the config
    /// directory — no lockfile next to the store.
    #[cfg(any(unix, windows))]
    #[test]
    fn store_lock_timeout_falls_back_unlocked() {
        let dir = tmpdir("store_lock_timeout");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("scheduled.json");
        let holder =
            acquire_scheduler_lock(&path, StdDuration::from_secs(1)).expect("lock takeable");
        let mut store = ScheduledMacros::at_path(path.clone());
        store.all.push(file_entry("/tmp/a.mcr", Frequency::Daily));
        let started = Instant::now();
        store
            .save_with_lock_timeout(StdDuration::from_millis(50))
            .unwrap();
        assert!(
            started.elapsed() < StdDuration::from_secs(2),
            "timeout fallback must be bounded"
        );
        let mut reloaded = ScheduledMacros::at_path(path);
        reloaded.load();
        assert_eq!(reloaded.all.len(), 1, "unlocked fallback still saves");
        drop(holder);
        #[cfg(unix)]
        {
            let mut names: Vec<String> = fs::read_dir(&dir)
                .unwrap()
                .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            names.sort();
            assert_eq!(names, ["scheduled.json"], "no lockfile litter");
        }
        let _ = fs::remove_dir_all(&dir);
    }

    /// Marker suffix round-trip: the boundary/expired suffix is
    /// stripped for spec comparison even when the spec JSON itself
    /// contains the separator text (a crafted file path).
    #[test]
    fn onetime_marker_suffix_round_trip() {
        let boundary = NaiveDate::from_ymd_opt(2030, 5, 6)
            .unwrap()
            .and_hms_opt(7, 8, 0)
            .unwrap();
        let spec = "cron3:[\"exe\",{\"File\":\"/tmp/|onetime-boundary:111111111111.mcr\"}]";
        let marker = marker_with_onetime_boundary(spec, Some(boundary));
        assert_eq!(marker_spec_part(&marker), spec);
        assert_eq!(
            marker_onetime_stamp(&marker, ONETIME_BOUNDARY_SEP),
            Some(boundary)
        );
        assert_eq!(marker_onetime_stamp(&marker, ONETIME_EXPIRED_SEP), None);
        // No boundary -> bare spec, unchanged.
        assert_eq!(marker_with_onetime_boundary(spec, None), spec);
        assert_eq!(marker_spec_part(spec), spec);
    }

    /// Legacy macOS boundary record: the plist's own calendar keys.
    #[test]
    fn plist_onetime_boundary_parses_calendar_keys() {
        let plist = launchd_plist(&entry(Frequency::OneTime), "exe", 14, 30);
        assert_eq!(
            plist_onetime_boundary(&plist),
            NaiveDate::from_ymd_opt(2099, 6, 10)
                .unwrap()
                .and_hms_opt(14, 30, 0)
        );
        // Recurring plists have no Year key -> no boundary.
        let daily = launchd_plist(&entry(Frequency::Daily), "exe", 14, 30);
        assert_eq!(plist_onetime_boundary(&daily), None);
        assert_eq!(plist_onetime_boundary("not a plist"), None);
        // A plutil-reformatted legacy plist (whitespace between key
        // and value, array-of-one-dict calendar) still yields its
        // boundary instead of falling back to the picked candidate.
        let variant = plist
            .replace(
                "<key>StartCalendarInterval</key><dict>",
                "<key>StartCalendarInterval</key>\n<array>\n<dict>",
            )
            .replace(
                "          </dict>\n</dict></plist>",
                "</dict>\n</array>\n</dict></plist>",
            )
            .replace(
                "<key>Year</key><integer>2099</integer>",
                "<key>Year</key>\n\t<integer>2099</integer>",
            );
        assert_eq!(
            plist_onetime_boundary(&variant),
            NaiveDate::from_ymd_opt(2099, 6, 10)
                .unwrap()
                .and_hms_opt(14, 30, 0)
        );
        // A string-typed Year is not a boundary launchd honours.
        let string_year = plist.replace(
            "<key>Year</key><integer>2099</integer>",
            "<key>Year</key><string>2099</string>",
        );
        assert_eq!(plist_onetime_boundary(&string_year), None);
    }

    /// Semantic plist drift verdicts: serialisation variants and
    /// extra user keys are not drift, a disabled agent is never
    /// drift, a proven app-owned difference is, and unparseable
    /// shapes trust the marker. (The byte-compare this replaces
    /// read every variant below as drift and rewrote the file,
    /// deleting user keys and re-enabling disabled agents.)
    #[test]
    fn launchd_plist_drift_verdicts() {
        let exe = "/usr/local/bin/openrecorder";
        let mut m = entry(Frequency::Daily);
        m.file = "/tmp/macros/a & <b>.mcr".into();
        m.first_run = "2020-01-01T00:00:00".into(); // guard stamp 202001011430
        let canonical = launchd_plist(&m, exe, 14, 30);
        let verdict = |plist: &str| launchd_plist_drift(plist.as_bytes(), &m, exe, None);
        assert_eq!(verdict(&canonical), LaunchdPlistDrift::Match);

        // plutil-style reformat: reordered keys, indentation,
        // comments, CDATA and numeric-entity spellings, the
        // array-of-one-dict calendar form, and extra user keys.
        let variant = r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<!-- hand-edited -->
	<key>WorkingDirectory</key>
	<string>/tmp</string>
	<key>StartCalendarInterval</key>
	<array>
		<dict>
			<key>Minute</key>
			<integer>30</integer>
			<key>Hour</key>
			<integer>14</integer>
		</dict>
	</array>
	<key>ProgramArguments</key>
	<array>
		<string>/bin/sh</string>
		<string>-c</string>
		<string><![CDATA[[ "$(date +%Y%m%d%H%M)" -ge 202001011430 ] && exec "$0" "$@"]]></string>
		<string>/usr/local/bin/openrecorder</string>
		<string><![CDATA[/tmp/macros/a & <b>.mcr]]></string>
		<string>/a</string>
		<string>/c</string>
	</array>
	<key>Label</key>
	<string>a &#38; &lt;b&gt;.mcr - Macro</string>
	<key>RunAtLoad</key>
	<false/>
	<key>KeepAlive</key>
	<dict><key>SuccessfulExit</key><false/></dict>
	<key>EnvironmentVariables</key>
	<dict><key>PATH</key><string>/usr/bin</string></dict>
</dict>
</plist>
"#;
        assert_eq!(verdict(variant), LaunchdPlistDrift::Match, "variant+extras");

        // UTF-16 serialisation of the same registration.
        let mut utf16 = vec![0xFF, 0xFE];
        for unit in canonical.encode_utf16() {
            utf16.extend_from_slice(&unit.to_le_bytes());
        }
        assert_eq!(
            launchd_plist_drift(&utf16, &m, exe, None),
            LaunchdPlistDrift::Match,
            "utf16"
        );

        // Disabled is user intent — even beside real drift, and in
        // the integer/string spellings a hand edit might use.
        for disabled in [
            "<key>Disabled</key><true/>",
            "<key>Disabled</key><integer>1</integer>",
            "<key>Disabled</key><string>true</string>",
        ] {
            let plist = canonical
                .replace("<integer>14</integer>", "<integer>9</integer>")
                .replace("</dict></plist>", &format!("{disabled}</dict></plist>"));
            assert_eq!(verdict(&plist), LaunchdPlistDrift::Disabled, "{disabled}");
        }
        let enabled = canonical.replace(
            "</dict></plist>",
            "<key>Disabled</key><false/></dict></plist>",
        );
        assert_eq!(
            verdict(&enabled),
            LaunchdPlistDrift::Match,
            "Disabled=false"
        );

        // Proven app-owned drift heals.
        for (name, plist) in [
            (
                "hour",
                canonical.replace("<integer>14</integer>", "<integer>9</integer>"),
            ),
            (
                "minute as string",
                canonical.replace(
                    "<key>Minute</key><integer>30</integer>",
                    "<key>Minute</key><string>30</string>",
                ),
            ),
            (
                "calendar narrowed by Month",
                canonical.replace(
                    "<key>Minute</key><integer>30</integer>",
                    "<key>Minute</key><integer>30</integer>\
                     <key>Month</key><integer>6</integer>",
                ),
            ),
            (
                "extra StartInterval",
                canonical.replace(
                    "</dict></plist>",
                    "<key>StartInterval</key><integer>60</integer></dict></plist>",
                ),
            ),
            (
                "competing Program",
                canonical.replace(
                    "</dict></plist>",
                    "<key>Program</key><string>/bin/true</string></dict></plist>",
                ),
            ),
            (
                "label",
                canonical.replace("a &amp; &lt;b&gt;.mcr - Macro", "other - Macro"),
            ),
            (
                "extra argument",
                canonical.replace(
                    "<string>/c</string>",
                    "<string>/c</string><string>/x</string>",
                ),
            ),
            (
                "duplicate Label",
                canonical.replace(
                    "</dict></plist>",
                    "<key>Label</key><string>a &amp; &lt;b&gt;.mcr - Macro</string>\
                     </dict></plist>",
                ),
            ),
        ] {
            assert_eq!(verdict(&plist), LaunchdPlistDrift::Mismatch, "{name}");
        }

        // Weekday 7 is Sunday, like 0; Weekday 1 is drift.
        let mut sunday = entry(Frequency::Weekly);
        sunday.day_of_week = 0;
        sunday.first_run = "2020-01-01T00:00:00".into();
        let weekly = launchd_plist(&sunday, exe, 14, 30);
        let weekday = |n: i32| {
            weekly.replace(
                "<key>Weekday</key><integer>0</integer>",
                &format!("<key>Weekday</key><integer>{n}</integer>"),
            )
        };
        assert_eq!(
            launchd_plist_drift(weekday(7).as_bytes(), &sunday, exe, None),
            LaunchdPlistDrift::Match,
            "Weekday 7 == Sunday"
        );
        assert_eq!(
            launchd_plist_drift(weekday(1).as_bytes(), &sunday, exe, None),
            LaunchdPlistDrift::Mismatch,
            "Weekday 1"
        );

        // Hourly StartInterval: exact seconds match, a calendar
        // trigger in its place is drift.
        let mut hourly = entry(Frequency::Hourly); // 2h30m -> StartInterval
        hourly.first_run = "2020-01-01T00:00:00".into();
        let hourly_plist = launchd_plist(&hourly, exe, 14, 30);
        assert!(hourly_plist.contains("<key>StartInterval</key><integer>9000</integer>"));
        assert_eq!(
            launchd_plist_drift(hourly_plist.as_bytes(), &hourly, exe, None),
            LaunchdPlistDrift::Match
        );
        let swapped = hourly_plist.replace(
            "<key>StartInterval</key><integer>9000</integer>",
            "<key>StartCalendarInterval</key><dict>\
             <key>Hour</key><integer>14</integer></dict>",
        );
        assert_eq!(
            launchd_plist_drift(swapped.as_bytes(), &hourly, exe, None),
            LaunchdPlistDrift::Mismatch,
            "calendar instead of interval"
        );

        // Unknown shapes trust the marker: garbage, a binary
        // plist, a bare dict fragment, a truncated file.
        for (name, bytes) in [
            ("garbage", b"not a plist".to_vec()),
            ("binary", b"bplist00\xd0\x01\x02".to_vec()),
            (
                "bare dict",
                b"<dict><key>Label</key><string>x</string></dict>".to_vec(),
            ),
            (
                "truncated",
                canonical.as_bytes()[..canonical.len() / 2].to_vec(),
            ),
        ] {
            assert_eq!(
                launchd_plist_drift(&bytes, &m, exe, None),
                LaunchdPlistDrift::Unknown,
                "{name}"
            );
        }
    }

    /// `write_launchd` semantic skip + preservation: a variant
    /// plist with user keys is left byte-for-byte (no unload;load
    /// clock reset), while a rewrite for proven drift — or an
    /// explicit re-schedule of a disabled agent — preserves the
    /// user keys and drops `Disabled`.
    #[test]
    fn write_launchd_preserves_user_keys_and_skips_semantic_match() {
        let dir = tmpdir("launchd_preserve");
        let _ = fs::remove_dir_all(&dir);
        let launchd = dir.join("LaunchAgents");
        fs::create_dir_all(&launchd).unwrap();
        let rec = Rec::default();
        let env = test_env(rec.clone(), launchd.clone());
        let mut m = entry(Frequency::Daily);
        m.file = "/tmp/macros/a & b.mcr".into();
        m.first_run = "2020-01-01T00:00:00".into();
        let plist_path = launchd.join("a & b.mcr - Macro.plist");
        let store = ScheduledMacros::at_path(dir.join("scheduled.json"));

        // Variant spelling of the same registration + user keys.
        let variant = launchd_plist(&m, &env.exe, 14, 30)
            .replace("a &amp; b.mcr - Macro", "a &#38; b.mcr - Macro")
            .replace(
                "</dict></plist>",
                "<key>WorkingDirectory</key><string>/tmp</string>\
                 <key>RunAtLoad</key><true/></dict></plist>",
            );
        fs::write(&plist_path, &variant).unwrap();
        store.write_launchd(&m, 14, 30, &env, None).unwrap();
        assert!(
            rec.calls().is_empty(),
            "semantic match churned: {:?}",
            rec.calls()
        );
        assert_eq!(fs::read_to_string(&plist_path).unwrap(), variant);

        // Drifted hour + Disabled + user keys, explicit write:
        // heals the hour, re-enables, preserves the user keys.
        let drifted = variant
            .replace("<integer>14</integer>", "<integer>9</integer>")
            .replace(
                "</dict></plist>",
                "<key>Disabled</key><true/></dict></plist>",
            );
        fs::write(&plist_path, &drifted).unwrap();
        store.write_launchd(&m, 14, 30, &env, None).unwrap();
        let calls = rec.calls();
        assert_eq!(calls.len(), 1, "same label, compound reload: {calls:?}");
        assert!(calls[0].1.contains("unload") && calls[0].1.contains("launchctl load"));
        let healed = fs::read_to_string(&plist_path).unwrap();
        assert!(healed.contains("<integer>14</integer>"), "{healed}");
        assert!(
            healed.contains("<key>WorkingDirectory</key><string>/tmp</string>"),
            "{healed}"
        );
        assert!(healed.contains("<key>RunAtLoad</key><true/>"), "{healed}");
        assert!(!healed.contains("Disabled"), "{healed}");
        assert_eq!(
            launchd_plist_drift(healed.as_bytes(), &m, &env.exe, None),
            LaunchdPlistDrift::Match
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// Startup heal on macOS respects a disabled agent and user
    /// keys, but still heals proven drift (preserving the keys).
    #[cfg(target_os = "macos")]
    #[test]
    fn apply_all_macos_respects_disabled_and_user_keys_but_heals_drift() {
        let dir = tmpdir("apply_macos_plistdrift");
        let _ = fs::remove_dir_all(&dir);
        let launchd = dir.join("LaunchAgents");
        fs::create_dir_all(&dir).unwrap();
        let mcr = dir.join("test.mcr");
        fs::write(&mcr, "DELAY : 1\n").unwrap();
        let m = file_entry(&mcr.to_string_lossy(), Frequency::Daily); // 14:30
        let plist_path = launchd.join("test.mcr - Macro.plist");

        let rec = Rec::default();
        let env = test_env(rec.clone(), launchd.clone());
        let mut store = ScheduledMacros::at_path(dir.join("scheduled.json"));
        store.all.push(m.clone());
        assert_eq!(store.apply(&m, &env), ApplyOutcome::Applied);
        assert_eq!(rec.calls().len(), 1);

        // User disables the agent, adds a key, and the hour drifts:
        // startup must not re-enable or rewrite anything.
        let disabled = fs::read_to_string(&plist_path)
            .unwrap()
            .replace("<integer>14</integer>", "<integer>9</integer>")
            .replace(
                "</dict></plist>",
                "<key>Disabled</key><true/>\
                 <key>WorkingDirectory</key><string>/tmp</string></dict></plist>",
            );
        fs::write(&plist_path, &disabled).unwrap();
        store.apply_all(&env);
        assert_eq!(rec.calls().len(), 1, "disabled agent healed back on");
        assert_eq!(fs::read_to_string(&plist_path).unwrap(), disabled);

        // Re-enabled by hand, still drifted: heal the hour,
        // preserve the user key.
        let drifted = disabled.replace("<key>Disabled</key><true/>", "");
        fs::write(&plist_path, &drifted).unwrap();
        store.apply_all(&env);
        assert_eq!(rec.calls().len(), 2, "drifted plist must heal");
        let healed = fs::read_to_string(&plist_path).unwrap();
        assert!(healed.contains("<integer>14</integer>"), "{healed}");
        assert!(
            healed.contains("<key>WorkingDirectory</key><string>/tmp</string>"),
            "{healed}"
        );

        // A matching plist with another user key: no churn.
        let variant = healed.replace(
            "</dict></plist>",
            "<key>RunAtLoad</key><true/></dict></plist>",
        );
        fs::write(&plist_path, &variant).unwrap();
        store.apply_all(&env);
        assert_eq!(rec.calls().len(), 2, "user key churned the plist");
        assert_eq!(fs::read_to_string(&plist_path).unwrap(), variant);
        let _ = fs::remove_dir_all(&dir);
    }

    /// Already-missed OneTime heal (macOS, legacy plist): a plist
    /// whose calendar date is long past (no marker recorded by the
    /// older build) is unloaded + deleted by `apply_all`, once.
    #[cfg(target_os = "macos")]
    #[test]
    fn apply_all_macos_heals_already_missed_onetime_plist_once() {
        let dir = tmpdir("onetime_heal_macos");
        let launchd = dir.join("LaunchAgents");
        fs::create_dir_all(&launchd).unwrap();
        let mcr = dir.join("test.mcr");
        fs::write(&mcr, "DELAY : 1\n").unwrap();

        let rec = Rec::default();
        let env = test_env(rec.clone(), launchd.clone());
        let mut m = entry(Frequency::OneTime);
        m.file = mcr.to_string_lossy().into_owned();
        m.first_run = "2020-01-01T00:00:00".into();
        // Legacy plist registered for the picked date itself.
        let plist = launchd_plist(&entry(Frequency::OneTime), &env.exe, 14, 30)
            .replace("<integer>2099</integer>", "<integer>2020</integer>");
        let plist_path = launchd.join("test.mcr - Macro.plist");
        fs::write(&plist_path, plist).unwrap();

        let mut store = ScheduledMacros::at_path(dir.join("scheduled.json"));
        store.all.push(m);
        store.apply_all(&env);
        assert!(!plist_path.exists(), "missed plist must be removed");
        assert_eq!(rec.calls().len(), 1, "one launchctl unload");
        assert!(rec.calls()[0].1.contains("unload"), "{:?}", rec.calls());
        store.apply_all(&env);
        assert_eq!(rec.calls().len(), 1, "heal must happen once");
        let _ = fs::remove_dir_all(&dir);
    }

    /// Already-missed OneTime heal (Windows): a legacy registration
    /// whose pick is long past is `/delete`d by `apply_all`, once;
    /// a just-registered rolled-forward pick is left pending.
    #[cfg(windows)]
    #[test]
    fn apply_all_windows_heals_already_missed_onetime_once() {
        let dir = tmpdir("onetime_heal_win");
        fs::create_dir_all(&dir).unwrap();
        let mcr = dir.join("test.mcr");
        fs::write(&mcr, "DELAY : 1\n").unwrap();

        let rec = Rec::default();
        let env = test_env(rec.clone(), dir.join("LaunchAgents"));
        let mut m = entry(Frequency::OneTime);
        m.file = mcr.to_string_lossy().into_owned();
        m.first_run = "2020-01-01T00:00:00".into();
        let mut store = ScheduledMacros::at_path(dir.join("scheduled.json"));
        store.all.push(m.clone());
        store.record_schtasks_marker(&m, &env, None); // legacy, no boundary

        store.apply_all(&env);
        let calls = rec.calls();
        assert_eq!(calls.len(), 2, "probe then delete: {calls:?}");
        assert_eq!(calls[0].0, "schtasks");
        assert!(calls[0].1.contains("/query"), "{:?}", calls[0]);
        assert!(calls[1].1.contains("/delete"), "{:?}", calls[1]);
        store.apply_all(&env);
        assert_eq!(rec.calls().len(), 2, "heal must happen once");

        // Explicit re-register rolls forward; restart must not delete
        // the pending task.
        assert_eq!(store.apply(&m, &env), ApplyOutcome::Applied);
        let after_apply = rec.calls().len();
        store.apply_all(&env);
        assert_eq!(
            rec.calls().len(),
            after_apply,
            "pending rolled-forward OneTime must not be healed away"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// An expired OneTime whose plist cannot be removed must not
    /// be tombstoned: the marker stays untouched and the next
    /// startup retries the unload/removal, without re-arming the
    /// entry. Once the plist is removable the heal completes and
    /// tombstones once.
    #[cfg(target_os = "macos")]
    #[test]
    fn apply_all_macos_retries_unremovable_expired_onetime_plist() {
        let dir = tmpdir("onetime_heal_retry_macos");
        let _ = fs::remove_dir_all(&dir);
        let launchd = dir.join("LaunchAgents");
        fs::create_dir_all(&launchd).unwrap();
        let mcr = dir.join("test.mcr");
        fs::write(&mcr, "DELAY : 1\n").unwrap();

        let rec = Rec::default();
        let env = test_env(rec.clone(), launchd.clone());
        let mut m = entry(Frequency::OneTime);
        m.file = mcr.to_string_lossy().into_owned();
        m.first_run = "2020-01-01T00:00:00".into();
        let boundary = NaiveDate::from_ymd_opt(2020, 1, 1)
            .unwrap()
            .and_hms_opt(14, 30, 0)
            .unwrap();
        let mut store = ScheduledMacros::at_path(dir.join("scheduled.json"));
        store.all.push(m.clone());
        store.record_launchd_marker(&m, &env, Some(boundary));
        let marker_before = store.applied_marker(&task_name(&m)).unwrap();
        // A directory at the plist path cannot be removed as a file.
        let plist_path = launchd.join("test.mcr - Macro.plist");
        fs::create_dir_all(&plist_path).unwrap();

        store.apply_all(&env);
        store.apply_all(&env);
        assert_eq!(rec.calls().len(), 2, "removal retried: {:?}", rec.calls());
        assert!(
            rec.calls().iter().all(|(_, a)| a.contains("unload")),
            "no re-arm: {:?}",
            rec.calls()
        );
        assert_eq!(
            store.applied_marker(&task_name(&m)).as_deref(),
            Some(marker_before.as_str()),
            "no tombstone for an unconfirmed removal"
        );
        assert_eq!(store.all.len(), 1, "entry kept for retry");

        // Removable again: heal completes, tombstones, then quiet.
        fs::remove_dir_all(&plist_path).unwrap();
        fs::write(&plist_path, "plist").unwrap();
        store.apply_all(&env);
        assert!(!plist_path.exists(), "missed plist must be removed");
        assert!(
            store
                .applied_marker(&task_name(&m))
                .is_some_and(|marker| marker.contains("onetime-expired:202001011430")),
            "tombstone after confirmed removal"
        );
        let calls = rec.calls().len();
        store.apply_all(&env);
        assert_eq!(rec.calls().len(), calls, "heal must happen once");
        let _ = fs::remove_dir_all(&dir);
    }

    /// An expired OneTime whose Windows delete is refused (or
    /// whose existence probe cannot report a status) must not be
    /// tombstoned: the task may still be registered and fire
    /// late, so the marker stays untouched and the next startup
    /// retries — without re-registering the overdue entry. A
    /// task already gone is confirmed by the probe alone, with
    /// no delete, and tombstoned once.
    #[cfg(windows)]
    #[test]
    fn apply_all_windows_retries_unconfirmed_expired_onetime_removal() {
        #[derive(Clone)]
        struct QueryRec {
            rec: Rec,
            query: Option<bool>,
            delete_ok: bool,
        }
        impl CommandRunner for QueryRec {
            fn run(&self, program: &str, args: &str) {
                self.rec.run(program, args);
            }
            fn run_argv(&self, program: &str, args: &[String]) {
                self.rec.run_argv(program, args);
            }
            fn try_run_argv(&self, program: &str, args: &[String]) -> Option<bool> {
                self.run_argv(program, args);
                match args.first().map(String::as_str) {
                    Some("/query") => self.query,
                    Some("/delete") => Some(self.delete_ok),
                    _ => Some(true),
                }
            }
        }

        let dir = tmpdir("onetime_heal_retry_win");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let mcr = dir.join("test.mcr");
        fs::write(&mcr, "DELAY : 1\n").unwrap();

        let rec = Rec::default();
        let env = test_env(rec.clone(), dir.join("LaunchAgents"));
        let mut m = entry(Frequency::OneTime);
        m.file = mcr.to_string_lossy().into_owned();
        m.first_run = "2020-01-01T00:00:00".into();
        let mut store = ScheduledMacros::at_path(dir.join("scheduled.json"));
        store.all.push(m.clone());
        store.record_schtasks_marker(&m, &env, None);
        let marker_before = store.applied_marker(&task_name(&m)).unwrap();

        // Task exists, delete refused: retried, never tombstoned
        // or re-registered.
        let refused = QueryRec {
            rec: Rec::default(),
            query: Some(true),
            delete_ok: false,
        };
        let refused_env = test_env(refused.clone(), dir.join("LaunchAgents"));
        store.apply_all(&refused_env);
        store.apply_all(&refused_env);
        let calls = refused.rec.calls();
        assert_eq!(calls.len(), 4, "probe+delete retried: {calls:?}");
        assert!(
            !calls.iter().any(|(_, a)| a.contains("/create")),
            "no re-arm: {calls:?}"
        );
        assert_eq!(
            store.applied_marker(&task_name(&m)).as_deref(),
            Some(marker_before.as_str()),
            "no tombstone for a refused delete"
        );
        assert_eq!(store.all.len(), 1, "entry kept for retry");

        // Probe status unknown: no delete is attempted on a guess,
        // and still no tombstone.
        let unknown = QueryRec {
            rec: Rec::default(),
            query: None,
            delete_ok: true,
        };
        let unknown_env = test_env(unknown.clone(), dir.join("LaunchAgents"));
        store.apply_all(&unknown_env);
        let calls = unknown.rec.calls();
        assert_eq!(calls.len(), 1, "probe only: {calls:?}");
        assert!(calls[0].1.contains("/query"), "{calls:?}");
        assert_eq!(
            store.applied_marker(&task_name(&m)).as_deref(),
            Some(marker_before.as_str()),
            "no tombstone for an unknown probe"
        );

        // Task already gone: probe confirms, no delete, tombstoned
        // once and quiet afterwards.
        let gone = QueryRec {
            rec: Rec::default(),
            query: Some(false),
            delete_ok: false,
        };
        let gone_env = test_env(gone.clone(), dir.join("LaunchAgents"));
        store.apply_all(&gone_env);
        let calls = gone.rec.calls();
        assert_eq!(calls.len(), 1, "probe only: {calls:?}");
        assert!(
            store
                .applied_marker(&task_name(&m))
                .is_some_and(|marker| marker.contains("onetime-expired:202001011430")),
            "tombstone after confirmed removal"
        );
        store.apply_all(&gone_env);
        assert_eq!(gone.rec.calls().len(), 1, "heal must happen once");
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn remove_linux_deletes_block_and_marker() {
        let dir = tmpdir("remove_linux");
        fs::create_dir_all(&dir).unwrap();
        let mcr = dir.join("test.mcr");
        fs::write(&mcr, "DELAY : 1\n").unwrap();

        let rec = Rec::default();
        let env = test_env(rec.clone(), dir.join("LaunchAgents"));
        let mut m = entry(Frequency::Daily);
        m.file = mcr.to_string_lossy().into_owned();

        let mut store = ScheduledMacros::at_path(dir.join("scheduled.json"));
        assert_eq!(store.register(&m, &env).apply, ApplyOutcome::Applied);
        assert!(dir.join("scheduled.applied.json").exists());
        assert!(fs::read_to_string(dir.join("scheduled.json"))
            .unwrap()
            .contains("test.mcr"));

        store.remove(&m, &env).unwrap();
        // Entry must leave the store too, or the next apply_all would
        // resurrect the removed schedule (marker is gone).
        assert!(store.all.is_empty());
        assert!(!fs::read_to_string(dir.join("scheduled.json"))
            .unwrap()
            .contains("test.mcr"));
        let calls = rec.calls();
        assert_eq!(calls.len(), 2, "{calls:?}");
        assert_eq!(calls[1].0, "/bin/sh");
        assert!(
            calls[1].1.starts_with(CRON_PATH_SETUP)
                && calls[1].1[CRON_PATH_SETUP.len()..].starts_with("lk=/tmp/openrecorder-crontab-")
                && calls[1].1.contains("test.mcr_u20_-_u20_Macro")
                && calls[1].1.ends_with("crontab - <$u"),
            "{}",
            calls[1].1
        );
        assert!(
            !dir.join("scheduled.applied.json").exists(),
            "marker must be dropped"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// Remove-side mirror of the apply unknown-status rule: when
    /// the crontab delete fails (or its status is unknown), the
    /// entry and its applied-spec marker must survive and the
    /// failure must surface — dropping them orphaned a
    /// still-installed block firing forever, with nothing left
    /// that lists it or could retry the delete. A later remove
    /// with a working backend completes normally.
    #[cfg(target_os = "linux")]
    #[test]
    fn remove_linux_failed_backend_keeps_entry_and_marker_for_retry() {
        let dir = tmpdir("remove_linux_fail");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let mcr = dir.join("test.mcr");
        fs::write(&mcr, "DELAY : 1\n").unwrap();
        let mut m = entry(Frequency::Daily);
        m.file = mcr.to_string_lossy().into_owned();

        let rec = Rec::default();
        let env = test_env(rec.clone(), dir.join("LaunchAgents"));
        let mut store = ScheduledMacros::at_path(dir.join("scheduled.json"));
        assert_eq!(store.register(&m, &env).apply, ApplyOutcome::Applied);
        assert!(store.applied_marker(&task_name(&m)).is_some());

        for status in [Some(false), None] {
            let failing = StatusRec {
                rec: Rec::default(),
                status,
            };
            let failing_env = test_env(failing, dir.join("LaunchAgents"));
            assert!(
                store.remove(&m, &failing_env).is_err(),
                "unconfirmed removal ({status:?}) must surface"
            );
            assert_eq!(store.all.len(), 1, "entry kept for retry");
            assert!(
                store.applied_marker(&task_name(&m)).is_some(),
                "marker kept: it is the record the task may still exist"
            );
            assert!(
                fs::read_to_string(dir.join("scheduled.json"))
                    .unwrap()
                    .contains("test.mcr"),
                "store on disk still lists the entry"
            );
        }

        // Retry with a working backend removes entry + marker.
        store.remove(&m, &env).unwrap();
        assert!(store.all.is_empty());
        assert!(store.applied_marker(&task_name(&m)).is_none());
        let _ = fs::remove_dir_all(&dir);
    }

    /// Same rule on the `register` displaced path: scheduling the
    /// same file under a symlink basename whose old block cannot
    /// be removed must keep the displaced entry (ahead of the
    /// winner) so the next `apply_all` superseded sweep retries
    /// the removal, instead of orphaning the old block firing
    /// alongside the new schedule.
    #[cfg(target_os = "linux")]
    #[test]
    fn register_displaced_removal_failure_keeps_superseded_entry() {
        let dir = tmpdir("reg_displaced_fail");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let real = dir.join("real.mcr");
        fs::write(&real, "DELAY : 1\n").unwrap();
        let alias = dir.join("alias.mcr");
        std::os::unix::fs::symlink(&real, &alias).unwrap();
        let old = file_entry(&real.to_string_lossy(), Frequency::Daily);
        let fresh = file_entry(&alias.to_string_lossy(), Frequency::Weekly);

        let mut store = ScheduledMacros::at_path(dir.join("scheduled.json"));
        let rec = Rec::default();
        let env = test_env(rec.clone(), dir.join("LaunchAgents"));
        assert_eq!(store.register(&old, &env).apply, ApplyOutcome::Applied);

        let failing = FailScriptRec {
            rec: Rec::default(),
            fail_script: cron_remove_script(&old),
        };
        let failing_env = test_env(failing, dir.join("LaunchAgents"));
        let outcome = store.register(&fresh, &failing_env);
        assert_eq!(outcome.apply, ApplyOutcome::Applied);
        assert_eq!(outcome.save_error, None);
        assert_eq!(
            store.all.len(),
            2,
            "displaced entry kept for retry: {:?}",
            store.all
        );
        assert_eq!(store.all[0].file, old.file, "superseded entry first");
        assert_eq!(store.all[1].file, fresh.file, "winner last");
        assert!(
            store.applied_marker(&task_name(&old)).is_some(),
            "old marker kept while its block may still be installed"
        );
        let disk = fs::read_to_string(dir.join("scheduled.json")).unwrap();
        assert!(
            disk.contains("real.mcr") && disk.contains("alias.mcr"),
            "both entries persisted: {disk}"
        );

        // Next startup with a working backend: the superseded
        // sweep removes the old block and tombstones it.
        store.apply_all(&env);
        assert!(
            rec.calls()
                .iter()
                .any(|(_, args)| *args == cron_remove_script(&old)),
            "superseded removal retried at startup: {:?}",
            rec.calls()
        );
        let marker = store.applied_marker(&task_name(&old)).unwrap();
        assert!(
            marker.ends_with(SUPERSEDED_REMOVED_SUFFIX),
            "removal tombstoned: {marker}"
        );
        assert_eq!(store.all.len(), 1, "displaced entry pruned at startup");
        assert_eq!(store.all[0].file, fresh.file);
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn register_linux_applies_and_persists() {
        // F9 fixed on Linux: the entry now fires (crontab block) instead
        // of persisting as a never-applied phantom.
        let dir = tmpdir("register_linux");
        fs::create_dir_all(&dir).unwrap();
        let mcr = dir.join("test.mcr");
        fs::write(&mcr, "DELAY : 1\n").unwrap();
        let pm = mcr.to_string_lossy().into_owned();

        let rec = Rec::default();
        let env = test_env(rec.clone(), dir.join("LaunchAgents"));
        let store_path = dir.join("scheduled.json");
        let mut store = ScheduledMacros::at_path(store_path.clone());

        let outcome = store.register(&file_entry(&pm, Frequency::Daily), &env);
        assert_eq!(outcome.apply, ApplyOutcome::Applied);
        assert_eq!(outcome.save_error, None);
        assert_eq!(rec.calls().len(), 1, "a crontab install must run");
        assert_eq!(store.all.len(), 1);
        assert!(store_path.exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn apply_linux_inexpressible_hourly_fails_without_persisting() {
        let dir = tmpdir("apply_linux_bad");
        fs::create_dir_all(&dir).unwrap();
        let mcr = dir.join("test.mcr");
        fs::write(&mcr, "DELAY : 1\n").unwrap();
        let pm = mcr.to_string_lossy().into_owned();

        let rec = Rec::default();
        let env = test_env(rec.clone(), dir.join("LaunchAgents"));
        let store_path = dir.join("scheduled.json");
        let mut store = ScheduledMacros::at_path(store_path.clone());

        let mut m = file_entry(&pm, Frequency::Hourly);
        m.interval_hours = 1;
        m.interval_minutes = 10; // every 70 minutes — cron cannot express
        let outcome = store.register(&m, &env);
        assert!(
            matches!(outcome.apply, ApplyOutcome::Failed(_)),
            "{outcome:?}"
        );
        assert_eq!(outcome.save_error, None, "save not attempted on Failed");
        assert!(
            rec.calls().is_empty(),
            "nothing installed for a bad interval"
        );
        assert!(store.all.is_empty(), "Failed must not persist a phantom");
        let _ = fs::remove_dir_all(&dir);
    }

    // ---------- crafted scheduled.json clamps (audit r7) ----------

    /// Hand-edited `scheduled.json` can carry out-of-range integers; the
    /// OS-task outputs must clamp them into the documented domains like
    /// the specified consumers do (launchd `<integer>` / schtasks `/d`, `/mo`).
    #[test]
    fn crafted_json_values_clamp_in_launchd_plist() {
        let entries: Vec<ScheduledMacro> = serde_json::from_str(
            r#"[
                {"File":"/tmp/w.mcr","Frequency":"Weekly","DayOfWeek":9,"Time":"09:00"},
                {"File":"/tmp/m0.mcr","Frequency":"Monthly","DayOfMonth":0,"Time":"09:00"},
                {"File":"/tmp/m40.mcr","Frequency":"Monthly","DayOfMonth":40,"Time":"09:00"},
                {"File":"/tmp/h.mcr","Frequency":"Hourly","IntervalHours":0,"IntervalMinutes":-30,"Time":"09:00"}
            ]"#,
        )
        .unwrap();
        assert_eq!(entries.len(), 4);

        // Weekly day_of_week=9 -> reference AllDays: the Weekday key is
        // OMITTED entirely (fires daily), not clamped to a day (b2q).
        let plist = launchd_plist(&entries[0], "exe", 9, 5);
        assert!(
            !plist.contains("<key>Weekday</key>"),
            "out-of-range DayOfWeek must omit Weekday: {plist}"
        );

        // Monthly day_of_month=0 -> Day 1; =40 -> Day 31.
        let plist = launchd_plist(&entries[1], "exe", 9, 5);
        assert!(
            plist.contains("<key>Day</key><integer>1</integer>"),
            "{plist}"
        );
        let plist = launchd_plist(&entries[2], "exe", 9, 5);
        assert!(
            plist.contains("<key>Day</key><integer>31</integer>"),
            "{plist}"
        );

        // Hourly interval_minutes=-30 (hours=0) -> operands clamp at 0,
        // then the 60s floor applies -> non-negative StartInterval.
        let plist = launchd_plist(&entries[3], "exe", 9, 5);
        assert!(
            plist.contains("<key>StartInterval</key><integer>60</integer>"),
            "{plist}"
        );
    }

    #[test]
    fn crafted_json_values_clamp_in_schtasks_argv() {
        // schtasks Monthly `/d` clamps day_of_month into 1..=31.
        let mut m = entry(Frequency::Monthly);
        m.day_of_month = 0;
        let args = schtasks_create_argv(&m, "exe", 14, 30);
        let d = args.iter().position(|a| a == "/d").unwrap();
        assert_eq!(args[d + 1], "1", "{args:?}");
        m.day_of_month = 40;
        let args = schtasks_create_argv(&m, "exe", 14, 30);
        let d = args.iter().position(|a| a == "/d").unwrap();
        assert_eq!(args[d + 1], "31", "{args:?}");

        // Negative Hourly intervals clamp at 0 before the /mo math —
        // never a negative `/mo` value.
        let mut m = entry(Frequency::Hourly);
        m.interval_hours = -3;
        m.interval_minutes = -30;
        let args = schtasks_create_argv(&m, "exe", 14, 30);
        let mo = args.iter().position(|a| a == "/mo").unwrap();
        let value: i64 = args[mo + 1].parse().unwrap();
        assert!(value >= 0, "/mo went negative: {args:?}");
        assert_eq!(value, 1, "0h0m floors to /mo 1: {args:?}");

        // Mixed sign: minutes=-30 clamps to 0, so hours=2 takes the
        // `/sc hourly /mo <hours>` arm — still non-negative.
        m.interval_hours = 2;
        let args = schtasks_create_argv(&m, "exe", 14, 30);
        let mo = args.iter().position(|a| a == "/mo").unwrap();
        assert_eq!(args[mo + 1], "2", "{args:?}");
        let sc = args.iter().position(|a| a == "/sc").unwrap();
        assert_eq!(args[sc + 1], "hourly", "{args:?}");
    }

    #[test]
    fn crafted_first_run_outside_dotnet_year_range_falls_back() {
        // chrono accepts years outside .NET DateTime's 1..=9999; a
        // crafted `scheduled.json` must fall back to now+5min like a
        // `TryParse` failure instead of emitting invalid scheduler data.
        let entries: Vec<ScheduledMacro> = serde_json::from_str(
            r#"[
                {"File":"/tmp/y0.mcr","Frequency":"OneTime","FirstRun":"0000-01-01T00:00:00"},
                {"File":"/tmp/y10000.mcr","Frequency":"OneTime","FirstRun":"10000-01-01T00:00:00"}
            ]"#,
        )
        .unwrap();
        assert_eq!(entries.len(), 2);
        for m in &entries {
            let year = first_run_date(m).year();
            assert!(
                (2024..=2100).contains(&year),
                "year {year} — fallback missed"
            );
        }
    }

    #[test]
    fn onetime_garbage_first_run_rolls_to_now_plus_5min_not_1min() {
        // F5: a crafted OneTime entry with an unparseable `FirstRun`
        // used to take only the DATE from the now+5min fallback and
        // re-apply `Time`'s hh:mm — with a past `Time` the candidate
        // landed in the past and `onetime_start` rolled it to now+1min.
        // The `FirstRunDate` fallback is now+5min as a WHOLE
        // datetime, so the roll must land there.
        let mut m = entry(Frequency::OneTime);
        m.first_run = "garbage".into();
        m.time = "00:00".into(); // past wall-clock time today
        let start = onetime_start(&m, 0, 0);
        let now = Local::now().naive_local();
        assert!(
            start > now + Duration::minutes(4),
            "start {start} should be ~now+5min, not now+1min"
        );
        assert!(
            start <= now + Duration::minutes(6),
            "start {start} overshot now+5min"
        );
        // The same garbage entry must NOT look "passed" to apply_all
        // (its effective start is ~5min in the future).
        assert!(!onetime_pick_passed(&m));
        // An out-of-range year is the same `TryParse` failure.
        m.first_run = "10000-01-01T00:00:00".into();
        let start = onetime_start(&m, 0, 0);
        let now = Local::now().naive_local();
        assert!(start > now + Duration::minutes(4), "start {start}");
        // ... while a PARSEABLE past pick still rolls to now+1min
        // (the intended "run once soon" behaviour, unchanged).
        m.first_run = "2020-01-01T00:00:00".into();
        let start = onetime_start(&m, 0, 0);
        let now = Local::now().naive_local();
        assert!(start > now, "start {start}");
        assert!(
            start <= now + Duration::minutes(2),
            "parseable past pick should roll to now+1min, got {start}"
        );
    }

    #[test]
    fn crafted_interval_overflow_clamps_schtasks_mo_upper_bounds() {
        // schtasks `/mo` domains: hourly 1..=23, minute 1..=1439. The
        // reference implementation passes raw values; the crafted-input-clamp policy
        // caps them like the lower-bound clamps.
        let mut m = entry(Frequency::Hourly);
        m.interval_hours = 24;
        m.interval_minutes = 0;
        let args = schtasks_create_argv(&m, "exe", 14, 30);
        let mo = args.iter().position(|a| a == "/mo").unwrap();
        assert_eq!(args[mo + 1], "23", "{args:?}");
        let sc = args.iter().position(|a| a == "/sc").unwrap();
        assert_eq!(args[sc + 1], "hourly", "{args:?}");

        // 1440 minutes = the minute-arm ceiling -> clamps to 1439.
        m.interval_hours = 0;
        m.interval_minutes = 1440;
        let args = schtasks_create_argv(&m, "exe", 14, 30);
        let mo = args.iter().position(|a| a == "/mo").unwrap();
        assert_eq!(args[mo + 1], "1439", "{args:?}");
        let sc = args.iter().position(|a| a == "/sc").unwrap();
        assert_eq!(args[sc + 1], "minute", "{args:?}");

        // Mixed overflow: the total (not the clamped hours operand)
        // drives the minute-arm /mo — 100h30m -> 1439, not 1410.
        m.interval_hours = 100;
        m.interval_minutes = 30;
        let args = schtasks_create_argv(&m, "exe", 14, 30);
        let mo = args.iter().position(|a| a == "/mo").unwrap();
        assert_eq!(args[mo + 1], "1439", "{args:?}");
    }

    // ---------- T2 pins: apply_all resurrection / interval reset /
    // basename collisions / schtasks swallow / crafted edges ----------
    //
    // Audit refs: audit/w3-scheduler-deep.md findings F2/F3/F4/F5/F7/F8/
    // F9/F13 and audit/w4-test-gap-round2.md §4.2 + §5 bead T2. These
    // tests pin behavior — they are NOT a fix. Note the header
    // doc (lines 12-44): the W3-M8 batch already landed partial fixes —
    // `apply_all` probes per-entry (macOS: plist must exist; Windows:
    // recorded-spec marker must be stale, b2q) and `write_launchd`
    // skips `unload;load` when the plist is unchanged (so the Hourly
    // `StartInterval` clock survives). The b2q batch additionally
    // landed: Windows schtasks exit-status -> `ApplyOutcome::Failed`,
    // task-name (basename) upsert so colliding files can't leave
    // phantom store entries, and `ConvertDayOfWeek(_) => AllDays`
    // fidelity for crafted `DayOfWeek` values. Still pinned as
    // documented residuals: the 0h0m Hourly floor (the reference's
    // `TimeSpan(0,0,0)` repetition is degenerate — Task Scheduler
    // behavior undefined) and Linux `UnsupportedPlatform` persisting
    // the entry (cross-platform design store semantics; the platform is unsupported
    // anyway).

    /// F3 (partial fix, macOS side): `load_and_apply_all` (main.rs:477)
    /// -> `load()` + `apply_all(env)` runs at every UI start — including
    /// inside scheduled firings (`exe "file" /a /c` goes through
    /// `run_ui`). CURRENT macOS behavior: `apply_all` probes each entry
    /// via `os_registration_present` — a missing plist (user-deleted or
    /// never-created LaunchAgent) is SKIPPED, not resurrected; an
    /// existing-but-changed plist is healed (rewrite + `unload;load`).
    /// Pre-W3-M8 this re-registered EVERY entry every launch.
    #[cfg(target_os = "macos")]
    #[test]
    fn apply_all_macos_probes_each_entry_no_resurrect_but_heals() {
        let dir = tmpdir("apply_all_multi");
        let launchd = dir.join("LaunchAgents");
        let a = dir.join("a.mcr");
        let b = dir.join("b.mcr");
        fs::create_dir_all(&dir).unwrap();
        fs::write(&a, "DELAY : 1\n").unwrap();
        fs::write(&b, "DELAY : 1\n").unwrap();
        let pa = a.to_string_lossy().into_owned();
        let pb = b.to_string_lossy().into_owned();

        let rec = Rec::default();
        let env = test_env(rec.clone(), launchd.clone());
        let plist_b = launchd.join("b.mcr - Macro.plist");

        let mut store = ScheduledMacros::at_path(dir.join("scheduled.json"));
        store.all = vec![
            file_entry(&pa, Frequency::Daily),
            file_entry(&pb, Frequency::Daily),
        ];

        // Only A was ever explicitly registered -> only A has a plist.
        assert_eq!(store.apply(&store.all[0], &env), ApplyOutcome::Applied);
        assert_eq!(rec.calls().len(), 1);

        // Startup apply_all round 1: A's plist is byte-identical -> no
        // `unload;load`; B's plist is absent -> skipped, NOT resurrected.
        store.apply_all(&env);
        assert_eq!(
            rec.calls().len(),
            1,
            "identical plist must not be unload;loaded (F4 clock reset)"
        );
        assert!(
            !plist_b.exists(),
            "deleted/never-created agent resurrected (F3)"
        );

        // Change A's schedule -> heal path rewrites + reloads A only;
        // B stays dead (per-entry probe, not all-or-nothing).
        store.all[0].time = "10:00".into();
        store.apply_all(&env);
        let calls = rec.calls();
        assert_eq!(calls.len(), 2);
        assert!(
            calls[1].1.contains("a.mcr - Macro.plist"),
            "expected heal reload of A, got {:?}",
            calls[1]
        );
        assert!(!plist_b.exists(), "B resurrected during A's heal");
        let _ = fs::remove_dir_all(&dir);
    }

    /// F4 (fix pinned): the scheduled firing itself (`/a /c`) re-enters
    /// `run_ui` -> `load_and_apply_all` -> `apply_all`. CURRENT behavior:
    /// an unchanged plist is never `unload;load`ed, so the Hourly
    /// `StartInterval` clock keeps running across firings and restarts.
    /// Pre-fix EVERY apply_all reset the interval (audit F4: "Hourly
    /// cadence drifts"). A genuinely changed schedule still reloads —
    /// that is the intended heal.
    #[cfg(target_os = "macos")]
    #[test]
    fn hourly_start_interval_clock_survives_repeat_apply_all() {
        let dir = tmpdir("hourly_clock");
        let launchd = dir.join("LaunchAgents");
        let mcr = dir.join("hourly.mcr");
        fs::create_dir_all(&dir).unwrap();
        fs::write(&mcr, "DELAY : 1\n").unwrap();
        let pm = mcr.to_string_lossy().into_owned();

        let rec = Rec::default();
        let env = test_env(rec.clone(), launchd.clone());
        let mut m = file_entry(&pm, Frequency::Hourly);
        m.interval_hours = 1;
        m.interval_minutes = 0;

        let mut store = ScheduledMacros::at_path(dir.join("scheduled.json"));
        store.all.push(m.clone());

        // Explicit register -> plist written + one unload;load.
        assert_eq!(store.apply(&m, &env), ApplyOutcome::Applied);
        assert_eq!(rec.calls().len(), 1);

        // Simulate 3 scheduled firings / app restarts: apply_all each
        // time. Identical plist -> ZERO additional launchctl calls ->
        // StartInterval clock never resets.
        for round in 0..3 {
            store.apply_all(&env);
            assert_eq!(
                rec.calls().len(),
                1,
                "apply_all round {round} reset the interval clock (F4)"
            );
        }

        // A real schedule change still heals: new plist -> unload;load.
        store.all[0].interval_minutes = 30;
        store.apply_all(&env);
        assert_eq!(rec.calls().len(), 2);
        let _ = fs::remove_dir_all(&dir);
    }

    /// F3/F4 (Windows side — FIXED by b2q): `apply_all` no longer
    /// re-emits `schtasks /create /f` for every entry on every launch.
    /// The gate is the recorded-spec marker (`scheduled.applied.json`
    /// sidecar): the FIRST apply_all `/create`s each entry and records
    /// its fingerprint; subsequent apply_alls skip unchanged specs —
    /// so the schtasks repetition anchor is not reset on every app
    /// start / `/a /c` firing, and a user-deleted task stays deleted
    /// (the marker does not resurrect it). A changed entry (edited
    /// `scheduled.json`, moved exe) re-registers — the heal path.
    #[cfg(windows)]
    #[test]
    fn apply_all_windows_dedups_unchanged_specs() {
        let dir = tmpdir("apply_all_win");
        fs::create_dir_all(&dir).unwrap();
        let a = dir.join("a.mcr");
        let b = dir.join("b.mcr");
        fs::write(&a, "DELAY : 1\n").unwrap();
        fs::write(&b, "DELAY : 1\n").unwrap();
        let pa = a.to_string_lossy().into_owned();
        let pb = b.to_string_lossy().into_owned();

        let rec = Rec::default();
        let env = test_env(rec.clone(), dir.join("LaunchAgents"));
        let mut store = ScheduledMacros::at_path(dir.join("scheduled.json"));
        store.all = vec![
            file_entry(&pa, Frequency::Daily),
            file_entry(&pb, Frequency::Weekly),
        ];

        store.apply_all(&env);
        let calls = rec.calls();
        assert_eq!(calls.len(), 2, "one schtasks /create per entry");
        assert!(calls.iter().all(|(p, _)| p == "schtasks"));
        assert!(calls[0].1.contains("/create") && calls[0].1.contains("/f"));
        assert!(calls[0].1.contains("a.mcr - Macro"), "{:?}", calls[0]);
        assert!(calls[1].1.contains("b.mcr - Macro"), "{:?}", calls[1]);

        // Spec markers recorded -> next launch/firing emits NOTHING.
        store.apply_all(&env);
        assert_eq!(
            rec.calls().len(),
            2,
            "unchanged specs must not be re-/create /f'd (b2q)"
        );
        store.apply_all(&env);
        assert_eq!(rec.calls().len(), 2);

        // A changed entry heals: new spec -> one new /create.
        store.all[0].time = "10:00".into();
        store.apply_all(&env);
        let calls = rec.calls();
        assert_eq!(calls.len(), 3, "changed spec must re-register");
        assert!(calls[2].1.contains("a.mcr - Macro"), "{:?}", calls[2]);
        let _ = fs::remove_dir_all(&dir);
    }

    /// w10-registry-equiv (Windows side of the same bug): a past-OneTime
    /// re-`/create /f`-d at every launch re-arms `/sc once` with a fresh
    /// rolled `/sd`+`/st` -> the macro fires ~1min after every app start.
    /// apply_all now skips past-OneTime picks entirely; a future OneTime
    /// still re-registers (the heal path is preserved).
    #[cfg(windows)]
    #[test]
    fn apply_all_windows_skips_past_onetime_but_heals_future() {
        let dir = tmpdir("apply_all_win_onetime");
        fs::create_dir_all(&dir).unwrap();
        let past = dir.join("past.mcr");
        let future = dir.join("future.mcr");
        fs::write(&past, "DELAY : 1\n").unwrap();
        fs::write(&future, "DELAY : 1\n").unwrap();

        let rec = Rec::default();
        let env = test_env(rec.clone(), dir.join("LaunchAgents"));
        let mut past_entry = file_entry(past.to_str().unwrap(), Frequency::OneTime);
        past_entry.first_run = "2020-01-01T00:00:00".into(); // past -> skip
        let future_entry = file_entry(future.to_str().unwrap(), Frequency::OneTime); // 2099

        let mut store = ScheduledMacros::at_path(dir.join("scheduled.json"));
        store.all = vec![past_entry, future_entry];

        store.apply_all(&env);
        let calls = rec.calls();
        assert_eq!(
            calls.len(),
            1,
            "past OneTime must not be re-created: {calls:?}"
        );
        assert!(calls[0].1.contains("/sc once"), "{:?}", calls[0]);
        assert!(
            calls[0].1.contains("future.mcr"),
            "only the future OneTime should register: {:?}",
            calls[0]
        );
        assert!(!calls[0].1.contains("past.mcr"), "{:?}", calls[0]);

        // Repeat launches: the past entry stays skipped AND the future
        // entry's unchanged spec is deduped by the applied-marker
        // (b2q) — no second /create at all.
        store.apply_all(&env);
        assert_eq!(
            rec.calls().len(),
            1,
            "past OneTime re-armed / spec not deduped"
        );

        // Heal path preserved: editing the future entry's schedule
        // changes its spec fingerprint -> one re-/create.
        store.all[1].time = "12:00".into();
        store.apply_all(&env);
        assert_eq!(
            rec.calls().len(),
            2,
            "changed future OneTime lost its heal path"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// F2/K13 (FIXED by b2q): `CommandRunner::try_run_argv` now carries
    /// the child exit status. A runner reporting `Some(false)` (nonzero
    /// schtasks exit — e.g. access denied on `/rl HIGHEST` unelevated —
    /// or a spawn failure) makes `apply` return
    /// [`ApplyOutcome::Failed`], the `RegisterTaskDefinition` throw
    /// analogue: `register` early-returns BEFORE upsert+save so the
    /// entry is NOT persisted, and no applied-marker is recorded so the
    /// next `apply_all` retries the heal. APP-3: a runner that cannot
    /// report a status (`None`) is a failure too — no persist, no
    /// marker — instead of the old best-effort `Applied` that masked
    /// the failure forever.
    /// schtasks `/st`+`/sd` acceptance on `/sc minute` remains
    /// unverified (needs a real Windows smoke test — w4 T12).
    #[cfg(windows)]
    #[test]
    fn apply_windows_failed_schtasks_surfaces_failed_and_skips_marker() {
        let dir = tmpdir("apply_win_fail");
        fs::create_dir_all(&dir).unwrap();
        let mcr = dir.join("test.mcr");
        fs::write(&mcr, "DELAY : 1\n").unwrap();
        let pm = mcr.to_string_lossy().into_owned();

        // Status-reporting runner whose schtasks exits nonzero.
        let rec = StatusRec {
            status: Some(false),
            ..StatusRec::default()
        };
        let env = test_env(rec.clone(), dir.join("LaunchAgents"));
        let store_path = dir.join("scheduled.json");
        let mut store = ScheduledMacros::at_path(store_path.clone());

        let outcome = store.register(&file_entry(&pm, Frequency::Hourly), &env);
        assert!(
            matches!(outcome.apply, ApplyOutcome::Failed(_)),
            "schtasks failure must surface Failed, got {outcome:?}"
        );
        assert_eq!(rec.calls().len(), 1);
        assert_eq!(rec.calls()[0].0, "schtasks");
        // `RegisterTaskDefinition` throws BEFORE the entry is added —
        // nothing persisted, no marker recorded.
        assert!(
            store.all.is_empty(),
            "failed apply must not persist the entry"
        );
        assert!(!store_path.exists());
        assert!(!dir.join("scheduled.applied.json").exists());

        // Status-unknown runner (`None`): APP-3 — NOT `Applied`, not
        // persisted, no marker, so a later `apply_all` retries instead
        // of deduping a task that may never have registered.
        let rec2 = StatusRec {
            status: None,
            ..StatusRec::default()
        };
        let env2 = test_env(rec2.clone(), dir.join("LaunchAgents"));
        let mut store2 = ScheduledMacros::at_path(store_path.clone());
        let outcome = store2.register(&file_entry(&pm, Frequency::Hourly), &env2);
        assert!(
            matches!(outcome.apply, ApplyOutcome::Failed(_)),
            "unknown schtasks status must surface Failed, got {outcome:?}"
        );
        assert!(store2.all.is_empty());
        assert!(!store_path.exists());
        assert!(!dir.join("scheduled.applied.json").exists());
        let _ = fs::remove_dir_all(&dir);
    }

    /// APP-3 (Linux arm, same masking as schtasks): a `crontab`
    /// install whose exit status is unknown (`None`) must NOT be
    /// recorded `Applied` with the dedup marker — that masked the
    /// failure forever. It surfaces `Failed`, records no marker, and
    /// the next `apply_all` retries. Known failure (`Some(false)`)
    /// keeps its existing behaviour; success (`Some(true)`) is
    /// `Applied` + marker + deduped thereafter.
    #[cfg(target_os = "linux")]
    #[test]
    fn apply_linux_unknown_status_fails_without_marker_and_retries() {
        let dir = tmpdir("apply_linux_unknown");
        fs::create_dir_all(&dir).unwrap();
        let mcr = dir.join("test.mcr");
        fs::write(&mcr, "DELAY : 1\n").unwrap();
        let pm = mcr.to_string_lossy().into_owned();
        let marker = dir.join("scheduled.applied.json");

        // Entry already persisted (e.g. from an earlier session), so
        // `apply_all` is the retry path under test.
        let mut store = ScheduledMacros::at_path(dir.join("scheduled.json"));
        store.all.push(file_entry(&pm, Frequency::Daily));

        // Unknown status: Failed, no marker, retried every apply_all.
        let rec = StatusRec {
            status: None,
            ..StatusRec::default()
        };
        let env = test_env(rec.clone(), dir.join("LaunchAgents"));
        let outcome = store.apply(&store.all[0].clone(), &env);
        assert!(
            matches!(outcome, ApplyOutcome::Failed(_)),
            "unknown crontab status must surface Failed, got {outcome:?}"
        );
        assert!(!marker.exists(), "unknown status must not record a marker");
        store.apply_all(&env);
        store.apply_all(&env);
        assert_eq!(
            rec.calls().len(),
            3,
            "unknown-status entry must be retried, not deduped: {:?}",
            rec.calls()
        );
        assert!(!marker.exists());

        // Known failure: existing behaviour unchanged (Failed, no marker).
        let rec_fail = StatusRec {
            status: Some(false),
            ..StatusRec::default()
        };
        let env_fail = test_env(rec_fail, dir.join("LaunchAgents"));
        assert!(matches!(
            store.apply(&store.all[0].clone(), &env_fail),
            ApplyOutcome::Failed(_)
        ));
        assert!(!marker.exists());

        // Success: Applied + marker, then apply_all dedups.
        let rec_ok = StatusRec {
            status: Some(true),
            ..StatusRec::default()
        };
        let env_ok = test_env(rec_ok.clone(), dir.join("LaunchAgents"));
        assert_eq!(
            store.apply(&store.all[0].clone(), &env_ok),
            ApplyOutcome::Applied
        );
        assert!(marker.exists());
        store.apply_all(&env_ok);
        assert_eq!(
            rec_ok.calls().len(),
            1,
            "applied entry must be deduped by the marker"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// Runner with a scripted `crontab -l` capture for the drift
    /// probe: `capture` is what the probe sees (`None` = no capture
    /// channel / unreadable), installs record like [`Rec`].
    #[cfg(target_os = "linux")]
    #[derive(Clone, Default)]
    struct ProbeRec {
        rec: Rec,
        capture: Rc<RefCell<Option<(bool, String)>>>,
        captures: Rc<RefCell<usize>>,
    }

    #[cfg(target_os = "linux")]
    impl CommandRunner for ProbeRec {
        fn run(&self, program: &str, args: &str) {
            self.rec.run(program, args);
        }
        fn run_argv(&self, program: &str, args: &[String]) {
            self.rec.run_argv(program, args);
        }
        fn try_run_argv(&self, program: &str, args: &[String]) -> Option<bool> {
            self.run_argv(program, args);
            Some(true)
        }
        fn capture_argv(&self, program: &str, args: &[String]) -> Option<(bool, Vec<u8>)> {
            assert_eq!(program, "crontab");
            assert_eq!(args, ["-l".to_string()]);
            *self.captures.borrow_mut() += 1;
            self.capture
                .borrow()
                .clone()
                .map(|(ok, text)| (ok, text.into_bytes()))
        }
    }

    /// Same-slot race, Linux arm: store+marker settled on the
    /// winner (14:30) but the installed crontab block still holds
    /// the loser's schedule (09:00) — the marker gate alone skipped
    /// this forever. `apply_all` must probe the block and heal it,
    /// while a matching block, an absent block (user-deleted stays
    /// deleted), an unreadable crontab and a hand-broken
    /// unterminated block all trust the marker (no rewrite).
    #[cfg(target_os = "linux")]
    #[test]
    fn apply_all_linux_heals_drifted_cron_block_but_trusts_absent_or_unknown() {
        let dir = tmpdir("apply_linux_drift");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let mcr = dir.join("test.mcr");
        fs::write(&mcr, "DELAY : 1\n").unwrap();
        let pm = mcr.to_string_lossy().into_owned();
        let winner = file_entry(&pm, Frequency::Daily); // 14:30
        let mut loser = winner.clone();
        loser.time = "09:00".into();
        let block = |m: &ScheduledMacro| {
            let (hh, mm) = parse_time(&m.time);
            cron_block_lines_at(m, "/usr/local/bin/openrecorder", hh, mm, None)
                .unwrap()
                .join("\n")
        };

        let probe = ProbeRec::default();
        let env = test_env(probe.clone(), dir.join("LaunchAgents"));
        let mut store = ScheduledMacros::at_path(dir.join("scheduled.json"));
        store.all.push(winner.clone());
        // Winner applied: marker recorded, one install recorded.
        assert_eq!(store.apply(&winner, &env), ApplyOutcome::Applied);
        assert_eq!(probe.rec.calls().len(), 1);

        // Installed block is the loser's -> heal (one more install).
        *probe.capture.borrow_mut() =
            Some((true, format!("0 0 * * * /bin/true\n{}\n", block(&loser))));
        store.apply_all(&env);
        assert_eq!(
            probe.rec.calls().len(),
            2,
            "drifted block must heal: {:?}",
            probe.rec.calls()
        );

        // Matching block -> dedup, no rewrite.
        *probe.capture.borrow_mut() = Some((true, format!("{}\n", block(&winner))));
        store.apply_all(&env);
        assert_eq!(probe.rec.calls().len(), 2, "matching block rewritten");

        // Absent block (user deleted it) -> stays deleted.
        *probe.capture.borrow_mut() = Some((true, "0 0 * * * /bin/true\n".into()));
        store.apply_all(&env);
        assert_eq!(probe.rec.calls().len(), 2, "deleted block resurrected");

        // No crontab / unreadable / no capture channel -> unknown,
        // trust the marker.
        *probe.capture.borrow_mut() = Some((false, String::new()));
        store.apply_all(&env);
        *probe.capture.borrow_mut() = None;
        store.apply_all(&env);
        assert_eq!(probe.rec.calls().len(), 2, "unknown probe rewrote");

        // Hand-broken unterminated block -> unknown, never a
        // rewrite-every-launch loop.
        let marker = cron_marker(&winner);
        *probe.capture.borrow_mut() = Some((
            true,
            format!("# openrecorder-begin: {marker}\n30 14 * * * /bin/true\n"),
        ));
        store.apply_all(&env);
        assert_eq!(probe.rec.calls().len(), 2, "unterminated block rewrote");

        // Duplicate blocks (one current, one stale) -> heal: the
        // stale copy would fire alongside the winner.
        *probe.capture.borrow_mut() =
            Some((true, format!("{}\n{}\n", block(&winner), block(&loser))));
        store.apply_all(&env);
        assert_eq!(probe.rec.calls().len(), 3, "duplicate block not healed");

        // User comment/environment lines inside a matching block
        // are not drift: no rewrite that would delete them.
        let winner_lines = block(&winner);
        let mut parts = winner_lines.lines();
        let begin = parts.next().unwrap().to_string();
        let job = parts.next().unwrap().to_string();
        let end = parts.next().unwrap().to_string();
        *probe.capture.borrow_mut() = Some((
            true,
            format!("{begin}\n# my note\nDISPLAY=:0\n{job}\n{end}\n"),
        ));
        store.apply_all(&env);
        assert_eq!(probe.rec.calls().len(), 3, "user lines treated as drift");

        // Commented-out job line: disabled intent. `apply_all`
        // must not re-enable it — not even when the store entry
        // changed meanwhile (stale marker), like a launchd
        // `Disabled` agent. Explicit apply re-enables.
        *probe.capture.borrow_mut() = Some((true, format!("{begin}\n# {job}\n{end}\n")));
        store.apply_all(&env);
        assert_eq!(probe.rec.calls().len(), 3, "disabled block re-enabled");
        store.all[0].time = "16:00".into();
        store.apply_all(&env);
        assert_eq!(
            probe.rec.calls().len(),
            3,
            "disabled block re-enabled over a stale marker"
        );
        let rescheduled = store.all[0].clone();
        assert_eq!(store.apply(&rescheduled, &env), ApplyOutcome::Applied);
        assert_eq!(probe.rec.calls().len(), 4, "explicit apply must re-enable");
        let _ = fs::remove_dir_all(&dir);
    }

    /// Drift-probe cost, Linux arm: one `apply_all` pass judges
    /// every marker-current entry from ONE shared `crontab -l`
    /// snapshot, not one spawn per entry. The snapshot is
    /// refreshed after the pass itself rewrites the crontab (a
    /// heal), so a later gate never judges pre-heal state, and a
    /// failed capture is shared too — every entry trusts its
    /// marker off the single failed probe.
    #[cfg(target_os = "linux")]
    #[test]
    fn apply_all_linux_drift_probe_reads_crontab_once_per_pass() {
        let dir = tmpdir("apply_linux_probe_batch");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let mut entries = Vec::new();
        for name in ["a.mcr", "b.mcr", "c.mcr"] {
            let mcr = dir.join(name);
            fs::write(&mcr, "DELAY : 1\n").unwrap();
            entries.push(file_entry(
                &mcr.to_string_lossy().into_owned(),
                Frequency::Daily,
            ));
        }
        let block = |m: &ScheduledMacro| {
            let (hh, mm) = parse_time(&m.time);
            cron_block_lines_at(m, "/usr/local/bin/openrecorder", hh, mm, None)
                .unwrap()
                .join("\n")
        };
        let all_blocks = entries.iter().map(&block).collect::<Vec<_>>().join("\n");

        let probe = ProbeRec::default();
        let env = test_env(probe.clone(), dir.join("LaunchAgents"));
        let mut store = ScheduledMacros::at_path(dir.join("scheduled.json"));
        store.all.extend(entries.iter().cloned());
        for m in &entries {
            assert_eq!(store.apply(m, &env), ApplyOutcome::Applied);
        }
        assert_eq!(probe.rec.calls().len(), 3);
        assert_eq!(*probe.captures.borrow(), 0, "apply must not probe");

        // All three marker-current, all blocks matching: one
        // capture for the whole pass, no rewrites.
        *probe.capture.borrow_mut() = Some((true, format!("{all_blocks}\n")));
        store.apply_all(&env);
        assert_eq!(*probe.captures.borrow(), 1, "probe not batched");
        assert_eq!(probe.rec.calls().len(), 3, "matching blocks rewritten");

        // Middle block drifted: it heals, and the entry after it
        // re-probes (the heal rewrote the crontab, so the shared
        // snapshot was invalidated) — two captures, one install.
        let mut loser = entries[1].clone();
        loser.time = "09:00".into();
        *probe.capture.borrow_mut() = Some((
            true,
            format!(
                "{}\n{}\n{}\n",
                block(&entries[0]),
                block(&loser),
                block(&entries[2])
            ),
        ));
        *probe.captures.borrow_mut() = 0;
        store.apply_all(&env);
        assert_eq!(
            *probe.captures.borrow(),
            2,
            "gate after a heal judged the pre-heal snapshot"
        );
        assert_eq!(probe.rec.calls().len(), 4, "drifted block not healed");

        // Unreadable crontab: one failed capture shared by all
        // three entries, every marker trusted, no rewrites.
        *probe.capture.borrow_mut() = Some((false, String::new()));
        *probe.captures.borrow_mut() = 0;
        store.apply_all(&env);
        assert_eq!(*probe.captures.borrow(), 1, "failed probe not shared");
        assert_eq!(probe.rec.calls().len(), 4, "unknown probe rewrote");
        let _ = fs::remove_dir_all(&dir);
    }

    /// Pure crontab verdict: legacy-marker block is present-but-
    /// unmigrated (mismatch), garbage around a matching block is
    /// not, and a OneTime block is judged against the recorded
    /// boundary, not a recomputed roll-forward.
    #[test]
    fn cron_block_mismatch_verdicts() {
        let m = entry(Frequency::Daily);
        let exe = "/usr/local/bin/openrecorder";
        let (hh, mm) = parse_time(&m.time);
        let lines = cron_block_lines_at(&m, exe, hh, mm, None).unwrap();
        let text = format!("0 0 * * * /bin/true\n{}\n", lines.join("\n"));
        assert!(!cron_block_mismatch(&text, &m, exe, None));
        assert!(!cron_block_mismatch("", &m, exe, None), "absent");
        assert!(
            !cron_block_mismatch("# openrecorder-begin: other\n", &m, exe, None),
            "someone else's stray begin is not our block"
        );
        // Legacy marker spelling of the same block: unmigrated.
        let legacy_text = text.replace(&cron_marker(&m), &cron_marker_legacy(&m));
        if cron_marker_legacy(&m) != cron_marker(&m) {
            assert!(cron_block_mismatch(&legacy_text, &m, exe, None));
        }
        // OneTime: block installed for the recorded boundary
        // matches even though the pick is now in the past.
        let once = entry(Frequency::OneTime);
        let boundary = NaiveDate::from_ymd_opt(2020, 1, 2)
            .unwrap()
            .and_hms_opt(14, 30, 0)
            .unwrap();
        let once_lines = cron_block_lines_at(&once, exe, hh, mm, Some(boundary)).unwrap();
        assert!(!cron_block_mismatch(
            &once_lines.join("\n"),
            &once,
            exe,
            Some(boundary)
        ));
        let other = NaiveDate::from_ymd_opt(2020, 1, 3)
            .unwrap()
            .and_hms_opt(14, 30, 0)
            .unwrap();
        assert!(cron_block_mismatch(
            &once_lines.join("\n"),
            &once,
            exe,
            Some(other)
        ));

        // User lines inside the block — comments, environment
        // assignments, blanks — are not drift and not a disable.
        let with_extras = format!(
            "{}\n# my note\nDISPLAY=:0\n\n{}\nFOO=bar\n{}\n",
            lines[0], lines[1], lines[2]
        );
        assert!(!cron_block_mismatch(&with_extras, &m, exe, None), "extras");
        assert!(!cron_block_disabled(&with_extras, &m), "extras disabled");

        // Serialisation variants of the same job: tabs/extra
        // blanks, trailing blanks on every line, CRLF endings,
        // star-step field spellings, a trailing shell comment.
        let spaced = lines[1].replacen("30 14 * * * ", "30\t14  */1   */1 */1   ", 1);
        let variant = format!("{}  \n{spaced}  # my note\n{}\t\n", lines[0], lines[2]);
        assert!(!cron_block_mismatch(&variant, &m, exe, None), "spaced");
        let crlf = format!("{}\r\n", lines.join("\r\n"));
        assert!(!cron_block_mismatch(&crlf, &m, exe, None), "crlf");

        // Weekday name / degenerate range spellings.
        let weekly = entry(Frequency::Weekly); // Wed 14:30
        let weekly_lines = cron_block_lines_at(&weekly, exe, hh, mm, None).unwrap();
        for spelling in ["30 14 * * wed", "30 14 * * 3-3", "30 14 * * WED"] {
            let text = format!(
                "{}\n{}\n{}\n",
                weekly_lines[0],
                weekly_lines[1].replacen("30 14 * * 3", spelling, 1),
                weekly_lines[2]
            );
            assert!(
                !cron_block_mismatch(&text, &weekly, exe, None),
                "{spelling}"
            );
        }

        // `@daily`/`@midnight` for a midnight entry, `@weekly`
        // for a Sunday-midnight weekly entry.
        let mut midnight = entry(Frequency::Daily);
        midnight.time = "00:00".into();
        let midnight_lines = cron_block_lines_at(&midnight, exe, 0, 0, None).unwrap();
        for special in ["@daily", "@midnight"] {
            let text = format!(
                "{}\n{}\n{}\n",
                midnight_lines[0],
                midnight_lines[1].replacen("0 0 * * *", special, 1),
                midnight_lines[2]
            );
            assert!(
                !cron_block_mismatch(&text, &midnight, exe, None),
                "{special}"
            );
        }
        // `@daily` is not a 14:30 schedule: proven drift.
        let wrong_special = format!(
            "{}\n{}\n{}\n",
            lines[0],
            lines[1].replacen("30 14 * * *", "@daily", 1),
            lines[2]
        );
        assert!(cron_block_mismatch(&wrong_special, &m, exe, None));

        // Reordered hourly lines are the same firing set.
        let mut hourly = entry(Frequency::Hourly);
        hourly.interval_hours = 1;
        hourly.interval_minutes = 30;
        let hourly_lines = cron_block_lines_at(&hourly, exe, hh, mm, None).unwrap();
        assert!(hourly_lines.len() > 3, "{hourly_lines:?}");
        let mut reordered = hourly_lines.clone();
        let last = reordered.len() - 1;
        reordered[1..last].reverse();
        assert!(!cron_block_mismatch(
            &reordered.join("\n"),
            &hourly,
            exe,
            None
        ));

        // Commented-out job line: disabled intent, never drift —
        // even beside a drifted active line. A plain comment is
        // not a disable.
        for commented in [
            format!("{}\n# {}\n{}\n", lines[0], lines[1], lines[2]),
            format!("{}\n#  {}\n{}\n", lines[0], lines[1], lines[2]),
            format!(
                "{}\n# {}\n{}\n{}\n",
                lines[0],
                lines[1],
                lines[1].replacen("30 14", "0 9", 1),
                lines[2]
            ),
        ] {
            assert!(cron_block_disabled(&commented, &m), "{commented}");
            assert!(!cron_block_mismatch(&commented, &m, exe, None));
        }
        let note = format!(
            "{}\n# off for holidays\n{}\n{}\n",
            lines[0], lines[1], lines[2]
        );
        assert!(!cron_block_disabled(&note, &m));

        // Another entry's commented block does not disable ours.
        let other_entry = file_entry("/tmp/macros/other.mcr", Frequency::Daily);
        let other_lines = cron_block_lines_at(&other_entry, exe, hh, mm, None).unwrap();
        let both = format!(
            "{}\n# {}\n{}\n{}\n",
            other_lines[0], other_lines[1], other_lines[2], text
        );
        assert!(!cron_block_disabled(&both, &m));
        assert!(!cron_block_mismatch(&both, &m, exe, None));

        // App-owned job lines: a hand-edited schedule or command
        // (markers left in place), an extra active job, a garbage
        // line, or a block emptied of its job all heal. Extra
        // jobs belong outside the block, where they are preserved.
        for drifted in [
            format!(
                "{}\n{}\n{}\n",
                lines[0],
                lines[1].replacen("30 14", "31 14", 1),
                lines[2]
            ),
            format!("{}\n{} >>/tmp/log 2>&1\n{}\n", lines[0], lines[1], lines[2]),
            format!(
                "{}\n{}\n0 0 * * * /bin/true\n{}\n",
                lines[0], lines[1], lines[2]
            ),
            format!("{}\n{}\nhello\n{}\n", lines[0], lines[1], lines[2]),
            format!("{}\n{}\n", lines[0], lines[2]),
            format!("{}\nDISPLAY=:0\n{}\n", lines[0], lines[2]),
        ] {
            assert!(cron_block_mismatch(&drifted, &m, exe, None), "{drifted}");
            assert!(!cron_block_disabled(&drifted, &m), "{drifted}");
        }
    }

    /// Pure schtasks-XML verdict (the Windows probe's brain,
    /// testable on any host): matching task XML is current;
    /// a different action, start time, weekly day, monthly day,
    /// hourly interval or OneTime date is a proven mismatch;
    /// garbage / missing fields are unknown, never a mismatch.
    #[test]
    fn schtasks_xml_mismatch_verdicts() {
        let exe = r"C:\Program Files\OpenMacroRecorder\openrecorder.exe";
        let mut m = entry(Frequency::Daily);
        m.file = r"C:\macros\test.mcr".into();
        let xml = |trigger: &str, command: &str, args: &str| {
            format!(
                "<Task><Triggers>{trigger}</Triggers><Actions><Exec>\
                 <Command>{command}</Command><Arguments>{args}</Arguments>\
                 </Exec></Actions></Task>"
            )
        };
        let daily = "<CalendarTrigger><StartBoundary>2099-06-10T14:30:00</StartBoundary>\
                     <ScheduleByDay><DaysInterval>1</DaysInterval></ScheduleByDay></CalendarTrigger>";
        let good_args = r#"&quot;C:\macros\test.mcr&quot; /a /c"#;
        assert!(!schtasks_xml_mismatch(
            &xml(daily, exe, good_args),
            &m,
            exe,
            None
        ));
        // Race loser: same slot, old start time.
        let loser = daily.replace("T14:30", "T09:00");
        assert!(schtasks_xml_mismatch(
            &xml(&loser, exe, good_args),
            &m,
            exe,
            None
        ));
        // Different macro file / different exe.
        assert!(schtasks_xml_mismatch(
            &xml(daily, exe, r#"&quot;C:\macros\other.mcr&quot; /a /c"#),
            &m,
            exe,
            None
        ));
        assert!(schtasks_xml_mismatch(
            &xml(daily, r"C:\old\openrecorder.exe", good_args),
            &m,
            exe,
            None
        ));
        // Unknown shapes trust the marker.
        assert!(!schtasks_xml_mismatch("not xml at all", &m, exe, None));
        assert!(!schtasks_xml_mismatch("", &m, exe, None));
        assert!(!schtasks_xml_mismatch(
            &xml("<CalendarTrigger/>", exe, good_args),
            &m,
            exe,
            None
        ));

        // Weekly: Wednesday entry, Tuesday task.
        m.frequency = Frequency::Weekly;
        let weekly = |day: &str| {
            format!(
                "<CalendarTrigger><StartBoundary>2099-06-10T14:30:00</StartBoundary>\
                 <ScheduleByWeek><DaysOfWeek><{day}/></DaysOfWeek></ScheduleByWeek></CalendarTrigger>"
            )
        };
        assert!(!schtasks_xml_mismatch(
            &xml(&weekly("Wednesday"), exe, good_args),
            &m,
            exe,
            None
        ));
        assert!(schtasks_xml_mismatch(
            &xml(&weekly("Tuesday"), exe, good_args),
            &m,
            exe,
            None
        ));

        // Monthly: day 15 entry, day 1 task; subset months too.
        m.frequency = Frequency::Monthly;
        let monthly = |day: i32, months: &str| {
            format!(
                "<CalendarTrigger><StartBoundary>2099-06-10T14:30:00</StartBoundary>\
                 <ScheduleByMonth><DaysOfMonth><Day>{day}</Day></DaysOfMonth>{months}\
                 </ScheduleByMonth></CalendarTrigger>"
            )
        };
        assert!(!schtasks_xml_mismatch(
            &xml(&monthly(15, ""), exe, good_args),
            &m,
            exe,
            None
        ));
        assert!(schtasks_xml_mismatch(
            &xml(&monthly(1, ""), exe, good_args),
            &m,
            exe,
            None
        ));
        assert!(schtasks_xml_mismatch(
            &xml(&monthly(15, "<Months><January/></Months>"), exe, good_args),
            &m,
            exe,
            None
        ));

        // Hourly: every 2h30m entry (150m), PT1H task.
        m.frequency = Frequency::Hourly;
        let hourly = |interval: &str| {
            format!(
                "<TimeTrigger><StartBoundary>2099-06-10T14:30:00</StartBoundary>\
                 <Repetition><Interval>{interval}</Interval></Repetition></TimeTrigger>"
            )
        };
        assert!(!schtasks_xml_mismatch(
            &xml(&hourly("PT2H30M"), exe, good_args),
            &m,
            exe,
            None
        ));
        assert!(schtasks_xml_mismatch(
            &xml(&hourly("PT1H"), exe, good_args),
            &m,
            exe,
            None
        ));

        // OneTime: judged against the recorded boundary date.
        m.frequency = Frequency::OneTime;
        let boundary = NaiveDate::from_ymd_opt(2099, 6, 10)
            .unwrap()
            .and_hms_opt(14, 30, 0)
            .unwrap();
        let once = |date: &str| {
            format!("<TimeTrigger><StartBoundary>{date}T14:30:00</StartBoundary></TimeTrigger>")
        };
        assert!(!schtasks_xml_mismatch(
            &xml(&once("2099-06-10"), exe, good_args),
            &m,
            exe,
            Some(boundary)
        ));
        assert!(schtasks_xml_mismatch(
            &xml(&once("2099-06-11"), exe, good_args),
            &m,
            exe,
            Some(boundary)
        ));
        // UTF-16LE/BE and UTF-8 BOM captures all decode.
        let text = xml(daily, exe, good_args);
        let mut le = vec![0xFF, 0xFE];
        le.extend(text.encode_utf16().flat_map(u16::to_le_bytes));
        assert_eq!(decode_schtasks_xml(&le).as_deref(), Some(text.as_str()));
        let mut be = vec![0xFE, 0xFF];
        be.extend(text.encode_utf16().flat_map(u16::to_be_bytes));
        assert_eq!(decode_schtasks_xml(&be).as_deref(), Some(text.as_str()));
        assert_eq!(
            decode_schtasks_xml(text.as_bytes()).as_deref(),
            Some(text.as_str())
        );
        assert_eq!(decode_schtasks_xml(&[0xFF, 0xFE, 0x41]), None);
    }

    /// Real-world Task Scheduler XML variants (the shapes a
    /// `schtasks /query /xml` capture or a re-serialisation by
    /// another tool can legitimately take): namespace prefixes,
    /// attributes, CDATA, comments quoting fake elements,
    /// entity spellings, loose argument spacing, disabled tasks,
    /// MonthDOW / foreign trigger kinds, repetitions, and the
    /// encodings a console capture can produce. Matching
    /// variants must not read as drift (a false positive heals
    /// on every launch); drifted variants must still prove it.
    #[test]
    fn schtasks_xml_mismatch_real_world_variants() {
        let exe = r"C:\Program Files\OpenMacroRecorder\openrecorder.exe";
        let mut m = entry(Frequency::Daily);
        m.file = r"C:\macros\test.mcr".into();
        let good_args = r#"&quot;C:\macros\test.mcr&quot; /a /c"#;
        let daily = "<CalendarTrigger><StartBoundary>2099-06-10T14:30:00</StartBoundary>\
                     <ScheduleByDay><DaysInterval>1</DaysInterval></ScheduleByDay></CalendarTrigger>";
        let doc = |trigger: &str, command: &str, args: &str| {
            format!(
                "<Task><Triggers>{trigger}</Triggers><Actions><Exec>\
                 <Command>{command}</Command><Arguments>{args}</Arguments>\
                 </Exec></Actions></Task>"
            )
        };
        let verdict = |xml: &str, m: &ScheduledMacro| schtasks_xml_mismatch(xml, m, exe, None);

        // Full canonical shape: XML declaration, default
        // namespace, version/Context attributes, CRLF indent,
        // RegistrationInfo/Settings/Principals around the parts
        // the probe reads.
        let canonical = format!(
            "<?xml version=\"1.0\" encoding=\"UTF-16\"?>\r\n\
             <Task version=\"1.2\" xmlns=\"http://schemas.microsoft.com/windows/2004/02/mit/task\">\r\n\
             <RegistrationInfo><Description>Launch macro - C:\\macros\\test.mcr</Description></RegistrationInfo>\r\n\
             <Triggers>\r\n  {daily}\r\n</Triggers>\r\n\
             <Settings><Enabled>true</Enabled></Settings>\r\n\
             <Actions Context=\"Author\"><Exec><Command>{exe}</Command>\
             <Arguments>{good_args}</Arguments><WorkingDirectory>C:\\macros</WorkingDirectory>\
             </Exec></Actions>\r\n</Task>"
        );
        assert!(!verdict(&canonical, &m), "canonical export");
        // A description quoting a fake action (CDATA) is text,
        // not the action; the real Exec still decides.
        let quoted = canonical.replace(
            "Launch macro - C:\\macros\\test.mcr",
            "<![CDATA[<Command>C:\\evil.exe</Command>]]>",
        );
        assert!(!verdict(&quoted, &m), "CDATA description");
        // A comment quoting a fake command likewise.
        let commented = format!("<!-- <Command>C:\\evil.exe</Command> -->{canonical}");
        assert!(!verdict(&commented, &m), "comment");

        // Namespace-prefixed serialisation of the same schema,
        // matching and drifted.
        let prefixed = |time: &str| {
            format!(
                "<t:Task xmlns:t=\"http://schemas.microsoft.com/windows/2004/02/mit/task\">\
                 <t:Triggers><t:CalendarTrigger>\
                 <t:StartBoundary>2099-06-10T{time}:00</t:StartBoundary>\
                 <t:ScheduleByDay><t:DaysInterval>1</t:DaysInterval></t:ScheduleByDay>\
                 </t:CalendarTrigger></t:Triggers>\
                 <t:Actions><t:Exec><t:Command>{exe}</t:Command>\
                 <t:Arguments>{good_args}</t:Arguments></t:Exec></t:Actions></t:Task>"
            )
        };
        assert!(!verdict(&prefixed("14:30"), &m), "prefixed matching");
        assert!(verdict(&prefixed("09:00"), &m), "prefixed drifted");

        // Attributes on leaf elements, single-quoted values, and
        // a `>` inside an attribute value.
        let attributed = doc(
            &daily.replace("<StartBoundary>", "<StartBoundary data-x='a>b'>"),
            exe,
            good_args,
        )
        .replace("<Command>", "<Command data-y=\"1>2\">");
        assert!(!verdict(&attributed, &m), "attributes");

        // CDATA action fields and numeric character references
        // for the argument quotes.
        assert!(
            !verdict(
                &doc(
                    daily,
                    &format!("<![CDATA[{exe}]]>"),
                    r#"<![CDATA["C:\macros\test.mcr" /a /c]]>"#
                ),
                &m
            ),
            "CDATA fields"
        );
        assert!(
            !verdict(&doc(daily, exe, r"&#34;C:\macros\test.mcr&#x22; /a /c"), &m),
            "numeric entities"
        );
        // An ampersand in the macro path, entity-escaped.
        m.file = r"C:\macros\a&b.mcr".into();
        assert!(
            !verdict(
                &doc(daily, exe, r"&quot;C:\macros\a&amp;b.mcr&quot; /a /c"),
                &m
            ),
            "ampersand path"
        );
        m.file = r"C:\macros\test.mcr".into();
        // A malformed entity is unknown, never a guessed mismatch.
        assert!(
            !verdict(&doc(daily, r"C:\a&foo;\openrecorder.exe", good_args), &m),
            "malformed entity trusts the marker"
        );

        // Argument spacing/quoting variants of the same command
        // line, and forward-slash spellings of the same paths.
        for args in [
            r#"&quot;C:\macros\test.mcr&quot;    /a   /c"#,
            "\"C:\\macros\\test.mcr\"\t/a\t/c",
            r"C:\macros\test.mcr /a /c",
            r"&quot;C:/macros/test.mcr&quot; /A /C",
        ] {
            assert!(!verdict(&doc(daily, exe, args), &m), "args variant {args}");
        }
        assert!(
            !verdict(
                &doc(
                    daily,
                    "C:/Program Files/OpenMacroRecorder/openrecorder.exe",
                    good_args
                ),
                &m
            ),
            "forward-slash command"
        );
        // …but a different flag set is still proven drift.
        assert!(verdict(
            &doc(daily, exe, r"&quot;C:\macros\test.mcr&quot; /a"),
            &m
        ));

        // Disabled is user intent: task-level and trigger-level,
        // `false` and `0`, even with a drifted start time.
        let drifted = daily.replace("T14:30", "T09:00");
        for xml in [
            doc(&drifted, exe, good_args).replace(
                "</Task>",
                "<Settings><Enabled>false</Enabled></Settings></Task>",
            ),
            doc(&drifted, exe, good_args).replace(
                "</Task>",
                "<Settings><Enabled>0</Enabled></Settings></Task>",
            ),
            doc(
                &drifted.replace(
                    "<CalendarTrigger>",
                    "<CalendarTrigger><Enabled>false</Enabled>",
                ),
                exe,
                good_args,
            ),
        ] {
            assert!(!verdict(&xml, &m), "disabled task is not drift: {xml}");
        }
        // Enabled `true`/`1` does not mask drift.
        for enabled in ["true", "1"] {
            let xml = doc(&drifted, exe, good_args).replace(
                "</Task>",
                &format!("<Settings><Enabled>{enabled}</Enabled></Settings></Task>"),
            );
            assert!(verdict(&xml, &m), "enabled={enabled} still heals");
        }

        // Present-but-broken actions prove drift; absent sections
        // stay unknown.
        assert!(verdict(
            &format!(
                "<Task><Triggers>{daily}</Triggers><Actions><Exec>\
                 <Command>{exe}</Command></Exec></Actions></Task>"
            ),
            &m
        ));
        assert!(verdict(
            &doc(daily, exe, "").replace("<Arguments></Arguments>", "<Arguments/>"),
            &m
        ));
        assert!(verdict(
            &format!(
                "<Task><Triggers>{daily}</Triggers><Actions>\
                 <ComHandler><ClassId>{{00000000-0000-0000-0000-000000000000}}</ClassId></ComHandler>\
                 </Actions></Task>"
            ),
            &m
        ));

        // Trigger kinds this frequency never registers.
        assert!(
            verdict(
                &doc(
                    &format!("{daily}<LogonTrigger><Enabled>true</Enabled></LogonTrigger>"),
                    exe,
                    good_args
                ),
                &m
            ),
            "added logon trigger"
        );
        assert!(
            verdict(
                &doc(
                    "<TimeTrigger><StartBoundary>2099-06-10T14:30:00</StartBoundary></TimeTrigger>",
                    exe,
                    good_args
                ),
                &m
            ),
            "one-shot trigger for a daily entry"
        );
        // A repetition on a daily task fires it extra times.
        assert!(verdict(
            &doc(
                &daily.replace(
                    "</CalendarTrigger>",
                    "<Repetition><Interval>PT1H</Interval></Repetition></CalendarTrigger>"
                ),
                exe,
                good_args
            ),
            &m
        ));

        // StartBoundary spellings: numeric offset keeps the
        // local wall time; `Z` is UTC and cannot be compared;
        // nonzero seconds fire late; garbage is unknown.
        for (boundary, want) in [
            ("2099-06-10T14:30:00+07:00", false),
            ("2099-06-10T09:00:00+07:00", true),
            ("2099-06-10T07:30:00Z", false),
            ("2099-06-10T14:30:45", true),
            ("2099-06-10T14:30", false),
            ("not-a-dateT14:30:00", false),
            ("2099-13-10T14:30:00", false),
        ] {
            let trigger = daily.replace("2099-06-10T14:30:00", boundary);
            assert_eq!(
                verdict(&doc(&trigger, exe, good_args), &m),
                want,
                "boundary {boundary}"
            );
        }

        // MonthDOW drift hides behind matching DaysOfWeek /
        // Months sets; it is not any frequency's schedule.
        let month_dow = "<CalendarTrigger><StartBoundary>2099-06-10T14:30:00</StartBoundary>\
                         <ScheduleByMonthDOW><Weeks><Week>1</Week></Weeks>\
                         <DaysOfWeek><Wednesday/></DaysOfWeek>\
                         <Months><January/><February/><March/><April/><May/><June/>\
                         <July/><August/><September/><October/><November/><December/></Months>\
                         </ScheduleByMonthDOW></CalendarTrigger>";
        for frequency in [
            Frequency::Daily,
            Frequency::Weekly,
            Frequency::Monthly,
            Frequency::OneTime,
        ] {
            m.frequency = frequency;
            assert!(
                verdict(&doc(month_dow, exe, good_args), &m),
                "MonthDOW for {frequency:?}"
            );
        }

        // Weekly: week interval and empty day set.
        m.frequency = Frequency::Weekly;
        let weekly = |inner: &str| {
            format!(
                "<CalendarTrigger><StartBoundary>2099-06-10T14:30:00</StartBoundary>\
                 <ScheduleByWeek>{inner}</ScheduleByWeek></CalendarTrigger>"
            )
        };
        assert!(verdict(
            &doc(
                &weekly("<WeeksInterval>2</WeeksInterval><DaysOfWeek><Wednesday/></DaysOfWeek>"),
                exe,
                good_args
            ),
            &m
        ));
        assert!(verdict(&doc(&weekly("<DaysOfWeek/>"), exe, good_args), &m));
        // Out-of-range stored day means every day, any order.
        m.day_of_week = 9;
        assert!(!verdict(
            &doc(
                &weekly(
                    "<DaysOfWeek><Saturday/><Monday/><Wednesday/><Sunday/>\
                     <Friday/><Tuesday/><Thursday/></DaysOfWeek>"
                ),
                exe,
                good_args
            ),
            &m
        ));
        m.day_of_week = 3;

        // Monthly: `Last`, empty day/month sets, zero-padded day.
        m.frequency = Frequency::Monthly;
        let monthly = |inner: &str| {
            format!(
                "<CalendarTrigger><StartBoundary>2099-06-10T14:30:00</StartBoundary>\
                 <ScheduleByMonth>{inner}</ScheduleByMonth></CalendarTrigger>"
            )
        };
        assert!(verdict(
            &doc(
                &monthly("<DaysOfMonth><Day>Last</Day></DaysOfMonth>"),
                exe,
                good_args
            ),
            &m
        ));
        assert!(verdict(
            &doc(&monthly("<DaysOfMonth/>"), exe, good_args),
            &m
        ));
        assert!(verdict(
            &doc(
                &monthly("<DaysOfMonth><Day>15</Day></DaysOfMonth><Months/>"),
                exe,
                good_args
            ),
            &m
        ));
        assert!(!verdict(
            &doc(
                &monthly("<DaysOfMonth><Day>015</Day></DaysOfMonth>"),
                exe,
                good_args
            ),
            &m
        ));

        // Hourly: seconds-bearing intervals compare exactly; a
        // trigger with no repetition fires once, not hourly.
        m.frequency = Frequency::Hourly; // every 2h30m
        let hourly = |inner: &str| {
            format!(
                "<TimeTrigger><StartBoundary>2099-06-10T14:30:00</StartBoundary>\
                 {inner}</TimeTrigger>"
            )
        };
        for (interval, want) in [
            ("PT2H30M0S", false),
            ("PT150M", false),
            ("PT9000S", false),
            ("PT90S", true),
            ("P1W", true),
            ("PT2H30M30S", true),
        ] {
            let trigger = hourly(&format!(
                "<Repetition><Interval>{interval}</Interval></Repetition>"
            ));
            assert_eq!(
                verdict(&doc(&trigger, exe, good_args), &m),
                want,
                "interval {interval}"
            );
        }
        assert!(verdict(&doc(&hourly(""), exe, good_args), &m));

        // Encodings: BOM-less UTF-16 both endians and UTF-32LE
        // decode to the same document.
        let text = doc(daily, exe, good_args);
        let le: Vec<u8> = text.encode_utf16().flat_map(u16::to_le_bytes).collect();
        assert_eq!(decode_schtasks_xml(&le).as_deref(), Some(text.as_str()));
        let be: Vec<u8> = text.encode_utf16().flat_map(u16::to_be_bytes).collect();
        assert_eq!(decode_schtasks_xml(&be).as_deref(), Some(text.as_str()));
        let mut utf32 = vec![0xFF, 0xFE, 0x00, 0x00];
        utf32.extend(text.chars().flat_map(|c| (c as u32).to_le_bytes()));
        assert_eq!(decode_schtasks_xml(&utf32).as_deref(), Some(text.as_str()));
    }

    /// Windows drift-probe shape (pinned on any host): the probe
    /// argv names exactly one root-folder task — `/tn` is always
    /// present with the bare `<basename> - Macro` name (no app
    /// folder prefix), so the capture can never degrade into the
    /// unscoped every-task-on-the-machine dump. Batching this
    /// probe needs a scoped form schtasks does not offer; see
    /// `apply_all_gate` for why the alternatives stay out until
    /// real-Windows evidence exists.
    #[test]
    fn schtasks_query_xml_args_are_scoped_to_one_root_task() {
        let m = entry(Frequency::Daily); // /tmp/macros/test.mcr
        assert_eq!(
            schtasks_query_xml_args(&m),
            ["/query", "/tn", "test.mcr - Macro", "/xml"]
        );
    }

    /// Same-slot race, Windows arm: store+marker settled on the
    /// winner but the installed task still holds the loser's
    /// schedule — `apply_all` must probe each marker-current
    /// entry with its own scoped `/query /tn <name> /xml` capture
    /// (one per entry; there is no scoped batch form) and heal
    /// only the provably drifted one. A matching task, an absent
    /// task (hand-deleted stays deleted), an unreadable capture
    /// and unparseable XML all trust the marker — no `/create`,
    /// so no resurrected task and no reset repetition anchor.
    #[cfg(windows)]
    #[test]
    fn apply_all_windows_probes_each_task_and_heals_only_drift() {
        #[derive(Clone, Default)]
        struct QueryXmlRec {
            rec: Rec,
            /// Scripted capture per task name; a name missing from
            /// the map is an unreadable probe (`None`).
            captures: Rc<RefCell<std::collections::HashMap<String, Option<(bool, Vec<u8>)>>>>,
            queries: Rc<RefCell<Vec<Vec<String>>>>,
        }
        impl CommandRunner for QueryXmlRec {
            fn run(&self, program: &str, args: &str) {
                self.rec.run(program, args);
            }
            fn run_argv(&self, program: &str, args: &[String]) {
                self.rec.run_argv(program, args);
            }
            fn try_run_argv(&self, program: &str, args: &[String]) -> Option<bool> {
                self.run_argv(program, args);
                Some(true)
            }
            fn capture_argv(&self, program: &str, args: &[String]) -> Option<(bool, Vec<u8>)> {
                assert_eq!(program, "schtasks");
                self.queries.borrow_mut().push(args.to_vec());
                self.captures
                    .borrow()
                    .get(&args[2])
                    .cloned()
                    .unwrap_or(None)
            }
        }

        let dir = tmpdir("apply_windows_drift");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let mut entries = Vec::new();
        for name in ["a.mcr", "b.mcr", "c.mcr"] {
            let mcr = dir.join(name);
            fs::write(&mcr, "DELAY : 1\n").unwrap();
            entries.push(file_entry(
                &mcr.to_string_lossy().into_owned(),
                Frequency::Daily,
            ));
        }
        let xml = |m: &ScheduledMacro, hhmm: &str| {
            format!(
                "<Task><Triggers><CalendarTrigger>\
                 <StartBoundary>2099-06-10T{hhmm}:00</StartBoundary>\
                 <ScheduleByDay><DaysInterval>1</DaysInterval></ScheduleByDay>\
                 </CalendarTrigger></Triggers><Actions><Exec>\
                 <Command>/usr/local/bin/openrecorder</Command>\
                 <Arguments>&quot;{}&quot; /a /c</Arguments>\
                 </Exec></Actions></Task>",
                m.file
            )
            .into_bytes()
        };
        let creates = |rec: &Rec| {
            rec.calls()
                .iter()
                .filter(|(_, a)| a.contains("/create"))
                .count()
        };

        let probe = QueryXmlRec::default();
        let env = test_env(probe.clone(), dir.join("LaunchAgents"));
        let mut store = ScheduledMacros::at_path(dir.join("scheduled.json"));
        store.all.extend(entries.iter().cloned());
        for m in &entries {
            assert_eq!(store.apply(m, &env), ApplyOutcome::Applied);
        }
        assert_eq!(creates(&probe.rec), 3);
        assert!(probe.queries.borrow().is_empty(), "apply must not probe");

        // All matching: one scoped query per entry, no rewrites.
        for m in &entries {
            probe
                .captures
                .borrow_mut()
                .insert(task_name(m), Some((true, xml(m, "14:30"))));
        }
        store.apply_all(&env);
        assert_eq!(
            *probe.queries.borrow(),
            entries
                .iter()
                .map(|m| schtasks_query_xml_args(m))
                .collect::<Vec<_>>(),
            "one scoped probe per marker-current entry"
        );
        assert_eq!(creates(&probe.rec), 3, "matching tasks rewritten");

        // b drifted (loser's 09:00), a matching, c hand-deleted
        // (nonzero query): only b heals.
        probe.captures.borrow_mut().insert(
            task_name(&entries[1]),
            Some((true, xml(&entries[1], "09:00"))),
        );
        probe
            .captures
            .borrow_mut()
            .insert(task_name(&entries[2]), Some((false, Vec::new())));
        store.apply_all(&env);
        assert_eq!(probe.queries.borrow().len(), 6);
        assert_eq!(creates(&probe.rec), 4, "only the drifted task heals");

        // a unparseable, b unreadable, c still absent: every
        // verdict is unknown/absent — trust the marker, no heal.
        probe
            .captures
            .borrow_mut()
            .insert(task_name(&entries[0]), Some((true, b"not xml".to_vec())));
        probe
            .captures
            .borrow_mut()
            .insert(task_name(&entries[1]), None);
        store.apply_all(&env);
        assert_eq!(probe.queries.borrow().len(), 9);
        assert_eq!(creates(&probe.rec), 4, "unknown/absent probe rewrote");
        let _ = fs::remove_dir_all(&dir);
    }

    /// Same-slot race, macOS arm (already correct — pinned): the
    /// plist on disk holds the loser's schedule while the store
    /// holds the winner; `apply_all`'s plist-exists gate plus the
    /// byte-compare in `write_launchd` rewrites it. An absent plist
    /// still stays deleted.
    #[cfg(target_os = "macos")]
    #[test]
    fn apply_all_macos_heals_drifted_plist_but_not_absent() {
        let dir = tmpdir("apply_macos_drift");
        let _ = fs::remove_dir_all(&dir);
        let launchd = dir.join("LaunchAgents");
        fs::create_dir_all(&dir).unwrap();
        let mcr = dir.join("test.mcr");
        fs::write(&mcr, "DELAY : 1\n").unwrap();
        let pm = mcr.to_string_lossy().into_owned();
        let winner = file_entry(&pm, Frequency::Daily); // 14:30
        let mut loser = winner.clone();
        loser.time = "09:00".into();

        let rec = Rec::default();
        let env = test_env(rec.clone(), launchd.clone());
        let mut store = ScheduledMacros::at_path(dir.join("scheduled.json"));
        store.all.push(winner.clone());
        // Loser installed last on the OS side.
        assert_eq!(store.apply(&loser, &env), ApplyOutcome::Applied);
        assert_eq!(rec.calls().len(), 1);
        // Startup heal: present-but-drifted plist is rewritten.
        store.apply_all(&env);
        assert_eq!(rec.calls().len(), 2, "drifted plist must heal");
        let plist = fs::read_to_string(launchd.join("test.mcr - Macro.plist")).unwrap();
        assert!(plist.contains("<integer>14</integer>"), "{plist}");
        // Absent plist: user-deleted, not resurrected.
        fs::remove_file(launchd.join("test.mcr - Macro.plist")).unwrap();
        store.apply_all(&env);
        assert_eq!(rec.calls().len(), 2, "deleted plist resurrected");
        let _ = fs::remove_dir_all(&dir);
    }

    /// F5 (FIXED by b2q — store side, all platforms): `task_name` uses
    /// only the basename (`Path.GetFileName(file) + " - Macro"`), so
    /// `register` now upserts by TASK NAME, not full path. Two `.mcr`
    /// files sharing a filename in different directories map to ONE OS
    /// task/plist — the second registration replaces the first entry
    /// instead of leaving a permanent phantom whose registration is
    /// always overwritten by the other. `scheduled.json` stays 1:1
    /// with the OS tasks (the store itself is a port invention; the
    /// specified the desktop UI product keeps no list at all).
    #[test]
    fn basename_collision_upserts_single_store_entry() {
        let dir = tmpdir("basename_collision");
        let da = dir.join("dirA");
        let db = dir.join("dirB");
        fs::create_dir_all(&da).unwrap();
        fs::create_dir_all(&db).unwrap();
        let fa = da.join("x.mcr");
        let fb = db.join("x.mcr");
        fs::write(&fa, "DELAY : 1\n").unwrap();
        fs::write(&fb, "DELAY : 1\n").unwrap();
        let pa = fa.to_string_lossy().into_owned();
        let pb = fb.to_string_lossy().into_owned();

        let env = test_env(Rec::default(), dir.join("LaunchAgents"));
        let store_path = dir.join("scheduled.json");
        let mut store = ScheduledMacros::at_path(store_path.clone());
        store.register(&file_entry(&pa, Frequency::Daily), &env);
        store.register(&file_entry(&pb, Frequency::Weekly), &env);

        // Same task name -> the second register REPLACES the first
        // entry: one store row pointing at the last-registered file.
        assert_eq!(
            store.all.len(),
            1,
            "colliding basename must not leave a phantom"
        );
        assert_eq!(task_name(&store.all[0]), "x.mcr - Macro");
        assert_eq!(store.all[0].file, pb);
        assert_eq!(store.all[0].frequency, Frequency::Weekly);
        let disk = fs::read_to_string(&store_path).unwrap();
        assert!(disk.contains(&pb), "{disk}");
        assert!(!disk.contains(&pa), "stale path must be gone: {disk}");
        let _ = fs::remove_dir_all(&dir);
    }

    /// Same-basename collision must be detectable BEFORE `register`
    /// silently replaces the other folder's entry: the dialog asks
    /// for confirmation naming the entry that would be lost. Editing
    /// the same file's own schedule is not a collision, and neither
    /// is a different basename.
    #[test]
    fn colliding_schedule_entry_detects_same_basename_other_folder() {
        let entries = vec![
            file_entry("/a/x.mcr", Frequency::Daily),
            file_entry("/a/y.mcr", Frequency::Weekly),
        ];
        let hit = colliding_schedule_entry(&entries, "/b/x.mcr")
            .expect("same basename in another folder must collide");
        assert_eq!(hit.file, "/a/x.mcr");
        assert!(
            colliding_schedule_entry(&entries, "/a/x.mcr").is_none(),
            "re-scheduling the same file edits its own entry"
        );
        assert!(colliding_schedule_entry(&entries, "/b/z.mcr").is_none());
        assert!(colliding_schedule_entry(&[], "/b/x.mcr").is_none());
        // Hand-edited duplicates: the last entry is the effective
        // one (`apply_all` last-wins), so it is the one named.
        let dup = vec![
            file_entry("/a/x.mcr", Frequency::Daily),
            file_entry("/c/x.mcr", Frequency::Weekly),
        ];
        assert_eq!(
            colliding_schedule_entry(&dup, "/b/x.mcr").unwrap().file,
            "/c/x.mcr"
        );
    }

    fn fake_sched_key(resolved: &str, hard: Option<(u64, u64)>) -> Option<SchedFileKey> {
        Some(SchedFileKey {
            is_file: true,
            hard,
            resolved: PathBuf::from(resolved),
        })
    }

    /// The batch identity API submits every distinct spelling
    /// needing comparison — plus the candidate, once — as ONE
    /// probe batch, however many entries spell it, instead of a
    /// pairwise batch per spelling re-probing the candidate.
    /// Exact/empty spellings never probe, an unverifiable
    /// spelling (unknown or missing key) is NOT the same file,
    /// and resolved-path / hard-link aliases still match.
    #[test]
    fn scheduled_files_match_batches_distinct_spellings_once() {
        let mut keys: HashMap<String, Option<SchedFileKey>> = HashMap::new();
        keys.insert(
            "/tmp/x.mcr".into(),
            fake_sched_key("/tmp/x.mcr", Some((1, 7))),
        );
        keys.insert("/alias/x.mcr".into(), fake_sched_key("/tmp/x.mcr", None));
        keys.insert(
            "/hard/x.mcr".into(),
            fake_sched_key("/hard/x.mcr", Some((1, 7))),
        );
        keys.insert(
            "/other/x.mcr".into(),
            fake_sched_key("/other/x.mcr", Some((1, 9))),
        );
        keys.insert("/slow/x.mcr".into(), None);
        // "/missing/x.mcr" deliberately absent from the batch result.

        let mut calls = 0;
        let mut probed: Vec<String> = Vec::new();
        let spellings = [
            "/other/x.mcr",
            "/alias/x.mcr",
            "/other/x.mcr",
            "/tmp/x.mcr",
            "",
            "/hard/x.mcr",
            "/slow/x.mcr",
            "/missing/x.mcr",
            "/alias/x.mcr",
        ];
        let verdicts = scheduled_files_match_with(
            "/tmp/x.mcr",
            &spellings,
            |probe| {
                calls += 1;
                probed = probe.iter().map(|s| s.to_string()).collect();
                keys.clone()
            },
            true,
        );
        assert_eq!(calls, 1, "one batch for the whole comparison set");
        assert_eq!(
            probed,
            [
                "/tmp/x.mcr",
                "/other/x.mcr",
                "/alias/x.mcr",
                "/hard/x.mcr",
                "/slow/x.mcr",
                "/missing/x.mcr"
            ],
            "candidate once, then each distinct non-exact spelling once"
        );
        assert_eq!(
            verdicts,
            [false, true, false, true, false, true, false, false, true],
            "different / alias / exact / hard-link / unknown / missing"
        );

        // Exact and empty spellings only: no batch at all, so an
        // exact-match prefill still hits while its share is dead.
        let mut calls = 0;
        let verdicts = scheduled_files_match_with(
            "/tmp/x.mcr",
            &["", "/tmp/x.mcr"],
            |_| {
                calls += 1;
                HashMap::new()
            },
            true,
        );
        assert_eq!(verdicts, [false, true]);
        assert_eq!(calls, 0);

        // Empty candidate never matches and never probes.
        let verdicts = scheduled_files_match_with(
            "",
            &["", "/tmp/x.mcr"],
            |_| {
                calls += 1;
                HashMap::new()
            },
            true,
        );
        assert_eq!(verdicts, [false, false]);
        assert_eq!(calls, 0);
    }

    /// Prefill selection over the batch API: last matching entry
    /// wins, entries before the last exact entry are not probed
    /// (they cannot win), an exact entry last probes nothing, an
    /// unknown alias never beats the exact entry, and nothing is
    /// cached across calls — a second open submits a fresh batch.
    #[test]
    fn matching_scheduled_entry_batches_and_last_wins() {
        let mut keys: HashMap<String, Option<SchedFileKey>> = HashMap::new();
        keys.insert("/tmp/x.mcr".into(), fake_sched_key("/tmp/x.mcr", None));
        keys.insert("/alias/x.mcr".into(), fake_sched_key("/tmp/x.mcr", None));
        keys.insert("/other/x.mcr".into(), fake_sched_key("/other/x.mcr", None));
        keys.insert("/slow/x.mcr".into(), None);

        // Alias after the exact entry wins; the alias before it
        // is never probed. Spellings probe latest-first.
        let entries = vec![
            file_entry("/alias/x.mcr", Frequency::Daily),
            file_entry("/tmp/x.mcr", Frequency::Weekly),
            file_entry("/other/x.mcr", Frequency::Daily),
            file_entry("/alias/x.mcr", Frequency::Monthly),
        ];
        let mut calls = 0;
        let mut probed: Vec<String> = Vec::new();
        let hit = matching_scheduled_entry_with(&entries, "/tmp/x.mcr", |probe| {
            calls += 1;
            probed = probe.iter().map(|s| s.to_string()).collect();
            keys.clone()
        })
        .expect("later alias entry prefills");
        assert_eq!(hit.frequency, Frequency::Monthly);
        assert_eq!(calls, 1);
        assert_eq!(probed, ["/tmp/x.mcr", "/alias/x.mcr", "/other/x.mcr"]);

        // Unknown alias after the exact entry: NOT the same, so
        // the exact entry still prefills.
        let entries = vec![
            file_entry("/tmp/x.mcr", Frequency::Weekly),
            file_entry("/slow/x.mcr", Frequency::Monthly),
        ];
        let hit = matching_scheduled_entry_with(&entries, "/tmp/x.mcr", |_| keys.clone())
            .expect("exact entry prefills");
        assert_eq!(hit.frequency, Frequency::Weekly);

        // Exact entry last: no batch, earlier alias irrelevant.
        let entries = vec![
            file_entry("/alias/x.mcr", Frequency::Monthly),
            file_entry("/tmp/x.mcr", Frequency::Weekly),
        ];
        let mut calls = 0;
        let hit = matching_scheduled_entry_with(&entries, "/tmp/x.mcr", |_| {
            calls += 1;
            keys.clone()
        })
        .expect("exact entry prefills");
        assert_eq!(hit.frequency, Frequency::Weekly);
        assert_eq!(calls, 0, "exact-last prefill probes nothing");

        // No exact entry: one batch, last alias wins, duplicates
        // of one spelling probe once; a second call re-batches
        // (no verdict cache across dialog opens).
        let entries = vec![
            file_entry("/alias/x.mcr", Frequency::Daily),
            file_entry("/other/x.mcr", Frequency::Weekly),
            file_entry("/alias/x.mcr", Frequency::Monthly),
        ];
        let mut calls = 0;
        for _ in 0..2 {
            let hit = matching_scheduled_entry_with(&entries, "/tmp/x.mcr", |probe| {
                calls += 1;
                assert_eq!(probe, ["/tmp/x.mcr", "/alias/x.mcr", "/other/x.mcr"]);
                keys.clone()
            })
            .expect("alias entry prefills");
            assert_eq!(hit.frequency, Frequency::Monthly);
        }
        assert_eq!(calls, 2, "each open submits its own batch");

        // Only unknown/different/empty entries: no prefill.
        let entries = vec![
            file_entry("", Frequency::Daily),
            file_entry("/slow/x.mcr", Frequency::Weekly),
            file_entry("/other/x.mcr", Frequency::Monthly),
        ];
        assert!(matching_scheduled_entry_with(&entries, "/tmp/x.mcr", |_| keys.clone()).is_none());
        assert!(matching_scheduled_entry_with(&entries, "", |_| keys.clone()).is_none());
        assert!(matching_scheduled_entry(&[], "/tmp/x.mcr").is_none());
    }

    /// Dialog prefill must surface an entry an older build stored
    /// under the healed spelling of the opened macro (LF to a
    /// space here): registering the verbatim path replaces that
    /// twin, so opening on fresh defaults would let an unchanged
    /// OK silently reset its schedule. The same proof as
    /// register/remove gates it — verbatim present, healed
    /// spelling not a regular file — so a real namesake macro at
    /// the healed spelling, a missing verbatim macro, or an
    /// unverifiable side never prefills.
    #[test]
    fn matching_scheduled_entry_prefills_healed_twin_with_proof() {
        fn keys(
            verbatim: Option<bool>,
            stored: Option<bool>,
        ) -> HashMap<String, Option<SchedFileKey>> {
            [("/tmp/a\nb.mcr", verbatim), ("/tmp/a b.mcr", stored)]
                .iter()
                .map(|(spelling, present)| {
                    (
                        spelling.to_string(),
                        present.map(|is_file| SchedFileKey {
                            is_file,
                            hard: None,
                            resolved: PathBuf::from(spelling),
                        }),
                    )
                })
                .collect()
        }
        let entries = vec![file_entry("/tmp/a b.mcr", Frequency::Daily)];
        let hit = matching_scheduled_entry_with(&entries, "/tmp/a\nb.mcr", |_| {
            keys(Some(true), Some(false))
        })
        .expect("proven healed twin prefills its schedule");
        assert_eq!(hit.frequency, Frequency::Daily);
        for (verbatim, stored) in [
            (Some(true), Some(true)),
            (Some(false), Some(false)),
            (None, Some(false)),
            (Some(true), None),
        ] {
            assert!(
                matching_scheduled_entry_with(&entries, "/tmp/a\nb.mcr", |_| {
                    keys(verbatim, stored)
                })
                .is_none(),
                "verbatim {verbatim:?} / stored {stored:?} must not prefill"
            );
        }
    }

    /// On the real filesystem: the healed twin prefills, and
    /// where the healing was in a directory component (same
    /// basename, same OS slot) it is the macro's own schedule,
    /// not a same-name collision to confirm replacing. Once a
    /// real namesake file exists at the healed spelling, its
    /// entry is that namesake's: no prefill, and the slot
    /// collision surfaces for the confirm.
    #[cfg(unix)]
    #[test]
    fn healed_twin_prefill_and_collision_on_disk() {
        let dir = tmpdir("healed_prefill");
        let _ = fs::remove_dir_all(&dir);
        let verbatim_dir = dir.join("a\nb");
        fs::create_dir_all(&verbatim_dir).unwrap();
        let verbatim = verbatim_dir.join("x.mcr");
        fs::write(&verbatim, "DELAY : 1\n").unwrap();
        let verbatim = verbatim.to_string_lossy().into_owned();
        let healed = dir.join("a b").join("x.mcr");
        let entries = vec![file_entry(&healed.to_string_lossy(), Frequency::Daily)];

        let hit =
            matching_scheduled_entry(&entries, &verbatim).expect("healed twin on disk prefills");
        assert_eq!(hit.frequency, Frequency::Daily);
        assert!(
            colliding_schedule_entry(&entries, &verbatim).is_none(),
            "own healed twin is not a same-name collision"
        );

        fs::create_dir_all(healed.parent().unwrap()).unwrap();
        fs::write(&healed, "DELAY : 2\n").unwrap();
        assert!(
            matching_scheduled_entry(&entries, &verbatim).is_none(),
            "real namesake entry must not prefill the verbatim macro"
        );
        assert!(
            colliding_schedule_entry(&entries, &verbatim).is_some(),
            "real namesake in the same slot still confirms"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// Schedule identity is the file, not the spelling: a symlink
    /// (even under another basename), a `./` or `sub/../` detour
    /// and a deleted file's normalized spelling all match the
    /// stored entry, so prefill finds it and no second task is
    /// registered for the same macro. A different file — including
    /// a same-basename macro in another folder — never matches.
    #[cfg(unix)]
    #[test]
    fn same_scheduled_file_matches_alternate_spellings() {
        let dir = tmpdir("same_file");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("sub")).unwrap();
        fs::create_dir_all(dir.join("b")).unwrap();
        let real = dir.join("real.mcr");
        fs::write(&real, "DELAY : 1\n").unwrap();
        let alias = dir.join("alias.mcr");
        std::os::unix::fs::symlink(&real, &alias).unwrap();
        let real = real.to_string_lossy().into_owned();
        let alias = alias.to_string_lossy().into_owned();

        assert!(same_scheduled_file(&real, &alias), "symlink spelling");
        let hard = dir.join("hard.mcr");
        fs::hard_link(dir.join("real.mcr"), &hard).unwrap();
        assert!(
            same_scheduled_file(&real, &hard.to_string_lossy()),
            "hard-link spelling"
        );
        assert!(same_scheduled_file(
            &real,
            &dir.join(".").join("real.mcr").to_string_lossy()
        ));
        assert!(same_scheduled_file(
            &real,
            &dir.join("sub")
                .join("..")
                .join("real.mcr")
                .to_string_lossy()
        ));
        // Deleted file: normalized-spelling fallback, no crash.
        let ghost = dir.join("ghost.mcr").to_string_lossy().into_owned();
        assert!(same_scheduled_file(
            &ghost,
            &dir.join(".").join("ghost.mcr").to_string_lossy()
        ));
        assert!(!same_scheduled_file(
            &ghost,
            &dir.join("other.mcr").to_string_lossy()
        ));
        assert!(!same_scheduled_file(&real, &ghost));
        assert!(!same_scheduled_file("", &real));
        assert!(!same_scheduled_file(&real, ""));

        // Same-basename symlink in another folder is the same file,
        // not a collision; the real other-folder file still is.
        let a = dir.join("a");
        fs::create_dir_all(&a).unwrap();
        let ax = a.join("x.mcr");
        fs::write(&ax, "DELAY : 1\n").unwrap();
        let bx = dir.join("b").join("x.mcr");
        std::os::unix::fs::symlink(&ax, &bx).unwrap();
        let entries = vec![file_entry(&ax.to_string_lossy(), Frequency::Daily)];
        assert!(
            colliding_schedule_entry(&entries, &bx.to_string_lossy()).is_none(),
            "symlink spelling of the stored file edits its own entry"
        );
        assert!(
            colliding_schedule_entry(&entries, &alias).is_none(),
            "different basename never collides"
        );

        // The batch API and the prefill lookup agree on the real
        // filesystem: symlink alias matches, a different file and
        // the empty spelling do not, exact spelling does.
        assert_eq!(
            scheduled_files_match(&alias, &[&real, &ghost, &alias, ""]),
            [true, false, true, false]
        );
        let entries = vec![
            file_entry(&ghost, Frequency::Weekly),
            file_entry(&real, Frequency::Daily),
        ];
        let hit = matching_scheduled_entry(&entries, &alias)
            .expect("symlink spelling prefills the stored entry");
        assert_eq!(hit.file, real);
        assert!(matching_scheduled_entry(&entries, &ghost).is_some());
        assert!(matching_scheduled_entry(&entries, "").is_none());
        let _ = fs::remove_dir_all(&dir);
    }

    /// A stored spelling on a dead network share: probing it
    /// blocks for the filesystem's own timeout, and the identity
    /// checks run synchronously at startup / dialog open. The
    /// batch must give up at the budget, keep keys already
    /// resolved, leave the stuck spelling (and the unattempted
    /// ones behind it) UNKNOWN — conservatively not-the-same
    /// file and of unknown presence, never a lexical guess that
    /// could merge distinct entries — and remember ONLY the
    /// stuck spelling so the next batch neither pays the budget
    /// again nor parks another worker in the dead filesystem.
    /// The stuck probe is channel-blocked, not slept, so the
    /// test is deterministic and releases the worker at the end.
    #[test]
    fn sched_probe_timeout_is_unknown_not_same_and_is_remembered() {
        let mut rotation: Vec<String> = Vec::new();
        let timed_out: Mutex<Option<HashMap<String, Instant>>> = Mutex::new(None);
        let spellings = ["fast-a", "alias-a", "slow", "fast-b", "slow"];
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let release_rx = Arc::new(Mutex::new(release_rx));
        let started = Instant::now();
        let keys = sched_file_keys_bounded(
            &spellings,
            StdDuration::from_millis(250),
            StdDuration::from_secs(5),
            &timed_out,
            &mut rotation,
            move |p| {
                if p == "slow" {
                    // Park until the test releases us (sender
                    // dropped): the dead-share stand-in.
                    let _ = release_rx.lock().unwrap().recv();
                }
                SchedFileKey {
                    is_file: true,
                    hard: None,
                    resolved: PathBuf::from(if p == "alias-a" {
                        "/resolved/fast-a".to_string()
                    } else {
                        format!("/resolved/{p}")
                    }),
                }
            },
        );
        assert!(
            started.elapsed() < StdDuration::from_millis(1500),
            "batch must not wait out the stuck probe: {:?}",
            started.elapsed()
        );
        assert!(keys["fast-a"].is_some());
        assert!(keys["alias-a"].is_some());
        assert_eq!(keys["slow"], None, "stuck spelling is unknown");
        // Behind the stuck spelling: never attempted, unknown for
        // now — but not poisoned in the registry.
        assert_eq!(keys["fast-b"], None);
        // Resolved alias identity still matches; unknown never
        // merges with anything but its exact spelling, and its
        // presence is unverifiable rather than missing.
        assert!(same_sched_file_with_keys(&keys, "fast-a", "alias-a"));
        assert!(!same_sched_file_with_keys(&keys, "fast-a", "slow"));
        assert!(!same_sched_file_with_keys(&keys, "slow", "fast-b"));
        assert!(same_sched_file_with_keys(&keys, "slow", "slow"));
        assert_eq!(sched_presence(&keys, "fast-a"), Some(true));
        assert_eq!(sched_presence(&keys, "slow"), None);
        {
            let registry = timed_out.lock().unwrap();
            let registry = registry.as_ref().unwrap();
            assert!(registry.contains_key("slow"));
            assert!(!registry.contains_key("fast-b"));
            assert!(!registry.contains_key("fast-a"));
        }
        // The unattempted spelling behind the stuck one heads
        // the rotation; the stuck spelling itself does not (the
        // skip registry owns it).
        assert_eq!(rotation, ["fast-b".to_string()]);
        // Release the parked worker; it observes cancellation /
        // the closed channel and exits instead of lingering.
        drop(release_tx);

        // Next batch: the stuck spelling is skipped without
        // probing (the probe must not even be called for it),
        // duplicates probe once, and the previously unattempted
        // spelling probes FIRST (rotation) and now resolves.
        let probed: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let probed_in_worker = Arc::clone(&probed);
        let keys = sched_file_keys_bounded(
            &spellings,
            StdDuration::from_secs(5),
            StdDuration::from_secs(30),
            &timed_out,
            &mut rotation,
            move |p| {
                probed_in_worker.lock().unwrap().push(p.to_string());
                SchedFileKey {
                    is_file: true,
                    hard: None,
                    resolved: PathBuf::from(format!("/resolved/{p}")),
                }
            },
        );
        assert_eq!(
            *probed.lock().unwrap(),
            [
                "fast-b".to_string(),
                "fast-a".to_string(),
                "alias-a".to_string()
            ]
        );
        assert_eq!(keys["slow"], None);
        assert!(keys["fast-b"].is_some());
        assert!(rotation.is_empty(), "resolved spellings leave the rotation");
    }

    /// A large store on a slow-but-healthy share: every probe
    /// completes well inside the progress budget, but together
    /// they far exceed one budget. The tail spellings must
    /// still resolve (each completion renews the budget) instead
    /// of starving into unknown behind a batch-wide deadline —
    /// unknown would mean a temporary double entry/registration
    /// on every startup even though the share answers fine.
    #[test]
    fn sched_probe_slow_but_healthy_tail_still_resolves() {
        let mut rotation: Vec<String> = Vec::new();
        let timed_out: Mutex<Option<HashMap<String, Instant>>> = Mutex::new(None);
        let owned: Vec<String> = (0..12).map(|i| format!("slow-{i}")).collect();
        let spellings: Vec<&str> = owned.iter().map(String::as_str).collect();
        let keys = sched_file_keys_bounded(
            &spellings,
            StdDuration::from_millis(50),
            StdDuration::from_secs(5),
            &timed_out,
            &mut rotation,
            |p| {
                std::thread::sleep(StdDuration::from_millis(20));
                SchedFileKey {
                    is_file: true,
                    hard: None,
                    // The tail spelling aliases the head one.
                    resolved: PathBuf::from(if p == "slow-11" {
                        "/resolved/slow-0".to_string()
                    } else {
                        format!("/resolved/{p}")
                    }),
                }
            },
        );
        assert!(
            keys.values().all(|k| k.is_some()),
            "every slow-but-healthy spelling resolves: {keys:?}"
        );
        assert!(same_sched_file_with_keys(&keys, "slow-0", "slow-11"));
        assert_eq!(sched_presence(&keys, "slow-11"), Some(true));
        assert!(
            timed_out
                .lock()
                .unwrap()
                .as_ref()
                .is_none_or(|r| r.is_empty()),
            "healthy probes are never entered in the skip registry"
        );
        assert!(rotation.is_empty(), "nothing starved, nothing deferred");
    }

    /// The total ceiling still bounds a batch whose probes keep
    /// completing: past the ceiling the tail stays unknown
    /// (conservatively not-the-same / unverifiable) and the
    /// caller returns near the ceiling rather than waiting out
    /// the whole store — but nothing is entered in the skip
    /// registry, because no spelling was proven slow; the
    /// in-flight one was progressing inside its budget.
    #[test]
    fn sched_probe_total_cap_bounds_batch_without_poisoning() {
        let mut rotation: Vec<String> = Vec::new();
        let timed_out: Mutex<Option<HashMap<String, Instant>>> = Mutex::new(None);
        let owned: Vec<String> = (0..10).map(|i| format!("cap-{i}")).collect();
        let spellings: Vec<&str> = owned.iter().map(String::as_str).collect();
        let started = Instant::now();
        let keys = sched_file_keys_bounded(
            &spellings,
            StdDuration::from_millis(500),
            StdDuration::from_millis(120),
            &timed_out,
            &mut rotation,
            |p| {
                std::thread::sleep(StdDuration::from_millis(30));
                SchedFileKey {
                    is_file: true,
                    hard: None,
                    resolved: PathBuf::from(if p == "cap-9" {
                        "/resolved/cap-0".to_string()
                    } else {
                        format!("/resolved/{p}")
                    }),
                }
            },
        );
        assert!(
            started.elapsed() < StdDuration::from_millis(240),
            "batch must stop near the total ceiling, not probe \
             the whole store: {:?}",
            started.elapsed()
        );
        assert!(keys["cap-0"].is_some(), "head spellings resolve");
        assert_eq!(keys["cap-9"], None, "tail past the ceiling is unknown");
        assert!(!same_sched_file_with_keys(&keys, "cap-0", "cap-9"));
        assert_eq!(sched_presence(&keys, "cap-9"), None);
        assert!(
            timed_out
                .lock()
                .unwrap()
                .as_ref()
                .is_none_or(|r| r.is_empty()),
            "total-ceiling expiry must not poison any spelling"
        );
        // Instead the starved tail is deferred to the front of
        // the next batch; resolved head spellings are not.
        assert!(rotation.contains(&"cap-9".to_string()));
        assert!(!rotation.contains(&"cap-0".to_string()));
    }

    /// A store whose total probe time exceeds the ceiling:
    /// batch 1 (one startup) resolves the head and leaves the
    /// tail unknown past the ceiling. The starved spellings
    /// must be deferred — persisted in the rotation sidecar —
    /// so batch 2 (the next startup: fresh rotation loaded
    /// from the sidecar, fresh skip registry) probes them
    /// FIRST and the tail resolves, instead of store order
    /// starving the same tail on every launch and leaving its
    /// double entry/registration unhealed forever. Unknown in
    /// batch 1 stays conservative (not-the-same, presence
    /// unverifiable) and nothing enters the skip registry.
    #[test]
    fn sched_probe_rotation_heals_ceiling_starved_tail_next_batch() {
        let dir = tmpdir("rotation");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let store_path = dir.join("scheduled.json");
        let owned: Vec<String> = (0..6).map(|i| format!("rot-{i}")).collect();
        let spellings: Vec<&str> = owned.iter().map(String::as_str).collect();
        let probe = |p: &str| {
            std::thread::sleep(StdDuration::from_millis(20));
            SchedFileKey {
                is_file: true,
                hard: None,
                // The tail spelling aliases its neighbour, so
                // identity heals only once both resolve.
                resolved: PathBuf::from(if p == "rot-5" {
                    "/resolved/rot-4".to_string()
                } else {
                    format!("/resolved/{p}")
                }),
            }
        };

        // Batch 1: ~4 of 6 probes fit the 90ms ceiling.
        let timed_out: Mutex<Option<HashMap<String, Instant>>> = Mutex::new(None);
        let mut rotation: Vec<String> = Vec::new();
        let keys = sched_file_keys_bounded(
            &spellings,
            StdDuration::from_millis(500),
            StdDuration::from_millis(90),
            &timed_out,
            &mut rotation,
            probe,
        );
        assert!(keys["rot-0"].is_some(), "head resolves in batch 1");
        assert_eq!(keys["rot-5"], None, "tail starved past the ceiling");
        assert!(!same_sched_file_with_keys(&keys, "rot-4", "rot-5"));
        assert_eq!(sched_presence(&keys, "rot-5"), None);
        assert!(
            rotation.contains(&"rot-5".to_string()),
            "starved tail is deferred, not dropped: {rotation:?}"
        );
        assert!(
            timed_out
                .lock()
                .unwrap()
                .as_ref()
                .is_none_or(|r| r.is_empty()),
            "ceiling starvation never poisons the skip registry"
        );

        // Persist like the store-backed batch does, then
        // simulate a restart: only the sidecar carries over.
        save_probe_rotation(&store_path, &rotation);
        assert!(probe_rotation_path(&store_path).exists());
        let mut rotation = load_probe_rotation(&store_path);
        assert!(rotation.contains(&"rot-5".to_string()));
        let starved_head = rotation[0].clone();

        // Batch 2: the deferred spellings probe first, so the
        // tail resolves well inside the same ceiling.
        let timed_out: Mutex<Option<HashMap<String, Instant>>> = Mutex::new(None);
        let probed: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let probed_in_worker = Arc::clone(&probed);
        let keys = sched_file_keys_bounded(
            &spellings,
            StdDuration::from_millis(500),
            StdDuration::from_millis(90),
            &timed_out,
            &mut rotation,
            move |p| {
                probed_in_worker.lock().unwrap().push(p.to_string());
                probe(p)
            },
        );
        assert_eq!(
            probed.lock().unwrap().first(),
            Some(&starved_head),
            "batch 2 starts with the spellings batch 1 starved"
        );
        assert!(keys["rot-5"].is_some(), "tail resolves in batch 2");
        assert_eq!(sched_presence(&keys, "rot-5"), Some(true));
        assert!(
            same_sched_file_with_keys(&keys, "rot-4", "rot-5"),
            "alias identity heals once the tail probes first"
        );
        assert!(
            !rotation.contains(&"rot-5".to_string()),
            "resolved tail leaves the rotation: {rotation:?}"
        );

        // An empty rotation removes the sidecar; a corrupt
        // sidecar loads as empty and is preserved as `.bak`
        // when the next save replaces it.
        save_probe_rotation(&store_path, &[]);
        assert!(!probe_rotation_path(&store_path).exists());
        assert!(load_probe_rotation(&store_path).is_empty());
        fs::write(probe_rotation_path(&store_path), "not json").unwrap();
        assert!(load_probe_rotation(&store_path).is_empty());
        save_probe_rotation(&store_path, &["rot-5".to_string()]);
        assert_eq!(load_probe_rotation(&store_path), ["rot-5".to_string()]);
        assert!(dir.join("scheduled.probe-rotation.json.bak").exists());
        let _ = fs::remove_dir_all(&dir);
    }

    /// The rotation sidecar is a regenerable cache in a
    /// user-touchable config dir, so a hand-mangled or
    /// sync-duplicated one must not hang or bloat startup: the
    /// load is entry/byte bounded (head kept — it is the most
    /// starved), wrong-typed/duplicate/empty entries drop
    /// per-entry, and a non-regular node at the sidecar path
    /// (FIFO, directory, symlink to one) neither blocks the
    /// load/save nor gets deleted by an empty save. A normal
    /// save lands owner-only.
    #[test]
    fn sched_probe_rotation_sidecar_load_is_bounded_and_nonregular_safe() {
        let dir = tmpdir("rotation_bounds");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let store_path = dir.join("scheduled.json");
        let sidecar = probe_rotation_path(&store_path);

        // Wrong types, duplicates and empties drop per-entry.
        fs::write(&sidecar, r#"["a", 1, null, "a", "", {"x":1}, "b"]"#).unwrap();
        assert_eq!(load_probe_rotation(&store_path), ["a", "b"]);

        // An oversized list is truncated to the head, not
        // retained (and deduped) whole.
        let many: Vec<String> = (0..20_000).map(|i| format!("spelling-{i}")).collect();
        fs::write(&sidecar, serde_json::to_string(&many).unwrap()).unwrap();
        let loaded = load_probe_rotation(&store_path);
        assert_eq!(loaded.len(), 8192, "load must cap retained entries");
        assert_eq!(loaded.first().map(String::as_str), Some("spelling-0"));
        assert_eq!(loaded.last().map(String::as_str), Some("spelling-8191"));

        // One giant spelling must not crowd out the rest or be
        // retained: it alone exceeds the byte budget.
        let giant = "x".repeat(5 * 1024 * 1024);
        fs::write(
            &sidecar,
            serde_json::to_string(&[giant.as_str(), "after"]).unwrap(),
        )
        .unwrap();
        assert_eq!(load_probe_rotation(&store_path), ["after"]);

        // Saving an oversized rotation writes only the bounded
        // head, owner-only on unix.
        save_probe_rotation(&store_path, &many);
        assert_eq!(load_probe_rotation(&store_path).len(), 8192);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&sidecar).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "sidecar save must be owner-only");
        }

        // A directory at the sidecar path: load is empty, saves
        // neither hang nor remove/replace the directory.
        fs::remove_file(&sidecar).unwrap();
        fs::create_dir(&sidecar).unwrap();
        assert!(load_probe_rotation(&store_path).is_empty());
        save_probe_rotation(&store_path, &["a".to_string()]);
        assert!(
            sidecar.is_dir(),
            "non-empty save must not clobber a directory"
        );
        save_probe_rotation(&store_path, &[]);
        assert!(sidecar.is_dir(), "empty save must not remove a directory");
        fs::remove_dir(&sidecar).unwrap();

        #[cfg(unix)]
        {
            use std::os::unix::fs::FileTypeExt;
            // FIFO at the path, and a symlink to a FIFO: no
            // blocking open on load or save, and an empty save
            // removes only the symlink, never the FIFO node.
            let fifo = dir.join("fifo");
            assert!(std::process::Command::new("mkfifo")
                .arg(&fifo)
                .status()
                .unwrap()
                .success());
            std::os::unix::fs::symlink(&fifo, &sidecar).unwrap();
            assert!(load_probe_rotation(&store_path).is_empty());
            save_probe_rotation(&store_path, &[]);
            assert!(
                fs::symlink_metadata(&sidecar).is_err(),
                "empty save removes the symlink itself"
            );
            assert!(fifo.exists(), "the FIFO target must survive");
            fs::rename(&fifo, &sidecar).unwrap();
            assert!(load_probe_rotation(&store_path).is_empty());
            save_probe_rotation(&store_path, &["a".to_string()]);
            assert!(
                fs::symlink_metadata(&sidecar)
                    .unwrap()
                    .file_type()
                    .is_fifo(),
                "non-empty save must not clobber a FIFO"
            );
            save_probe_rotation(&store_path, &[]);
            assert!(
                fs::symlink_metadata(&sidecar)
                    .unwrap()
                    .file_type()
                    .is_fifo(),
                "empty save must not remove a FIFO"
            );
        }
        let _ = fs::remove_dir_all(&dir);
    }

    /// Serializes the two heavyweight streaming-parse tests
    /// against each other: together they saturate a small
    /// VM's CPUs long enough to starve the probe timing
    /// tests' 50-90ms budgets running in parallel, while
    /// either one alone does not.
    fn heavy_probe_rotation_test_guard() -> std::sync::MutexGuard<'static, ()> {
        static LOCK: Mutex<()> = Mutex::new(());
        LOCK.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The streaming sidecar parse must retain exactly what
    /// the old materialize-then-retain load retained,
    /// including every salvage outcome: a malformed tail is
    /// repaired or rejected exactly as before, never silently
    /// accepted as a clean head, and the salvage size bound
    /// still decides which malformed documents recover.
    #[test]
    fn sched_probe_rotation_streaming_parse_preserves_salvage_semantics() {
        let _guard = heavy_probe_rotation_test_guard();
        // Order, dedup (including an escaped duplicate),
        // empties and wrong types (nested duplicate keys and
        // all) drop per-entry.
        assert_eq!(
            parse_probe_rotation_text(
                r#"["b", "a", "b", 1, null, "", {"k": 1, "k": 2}, ["x"], "a", "\u0062"]"#
            ),
            ["b", "a"]
        );

        // Byte budget: an exact fit is retained, one byte over
        // is skipped, and a later spelling that fits the
        // remaining budget is still retained. Driven through
        // the collector with the budget nearly spent, so the
        // boundary needs no multi-MB fixture; the parse-level
        // over-budget skip is covered by the giant cases
        // below and the bounded-load test.
        let mut collector = ProbeRotationCollector {
            bytes: MAX_PROBE_ROTATION_BYTES - 1,
            ..Default::default()
        };
        collector.offer_str("yz");
        assert!(collector.rotation.is_empty());
        collector.offer_str("z");
        assert_eq!(collector.rotation, ["z"]);
        collector.offer_str("q");
        assert_eq!(collector.rotation, ["z"]);
        // Decoded length counts, not the escaped spelling:
        // "é" is two bytes however it is written.
        assert_eq!(parse_probe_rotation_text("[\"\\u00e9\", \"é\"]"), ["é"]);

        // Entry cap keeps the head; a damaged tail token
        // within the salvage bound still salvages (dropped
        // per-entry) instead of rejecting the head.
        let many: Vec<String> = (0..9000).map(|i| format!("spelling-{i}")).collect();
        let mut text = serde_json::to_string(&many).unwrap();
        text.truncate(text.len() - 1);
        text.push_str(",@@@]");
        let loaded = parse_probe_rotation_text(&text);
        assert_eq!(loaded.len(), 8192);
        assert_eq!(loaded.last().map(String::as_str), Some("spelling-8191"));

        // Trailing garbage / a spliced second document keeps
        // the first, as salvage always has.
        assert_eq!(
            parse_probe_rotation_text(r#"["a", "b"] trailing"#),
            ["a", "b"]
        );
        assert_eq!(parse_probe_rotation_text("[\"a\"]\n[\"b\"]"), ["a"]);

        // Repairs inside the array: missing comma, torn tail,
        // comments, a non-finite number, a lone surrogate and
        // an invalid escape all salvage per-entry.
        assert_eq!(parse_probe_rotation_text(r#"["a" "b"]"#), ["a", "b"]);
        assert_eq!(parse_probe_rotation_text(r#"["a", "b""#), ["a", "b"]);
        assert_eq!(
            parse_probe_rotation_text(r#"["a", /* note */ "b"]"#),
            ["a", "b"]
        );
        assert_eq!(
            parse_probe_rotation_text(r#"["a", 1e999, "b"]"#),
            ["a", "b"]
        );
        assert_eq!(
            parse_probe_rotation_text(r#"["a", "\ud800", "b"]"#),
            ["a", "\u{fffd}", "b"]
        );
        assert_eq!(
            parse_probe_rotation_text(r#"["C:\users", "b"]"#),
            ["C:\\users", "b"]
        );

        // A leading comment, BOM or stray punctuation can
        // still salvage into the array.
        assert_eq!(parse_probe_rotation_text("// note\n[\"a\"]"), ["a"]);
        assert_eq!(parse_probe_rotation_text("\u{feff}[\"a\"]"), ["a"]);
        for prefix in [",", "]", "}", ":"] {
            assert_eq!(
                parse_probe_rotation_text(&format!("{prefix}[\"a\"]")),
                ["a"],
                "stray prefix {prefix:?}"
            );
        }

        // Any other leading token can only be a non-array or
        // nothing: empty, including a garbage word in front
        // of an array (salvage refuses to guess there).
        for text in [
            r#"{"a": 1}"#,
            r#""a""#,
            "123",
            "true",
            "null",
            "garbage [\"a\"]",
            "",
            "   ",
        ] {
            assert!(
                parse_probe_rotation_text(text).is_empty(),
                "non-array {text:?}"
            );
        }

        // Nesting past the parser recursion limit rejects the
        // whole document (salvage cannot resurrect it either);
        // shallow nesting is just a dropped element.
        let shallow = format!("[\"a\", {}1{}, \"b\"]", "[".repeat(32), "]".repeat(32));
        assert_eq!(parse_probe_rotation_text(&shallow), ["a", "b"]);
        let deep = format!("[\"a\", {}1{}, \"b\"]", "[".repeat(200), "]".repeat(200));
        assert!(parse_probe_rotation_text(&deep).is_empty());

        // Beyond the salvage bound a malformed document is
        // empty, exactly as the repairing parse always
        // refused it: trailing garbage after a complete array,
        // a missing comma, and a comment prefix alike. The
        // same giant spelling in a valid array is skipped
        // over-budget and the rest still loads.
        let giant = "x".repeat(PROBE_ROTATION_SALVAGE_MAX_BYTES + 64 * 1024);
        let valid = serde_json::to_string(&[giant.as_str(), "after"]).unwrap();
        assert_eq!(parse_probe_rotation_text(&valid), ["after"]);
        assert!(parse_probe_rotation_text(&format!("{valid} trailing")).is_empty());
        let missing_comma = format!("[\"{giant}\" \"after\"]");
        assert!(parse_probe_rotation_text(&missing_comma).is_empty());
        assert!(parse_probe_rotation_text(&format!("// note\n{valid}")).is_empty());
        // The ignored tail validates as strictly as the old
        // materialized parse: a non-finite number or a
        // lone-surrogate escape past the salvage bound
        // refuses the whole document instead of being
        // skipped over, while the same tokens within the
        // bound salvage per-entry (above), and a nested
        // finite float is simply a dropped element.
        assert_eq!(
            parse_probe_rotation_text(r#"["a", [1.5, {"k": -2.5e3}], "b"]"#),
            ["a", "b"]
        );
        assert_eq!(
            parse_probe_rotation_text(r#"["a", {1: 2}, "b"]"#),
            ["a", "b"]
        );
        assert!(
            parse_probe_rotation_text(&format!("[\"{giant}\", {{1: 2}}, \"after\"]")).is_empty()
        );
        assert!(parse_probe_rotation_text(&format!("[\"{giant}\", 1e999, \"after\"]")).is_empty());
        assert!(
            parse_probe_rotation_text(&format!("[\"{giant}\", \"\\ud800\", \"after\"]")).is_empty()
        );
    }

    /// A bloated valid sidecar must not materialize every
    /// spelling before the retention caps apply: allocations
    /// during the parse track the retained head (8192
    /// spellings, each held by the rotation and the dedup
    /// set, plus container growth), not the planted entry
    /// count. The old whole-document parse allocated one
    /// string per entry — over 50k here.
    #[test]
    fn sched_probe_rotation_streaming_parse_allocations_track_retained_head() {
        let _guard = heavy_probe_rotation_test_guard();
        let mut text = String::with_capacity(900_000);
        text.push('[');
        for i in 0..50_000 {
            if i > 0 {
                text.push(',');
            }
            use std::fmt::Write as _;
            let _ = write!(text, "\"spelling-{i}\"");
        }
        text.push(']');

        super::probe_rotation_alloc_count::start();
        let loaded = parse_probe_rotation_text(&text);
        let (allocations, _, _) = super::probe_rotation_alloc_count::take();

        assert_eq!(loaded.len(), 8192);
        assert_eq!(loaded.first().map(String::as_str), Some("spelling-0"));
        assert_eq!(loaded.last().map(String::as_str), Some("spelling-8191"));
        assert!(
            allocations < 25_000,
            "parse allocated {allocations} times for 50k entries; \
             the tail must validate without materializing"
        );
    }

    /// The chunked parser must accept and refuse exactly
    /// what the materializing parse did, however the bytes
    /// straddle chunk boundaries: multi-byte UTF-8, escapes
    /// and surrogate pairs split at every offset, nested
    /// containers, duplicate keys, the recursion limit and
    /// borderline number ranges. The oracle is the old
    /// outcome rebuilt from a whole-document parse plus the
    /// salvage fallback.
    #[test]
    fn sched_probe_rotation_chunked_parse_matches_materialized() {
        let _guard = heavy_probe_rotation_test_guard();
        // The materializing outcome, rebuilt independently
        // of the streaming stages: strict whole-value parse,
        // else the engine repairing parse within the salvage
        // bound, retaining through the same collector.
        let oracle = |text: &str| -> Vec<String> {
            let retain = |entries: Vec<serde_json::Value>| {
                let mut collector = ProbeRotationCollector::default();
                for entry in entries {
                    if collector.full() {
                        break;
                    }
                    if let serde_json::Value::String(spelling) = entry {
                        collector.offer_string(spelling);
                    }
                }
                collector.rotation
            };
            match serde_json::from_str::<serde_json::Value>(text) {
                Ok(serde_json::Value::Array(entries)) => retain(entries),
                _ if text.len() <= PROBE_ROTATION_SALVAGE_MAX_BYTES => {
                    match eng::parse_store_value(text) {
                        Some(serde_json::Value::Array(entries)) => retain(entries),
                        _ => Vec::new(),
                    }
                }
                _ => Vec::new(),
            }
        };
        let deep_ok = format!("[\"a\", {}1{}, \"b\"]", "[".repeat(126), "]".repeat(126));
        let deep_over = format!("[\"a\", {}1{}, \"b\"]", "[".repeat(127), "]".repeat(127));
        let cases: Vec<String> = [
            r#"["é", "😀", "aé😀b"]"#,
            r#"["\u00e9", "\ud83d\ude00", "a\"b\\c\/d", "e\bf\ng\rh\ti"]"#,
            r#"["a", {"k": 1, "k": 2}, [true, false, null], "b"]"#,
            r#"["a", {1: 2}, "b"]"#,
            r#"["a", "\ud800", "b"]"#,
            r#"["a", "\udc00", "b"]"#,
            r#"["a", "\ud800\ud800", "b"]"#,
            r#"["a", "\x", "b"]"#,
            "[\"a\", \"b\x01c\"]",
            r#"["a", 0, -0, 1e308, 1.7e308, 0e999, 0.0e-999, 1e-999, "b"]"#,
            r#"["a", 1e309, "b"]"#,
            r#"["a", 2e308, "b"]"#,
            r#"["a", 1.7976931348623157e308, "b"]"#,
            r#"["a", 17976931348623157e292, "b"]"#,
            r#"["a", 123456789012345678901234567890, "b"]"#,
            r#"["a", 999999999999999999999999999999999999999999, "b"]"#,
            r#"["a", 1e999999999999999999999, "b"]"#,
            r#"["a", 0e999999999999999999999, "b"]"#,
            r#"["a", 1e-999999999999999999999, "b"]"#,
            r#"["a", 01, "b"]"#,
            r#"["a", 1., "b"]"#,
            r#"["a", .5, "b"]"#,
            r#"["a", +1, "b"]"#,
            r#"["a", 1e, "b"]"#,
            r#"["a", - 1, "b"]"#,
            r#"["a", tru, "b"]"#,
            r#"["a", truex, "b"]"#,
            r#"["a", "b",]"#,
            r#"["a" "b"]"#,
            r#"["a",, "b"]"#,
            r#"[["a"], {"x": [1, {"y": "z"}]}, "b"]"#,
            &deep_ok,
            &deep_over,
        ]
        .iter()
        .map(|case| case.to_string())
        .collect();
        for text in &cases {
            let expected = oracle(text);
            for chunk in [1usize, 2, 3, 5, 7, 64] {
                let loaded = parse_probe_rotation_stream(
                    ProbeRotationSliceSource {
                        bytes: text.as_bytes(),
                        pos: 0,
                        chunk,
                        produced: 0,
                    },
                    || salvage_probe_rotation_text(text),
                );
                assert_eq!(loaded, expected, "chunk {chunk} for {text:?}");
            }
        }
    }

    /// The streaming salvage must retain exactly what the
    /// materializing salvage retained (engine repairing parse
    /// plus whole-value retention), however the damage is
    /// shaped and however bytes straddle chunk boundaries:
    /// missing commas/colons, empty slots, incomplete members,
    /// mismatched/stray closers, comments, BOMs, unquoted keys,
    /// damaged tokens, lone-surrogate/invalid/torn escapes,
    /// torn tails, spliced documents and nesting past the
    /// recursion limit. The oracle is the materializing parse
    /// rebuilt independently; a token-sequence sweep covers
    /// the small-document state space exhaustively.
    #[test]
    fn sched_probe_rotation_streaming_salvage_matches_materialized() {
        let _guard = heavy_probe_rotation_test_guard();
        let oracle = |text: &str| -> Vec<String> {
            if text.len() > PROBE_ROTATION_SALVAGE_MAX_BYTES {
                return Vec::new();
            }
            match eng::parse_store_value(text) {
                Some(serde_json::Value::Array(entries)) => {
                    let mut collector = ProbeRotationCollector::default();
                    for entry in entries {
                        if collector.full() {
                            break;
                        }
                        if let serde_json::Value::String(spelling) = entry {
                            collector.offer_string(spelling);
                        }
                    }
                    collector.rotation
                }
                _ => Vec::new(),
            }
        };
        let check = |text: &str, chunks: &[usize]| {
            let expected = oracle(text);
            for &chunk in chunks {
                let loaded = salvage_probe_rotation_stream(ProbeRotationSliceSource {
                    bytes: text.as_bytes(),
                    pos: 0,
                    chunk,
                    produced: 0,
                });
                assert_eq!(loaded, expected, "chunk {chunk} for {text:?}");
            }
        };

        let deep = |depth: usize| {
            format!(
                "[\"a\", {}1{}, \"b\"]",
                "[".repeat(depth),
                "]".repeat(depth)
            )
        };
        let cases: Vec<String> = [
            r#"["a" "b" "c"]"#,
            r#"["a",, "b",,]"#,
            r#"[,,"a"]"#,
            r#"["a", {"k": [1, 2}, "b"]"#,
            r#"[{"a"}, "b"]"#,
            r#"[{"a":}, "b"]"#,
            r#"[{a: 1, b}, "c"]"#,
            r#"[{1: 2, 3}, "a"]"#,
            r#"[{"a" 1, "b" 2}, "c"]"#,
            r#"[{"a": 1 "b": 2}, "c"]"#,
            r#"[["a"], "b"]"#,
            r#"{"a": ["b"]}"#,
            r#"123 ["a"]"#,
            r#""a" "b""#,
            r#"true,]}:"#,
            r#",,,["a"]"#,
            r#"]]]["a"]"#,
            r#"::: ["a"]"#,
            r#"["a", 1e999, NaN, Infinity, tru, -, +1, .5, 01, "b"]"#,
            r#"["a";"b"]"#,
            r#"["a"/"b"]"#,
            r#"["a"/*c*/"b"]"#,
            "[\"a\"//c\n\"b\"]",
            r#"["a", /* unterminated"#,
            r#"["a", // tail"#,
            r#"["a", /*/ "b"]"#,
            r#"["\ud800", "\udc00", "\ud800\ud800", "\ud83d\ude00", "b"]"#,
            r#"["\u12", "b"]"#,
            r#"["\u12xz", "b"]"#,
            r#"["C:\users", "\x", "b"]"#,
            "[\"a\x01b\", \"c\nd\", @@@]",
            "[\"a\", \"b",
            "[\"a\", \"\\u12",
            "[\"a\", \"\\u",
            "[\"a\", \"\\",
            "[\"a\", \"\\ud800\\u12",
            r#"["a"] ["b"]"#,
            r#"["a"] garbage"#,
            r#"["a"],,,"#,
            "\u{feff}\u{feff}[\"a\"]",
            "[\"a\",\u{feff}\"b\"]",
            "// note\n[\"a\", /* mid */ \"b\"] // tail",
            r#"["a", {"k": "v",}, "b",]"#,
            r#"[ {"k" : } , "a" ]"#,
            &deep(126),
            &deep(127),
            &deep(200),
            &deep(600),
        ]
        .iter()
        .map(|case| case.to_string())
        .collect();
        for text in &cases {
            check(text, &[1, 2, 3, 7, 64]);
        }
        // Nesting past the recursion limit inside an object
        // value, torn or closed, refuses the whole document.
        for depth in [126usize, 127, 200] {
            check(
                &format!(
                    "[\"a\", {{\"k\": {}1{}}}, \"b\"]",
                    "[".repeat(depth),
                    "]".repeat(depth)
                ),
                &[1, 7],
            );
            check(&format!("[\"a\", {{\"k\": {}1", "[".repeat(depth)), &[1, 7]);
        }

        // Exhaustive small token sequences: every document of
        // up to four tokens from a damage-heavy alphabet.
        let tokens = [
            "[", "]", "{", "}", ",", ":", "\"a\"", "1", "@@@", "/*c*/", " ", "\"b",
        ];
        let mut sequences: Vec<String> = vec![String::new()];
        let mut frontier: Vec<String> = vec![String::new()];
        for _ in 0..4 {
            let mut next = Vec::new();
            for prefix in &frontier {
                for token in tokens {
                    next.push(format!("{prefix}{token}"));
                }
            }
            sequences.extend(next.iter().cloned());
            frontier = next;
        }
        for text in &sequences {
            check(text, &[1, 7]);
        }

        // Deterministic fragment soup: longer damaged
        // documents mixing escapes, comments and structure.
        let fragments = [
            "[", "]", "{", "}", ",", ":", "\"", "a", "b", "1", "@", "/", "*", "\\", "u", "d", "8",
            "0", " ", "\n", "é", "\u{feff}", "-", ".", "e", "t", "r", "'", ";",
        ];
        let mut state = 0x9e37_79b9_7f4a_7c15u64;
        let mut next = move || {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (state >> 33) as usize
        };
        for _ in 0..3000 {
            let len = next() % 41;
            let mut text = String::new();
            for _ in 0..len {
                text.push_str(fragments[next() % fragments.len()]);
            }
            check(&text, &[3]);
        }
    }

    /// A malformed sidecar near the salvage bound must
    /// salvage without materializing the document, the
    /// repaired text or the entry list: peak live heap tracks
    /// the retained head plus the spelling being examined,
    /// not the planted entry count or a nested giant string.
    /// The materializing salvage held the collected text and
    /// repaired text (each near the bound) plus one value per
    /// entry — well past 16 MiB on the first fixture.
    #[test]
    fn sched_probe_rotation_salvage_peak_tracks_retained_head() {
        let _guard = heavy_probe_rotation_test_guard();
        let dir = tmpdir("rotation_salvage_peak");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let store_path = dir.join("scheduled.json");
        let sidecar = probe_rotation_path(&store_path);

        // Many small entries with scattered damage, near the
        // salvage bound; only the 8192-entry head is retained.
        let mut text = String::with_capacity(4 * 1024 * 1024);
        text.push('[');
        for i in 0..210_000 {
            if i > 0 {
                text.push(',');
            }
            use std::fmt::Write as _;
            let _ = write!(text, "\"keep-{i}\",@@@");
        }
        text.push(']');
        assert!(text.len() > 3 * 1024 * 1024);
        assert!(text.len() < PROBE_ROTATION_SALVAGE_MAX_BYTES);
        fs::write(&sidecar, &text).unwrap();
        drop(text);

        super::probe_rotation_alloc_count::start();
        let loaded = load_probe_rotation(&store_path);
        let (allocations, allocated_bytes, peak_live) = super::probe_rotation_alloc_count::take();
        assert_eq!(loaded.len(), 8192);
        assert_eq!(loaded.first().map(String::as_str), Some("keep-0"));
        assert_eq!(loaded.last().map(String::as_str), Some("keep-8191"));
        openrecorder_engine::err_line!(
            "probe-rotation salvage load: peak_live={peak_live} \
             allocated={allocated_bytes} allocations={allocations}"
        );
        assert!(
            peak_live < 2 * 1024 * 1024,
            "salvage peaked at {peak_live} live bytes ({allocated_bytes} allocated \
             in {allocations} allocations) for a near-bound malformed sidecar; \
             peak must track the retained head, not the document"
        );

        // A giant string nested in a dropped element, with
        // damage after it: walked unbuffered in both passes.
        let mut text = String::with_capacity(4 * 1024 * 1024);
        text.push_str("[{\"k\":\"");
        text.push_str(&"x".repeat(3 * 1024 * 1024));
        text.push_str("\"},@@@,\"after\"]");
        assert!(text.len() < PROBE_ROTATION_SALVAGE_MAX_BYTES);
        fs::write(&sidecar, &text).unwrap();
        drop(text);

        super::probe_rotation_alloc_count::start();
        let loaded = load_probe_rotation(&store_path);
        let (allocations, allocated_bytes, peak_live) = super::probe_rotation_alloc_count::take();
        assert_eq!(loaded, ["after"]);
        openrecorder_engine::err_line!(
            "probe-rotation nested-giant salvage: peak_live={peak_live} \
             allocated={allocated_bytes} allocations={allocations}"
        );
        assert!(
            peak_live < 1024 * 1024,
            "salvage peaked at {peak_live} live bytes for a nested giant string; \
             only a top-level spelling within the retention budget may buffer"
        );

        // A giant top-level spelling that fits the retention
        // budget is retained through the damage: peak is the
        // retained spelling plus its dedup copy, with no
        // third copy of the examined string and no document
        // or repaired-text copy beside them.
        let mut text = String::with_capacity(4 * 1024 * 1024);
        text.push_str("[\"");
        text.push_str(&"y".repeat(3 * 1024 * 1024));
        text.push_str("\",@@@,\"after\"]");
        assert!(text.len() < PROBE_ROTATION_SALVAGE_MAX_BYTES);
        fs::write(&sidecar, &text).unwrap();
        drop(text);

        super::probe_rotation_alloc_count::start();
        let loaded = load_probe_rotation(&store_path);
        let (allocations, allocated_bytes, peak_live) = super::probe_rotation_alloc_count::take();
        assert_eq!(loaded.len(), 2);
        assert_eq!(loaded[0].len(), 3 * 1024 * 1024);
        assert_eq!(loaded[1], "after");
        openrecorder_engine::err_line!(
            "probe-rotation giant-retained salvage: peak_live={peak_live} \
             allocated={allocated_bytes} allocations={allocations}"
        );
        assert!(
            peak_live < 7 * 1024 * 1024,
            "salvage peaked at {peak_live} live bytes retaining a 3 MiB spelling; \
             peak must track the retained head, not the document"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    /// The file load streams end to end: a large valid
    /// sidecar retains only the bounded head, a malformed
    /// tail far past many chunks still refuses/salvages by
    /// the salvage bound, scattered damage within the bound
    /// salvages the intact spellings, and allocated bytes
    /// track the retained head plus chunk buffers — not the
    /// planted file size (the old load held the raw bytes
    /// and the decoded text, two whole copies).
    #[test]
    fn sched_probe_rotation_file_load_streams_without_materializing() {
        let _guard = heavy_probe_rotation_test_guard();
        let dir = tmpdir("rotation_stream");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let store_path = dir.join("scheduled.json");
        let sidecar = probe_rotation_path(&store_path);

        // Large valid file: 100k entries plus one giant
        // over-budget spelling, ~13 MiB on disk.
        let mut text = String::with_capacity(13 * 1024 * 1024);
        text.push_str("[\"");
        text.push_str(&"x".repeat(11 * 1024 * 1024));
        text.push('"');
        for i in 0..100_000 {
            use std::fmt::Write as _;
            let _ = write!(text, ",\"spelling-{i}\"");
        }
        text.push(']');
        assert!(text.len() > 12 * 1024 * 1024);
        fs::write(&sidecar, &text).unwrap();
        drop(text);

        super::probe_rotation_alloc_count::start();
        let loaded = load_probe_rotation(&store_path);
        let (allocations, allocated_bytes, peak_live) = super::probe_rotation_alloc_count::take();
        assert_eq!(loaded.len(), 8192);
        assert_eq!(loaded.first().map(String::as_str), Some("spelling-0"));
        assert_eq!(loaded.last().map(String::as_str), Some("spelling-8191"));
        // Peak live heap: the retained head plus its dedup
        // set, one spelling buffer capped by the retention
        // byte budget (the giant spelling fills it before
        // being skipped), and chunk buffers. The old load
        // held the raw bytes and decoded text of the whole
        // >12 MiB file at once — over 24 MiB live.
        openrecorder_engine::err_line!(
            "probe-rotation streaming load: peak_live={peak_live} \
             allocated={allocated_bytes} allocations={allocations}"
        );
        assert!(
            peak_live < 6 * 1024 * 1024,
            "load peaked at {peak_live} live bytes ({allocated_bytes} allocated \
             in {allocations} allocations) for a >12 MiB sidecar; \
             peak must track the retained head, not the file"
        );

        // Malformed tail after many chunks, beyond the
        // salvage bound: the head must not be accepted.
        let mut text = String::from("[\"head\"");
        for i in 0..400_000 {
            use std::fmt::Write as _;
            let _ = write!(text, ",\"spelling-{i}\"");
        }
        text.push_str(",@@@]");
        assert!(text.len() > PROBE_ROTATION_SALVAGE_MAX_BYTES);
        fs::write(&sidecar, &text).unwrap();
        drop(text);
        assert!(load_probe_rotation(&store_path).is_empty());

        // Scattered damage within the salvage bound: intact
        // spellings survive, damaged tokens drop per-entry,
        // however many chunks the salvage scan crosses.
        let mut text = String::from("[");
        let mut expected: Vec<String> = Vec::new();
        for i in 0..20_000 {
            if i > 0 {
                text.push(',');
            }
            use std::fmt::Write as _;
            let _ = write!(text, "\"keep-{i}\",@@@,\"also-{i}\"");
            if expected.len() < 8192 {
                expected.push(format!("keep-{i}"));
            }
            if expected.len() < 8192 {
                expected.push(format!("also-{i}"));
            }
        }
        text.push(']');
        assert!(text.len() < PROBE_ROTATION_SALVAGE_MAX_BYTES);
        fs::write(&sidecar, &text).unwrap();
        drop(text);
        assert_eq!(load_probe_rotation(&store_path), expected);

        // Over the file cap: loads empty even though the
        // prefix is a valid array head.
        let file = fs::File::create(&sidecar).unwrap();
        file.set_len(PROBE_ROTATION_MAX_FILE_BYTES + 1).unwrap();
        drop(file);
        assert!(load_probe_rotation(&store_path).is_empty());

        let _ = fs::remove_dir_all(&dir);
    }

    /// Encodings decode exactly as the engine store read
    /// decoded them — BOM UTF-16/32, BOM-less UTF-16 from
    /// its NUL pattern, legacy Windows-1252 bytes, repeated
    /// BOMs — now incrementally across chunk boundaries.
    /// The oracle is the engine decoder plus the text parse.
    #[test]
    fn sched_probe_rotation_file_load_decodes_like_store_read() {
        let _guard = heavy_probe_rotation_test_guard();
        let dir = tmpdir("rotation_encoding");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let store_path = dir.join("scheduled.json");
        let sidecar = probe_rotation_path(&store_path);

        let json = "[\"caf\u{e9}\", \"\u{1f600}\", \"plain\"]";
        let mut utf16le_bom = vec![0xff, 0xfe];
        utf16le_bom.extend(json.encode_utf16().flat_map(u16::to_le_bytes));
        let mut utf16be_bom = vec![0xfe, 0xff];
        utf16be_bom.extend(json.encode_utf16().flat_map(u16::to_be_bytes));
        let mut utf32le_bom = vec![0xff, 0xfe, 0x00, 0x00];
        utf32le_bom.extend(json.chars().flat_map(|c| (c as u32).to_le_bytes()));
        let mut utf32be_bom = vec![0x00, 0x00, 0xfe, 0xff];
        utf32be_bom.extend(json.chars().flat_map(|c| (c as u32).to_be_bytes()));
        // BOM-less UTF-16LE: leading spaces so the sniff's
        // first-char check passes, then the array.
        let spaced = format!("  {json}");
        let utf16le_no_bom: Vec<u8> = spaced.encode_utf16().flat_map(u16::to_le_bytes).collect();
        let utf32le_no_bom: Vec<u8> = spaced
            .chars()
            .flat_map(|c| (c as u32).to_le_bytes())
            .collect();
        // Legacy byte 0xe9 inside a string, a double UTF-8
        // BOM, and a BOM after spaces (salvage dispatch).
        let legacy = b"[\"caf\xe9\", \"plain\"]".to_vec();
        let mut double_bom = vec![0xef, 0xbb, 0xbf, 0xef, 0xbb, 0xbf];
        double_bom.extend_from_slice(json.as_bytes());
        let mut spaced_bom = b"  ".to_vec();
        spaced_bom.extend_from_slice(&[0xef, 0xbb, 0xbf]);
        spaced_bom.extend_from_slice(json.as_bytes());
        // A keyword-led BOM-less UTF-16 document (structural
        // sniff): not an array, loads empty.
        let keyword: Vec<u8> = "LABEL : start\n[\"a\"]\n"
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect();

        for (name, bytes) in [
            ("utf16le_bom", utf16le_bom),
            ("utf16be_bom", utf16be_bom),
            ("utf32le_bom", utf32le_bom),
            ("utf32be_bom", utf32be_bom),
            ("utf16le_no_bom", utf16le_no_bom),
            ("utf32le_no_bom", utf32le_no_bom),
            ("legacy", legacy),
            ("double_bom", double_bom),
            ("spaced_bom", spaced_bom),
            ("keyword", keyword),
        ] {
            fs::write(&sidecar, &bytes).unwrap();
            let expected = parse_probe_rotation_text(&eng::mcr::decode_csharp_bytes(&bytes));
            assert_eq!(load_probe_rotation(&store_path), expected, "{name}");
        }

        let _ = fs::remove_dir_all(&dir);
    }

    /// An expired skip entry is probed again (the share may be
    /// back), a proven-missing file keys as present-but-not-a-file
    /// (distinct from unknown), identical spellings probe once,
    /// empty spellings are never keyed, and a zero budget probes
    /// nothing at all.
    #[test]
    fn sched_probe_skip_expires_and_zero_budget_never_probes() {
        let mut rotation: Vec<String> = Vec::new();
        let timed_out: Mutex<Option<HashMap<String, Instant>>> =
            Mutex::new(Some(HashMap::from([(
                "back".to_string(),
                Instant::now() - StdDuration::from_secs(1),
            )])));
        let spellings = ["back", "missing", "missing", ""];
        let probed: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let probed_in_worker = Arc::clone(&probed);
        let keys = sched_file_keys_bounded(
            &spellings,
            StdDuration::from_secs(5),
            StdDuration::from_secs(30),
            &timed_out,
            &mut rotation,
            move |p| {
                probed_in_worker.lock().unwrap().push(p.to_string());
                SchedFileKey {
                    is_file: p == "back",
                    hard: None,
                    resolved: PathBuf::from(format!("/resolved/{p}")),
                }
            },
        );
        assert_eq!(
            *probed.lock().unwrap(),
            ["back".to_string(), "missing".to_string()]
        );
        assert_eq!(keys.len(), 2, "empty spelling is never keyed");
        assert_eq!(sched_presence(&keys, "back"), Some(true));
        assert_eq!(sched_presence(&keys, "missing"), Some(false));

        rotation = vec!["back".to_string()];
        let keys = sched_file_keys_bounded(
            &spellings,
            StdDuration::ZERO,
            StdDuration::ZERO,
            &timed_out,
            &mut rotation,
            |_| panic!("zero budget must not probe"),
        );
        assert!(keys.values().all(|k| k.is_none()));
        assert_eq!(
            rotation,
            ["back".to_string()],
            "a batch that probes nothing leaves the rotation untouched"
        );
        assert!(!same_sched_file_with_keys(&keys, "back", "missing"));
        assert!(same_sched_file_with_keys(&keys, "back", "back"));
        assert!(!same_sched_file_with_keys(&keys, "", ""));
    }

    /// Hard-link identity matches across different resolved
    /// paths; different identities at different paths do not;
    /// an unknown side never matches a different spelling.
    #[test]
    fn same_sched_file_with_keys_hard_identity_and_unknown() {
        let key = |hard: Option<(u64, u64)>, resolved: &str| {
            Some(SchedFileKey {
                is_file: true,
                hard,
                resolved: PathBuf::from(resolved),
            })
        };
        let keys: HashMap<String, Option<SchedFileKey>> = HashMap::from([
            ("a".to_string(), key(Some((7, 42)), "/x/a.mcr")),
            ("link".to_string(), key(Some((7, 42)), "/y/link.mcr")),
            ("other".to_string(), key(Some((7, 43)), "/x/other.mcr")),
            ("dead".to_string(), None),
        ]);
        assert!(same_sched_file_with_keys(&keys, "a", "link"));
        assert!(!same_sched_file_with_keys(&keys, "a", "other"));
        assert!(!same_sched_file_with_keys(&keys, "a", "dead"));
        assert!(!same_sched_file_with_keys(&keys, "dead", "other"));
        assert_eq!(sched_presence(&keys, "dead"), None);
        assert_eq!(sched_presence(&keys, "unprobed"), None);
    }

    /// End to end with a spelling inside its skip window (the
    /// state a dead-share timeout leaves behind): the alias is
    /// conservatively NOT the same file, so the collision
    /// confirm still fires for a same-basename entry, `register`
    /// keeps both entries instead of merging/displacing, `apply`
    /// writes no registration for the unverifiable file, and
    /// `apply_all` never removes the "superseded" registration
    /// on a guess. The possible temporary double entry is the
    /// accepted cost; merging or deleting on a guess is not.
    #[cfg(unix)]
    #[test]
    fn unverifiable_spelling_never_merges_or_removes() {
        let dir = tmpdir("sched_unknown");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("a")).unwrap();
        fs::create_dir_all(dir.join("b")).unwrap();
        let real = dir.join("a").join("x.mcr");
        fs::write(&real, "DELAY : 1\n").unwrap();
        // Same-basename symlink (collision shape) and a
        // differently-named symlink (register/superseded shape),
        // both really the same file as `real`.
        let same_base_alias = dir.join("b").join("x.mcr");
        std::os::unix::fs::symlink(&real, &same_base_alias).unwrap();
        let alias = dir.join("alias.mcr");
        std::os::unix::fs::symlink(&real, &alias).unwrap();
        let real_s = real.to_string_lossy().into_owned();
        let same_base_s = same_base_alias.to_string_lossy().into_owned();
        let alias_s = alias.to_string_lossy().into_owned();

        // Seed both alias spellings as recently timed out; the
        // guard removes them even if an assertion fails, so no
        // other test inherits the skip.
        struct SeedGuard(Vec<String>);
        impl Drop for SeedGuard {
            fn drop(&mut self) {
                let mut registry = SCHED_PROBE_TIMED_OUT
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                if let Some(registry) = registry.as_mut() {
                    for spelling in &self.0 {
                        registry.remove(spelling);
                    }
                }
            }
        }
        let _seed = SeedGuard(vec![same_base_s.clone(), alias_s.clone()]);
        {
            let mut registry = SCHED_PROBE_TIMED_OUT
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let registry = registry.get_or_insert_with(HashMap::new);
            for spelling in [&same_base_s, &alias_s] {
                registry.insert(
                    spelling.clone(),
                    Instant::now() + StdDuration::from_secs(60),
                );
            }
        }

        // Collision: unknown identity + same slot => warn, where
        // a probed alias would silently edit its own entry.
        let entries = vec![file_entry(&real_s, Frequency::Daily)];
        assert_eq!(
            colliding_schedule_entry(&entries, &same_base_s)
                .unwrap()
                .file,
            real_s
        );
        assert!(!same_scheduled_file(&real_s, &alias_s));
        assert!(same_scheduled_file(&alias_s, &alias_s), "exact spelling");

        // Register: presence unverifiable => no OS registration
        // written; identity unknown => the stored entry is kept
        // alongside instead of replaced/displaced.
        let mut store = ScheduledMacros::at_path(dir.join("scheduled.json"));
        store.all.push(file_entry(&real_s, Frequency::Daily));
        let env = test_env(Rec::default(), dir.join("LaunchAgents"));
        let outcome = store.register(&file_entry(&alias_s, Frequency::Weekly), &env);
        assert_eq!(outcome.apply, ApplyOutcome::SkippedMissingFile);
        assert_eq!(outcome.save_error, None);
        assert_eq!(store.all.len(), 2, "no merge on a guess: {:?}", store.all);

        // apply_all: the unverifiable earlier entry must not be
        // treated as superseded by the later same-file entry —
        // its registration is never removed on a guess.
        let mut store2 = ScheduledMacros::at_path(dir.join("scheduled2.json"));
        let alias_entry = file_entry(&alias_s, Frequency::Daily);
        store2.all.push(alias_entry.clone());
        store2.all.push(file_entry(&real_s, Frequency::Weekly));
        let rec = Rec::default();
        let env2 = test_env(rec.clone(), dir.join("LaunchAgents2"));
        store2.apply_all(&env2);
        #[cfg(target_os = "linux")]
        assert!(
            !rec.calls()
                .iter()
                .any(|(_, args)| *args == cron_remove_script(&alias_entry)),
            "superseded removal must not fire on unknown identity: {:?}",
            rec.calls()
        );
        assert_eq!(
            store2.all.len(),
            2,
            "unknown identity prunes nothing: {:?}",
            store2.all
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// Registering the same file through a differently-named
    /// symlink replaces the stored entry instead of adding a
    /// second one, and removes the old basename's OS registration
    /// so the macro does not run twice.
    #[cfg(unix)]
    #[test]
    fn register_same_file_via_symlink_replaces_and_removes_old_task() {
        let dir = tmpdir("reg_symlink");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let real = dir.join("real.mcr");
        fs::write(&real, "DELAY : 1\n").unwrap();
        let alias = dir.join("alias.mcr");
        std::os::unix::fs::symlink(&real, &alias).unwrap();
        let old = file_entry(&real.to_string_lossy(), Frequency::Daily);

        let mut store = ScheduledMacros::at_path(dir.join("scheduled.json"));
        store.all.push(old.clone());
        let rec = Rec::default();
        let env = test_env(rec.clone(), dir.join("LaunchAgents"));
        let fresh = file_entry(&alias.to_string_lossy(), Frequency::Weekly);
        let outcome = store.register(&fresh, &env);

        assert_eq!(outcome.apply, ApplyOutcome::Applied);
        assert_eq!(store.all.len(), 1, "no duplicate entry: {:?}", store.all);
        assert_eq!(store.all[0].file, alias.to_string_lossy());
        assert_eq!(store.all[0].frequency, Frequency::Weekly);
        #[cfg(target_os = "linux")]
        assert!(
            rec.calls()
                .iter()
                .any(|(_, args)| *args == cron_remove_script(&old)),
            "old basename's cron block removed: {:?}",
            rec.calls()
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// The healed-twin predicate covers every spelling the old
    /// healing could store (CR dropped, LF to a space, padding
    /// and one wrapping quote pair stripped, or the single-line
    /// spelling kept when that literal name existed), and only
    /// with proof on both sides: verbatim present, healed
    /// spelling not a regular file.
    #[test]
    fn healed_schedule_twin_spellings_and_proof() {
        fn keys(pairs: &[(&str, Option<bool>)]) -> HashMap<String, Option<SchedFileKey>> {
            pairs
                .iter()
                .map(|(spelling, present)| {
                    (
                        spelling.to_string(),
                        present.map(|is_file| SchedFileKey {
                            is_file,
                            hard: None,
                            resolved: PathBuf::from(spelling),
                        }),
                    )
                })
                .collect()
        }
        for (verbatim, stored) in [
            ("/tmp/a\nb.mcr", "/tmp/a b.mcr"),
            ("/tmp/a\rb.mcr", "/tmp/ab.mcr"),
            ("/tmp/a\r\nb.mcr", "/tmp/a b.mcr"),
            ("/tmp/ padded .mcr ", "/tmp/ padded .mcr"),
            ("\"/tmp/quoted.mcr\"", "/tmp/quoted.mcr"),
            // Single-line spelling kept as-is (that literal name
            // existed when the entry was stored).
            ("\"/tmp/a\nb.mcr\"", "\"/tmp/a b.mcr\""),
            ("\"/tmp/a\nb.mcr\"", "/tmp/a b.mcr"),
        ] {
            let proven = keys(&[(verbatim, Some(true)), (stored, Some(false))]);
            assert!(
                healed_schedule_twin(&proven, stored, verbatim),
                "{stored:?} is the healed twin of {verbatim:?}"
            );
            // A real namesake at the healed spelling, a missing
            // verbatim macro, or either side unverifiable: keep.
            for pairs in [
                vec![(verbatim, Some(true)), (stored, Some(true))],
                vec![(verbatim, Some(false)), (stored, Some(false))],
                vec![(verbatim, None), (stored, Some(false))],
                vec![(verbatim, Some(true)), (stored, None)],
            ] {
                assert!(
                    !healed_schedule_twin(&keys(&pairs), stored, verbatim),
                    "{stored:?} vs {verbatim:?} with {pairs:?} must not heal"
                );
            }
        }
        // Unrelated and exact spellings never heal.
        let proven = keys(&[
            ("/tmp/a\nb.mcr", Some(true)),
            ("/tmp/other.mcr", Some(false)),
        ]);
        assert!(!healed_schedule_twin(
            &proven,
            "/tmp/other.mcr",
            "/tmp/a\nb.mcr"
        ));
        assert!(!healed_schedule_twin(
            &proven,
            "/tmp/a\nb.mcr",
            "/tmp/a\nb.mcr"
        ));
    }

    /// An entry stored under the healed spelling of the macro
    /// being registered (padding stripped by an older build) is
    /// the same schedule, not a second one: when the healed
    /// spelling names no regular file and the verbatim macro is
    /// present, registering the verbatim path replaces the
    /// healed entry and removes its OS registration instead of
    /// leaving both firing.
    #[cfg(unix)]
    #[test]
    fn register_replaces_healed_twin_when_namesake_missing() {
        let dir = tmpdir("reg_healed_twin");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let verbatim = dir.join(" padded .mcr ");
        fs::write(&verbatim, "DELAY : 1\n").unwrap();
        let healed = dir.join(" padded .mcr");
        let old = file_entry(&healed.to_string_lossy(), Frequency::Daily);

        let mut store = ScheduledMacros::at_path(dir.join("scheduled.json"));
        store.all.push(old.clone());
        let rec = Rec::default();
        let env = test_env(rec.clone(), dir.join("LaunchAgents"));
        let fresh = file_entry(&verbatim.to_string_lossy(), Frequency::Weekly);
        let outcome = store.register(&fresh, &env);

        assert_eq!(outcome.apply, ApplyOutcome::Applied);
        assert_eq!(store.all.len(), 1, "no duplicate entry: {:?}", store.all);
        assert_eq!(store.all[0].file, verbatim.to_string_lossy());
        assert_eq!(store.all[0].frequency, Frequency::Weekly);
        #[cfg(target_os = "linux")]
        assert!(
            rec.calls()
                .iter()
                .any(|(_, args)| *args == cron_remove_script(&old)),
            "healed entry's cron block removed: {:?}",
            rec.calls()
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// The healed spelling can also be a real, different macro:
    /// when it names an existing regular file, its entry is
    /// ambiguous (a genuine namesake schedule, or an old healed
    /// entry pointing at it) and registering the verbatim macro
    /// must keep it rather than silently unscheduling the
    /// namesake.
    #[cfg(unix)]
    #[test]
    fn register_keeps_healed_entry_when_namesake_exists() {
        let dir = tmpdir("reg_healed_namesake");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let verbatim = dir.join(" padded .mcr ");
        fs::write(&verbatim, "DELAY : 1\n").unwrap();
        let healed = dir.join(" padded .mcr");
        fs::write(&healed, "DELAY : 2\n").unwrap();

        let mut store = ScheduledMacros::at_path(dir.join("scheduled.json"));
        store
            .all
            .push(file_entry(&healed.to_string_lossy(), Frequency::Daily));
        let env = test_env(Rec::default(), dir.join("LaunchAgents"));
        let fresh = file_entry(&verbatim.to_string_lossy(), Frequency::Weekly);
        let outcome = store.register(&fresh, &env);

        assert_eq!(outcome.apply, ApplyOutcome::Applied);
        assert_eq!(store.all.len(), 2, "namesake kept: {:?}", store.all);
        assert!(
            store.all.iter().any(|e| e.file == healed.to_string_lossy()),
            "namesake entry kept: {:?}",
            store.all
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// Removing the verbatim macro's schedule also removes its
    /// healed twin (here the LF-to-space spelling an older build
    /// stored) when that spelling names no regular file, so the
    /// twin cannot keep firing after removal.
    #[cfg(unix)]
    #[test]
    fn remove_also_removes_healed_twin_when_namesake_missing() {
        let dir = tmpdir("remove_healed_twin");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let verbatim = dir.join("a\nb.mcr");
        fs::write(&verbatim, "DELAY : 1\n").unwrap();
        let healed = dir.join("a b.mcr");

        let mut store = ScheduledMacros::at_path(dir.join("scheduled.json"));
        store
            .all
            .push(file_entry(&healed.to_string_lossy(), Frequency::Daily));
        let fresh = file_entry(&verbatim.to_string_lossy(), Frequency::Weekly);
        store.all.push(fresh.clone());
        let env = test_env(Rec::default(), dir.join("LaunchAgents"));
        store.remove(&fresh, &env).unwrap();

        assert!(
            store.all.is_empty(),
            "both entries removed: {:?}",
            store.all
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// A store already carrying BOTH the verbatim entry and its
    /// healed twin (registered by an older build, then the
    /// verbatim path scheduled by a newer one without the twin
    /// replacement, or hand-edited): startup must collapse to
    /// the verbatim entry alone — whichever order the store
    /// lists them in — removing the twin's OS registration and
    /// pruning its entry, exactly as `register`/`remove` replace
    /// the twin. Leaving both kept a second registration (and a
    /// duplicate entry that resurrects if a namesake file later
    /// appears at the healed spelling) until the next
    /// register/remove happened to clean it up.
    #[cfg(target_os = "linux")]
    #[test]
    fn apply_all_collapses_healed_twin_behind_verbatim() {
        for twin_first in [true, false] {
            let dir = tmpdir(if twin_first {
                "apply_all_twin_first"
            } else {
                "apply_all_twin_last"
            });
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            let verbatim = dir.join(" padded .mcr ");
            fs::write(&verbatim, "DELAY : 1\n").unwrap();
            let healed = dir.join(" padded .mcr");
            let mut twin = file_entry(&healed.to_string_lossy(), Frequency::Daily);
            twin.time = "08:00".into();
            let mut fresh = file_entry(&verbatim.to_string_lossy(), Frequency::Daily);
            fresh.time = "09:30".into();

            let rec = Rec::default();
            let env = test_env(rec.clone(), dir.join("LaunchAgents"));
            let mut store = ScheduledMacros::at_path(dir.join("scheduled.json"));
            if twin_first {
                store.all.push(twin.clone());
                store.all.push(fresh.clone());
            } else {
                store.all.push(fresh.clone());
                store.all.push(twin.clone());
            }

            store.apply_all(&env);
            let calls = rec.calls();
            assert_eq!(calls.len(), 2, "twin_first={twin_first}: {calls:?}");
            assert!(
                calls[0].1.contains("30 9 * * *"),
                "only the verbatim entry installs: {calls:?}"
            );
            assert_eq!(
                calls[1].1,
                cron_remove_script(&twin),
                "the twin's registration is removed: {calls:?}"
            );
            assert_eq!(store.all.len(), 1, "twin pruned: {:?}", store.all);
            assert_eq!(store.all[0].file, fresh.file);
            // Second startup: winner current, no duplicate left.
            store.apply_all(&env);
            assert_eq!(rec.calls().len(), 2, "{:?}", rec.calls());
            let _ = fs::remove_dir_all(&dir);
        }
    }

    /// Same collapse when the healing was in a directory
    /// component, so twin and verbatim share one OS slot: the
    /// verbatim entry wins in either store order. On Linux the
    /// verbatim path's newline cannot be represented in a
    /// crontab line, so its apply fails loudly and stays
    /// unsettled; the twin is still pruned and the shared
    /// slot's registration removed (it points at the missing
    /// healed spelling), leaving only the verbatim entry to
    /// retry — never the twin applying or keeping the slot.
    #[cfg(target_os = "linux")]
    #[test]
    fn apply_all_same_slot_healed_twin_yields_to_verbatim() {
        for twin_first in [true, false] {
            let dir = tmpdir(if twin_first {
                "apply_all_slot_twin_first"
            } else {
                "apply_all_slot_twin_last"
            });
            let _ = fs::remove_dir_all(&dir);
            let verbatim_dir = dir.join("a\nb");
            fs::create_dir_all(&verbatim_dir).unwrap();
            let verbatim = verbatim_dir.join("x.mcr");
            fs::write(&verbatim, "DELAY : 1\n").unwrap();
            let healed = dir.join("a b").join("x.mcr");
            let mut twin = file_entry(&healed.to_string_lossy(), Frequency::Daily);
            twin.time = "08:00".into();
            let mut fresh = file_entry(&verbatim.to_string_lossy(), Frequency::Daily);
            fresh.time = "09:30".into();
            assert_eq!(task_name(&twin), task_name(&fresh), "one shared slot");

            let rec = Rec::default();
            let env = test_env(rec.clone(), dir.join("LaunchAgents"));
            let mut store = ScheduledMacros::at_path(dir.join("scheduled.json"));
            if twin_first {
                store.all.push(twin.clone());
                store.all.push(fresh.clone());
            } else {
                store.all.push(fresh.clone());
                store.all.push(twin.clone());
            }

            store.apply_all(&env);
            let calls = rec.calls();
            assert_eq!(calls.len(), 1, "twin_first={twin_first}: {calls:?}");
            assert_eq!(
                calls[0].1,
                cron_remove_script(&twin),
                "only the twin's slot registration is removed: {calls:?}"
            );
            assert_eq!(store.all.len(), 1, "twin pruned: {:?}", store.all);
            assert_eq!(store.all[0].file, fresh.file);
            let _ = fs::remove_dir_all(&dir);
        }
    }

    /// The collapse proof is the same as register/remove: a
    /// real namesake file at the healed spelling keeps both
    /// entries (each is its own macro's schedule), and a
    /// missing verbatim macro proves nothing, so neither entry
    /// is removed or pruned on a guess.
    #[cfg(target_os = "linux")]
    #[test]
    fn apply_all_keeps_healed_twin_namesake_and_missing_verbatim() {
        // Namesake exists: both apply, nothing removed/pruned.
        let dir = tmpdir("apply_all_twin_namesake");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let verbatim = dir.join(" padded .mcr ");
        fs::write(&verbatim, "DELAY : 1\n").unwrap();
        let healed = dir.join(" padded .mcr");
        fs::write(&healed, "DELAY : 2\n").unwrap();
        let twin = file_entry(&healed.to_string_lossy(), Frequency::Daily);
        let fresh = file_entry(&verbatim.to_string_lossy(), Frequency::Weekly);
        let rec = Rec::default();
        let env = test_env(rec.clone(), dir.join("LaunchAgents"));
        let mut store = ScheduledMacros::at_path(dir.join("scheduled.json"));
        store.all.push(fresh.clone());
        store.all.push(twin.clone());
        store.apply_all(&env);
        assert_eq!(store.all.len(), 2, "namesake kept: {:?}", store.all);
        assert!(
            rec.calls()
                .iter()
                .all(|(_, args)| *args != cron_remove_script(&twin)),
            "no removal for a real namesake: {:?}",
            rec.calls()
        );
        let _ = fs::remove_dir_all(&dir);

        // Verbatim missing: no proof, both entries stay.
        let dir = tmpdir("apply_all_twin_missing");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let verbatim = dir.join(" padded .mcr ");
        let healed = dir.join(" padded .mcr");
        let twin = file_entry(&healed.to_string_lossy(), Frequency::Daily);
        let fresh = file_entry(&verbatim.to_string_lossy(), Frequency::Weekly);
        let rec = Rec::default();
        let env = test_env(rec.clone(), dir.join("LaunchAgents"));
        let mut store = ScheduledMacros::at_path(dir.join("scheduled.json"));
        store.all.push(fresh);
        store.all.push(twin.clone());
        store.apply_all(&env);
        assert_eq!(store.all.len(), 2, "unproven pair kept: {:?}", store.all);
        assert!(
            rec.calls()
                .iter()
                .all(|(_, args)| *args != cron_remove_script(&twin)),
            "nothing removed on a guess: {:?}",
            rec.calls()
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// A twin removal the backend cannot confirm keeps the
    /// twin entry (unapplied) so the next startup retries,
    /// exactly like a superseded same-file spelling; once the
    /// removal lands the entry is pruned.
    #[cfg(target_os = "linux")]
    #[test]
    fn apply_all_retries_failed_healed_twin_removal() {
        let dir = tmpdir("apply_all_twin_retry");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let verbatim = dir.join(" padded .mcr ");
        fs::write(&verbatim, "DELAY : 1\n").unwrap();
        let healed = dir.join(" padded .mcr");
        let twin = file_entry(&healed.to_string_lossy(), Frequency::Daily);
        let fresh = file_entry(&verbatim.to_string_lossy(), Frequency::Weekly);

        let failing = FailScriptRec {
            rec: Rec::default(),
            fail_script: cron_remove_script(&twin),
        };
        let failing_env = test_env(failing.clone(), dir.join("LaunchAgents"));
        let mut store = ScheduledMacros::at_path(dir.join("scheduled.json"));
        store.all.push(fresh.clone());
        store.all.push(twin.clone());
        store.apply_all(&failing_env);
        assert_eq!(
            store.all.len(),
            2,
            "unconfirmed removal keeps the twin for retry: {:?}",
            store.all
        );
        store.apply_all(&failing_env);
        let removals = failing
            .rec
            .calls()
            .iter()
            .filter(|(_, args)| *args == cron_remove_script(&twin))
            .count();
        assert_eq!(removals, 2, "removal retried: {:?}", failing.rec.calls());

        let rec = Rec::default();
        let env = test_env(rec.clone(), dir.join("LaunchAgents"));
        store.apply_all(&env);
        assert_eq!(store.all.len(), 1, "twin pruned once removed");
        assert_eq!(store.all[0].file, fresh.file);
        let _ = fs::remove_dir_all(&dir);
    }

    /// With BOTH an exact entry and its proven healed twin in
    /// the store, prefill is the exact entry's schedule
    /// whichever order they sit in: the twin is the same
    /// schedule's older spelling, never a later duplicate that
    /// outranks the verbatim entry `apply_all` keeps.
    #[test]
    fn matching_scheduled_entry_exact_beats_healed_twin() {
        fn keys() -> HashMap<String, Option<SchedFileKey>> {
            [("/tmp/a\nb.mcr", true), ("/tmp/a b.mcr", false)]
                .iter()
                .map(|(spelling, is_file)| {
                    (
                        spelling.to_string(),
                        Some(SchedFileKey {
                            is_file: *is_file,
                            hard: None,
                            resolved: PathBuf::from(spelling),
                        }),
                    )
                })
                .collect()
        }
        let twin = file_entry("/tmp/a b.mcr", Frequency::Daily);
        let exact = file_entry("/tmp/a\nb.mcr", Frequency::Weekly);
        for entries in [vec![twin.clone(), exact.clone()], vec![exact, twin]] {
            let hit = matching_scheduled_entry_with(&entries, "/tmp/a\nb.mcr", |_| keys())
                .expect("exact entry prefills");
            assert_eq!(
                hit.frequency,
                Frequency::Weekly,
                "exact entry wins over its twin: {entries:?}"
            );
            assert_eq!(hit.file, "/tmp/a\nb.mcr");
        }
    }

    /// Case-variant basenames (`X.mcr` vs `x.mcr`): where the OS
    /// schedule slot folds case (Windows Task Scheduler / NTFS,
    /// macOS default APFS plist name) the two spellings are one
    /// slot, so the collision confirm must fire (same folder or
    /// another) and `register` must replace, not keep a phantom
    /// pair flip-flopping at every `apply_all`. Where the slot is
    /// case-sensitive (Linux cron marker + filesystem) they are
    /// two distinct schedules: no warning, no merge. The fold
    /// itself is pinned for both arms via the explicit-flag helper
    /// so the Windows/macOS arm is covered on any host.
    #[test]
    fn case_variant_basename_shares_slot_only_where_os_folds_case() {
        // Fold arm (Windows/macOS semantics).
        assert!(task_names_same_slot_fold(
            "X.mcr - Macro",
            "x.mcr - Macro",
            true
        ));
        assert!(task_names_same_slot_fold(
            "X.MCR - Macro",
            "x.mcr - Macro",
            true
        ));
        assert!(!task_names_same_slot_fold(
            "x.mcr - Macro",
            "y.mcr - Macro",
            true
        ));
        // Exact arm (Linux semantics).
        assert!(task_names_same_slot_fold(
            "x.mcr - Macro",
            "x.mcr - Macro",
            false
        ));
        assert!(!task_names_same_slot_fold(
            "X.mcr - Macro",
            "x.mcr - Macro",
            false
        ));

        let entries = vec![file_entry("/a/X.mcr", Frequency::Daily)];
        #[cfg(windows)]
        {
            // Other folder collides; same folder with a case-variant
            // spelling is the same file (`paths_same` folds case on
            // Windows, and the prefill finds the entry), so it edits
            // its own entry silently, as does the exact path.
            assert_eq!(
                colliding_schedule_entry(&entries, "/b/x.mcr").unwrap().file,
                "/a/X.mcr"
            );
            assert!(colliding_schedule_entry(&entries, "/a/x.mcr").is_none());
            assert!(colliding_schedule_entry(&entries, "/a/X.mcr").is_none());
        }
        #[cfg(target_os = "macos")]
        {
            // Other folder, and same folder with a case-variant
            // spelling of a file that does not exist here: identity
            // cannot be proven (a case-sensitive volume could hold
            // both), the prefill misses it too, so the confirm is
            // the only warning. An existing file matches by inode.
            assert_eq!(
                colliding_schedule_entry(&entries, "/b/x.mcr").unwrap().file,
                "/a/X.mcr"
            );
            assert_eq!(
                colliding_schedule_entry(&entries, "/a/x.mcr").unwrap().file,
                "/a/X.mcr"
            );
            assert!(colliding_schedule_entry(&entries, "/a/X.mcr").is_none());
        }
        #[cfg(not(any(windows, target_os = "macos")))]
        {
            assert!(colliding_schedule_entry(&entries, "/b/x.mcr").is_none());
            assert!(colliding_schedule_entry(&entries, "/a/x.mcr").is_none());
        }
    }

    /// `register` upsert + applied-marker keys follow the same
    /// slot identity as the collision confirm: on case-folding
    /// platforms scheduling `x.mcr` after `X.mcr` (confirmed by
    /// the dialog) leaves ONE store entry and ONE marker under
    /// the new spelling; on Linux both schedules coexist.
    #[test]
    fn case_variant_register_and_marker_follow_slot_identity() {
        let dir = tmpdir("case_variant_slot");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let fa = dir.join("X.mcr");
        let fb = dir.join("x.mcr");
        fs::write(&fa, "DELAY : 1\n").unwrap();
        // On a case-insensitive filesystem this is the same file;
        // writing it again is harmless either way.
        fs::write(&fb, "DELAY : 1\n").unwrap();
        let pa = fa.to_string_lossy().into_owned();
        let pb = fb.to_string_lossy().into_owned();

        let env = test_env(Rec::default(), dir.join("LaunchAgents"));
        let mut store = ScheduledMacros::at_path(dir.join("scheduled.json"));
        store.register(&file_entry(&pa, Frequency::Daily), &env);
        store.register(&file_entry(&pb, Frequency::Weekly), &env);

        #[cfg(any(windows, target_os = "macos"))]
        {
            assert_eq!(store.all.len(), 1, "case-variant must not leave a phantom");
            assert_eq!(store.all[0].file, pb);
            assert_eq!(store.all[0].frequency, Frequency::Weekly);
        }
        #[cfg(not(any(windows, target_os = "macos")))]
        {
            assert_eq!(
                store.all.len(),
                2,
                "Linux X.mcr/x.mcr are distinct schedules"
            );
        }

        // Marker keys: recording under one spelling replaces /
        // removes a case-variant key only where the slot folds.
        store.record_applied_marker("X.mcr - Macro", "spec-x");
        store.record_applied_marker("x.mcr - Macro", "spec-y");
        let markers = store.load_applied_markers();
        #[cfg(any(windows, target_os = "macos"))]
        {
            assert_eq!(markers.len(), 1, "{markers:?}");
            assert_eq!(markers["x.mcr - Macro"], "spec-y");
            assert_eq!(
                store.applied_marker("X.mcr - Macro").as_deref(),
                Some("spec-y")
            );
            store.remove_applied_marker("X.mcr - Macro");
            assert!(store.load_applied_markers().is_empty());
        }
        #[cfg(not(any(windows, target_os = "macos")))]
        {
            assert_eq!(markers.len(), 2, "{markers:?}");
            store.remove_applied_marker("X.mcr - Macro");
            let markers = store.load_applied_markers();
            assert_eq!(markers.len(), 1, "{markers:?}");
            assert_eq!(markers["x.mcr - Macro"], "spec-y");
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn applied_marker_removal_preserves_shadowed_duplicate_key() {
        // Removing the last marker deletes the sidecar; a shadowed
        // duplicate key in it (invisible in the parsed map) must be
        // `.bak`-preserved first, while a clean sidecar leaves no
        // backup behind.
        let dir = tmpdir("marker_dup_bak");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let store = ScheduledMacros::at_path(dir.join("scheduled.json"));
        let sidecar = store.applied_markers_path();
        let bak = dir.join("scheduled.applied.json.bak");

        fs::write(&sidecar, r#"{"X.mcr - Macro":"old","X.mcr - Macro":"new"}"#).unwrap();
        store.remove_applied_marker("X.mcr - Macro");
        assert!(!sidecar.exists());
        assert_eq!(
            fs::read_to_string(&bak).unwrap(),
            r#"{"X.mcr - Macro":"old","X.mcr - Macro":"new"}"#
        );

        let _ = fs::remove_file(&bak);
        fs::write(&sidecar, r#"{"X.mcr - Macro":"spec"}"#).unwrap();
        store.remove_applied_marker("X.mcr - Macro");
        assert!(!sidecar.exists());
        assert!(!bak.exists());
        let _ = fs::remove_dir_all(&dir);
    }

    /// F5 (macOS side — FIXED by b2q): both colliding files share the
    /// SAME plist path `<basename> - Macro.plist`; the second `register`
    /// overwrites the first's plist AND now replaces the store entry
    /// (task-name upsert), so `scheduled.json` no longer keeps a phantom.
    #[cfg(target_os = "macos")]
    #[test]
    fn basename_collision_macos_single_plist_last_wins() {
        let dir = tmpdir("basename_collision_mac");
        let da = dir.join("dirA");
        let db = dir.join("dirB");
        fs::create_dir_all(&da).unwrap();
        fs::create_dir_all(&db).unwrap();
        let fa = da.join("x.mcr");
        let fb = db.join("x.mcr");
        fs::write(&fa, "DELAY : 1\n").unwrap();
        fs::write(&fb, "DELAY : 1\n").unwrap();
        let pa = fa.to_string_lossy().into_owned();
        let pb = fb.to_string_lossy().into_owned();

        let launchd = dir.join("LaunchAgents");
        let rec = Rec::default();
        let env = test_env(rec.clone(), launchd.clone());
        let mut store = ScheduledMacros::at_path(dir.join("scheduled.json"));

        store.register(&file_entry(&pa, Frequency::Daily), &env);
        store.register(&file_entry(&pb, Frequency::Weekly), &env);

        // Exactly ONE plist on disk — B's registration clobbered A's.
        let plists: Vec<PathBuf> = fs::read_dir(&launchd)
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| p.extension().is_some_and(|x| x == "plist"))
            .collect();
        assert_eq!(plists.len(), 1, "expected single shared plist: {plists:?}");
        assert_eq!(plists[0].file_name().unwrap(), "x.mcr - Macro.plist");
        let plist = fs::read_to_string(&plists[0]).unwrap();
        assert!(
            plist.contains(&pb),
            "last-registered entry must win: {plist}"
        );
        assert!(!plist.contains(&pa), "{plist}");
        // Each register still ran its own unload;load.
        assert_eq!(rec.calls().len(), 2);
        // The store keeps only the last-registered entry (task-name
        // upsert, b2q) — no phantom.
        assert_eq!(store.all.len(), 1);
        assert_eq!(store.all[0].file, pb);
        let _ = fs::remove_dir_all(&dir);
    }

    /// F5 (Windows side — FIXED by b2q): colliding entries emit two
    /// `schtasks /create` calls with the SAME `/tn` task name — the
    /// second `/f`-overwrite wins OS-side — but the store now keeps a
    /// SINGLE entry (task-name upsert), so `apply_all` no longer
    /// re-registers a phantom pair every launch.
    #[cfg(windows)]
    #[test]
    fn basename_collision_windows_same_tn() {
        let dir = tmpdir("basename_collision_win");
        fs::create_dir_all(&dir).unwrap();
        let da = dir.join("dirA");
        let db = dir.join("dirB");
        fs::create_dir_all(&da).unwrap();
        fs::create_dir_all(&db).unwrap();
        let fa = da.join("x.mcr");
        let fb = db.join("x.mcr");
        fs::write(&fa, "DELAY : 1\n").unwrap();
        fs::write(&fb, "DELAY : 1\n").unwrap();

        let rec = Rec::default();
        let env = test_env(rec.clone(), dir.join("LaunchAgents"));
        let mut store = ScheduledMacros::at_path(dir.join("scheduled.json"));
        store.register(
            &file_entry(&fa.to_string_lossy().into_owned(), Frequency::Daily),
            &env,
        );
        store.register(
            &file_entry(&fb.to_string_lossy().into_owned(), Frequency::Weekly),
            &env,
        );

        let calls = rec.calls();
        assert_eq!(calls.len(), 2);
        for (_, args) in &calls {
            assert!(args.contains("/tn"), "{args}");
            assert!(args.contains("\"x.mcr - Macro\""), "{args}");
            assert!(args.contains("/f"), "{args}");
        }
        assert_eq!(store.all.len(), 1, "phantom entries must not persist (F5)");
        assert_eq!(store.all[0].file, fb.to_string_lossy().into_owned());
        let _ = fs::remove_dir_all(&dir);
    }

    /// F9 (bug NOT fixed, pinned — non-Linux/macOS/Windows unix only):
    /// on those platforms `apply` returns `UnsupportedPlatform` but
    /// `register` still upserts + saves — `scheduled.json` accumulates
    /// entries that were never applied to any OS scheduler, and the UI
    /// shows no message (only `Failed` gets a dialog;
    /// `UnsupportedPlatform` is `eprintln!`-only). Linux used to share
    /// this bug; the cron backend fixed it there (see
    /// `register_linux_applies_and_persists`).
    /// The specified behaviour is Windows-only; cross-platform design behaviour unverifiable.
    #[cfg(not(any(target_os = "macos", windows, target_os = "linux")))]
    #[test]
    fn register_unsupported_platform_still_persists_entry() {
        let dir = tmpdir("unsupported_persist");
        fs::create_dir_all(&dir).unwrap();
        let mcr = dir.join("test.mcr");
        fs::write(&mcr, "DELAY : 1\n").unwrap();
        let pm = mcr.to_string_lossy().into_owned();

        let rec = Rec::default();
        let env = test_env(rec.clone(), dir.join("LaunchAgents"));
        let store_path = dir.join("scheduled.json");
        let mut store = ScheduledMacros::at_path(store_path.clone());

        let outcome = store.register(&file_entry(&pm, Frequency::Daily), &env);
        assert_eq!(outcome.apply, ApplyOutcome::UnsupportedPlatform);
        assert_eq!(outcome.save_error, None);
        assert!(
            rec.calls().is_empty(),
            "no OS command on unsupported platform"
        );
        // ...yet the entry IS persisted — a never-applied phantom.
        assert_eq!(store.all.len(), 1);
        assert!(store_path.exists());
        let disk = fs::read_to_string(&store_path).unwrap();
        assert!(disk.contains("test.mcr"), "{disk}");
        let _ = fs::remove_dir_all(&dir);
    }

    /// Register save-failure must surface in the outcome, not just
    /// `eprintln!`: the OS task is already created (or, here, the entry
    /// was accepted for later heal) while `scheduled.json` could not be
    /// written, so reporting plain success leaves an orphan task the
    /// app can no longer list/heal/remove. Injection: the store's
    /// parent path is a regular file, so `save`'s `create_dir_all`
    /// fails even as root (chmod would not reproduce).
    #[test]
    fn register_save_failure_surfaces_in_outcome() {
        let dir = tmpdir("register_save_fail");
        fs::create_dir_all(&dir).unwrap();
        let blocker = dir.join("blocker");
        fs::write(&blocker, "not a directory").unwrap();
        let store_path = blocker.join("scheduled.json");
        let mut store = ScheduledMacros::at_path(store_path.clone());
        let env = test_env(Rec::default(), dir.join("LaunchAgents"));

        // Missing .mcr: SkippedMissingFile, entry upserted in memory,
        // but the save cannot land — that must be visible.
        let outcome = store.register(&entry(Frequency::Daily), &env);
        assert_eq!(outcome.apply, ApplyOutcome::SkippedMissingFile);
        assert!(
            outcome.save_error.is_some(),
            "save failure must surface, got {outcome:?}"
        );
        assert!(!store_path.exists());
        let _ = fs::remove_dir_all(&dir);
    }

    /// Linux arm of the same bug: crontab install succeeds, store save
    /// fails — outcome must say Applied AND not-saved (orphan task),
    /// never plain success.
    #[cfg(target_os = "linux")]
    #[test]
    fn register_linux_applied_but_not_saved_surfaces_both() {
        let dir = tmpdir("register_linux_save_fail");
        fs::create_dir_all(&dir).unwrap();
        let mcr = dir.join("test.mcr");
        fs::write(&mcr, "DELAY : 1\n").unwrap();
        let pm = mcr.to_string_lossy().into_owned();
        let blocker = dir.join("blocker");
        fs::write(&blocker, "not a directory").unwrap();
        let store_path = blocker.join("scheduled.json");
        let mut store = ScheduledMacros::at_path(store_path.clone());
        let rec = Rec::default();
        let env = test_env(rec.clone(), dir.join("LaunchAgents"));

        let outcome = store.register(&file_entry(&pm, Frequency::Daily), &env);
        assert_eq!(outcome.apply, ApplyOutcome::Applied);
        assert_eq!(rec.calls().len(), 1, "OS task was created");
        assert!(
            outcome.save_error.is_some(),
            "orphan task must not report plain success, got {outcome:?}"
        );
        assert!(!store_path.exists());
        let _ = fs::remove_dir_all(&dir);
    }

    /// F8/BA28 (FIXED by b2q): crafted `DayOfWeek` outside 0..=6 now
    /// matches the reference. `ScheduleForm.ConvertDayOfWeek`: `_ =>
    /// DaysOfTheWeek.AllDays` (127) = EVERY day of the week. schtasks
    /// spells AllDays as the full `/d` day list; launchd omits the
    /// `Weekday` key so `StartCalendarInterval` fires daily. Crafted
    /// `scheduled.json` only — the UI picker can't produce it.
    #[test]
    fn crafted_day_of_week_out_of_range_maps_to_alldays() {
        const ALL_DAYS: &str = "SUN,MON,TUE,WED,THU,FRI,SAT";
        // schtasks side: out-of-range -> the full day list.
        for dow in [7, -1, 42] {
            let mut m = entry(Frequency::Weekly);
            m.day_of_week = dow;
            let args = schtasks_create_argv(&m, "exe", 14, 30);
            let d = args.iter().position(|a| a == "/d").unwrap();
            assert_eq!(args[d + 1], ALL_DAYS, "day_of_week={dow}: {args:?}");
        }
        // launchd side (plist text is platform-independent — assertable
        // on every OS): out-of-range -> NO Weekday key (fires daily).
        for dow in [7, -1, 42] {
            let mut m = entry(Frequency::Weekly);
            m.day_of_week = dow;
            let plist = launchd_plist(&m, "exe", 14, 30);
            assert!(
                !plist.contains("<key>Weekday</key>"),
                "day_of_week={dow} must omit Weekday (AllDays): {plist}"
            );
            assert!(
                plist.contains("<key>Hour</key><integer>14</integer>"),
                "{plist}"
            );
        }
        // In-range values are unchanged: single day on both backends.
        let mut m = entry(Frequency::Weekly);
        m.day_of_week = 3;
        let args = schtasks_create_argv(&m, "exe", 14, 30);
        let d = args.iter().position(|a| a == "/d").unwrap();
        assert_eq!(args[d + 1], "WED", "{args:?}");
        let plist = launchd_plist(&m, "exe", 14, 30);
        assert!(
            plist.contains("<key>Weekday</key><integer>3</integer>"),
            "{plist}"
        );
    }

    /// The pure spec generators still floor a crafted
    /// `IntervalHours=0, IntervalMinutes=0` to one minute
    /// (schtasks `/sc minute /mo 1`, launchd `StartInterval` 60)
    /// rather than emitting an invalid spec — but that floor is
    /// now unreachable through `apply`/`register`/`apply_all`,
    /// which reject the entry first (see
    /// `crafted_hourly_zero_or_negative_interval_is_rejected`).
    /// Only hand-edited `scheduled.json` reaches either path; the
    /// dialog rejects a zero total.
    #[test]
    fn crafted_hourly_zero_interval_spec_generators_floor_to_one_minute() {
        let mut m = entry(Frequency::Hourly);
        m.interval_hours = 0;
        m.interval_minutes = 0;

        // schtasks: falls to the minute arm, /mo clamps 1..=1439 -> 1.
        let args = schtasks_create_argv(&m, "exe", 14, 30);
        let sc = args.iter().position(|a| a == "/sc").unwrap();
        let mo = args.iter().position(|a| a == "/mo").unwrap();
        assert_eq!(args[sc + 1], "minute", "{args:?}");
        assert_eq!(args[mo + 1], "1", "{args:?}");

        // launchd: StartInterval = max(60, 0*3600 + 0*60) = 60.
        let plist = launchd_plist(&m, "exe", 14, 30);
        assert!(
            plist.contains("<key>StartInterval</key><integer>60</integer>"),
            "{plist}"
        );
    }

    /// A crafted Hourly entry whose interval is zero or has a
    /// negative operand (only reachable via a hand-edited store —
    /// the dialog rejects a zero total) must be rejected loudly
    /// instead of flooring to an every-minute task on every
    /// backend: `apply`/`register` report `Failed`, install
    /// nothing, and persist nothing, while other entries in
    /// `apply_all` are unaffected (see the garbage-matrix test).
    /// A registration recorded by an older build for such an
    /// entry is left in place (removing it from `apply` would
    /// also destroy the previous schedule on a failed
    /// re-register), but the gate-skip path must warn instead of
    /// staying silent about a task that may fire every minute.
    #[test]
    fn crafted_hourly_zero_or_negative_interval_is_rejected() {
        let dir = tmpdir("invalid_interval");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let mcr = dir.join("hourly.mcr");
        fs::write(&mcr, "DELAY : 1\n").unwrap();
        let rec = Rec::default();
        let env = test_env(rec.clone(), dir.join("LaunchAgents"));
        let mut store = ScheduledMacros::at_path(dir.join("scheduled.json"));

        for (hours, minutes) in [(0, 0), (0, -30), (-1, 90), (1, -30)] {
            let mut m = file_entry(&mcr.to_string_lossy(), Frequency::Hourly);
            m.interval_hours = hours;
            m.interval_minutes = minutes;
            match store.apply(&m, &env) {
                ApplyOutcome::Failed(e) => {
                    assert!(e.contains("interval"), "{hours}h{minutes}m: {e}")
                }
                other => panic!("{hours}h{minutes}m must fail, got {other:?}"),
            }
            let outcome = store.register(&m, &env);
            assert!(
                matches!(outcome.apply, ApplyOutcome::Failed(_)),
                "{hours}h{minutes}m register: {outcome:?}"
            );
            assert!(outcome.save_error.is_none(), "{outcome:?}");
        }
        // Nothing was installed or persisted for any of them.
        assert!(rec.calls().is_empty(), "{:?}", rec.calls());
        assert!(store.all.is_empty(), "{:?}", store.all);
        assert!(!dir.join("scheduled.json").exists());

        // A one-minute interval is valid and still applies.
        let mut valid = file_entry(&mcr.to_string_lossy(), Frequency::Hourly);
        valid.interval_hours = 0;
        valid.interval_minutes = 1;
        assert_eq!(store.apply(&valid, &env), ApplyOutcome::Applied);

        // The same slot now holding a zero interval (hand-edited
        // after that registration, or recorded by an older build
        // that floored it to every minute): the gate-skip warning
        // names the invalid interval instead of staying silent.
        let mut invalid = valid.clone();
        invalid.interval_minutes = 0;
        let warning = store
            .apply_all_gate_skip_warning(&invalid, &env, Some(true))
            .expect("recorded registration + invalid interval warns");
        assert!(warning.contains("interval"), "{warning}");
        // No recorded registration: nothing fires, quiet.
        let unregistered = ScheduledMacros::at_path(dir.join("other.json"));
        assert!(unregistered
            .apply_all_gate_skip_warning(&invalid, &env, Some(true))
            .is_none());
        let _ = fs::remove_dir_all(&dir);
    }

    /// A crafted Hourly interval past the backend's exact ceiling
    /// (only reachable via a hand-edited store — the dialog caps
    /// the total at 23h59m) must be rejected loudly instead of
    /// clamping to a different cadence while reporting success:
    /// schtasks clamped `/mo` to 23h/1439m, launchd clamped
    /// `StartInterval` to `i32::MAX` seconds, and cron failed on
    /// the clamped 1439-minute total it invented. Intervals the
    /// backend expresses exactly stay valid — including a large
    /// launchd interval whose seconds fit, which the other
    /// backends refuse.
    #[test]
    fn crafted_hourly_interval_over_backend_ceiling_is_rejected() {
        let mut m = entry(Frequency::Hourly);
        // Cron/schtasks ceiling: 1439 total minutes exactly.
        for backend in [HourlyBackend::Cron, HourlyBackend::Schtasks] {
            for (hours, minutes, valid) in [
                (23, 59, true),
                (0, 1439, true),
                (24, 0, false),
                (0, 1440, false),
                (23, 60, false),
                (100, 30, false),
                (i32::MAX, i32::MAX, false),
            ] {
                m.interval_hours = hours;
                m.interval_minutes = minutes;
                assert_eq!(
                    invalid_hourly_interval_for(&m, Some(backend)).is_none(),
                    valid,
                    "{backend:?} {hours}h{minutes}m"
                );
            }
        }
        // Launchd ceiling: the largest whole-minute total whose
        // seconds fit `i32::MAX` (596523h14m = 2147483640s).
        for (hours, minutes, valid) in [
            (24, 0, true),
            (100_000, 0, true),
            (596_523, 14, true),
            (596_523, 15, false),
            (596_524, 0, false),
            (i32::MAX, i32::MAX, false),
        ] {
            m.interval_hours = hours;
            m.interval_minutes = minutes;
            assert_eq!(
                invalid_hourly_interval_for(&m, Some(HourlyBackend::Launchd)).is_none(),
                valid,
                "launchd {hours}h{minutes}m"
            );
        }
        // The large launchd interval the gate keeps is emitted
        // exactly, not approximated.
        m.interval_hours = 100_000;
        m.interval_minutes = 0;
        let plist = launchd_plist(&m, "exe", 14, 30);
        assert!(
            plist.contains("<key>StartInterval</key><integer>360000000</integer>"),
            "{plist}"
        );
        // Non-Hourly entries ignore the interval fields entirely.
        let mut daily = entry(Frequency::Daily);
        daily.interval_hours = i32::MAX;
        daily.interval_minutes = i32::MAX;
        for backend in [
            HourlyBackend::Cron,
            HourlyBackend::Schtasks,
            HourlyBackend::Launchd,
        ] {
            assert!(invalid_hourly_interval_for(&daily, Some(backend)).is_none());
        }
        // The cron builder names the real total, not the clamped
        // 1439 it used to invent.
        m.interval_hours = 24;
        m.interval_minutes = 0;
        let err = cron_schedule_exprs(&m, 14, 30).unwrap_err();
        assert!(err.contains("every-1440-minute"), "{err}");

        // Through `apply`/`register` on this platform: an interval
        // past every backend's ceiling installs and persists
        // nothing, and a recorded registration for it warns on
        // the gate-skip path instead of staying silent.
        let dir = tmpdir("huge_interval");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let mcr = dir.join("hourly.mcr");
        fs::write(&mcr, "DELAY : 1\n").unwrap();
        let rec = Rec::default();
        let env = test_env(rec.clone(), dir.join("LaunchAgents"));
        let mut store = ScheduledMacros::at_path(dir.join("scheduled.json"));
        let mut huge = file_entry(&mcr.to_string_lossy(), Frequency::Hourly);
        huge.interval_hours = i32::MAX;
        huge.interval_minutes = i32::MAX;
        match store.apply(&huge, &env) {
            ApplyOutcome::Failed(e) => assert!(e.contains("interval"), "{e}"),
            other => panic!("huge interval must fail, got {other:?}"),
        }
        let outcome = store.register(&huge, &env);
        assert!(
            matches!(outcome.apply, ApplyOutcome::Failed(_)),
            "huge register: {outcome:?}"
        );
        assert!(rec.calls().is_empty(), "{:?}", rec.calls());
        assert!(store.all.is_empty(), "{:?}", store.all);
        assert!(!dir.join("scheduled.json").exists());

        let mut valid = file_entry(&mcr.to_string_lossy(), Frequency::Hourly);
        valid.interval_hours = 0;
        valid.interval_minutes = 1;
        assert_eq!(store.apply(&valid, &env), ApplyOutcome::Applied);
        let warning = store
            .apply_all_gate_skip_warning(&huge, &env, Some(true))
            .expect("recorded registration + huge interval warns");
        assert!(warning.contains("interval"), "{warning}");
        let _ = fs::remove_dir_all(&dir);
    }

    /// A crafted entry whose `FirstRun` is shaped like an ISO date
    /// but names a day/time that does not exist (Feb 30, Apr 31,
    /// month 13, day 0, hour 25, minute 60, an out-of-range year
    /// or zone offset — only reachable via a hand-edited store;
    /// the dialog picker yields real dates or empty) must be
    /// rejected loudly instead of falling back silently: the
    /// fallback installed a OneTime task ~5 minutes out or a
    /// recurring task with no start boundary while `apply`
    /// reported success. `apply`/`register` report `Failed`,
    /// install nothing, and persist nothing. The specified
    /// fallbacks stay: an empty `FirstRun` and a non-date-shaped
    /// garbage string still apply (now+5min / no boundary), as
    /// does a real leap day. A registration recorded by an older
    /// build for such an entry is left in place, but the
    /// gate-skip path must warn instead of staying silent.
    #[test]
    fn crafted_nonexistent_first_run_date_is_rejected() {
        let dir = tmpdir("invalid_first_run");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let mcr = dir.join("dated.mcr");
        fs::write(&mcr, "DELAY : 1\n").unwrap();
        let rec = Rec::default();
        let env = test_env(rec.clone(), dir.join("LaunchAgents"));
        let mut store = ScheduledMacros::at_path(dir.join("scheduled.json"));

        for (frequency, first_run) in [
            (Frequency::OneTime, "2099-02-30T09:15:00"),
            (Frequency::Daily, "2099-04-31"),
            (Frequency::Weekly, "2099-13-01T09:15:00"),
            (Frequency::Monthly, "2099-06-00T09:15:00"),
            (Frequency::Daily, "2099-06-10T25:15:00"),
            (Frequency::Daily, "2099-06-10T09:60:00"),
            (Frequency::OneTime, "2099-02-29T09:15:00+07:00"),
            (Frequency::Daily, "0000-01-01T00:00:00"),
            (Frequency::Daily, "2099-06-10T09:15:00+15:00"),
        ] {
            let mut m = file_entry(&mcr.to_string_lossy(), frequency);
            m.first_run = first_run.into();
            match store.apply(&m, &env) {
                ApplyOutcome::Failed(e) => {
                    assert!(e.contains("FirstRun"), "{first_run}: {e}")
                }
                other => panic!("{first_run} must fail, got {other:?}"),
            }
            let outcome = store.register(&m, &env);
            assert!(
                matches!(outcome.apply, ApplyOutcome::Failed(_)),
                "{first_run} register: {outcome:?}"
            );
            assert!(outcome.save_error.is_none(), "{outcome:?}");
        }
        // Nothing was installed or persisted for any of them.
        assert!(rec.calls().is_empty(), "{:?}", rec.calls());
        assert!(store.all.is_empty(), "{:?}", store.all);
        assert!(!dir.join("scheduled.json").exists());

        // A real leap day, the empty fallback and the garbage
        // fallback all still apply.
        for first_run in ["2096-02-29T09:15:00", "", "not-a-date"] {
            let mut valid = file_entry(&mcr.to_string_lossy(), Frequency::Daily);
            valid.first_run = first_run.into();
            assert_eq!(
                store.apply(&valid, &env),
                ApplyOutcome::Applied,
                "{first_run:?}"
            );
        }

        // The same slot now holding a nonexistent date (hand-edited
        // after that registration, or recorded by an older build
        // that installed the fallback): the gate-skip warning
        // names the invalid date instead of staying silent.
        let mut invalid = file_entry(&mcr.to_string_lossy(), Frequency::Daily);
        invalid.first_run = "2099-02-30T09:15:00".into();
        let warning = store
            .apply_all_gate_skip_warning(&invalid, &env, Some(true))
            .expect("recorded registration + nonexistent date warns");
        assert!(warning.contains("FirstRun"), "{warning}");
        // No recorded registration: nothing fires, quiet.
        let unregistered = ScheduledMacros::at_path(dir.join("other.json"));
        assert!(unregistered
            .apply_all_gate_skip_warning(&invalid, &env, Some(true))
            .is_none());
        let _ = fs::remove_dir_all(&dir);
    }

    /// The nonexistent-date rejection must not stop at the
    /// canonical ISO spelling. A hand-edited `FirstRun` that
    /// plainly states a date in another numeric spelling —
    /// slash/dot-separated in any component order, compact
    /// `yyyyMMdd`, or a near-ISO variant (lowercase `t`, doubled
    /// whitespace, comma fraction, AM/PM, a zone spelling the
    /// parser declines) — naming a day/time that does not exist
    /// took the same silent fallback: OneTime ~5 minutes out or
    /// recurring with no start boundary, `apply` reporting
    /// success. Such entries are rejected like the ISO ones;
    /// a real date in an unsupported spelling is rejected too
    /// rather than silently replaced by the fallback day (the
    /// dash-separated day-first spelling already behaved that
    /// way). Supported ISO forms, the empty fallback and
    /// non-date-shaped garbage keep applying, and a near-ISO
    /// spelling of a real date must never fall back silently —
    /// it either parses or is rejected.
    #[test]
    fn crafted_non_iso_first_run_date_is_rejected() {
        let dir = tmpdir("invalid_first_run_non_iso");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let mcr = dir.join("dated.mcr");
        fs::write(&mcr, "DELAY : 1\n").unwrap();
        let rec = Rec::default();
        let env = test_env(rec.clone(), dir.join("LaunchAgents"));
        let store = ScheduledMacros::at_path(dir.join("scheduled.json"));

        for first_run in [
            // Slash/dot spellings, every component order.
            "30/02/2099",
            "02/30/2099",
            "2099/02/30T09:15:00",
            "31.04.2099",
            "2099.13.01 09:15",
            "30/02/99",
            "00/06/2099",
            "2099/06/10 25:15",
            // Compact spellings.
            "20990230",
            "20990230T091500",
            // Near-ISO spellings of a nonexistent date/time.
            "2099-02-30t09:15:00",
            "2099-02-30  09:15",
            "2099-02-30\t09:15:00",
            "2099-02-30T09:15:00,5",
            "2099-02-30T09:15:00.1234567890",
            "2099-02-30T09:15.5",
            "2099-06-10T09:15:00+15",
            "2099-02-30T09:15:00+07:00:00",
            "2099-02-30T09:15:00 +07:00",
            "2099-02-30 09:15 PM",
            // Real dates in unsupported spellings: rejected
            // loudly, not silently moved to the fallback day.
            "28/02/2099",
            "20990228",
        ] {
            let mut m = file_entry(&mcr.to_string_lossy(), Frequency::OneTime);
            m.first_run = first_run.into();
            match store.apply(&m, &env) {
                ApplyOutcome::Failed(e) => {
                    assert!(e.contains("FirstRun"), "{first_run}: {e}")
                }
                other => panic!("{first_run} must fail, got {other:?}"),
            }
        }
        assert!(rec.calls().is_empty(), "{:?}", rec.calls());
        assert!(store.all.is_empty(), "{:?}", store.all);
        assert!(!dir.join("scheduled.json").exists());

        // Supported forms and the specified fallbacks still apply.
        for first_run in [
            "2096-02-29T09:15:00",
            "2099-06-10 09:15",
            "2099-06-10",
            "2099-06-10T09:15:00+07:00",
            "",
            "not-a-date",
            "1.2.3",
        ] {
            let mut valid = file_entry(&mcr.to_string_lossy(), Frequency::Daily);
            valid.first_run = first_run.into();
            assert_eq!(
                store.apply(&valid, &env),
                ApplyOutcome::Applied,
                "{first_run:?}"
            );
        }

        // A near-ISO spelling of a real date never falls back
        // silently: it parses, or it is rejected above.
        for first_run in [
            "2099-06-10t09:15:00",
            "2099-06-10  09:15",
            "2099-06-10T09:15:00,5",
            "2099-06-10 09:15 PM",
        ] {
            let mut m = file_entry(&mcr.to_string_lossy(), Frequency::Daily);
            m.first_run = first_run.into();
            assert!(
                first_run_parsed(&m).is_some() || invalid_first_run(&m).is_some(),
                "{first_run} must parse or be rejected, not fall back"
            );
        }
        let _ = fs::remove_dir_all(&dir);
    }

    /// The rejection must not stop at purely numeric spellings
    /// either. A hand-edited `FirstRun` that plainly states a
    /// date with a month name (`30 Feb 2099`, `Feb 30, 2099`,
    /// ordinal day suffixes, a weekday prefix), an ISO week or
    /// ordinal date (`2099-W99-1`, `2099-366`), or mixed
    /// separators (`2099/02-30`) naming a day that does not
    /// exist took the same silent fallback as the numeric
    /// spellings: OneTime ~5 minutes out or recurring with no
    /// start boundary, `apply` reporting success. Such entries
    /// are rejected like the numeric ones; a real date in one
    /// of these unsupported spellings is rejected too rather
    /// than silently replaced by the fallback day. Supported
    /// ISO forms, the empty fallback and non-date-shaped
    /// garbage (an incomplete month-year, a bare time, an
    /// unknown month word) keep applying.
    #[test]
    fn crafted_textual_first_run_date_is_rejected() {
        let dir = tmpdir("invalid_first_run_textual");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let mcr = dir.join("dated.mcr");
        fs::write(&mcr, "DELAY : 1\n").unwrap();
        let rec = Rec::default();
        let env = test_env(rec.clone(), dir.join("LaunchAgents"));
        let store = ScheduledMacros::at_path(dir.join("scheduled.json"));

        for first_run in [
            // Month-name spellings, every component order.
            "30 Feb 2099",
            "Feb 30, 2099",
            "30 February 2099 09:15",
            "February 30th, 2099",
            "30th February 2099",
            "2099-Feb-30",
            "2099 Feb 30T09:15",
            "30/Feb/2099",
            "Feb/30/2099",
            "30.Feb.2099",
            "30Feb2099",
            "30 Feb 99",
            "Mon, 30 Feb 2099 09:15:00 +0700",
            "Monday, February 30, 2099",
            "30 Feb 2099 09:15 ICT",
            // ISO week dates, extended and compact.
            "2099-W99-1",
            "2099-W06-8",
            "2099-w06-1T09:15",
            "2099W061",
            // ISO ordinal dates, extended and compact.
            "2099-366",
            "2099-000",
            "2099060",
            // Mixed separators.
            "2099/02-30",
            "30/02.2099",
            "2099.02/30 09:15",
            "30-02/2099",
            "2099_02_30",
            "2099 02 30",
            "2099:02:30",
            // A zone abbreviation after a numeric date/time.
            "2099-02-30T09:15 UTC",
            // Real dates in unsupported spellings: rejected
            // loudly, not silently moved to the fallback day.
            "28 Feb 2099",
            "Feb 28, 2099 9:15 PM",
            "2099-W06",
            "2099-060",
            "2099/02-28",
        ] {
            let mut m = file_entry(&mcr.to_string_lossy(), Frequency::OneTime);
            m.first_run = first_run.into();
            match store.apply(&m, &env) {
                ApplyOutcome::Failed(e) => {
                    assert!(e.contains("FirstRun"), "{first_run}: {e}")
                }
                other => panic!("{first_run} must fail, got {other:?}"),
            }
        }
        assert!(rec.calls().is_empty(), "{:?}", rec.calls());
        assert!(store.all.is_empty(), "{:?}", store.all);
        assert!(!dir.join("scheduled.json").exists());

        // Supported forms and the specified fallbacks still
        // apply, including strings that merely resemble a date
        // without stating one.
        for first_run in [
            "2096-02-29T09:15:00",
            "2099-06-10",
            "",
            "not-a-date",
            "garbage",
            "1.2.3",
            "1 2 3",
            "09:15:00",
            "Feb 2099",
            "30 Feb",
            "30 Smarch 2099",
            "Mayonnaise 5 2099",
        ] {
            let mut valid = file_entry(&mcr.to_string_lossy(), Frequency::Daily);
            valid.first_run = first_run.into();
            assert_eq!(
                store.apply(&valid, &env),
                ApplyOutcome::Applied,
                "{first_run:?}"
            );
        }
        let _ = fs::remove_dir_all(&dir);
    }

    /// The date rejection must not stop at the canonical time
    /// spelling either. A hand-edited `FirstRun` whose date is
    /// plain but whose time is stated in another spelling — a
    /// signed component (`T-1:00`), a compact or hour-only time
    /// (`T0915`, `T09`), whitespace inside the time or around
    /// the `T`, another component separator (`09.15`, `09h15`),
    /// a dotted AM/PM marker, an extra or empty component
    /// (`09:15:00:00`, `09::15`), a trailing separator or empty
    /// fraction, or a zone spelling the parser declines
    /// (`[Asia/Saigon]`, `(UTC+07:00)`, `UTC +07:00`, `+070`,
    /// `+07.00`) — took the same silent fallback as a
    /// nonexistent date: OneTime ~5 minutes out or recurring
    /// with no start boundary, `apply` reporting success. A
    /// second of 60 was worse: the parser accepted it as a
    /// leap second on any date. Such entries are rejected like
    /// the nonexistent dates; supported forms (including the
    /// whitespace spellings the parser does accept), the empty
    /// fallback and non-date-shaped garbage keep applying, and
    /// the dialog prefill keeps reading every supported form
    /// while declining the rejected ones.
    #[test]
    fn crafted_first_run_time_spelling_is_rejected() {
        let dir = tmpdir("invalid_first_run_time");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let mcr = dir.join("dated.mcr");
        fs::write(&mcr, "DELAY : 1\n").unwrap();
        let rec = Rec::default();
        let env = test_env(rec.clone(), dir.join("LaunchAgents"));
        let store = ScheduledMacros::at_path(dir.join("scheduled.json"));

        for first_run in [
            // Nonexistent components in canonical spelling.
            "2099-06-10T24:00:00",
            "2099-06-10T09:15:60",
            "2099-06-10T23:59:60",
            // Signed components.
            "2099-06-10T-1:00",
            "2099-06-10T09:-5",
            "2099-06-10T09:15:-1",
            "2099-06-10T+9:15",
            // Compact and hour-only times.
            "2099-06-10T0915",
            "2099-06-10T091500",
            "2099-06-10T09",
            "2099-06-10T09Z",
            "2099-06-10 0915",
            "30 Feb 2099 0915",
            "2099-W06-1T0915",
            // Whitespace inside the time / around the separator,
            // naming a time that does not exist.
            "2099-06-10T 25:15",
            "2099-06-10 T25:15",
            "2099-06-10T09 :60",
            "2099-06-10T09: 60",
            "2099-06-10\u{a0}25:15",
            "2099-06-10T09:15\u{a0}PM",
            // Other component separators.
            "2099-06-10T09.15",
            "2099-06-10T09.15.00",
            "2099-06-10T09h15",
            "2099-06-10T09h15m30s",
            "2099-06-10T9h",
            "2099-06-10T09-15",
            "2099-06-10T09_15",
            "2099-06-10T09 15",
            "2099-06-10_09:15",
            "2099-06-10@09:15",
            // Dotted AM/PM markers.
            "2099-06-10 9:15 a.m.",
            "2099-06-10 9:15 p.m.",
            "2099-06-10 9:15 AM.",
            // Extra, empty or trailing components.
            "2099-06-10T09:15:00:00",
            "2099-06-10T09:15:",
            "2099-06-10T09:15.",
            "2099-06-10T09:15:00.",
            "2099-06-10T09::15",
            "2099-06-10T09:15:00.123.456",
            // Zone spellings the parser declines.
            "2099-06-10T09:15:00+07:00[Asia/Saigon]",
            "2099-06-10T09:15:00Z[UTC]",
            "2099-06-10T09:15:00 (UTC+07:00)",
            "2099-06-10T09:15 UTC +07:00",
            "2099-06-10T09:15:00+07:00 ICT",
            "2099-06-10T09:15:00+070",
            "2099-06-10T09:15:00+07.00",
            "2099-06-10T09:15:00+07:-30",
            "2099-06-10T09:15:00+ 07:00",
            "2099-06-10T09:15:00+07:00:00:00",
            "2099-06-10T09:15:00+07:",
            "2099-06-10T09:15:00[+07:00]",
        ] {
            let mut m = file_entry(&mcr.to_string_lossy(), Frequency::OneTime);
            m.first_run = first_run.into();
            match store.apply(&m, &env) {
                ApplyOutcome::Failed(e) => {
                    assert!(e.contains("FirstRun"), "{first_run}: {e}")
                }
                other => panic!("{first_run} must fail, got {other:?}"),
            }
            assert_eq!(
                first_run_local_date(first_run),
                None,
                "{first_run} must not prefill a picked date"
            );
        }
        assert!(rec.calls().is_empty(), "{:?}", rec.calls());
        assert!(store.all.is_empty(), "{:?}", store.all);
        assert!(!dir.join("scheduled.json").exists());

        // Supported forms and the specified fallbacks still
        // apply, including single-digit components, a missing
        // seconds part, fractions, zone offsets, and the
        // whitespace spellings the parser accepts.
        for first_run in [
            "2099-06-10T09:15:00",
            "2099-06-10T9:5:3",
            "2099-06-10T09:15",
            "2099-06-10",
            "2099-06-10T09:15:00.1234567+07:00",
            "2099-06-10T09:15:00Z",
            "2099-06-10 09:15:00+0700",
            "2099-06-10T 09:15",
            "2099-06-10T09: 15",
            "2099-06-10\u{a0}09:15",
            "",
            "not-a-date",
            "09:15:00",
            "1.2.3",
        ] {
            let mut valid = file_entry(&mcr.to_string_lossy(), Frequency::Daily);
            valid.first_run = first_run.into();
            assert_eq!(
                store.apply(&valid, &env),
                ApplyOutcome::Applied,
                "{first_run:?}"
            );
        }
        assert_eq!(
            first_run_local_date("2099-06-10T09:15:00"),
            Some((2099, 6, 10))
        );

        // A recorded registration for an entry hand-edited into
        // one of these spellings warns on the gate-skip path
        // instead of staying silent.
        let mut invalid = file_entry(&mcr.to_string_lossy(), Frequency::Daily);
        invalid.first_run = "2099-06-10T0915".into();
        let warning = store
            .apply_all_gate_skip_warning(&invalid, &env, Some(true))
            .expect("recorded registration + compact time warns");
        assert!(warning.contains("FirstRun"), "{warning}");
        let _ = fs::remove_dir_all(&dir);
    }

    /// F13 (bug NOT fixed, pinned): the specified behaviour has ONE
    /// `dateTimePicker1` value feeding date AND time;
    /// `scheduled.json` splits them into `FirstRun` (date) and `Time`
    /// (hh:mm), so crafted entries can disagree. CURRENT OneTime
    /// behavior: `onetime_start` takes the DATE from `FirstRun` but the
    /// wall-clock hh:mm from `Time` — the time inside `FirstRun` is
    /// discarded. Both backends agree on the split.
    #[test]
    fn crafted_onetime_first_run_date_with_time_field_overrides_clock() {
        let mut m = entry(Frequency::OneTime);
        // FirstRun says 09:15; entry().time = "14:30" — they disagree.
        m.first_run = "2099-06-10T09:15:00".into();

        // launchd: Year/Month/Day from FirstRun's date, Hour/Minute from
        // `Time` — NOT FirstRun's own 09:15.
        let plist = launchd_plist(&m, "exe", 14, 30);
        assert!(
            plist.contains("<key>Year</key><integer>2099</integer>"),
            "{plist}"
        );
        assert!(
            plist.contains("<key>Month</key><integer>6</integer>"),
            "{plist}"
        );
        assert!(
            plist.contains("<key>Day</key><integer>10</integer>"),
            "{plist}"
        );
        assert!(
            plist.contains("<key>Hour</key><integer>14</integer>"),
            "{plist}"
        );
        assert!(
            plist.contains("<key>Minute</key><integer>30</integer>"),
            "{plist}"
        );

        // schtasks agrees: /sd from FirstRun's date, /st from `Time`.
        let args = schtasks_create_argv(&m, "exe", 14, 30);
        let sd = args.iter().position(|a| a == "/sd").unwrap();
        let st = args.iter().position(|a| a == "/st").unwrap();
        assert_eq!(args[sd + 1], "2099/06/10", "{args:?}");
        assert_eq!(args[st + 1], "14:30", "{args:?}");
        // (Recurring frequencies ignore FirstRun's date on launchd
        // entirely — Daily emits no date keys; pinned by
        // plist_daily_has_calendar_interval + schtasks_recurring_past_
        // first_run_clamps_sd_but_keeps_time above.)
    }

    // ---------- applied-spec marker (b2q) — platform-independent ----------
    //
    // The helpers are pure file/serde logic (no OS commands), so the
    // dedup contract is testable on every platform even though the
    // `apply_all` gate only consults it under `cfg!(windows)`.

    #[test]
    fn schtasks_marker_round_trip_and_staleness() {
        let dir = tmpdir("marker_rt");
        let store = ScheduledMacros::at_path(dir.join("scheduled.json"));
        let env = test_env(Rec::default(), dir.join("LaunchAgents"));
        let m = file_entry("/tmp/x.mcr", Frequency::Daily);

        // No marker -> spec is stale -> apply_all would register.
        assert!(!store.schtasks_spec_is_current(&m, &env));
        store.record_schtasks_marker(&m, &env, None);
        assert!(dir.join("scheduled.applied.json").exists());
        assert!(store.schtasks_spec_is_current(&m, &env));

        // Edited schedule -> stale again (heal path).
        let mut changed = m.clone();
        changed.time = "10:00".into();
        assert!(!store.schtasks_spec_is_current(&changed, &env));

        // Moved exe -> stale (the drift apply_all exists to heal).
        let env_moved = SchedulerEnv {
            exe: "/other/openrecorder".into(),
            launchd_dir: env.launchd_dir.clone(),
            runner: Box::new(Rec::default()),
        };
        assert!(!store.schtasks_spec_is_current(&m, &env_moved));

        // Corrupt marker file -> treated as empty (stale), never panic.
        fs::write(dir.join("scheduled.applied.json"), "{not json").unwrap();
        assert!(!store.schtasks_spec_is_current(&m, &env));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn marker_one_bad_value_keeps_sibling_markers() {
        // One wrong-typed value in the sidecar (hand edit / version
        // skew) must not invalidate every other entry's marker:
        // the whole-map deserialize made all specs look stale
        // (apply_all resurrected deleted tasks, the OneTime heal
        // lost recorded boundaries) and the next record overwrote
        // the file with only its own entry.
        let dir = tmpdir("marker_bad_sibling");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let store = ScheduledMacros::at_path(dir.join("scheduled.json"));
        let env = test_env(Rec::default(), dir.join("LaunchAgents"));
        let a = file_entry("/tmp/a.mcr", Frequency::Daily);
        let b = file_entry("/tmp/b.mcr", Frequency::Daily);
        store.record_schtasks_marker(&a, &env, None);
        assert!(store.schtasks_spec_is_current(&a, &env));

        // Inject a wrong-typed sibling next to a's valid marker.
        let marker_path = dir.join("scheduled.applied.json");
        let mut map: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&marker_path).unwrap()).unwrap();
        map.as_object_mut()
            .unwrap()
            .insert("bad.mcr - Macro".into(), serde_json::json!(123));
        fs::write(&marker_path, map.to_string()).unwrap();

        // a's marker still counts; the bad value is not a spec.
        assert!(
            store.schtasks_spec_is_current(&a, &env),
            "valid sibling marker must survive a bad value"
        );

        // Recording b preserves both a's marker and the bad entry.
        store.record_schtasks_marker(&b, &env, None);
        assert!(store.schtasks_spec_is_current(&a, &env));
        assert!(store.schtasks_spec_is_current(&b, &env));
        let disk = fs::read_to_string(&marker_path).unwrap();
        assert!(disk.contains("\"bad.mcr - Macro\":123"), "{disk}");

        // Removing b likewise leaves a and the bad entry in place.
        store.remove_schtasks_marker(&b);
        assert!(store.schtasks_spec_is_current(&a, &env));
        let disk = fs::read_to_string(&marker_path).unwrap();
        assert!(disk.contains("\"bad.mcr - Macro\":123"), "{disk}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn marker_nonobject_sidecar_preserved_as_bak_on_record() {
        // A sidecar that is not a JSON object loads as empty; the
        // first record after that must preserve its bytes as .bak
        // instead of destroying them silently (main-store policy).
        let dir = tmpdir("marker_bak");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let store = ScheduledMacros::at_path(dir.join("scheduled.json"));
        let env = test_env(Rec::default(), dir.join("LaunchAgents"));
        let marker_path = dir.join("scheduled.applied.json");
        fs::write(&marker_path, "[1,2]").unwrap();
        let m = file_entry("/tmp/a.mcr", Frequency::Daily);
        store.record_schtasks_marker(&m, &env, None);
        assert!(store.schtasks_spec_is_current(&m, &env));
        assert_eq!(
            fs::read(dir.join("scheduled.applied.json.bak")).unwrap(),
            b"[1,2]"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn launchd_and_schtasks_clamp_out_of_range_clock() {
        // `launchd_plist`/`schtasks_create_argv` are pub: direct
        // garbage hh/mm must clamp like the cron backend instead
        // of emitting Hour 25 / `/st 25:99` the OS rejects.
        let m = entry(Frequency::Daily);
        let plist = launchd_plist(&m, "exe", 25, 99);
        assert!(
            plist.contains("<key>Hour</key><integer>23</integer>"),
            "{plist}"
        );
        assert!(
            plist.contains("<key>Minute</key><integer>59</integer>"),
            "{plist}"
        );
        let args = schtasks_create_argv(&m, "exe", 25, 99);
        let st = args.iter().position(|a| a == "/st").unwrap();
        assert_eq!(args[st + 1], "23:59", "{args:?}");
        // XML-unrepresentable control chars are detected (the
        // launchd write fails loudly instead of recording a
        // marker for a plist launchd will refuse).
        assert!(!xml_text_is_valid("/tmp/a\u{1}.mcr"));
        assert!(!xml_text_is_valid("\u{fffe}"));
        assert!(xml_text_is_valid("/tmp/a b\tc.mcr"));
    }

    #[test]
    fn apply_all_outcome_warning_covers_every_non_applied_outcome() {
        // Startup heal must not swallow failures: every outcome
        // other than Applied names the macro file and the reason,
        // so a dead schedule is diagnosable instead of silent.
        let m = file_entry("/tmp/gone.mcr", Frequency::Daily);
        assert_eq!(
            ScheduledMacros::apply_all_outcome_warning(&m, &ApplyOutcome::Applied),
            None
        );
        let missing =
            ScheduledMacros::apply_all_outcome_warning(&m, &ApplyOutcome::SkippedMissingFile)
                .unwrap();
        assert!(missing.contains("/tmp/gone.mcr"), "{missing}");
        assert!(missing.contains("macro file not found"), "{missing}");
        let unsupported =
            ScheduledMacros::apply_all_outcome_warning(&m, &ApplyOutcome::UnsupportedPlatform)
                .unwrap();
        assert!(unsupported.contains("/tmp/gone.mcr"), "{unsupported}");
        assert!(unsupported.contains("not supported"), "{unsupported}");
        let failed = ScheduledMacros::apply_all_outcome_warning(
            &m,
            &ApplyOutcome::Failed("crontab failed".into()),
        )
        .unwrap();
        assert!(failed.contains("/tmp/gone.mcr"), "{failed}");
        assert!(failed.contains("crontab failed"), "{failed}");
    }

    #[test]
    fn scheduler_warning_and_describe_bound_store_text() {
        // `file`/`time` come from the store: a crafted entry must
        // not forge log lines or reorder its own warning.
        let mut m = file_entry("/tmp/a\nb\u{1b}[31m\u{202e}c.mcr", Frequency::Daily);
        m.time = "12:00\nforged".into();
        let warning = ScheduledMacros::apply_all_outcome_warning(
            &m,
            &ApplyOutcome::Failed(format!("boom\n{}", "x".repeat(100_000))),
        )
        .unwrap();
        assert!(!warning.contains('\n'), "{warning}");
        assert!(!warning.contains('\u{1b}'), "{warning}");
        assert!(!warning.contains('\u{202e}'), "{warning}");
        assert!(
            warning.chars().count() <= crate::MAX_DISPLAY_LINE_CHARS,
            "{warning}"
        );
        let described = describe(&m);
        assert!(!described.contains('\n'), "{described}");
        assert!(!described.contains('\u{1b}'), "{described}");
    }

    /// Garbage-store matrix: invalid time/date, zero/huge interval,
    /// duplicate basename, missing file and a long-past OneTime in
    /// ONE store must not panic, loop, or block the valid entries
    /// behind them in `apply_all`.
    #[cfg(target_os = "linux")]
    #[test]
    fn apply_all_garbage_entries_do_not_block_valid_ones() {
        let dir = tmpdir("garbage_matrix");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let mk = |name: &str| {
            let p = dir.join(name);
            fs::write(&p, "DELAY : 1\n").unwrap();
            p.to_string_lossy().into_owned()
        };
        let mut huge = file_entry(&mk("huge.mcr"), Frequency::Hourly);
        huge.interval_hours = i32::MAX;
        huge.interval_minutes = i32::MAX;
        let mut bad_clock = file_entry(&mk("clock.mcr"), Frequency::Daily);
        bad_clock.time = "25:99".into();
        bad_clock.first_run = "2025-13-32T25:99:99".into();
        let mut zero = file_entry(&mk("zero.mcr"), Frequency::Hourly);
        zero.interval_hours = 0;
        zero.interval_minutes = -30;
        let mut past = file_entry(&mk("past.mcr"), Frequency::OneTime);
        past.first_run = "2000-01-01T00:00:00".into();
        let missing = file_entry("/nonexistent/gone.mcr", Frequency::Daily);
        let mut dup_stale = file_entry(&mk("dup.mcr"), Frequency::Daily);
        dup_stale.time = "01:00".into();
        let mut dup_fresh = dup_stale.clone();
        dup_fresh.time = "02:00".into();
        let valid = file_entry(&mk("valid.mcr"), Frequency::Daily);

        let rec = Rec::default();
        let env = test_env(rec.clone(), dir.join("LaunchAgents"));
        let mut store = ScheduledMacros::at_path(dir.join("scheduled.json"));
        // Failing/garbage entries FIRST: none may stop the rest.
        store.all = vec![
            huge,
            bad_clock,
            zero,
            past.clone(),
            missing,
            dup_stale,
            dup_fresh,
            valid,
        ];
        store.apply_all(&env);

        let calls = rec.calls();
        let joined = calls
            .iter()
            .map(|(_, a)| a.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        // Huge interval: past cron's exact ceiling, rejected
        // instead of clamped — nothing installs for it (and no
        // marker is recorded).
        assert!(!joined.contains("huge.mcr"), "{joined}");
        // A nonexistent FirstRun date is rejected, not silently
        // replaced by the parse-failure fallback — and it does
        // not block the valid entries behind it (asserted below).
        // (`Time` 25:99 still clamps to 23:59; see
        // `parse_time_clamps_and_defaults`.)
        assert!(!joined.contains("clock.mcr"), "{joined}");
        assert!(!joined.contains("59 23 * * *"), "{joined}");
        // Zero/negative interval is rejected, not floored to an
        // every-minute task — and it does not block the valid
        // entries behind it (asserted below).
        assert!(!joined.contains("zero.mcr"), "{joined}");
        assert!(!joined.contains("* * * * *"), "{joined}");
        // Long-past OneTime is healed away, never run.
        assert!(
            calls.iter().any(|(_, a)| a == &cron_remove_script(&past)),
            "{calls:?}"
        );
        // Duplicate basename: only the LAST entry installs.
        assert!(joined.contains("0 2 * * *"), "{joined}");
        assert!(!joined.contains("0 1 * * *"), "{joined}");
        // The valid entry behind all the garbage still installs.
        assert!(joined.contains("valid.mcr"), "{joined}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn schtasks_marker_keyed_by_task_name_and_removed() {
        let dir = tmpdir("marker_rm");
        let store = ScheduledMacros::at_path(dir.join("scheduled.json"));
        let env = test_env(Rec::default(), dir.join("LaunchAgents"));
        // Two DIFFERENT files sharing a basename share one task name —
        // the marker must follow the task name, not the full path.
        let a = file_entry("/tmp/dirA/x.mcr", Frequency::Daily);
        let b = file_entry("/tmp/dirB/x.mcr", Frequency::Weekly);
        assert_eq!(task_name(&a), task_name(&b));

        store.record_schtasks_marker(&a, &env, None);
        // B has a different spec but the SAME task name -> the recorded
        // fingerprint is A's, so B looks stale until applied.
        assert!(!store.schtasks_spec_is_current(&b, &env));
        store.record_schtasks_marker(&b, &env, None);
        assert!(store.schtasks_spec_is_current(&b, &env));
        // ...and A now looks stale (its fingerprint was overwritten) —
        // matching the OS reality that only ONE task exists.
        assert!(!store.schtasks_spec_is_current(&a, &env));

        // remove() drops the marker; removing the last entry deletes
        // the sidecar file entirely.
        store.remove_schtasks_marker(&b);
        assert!(!dir.join("scheduled.applied.json").exists());
        assert!(!store.schtasks_spec_is_current(&b, &env));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn schtasks_spec_key_is_stable_and_sensitive() {
        let m = entry(Frequency::Daily);
        // Deterministic: same inputs -> same fingerprint.
        assert_eq!(schtasks_spec_key(&m, "exe"), schtasks_spec_key(&m, "exe"));
        // Any spec-relevant change moves the fingerprint.
        let mut changed = m.clone();
        changed.interval_minutes = 45;
        assert_ne!(
            schtasks_spec_key(&m, "exe"),
            schtasks_spec_key(&changed, "exe")
        );
        assert_ne!(
            schtasks_spec_key(&m, "exe"),
            schtasks_spec_key(&m, "other-exe")
        );
        // A past-FirstRun recurring entry keeps a STABLE key even though
        // the emitted `/sd` clamps to "today" — that is the whole point
        // of fingerprinting the entry, not the argv.
        let mut past = entry(Frequency::Daily);
        past.first_run = "2020-01-01T00:00:00".into();
        assert_eq!(
            schtasks_spec_key(&past, "exe"),
            schtasks_spec_key(&past, "exe")
        );
    }

    #[test]
    fn unknown_entry_keys_do_not_move_the_spec_fingerprint() {
        // Unknown/future entry keys ride along verbatim in the
        // store, but they derive nothing on the OS side: editing
        // only such a key used to move every backend's spec
        // fingerprint, so the next `apply_all` re-registered the
        // OS task once for no schedule change (resetting the
        // schtasks repetition anchor / rewriting the crontab).
        // The fingerprint covers the known fields only; a known
        // change still moves it. A marker recorded by an older
        // build (fingerprint including the unknown keys) is
        // judged on its known fields too, so upgrading does not
        // churn every registration once either.
        let dir = tmpdir("extrakeyfp");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let store = ScheduledMacros::at_path(dir.join("scheduled.json"));
        let env = test_env(Rec::default(), dir.join("LaunchAgents"));
        let plain = file_entry("/tmp/x.mcr", Frequency::Daily);
        let mut noted = plain.clone();
        noted
            .extra
            .insert("Note".into(), serde_json::json!("first"));
        let mut renoted = plain.clone();
        renoted
            .extra
            .insert("Note".into(), serde_json::json!("edited"));
        renoted
            .extra
            .insert("FutureOption".into(), serde_json::json!({"nested": [1]}));

        for (name, key) in [
            (
                "schtasks",
                schtasks_spec_key as fn(&ScheduledMacro, &str) -> String,
            ),
            ("cron", cron_spec_key),
            ("launchd", launchd_spec_key),
        ] {
            assert_eq!(key(&plain, "exe"), key(&noted, "exe"), "{name}");
            assert_eq!(key(&noted, "exe"), key(&renoted, "exe"), "{name}");
            let mut changed = renoted.clone();
            changed.time = "10:00".into();
            assert_ne!(key(&renoted, "exe"), key(&changed, "exe"), "{name}");
        }

        // Legacy marker: fingerprint serialized with the unknown
        // keys included, as older builds recorded it.
        let legacy = serde_json::to_string(&(&env.exe, &noted)).unwrap();
        store.record_applied_marker(&task_name(&noted), &legacy);
        assert!(
            store.schtasks_spec_is_current(&renoted, &env),
            "unknown-key edit against a legacy marker stays current"
        );
        let mut changed = renoted.clone();
        changed.time = "10:00".into();
        assert!(
            !store.schtasks_spec_is_current(&changed, &env),
            "known change against a legacy marker is stale"
        );

        // Same for the prefixed backends.
        let legacy_cron = format!(
            "cron9:{}",
            serde_json::to_string(&(&env.exe, &noted)).unwrap()
        );
        store.record_applied_marker(&task_name(&noted), &legacy_cron);
        assert!(store.cron_spec_is_current(&renoted, &env));
        assert!(!store.cron_spec_is_current(&changed, &env));
        let legacy_launchd = format!(
            "launchd:{}",
            serde_json::to_string(&(&env.exe, &noted)).unwrap()
        );
        store.record_applied_marker(&task_name(&noted), &legacy_launchd);
        assert!(store.launchd_spec_is_current(&renoted, &env));
        assert!(!store.launchd_spec_is_current(&changed, &env));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn recurring_future_start_date_is_guarded_on_cron_and_launchd() {
        // entry() picks a first run on 2099-06-10 at Time 14:30.
        // Windows honours that boundary via schtasks `/sd`; cron and
        // launchd recurring specs have no start-date field, so
        // without a guard a Daily/Weekly/Monthly/Hourly entry fires
        // at the next matching wall-clock slot — decades before the
        // picked start. Both backends must gate the command on the
        // full start stamp instead.
        for freq in [
            Frequency::Daily,
            Frequency::Weekly,
            Frequency::Monthly,
            Frequency::Hourly,
        ] {
            let m = entry(freq);
            let cmd = cron_command(&m, "/usr/local/bin/openrecorder", "x");
            assert!(
                cmd.starts_with(&format!(
                    "{CRON_PATH_SETUP}[ $(date +\\%Y\\%m\\%d\\%H\\%M) -ge 209906101430 ] && "
                )),
                "{freq:?} cron command lacks start guard: {cmd}"
            );
            let plist = launchd_plist(&m, "/usr/local/bin/openrecorder", 14, 30);
            assert!(
                plist.contains("<string>/bin/sh</string>"),
                "{freq:?} plist lacks guard shell: {plist}"
            );
            assert!(
                plist.contains("-ge 209906101430"),
                "{freq:?} plist lacks start stamp: {plist}"
            );
            // The real argv still follows the guard script.
            assert!(
                plist.contains("<string>/usr/local/bin/openrecorder</string>"),
                "{freq:?} plist lost exe argv: {plist}"
            );
        }
        // An unparseable FirstRun has no picked boundary (the
        // fallback is now+5min as a whole): no guard, matching the
        // schtasks arm whose `/sd` clamps to today.
        let mut m = entry(Frequency::Daily);
        m.first_run = "garbage".into();
        assert_eq!(
            cron_command(&m, "/usr/local/bin/openrecorder", "x"),
            "'/usr/local/bin/openrecorder' '/tmp/macros/test.mcr' /a /c"
        );
        let plist = launchd_plist(&m, "/usr/local/bin/openrecorder", 14, 30);
        assert!(!plist.contains("/bin/sh"), "{plist}");
    }

    #[test]
    fn plist_hourly_anchors_phase_at_picked_time_when_day_divides() {
        // Every 2h picked from 14:30 must fire 14:30, 16:30, ...
        // (even hours at :30), like the cron anchored hour list and
        // the schtasks StartBoundary phase. A bare StartInterval
        // instead anchors at plist load time, so the phase drifted
        // with whenever the app last registered the agent.
        let mut m = entry(Frequency::Hourly);
        m.interval_hours = 2;
        m.interval_minutes = 0;
        let plist = launchd_plist(&m, "exe", 14, 30);
        assert!(!plist.contains("StartInterval"), "{plist}");
        assert!(
            plist.contains("<key>StartCalendarInterval</key><array>"),
            "{plist}"
        );
        assert!(
            plist.contains(
                "<key>Hour</key><integer>14</integer>\n            \
                 <key>Minute</key><integer>30</integer>"
            ),
            "{plist}"
        );
        assert!(
            plist.contains("<key>Hour</key><integer>0</integer>"),
            "{plist}"
        );
        assert!(
            !plist.contains("<key>Hour</key><integer>15</integer>"),
            "{plist}"
        );
        // Every 30 minutes from :45 -> Minute 15/45 dicts, no Hour.
        m.interval_hours = 0;
        m.interval_minutes = 30;
        let plist = launchd_plist(&m, "exe", 14, 45);
        assert!(!plist.contains("StartInterval"), "{plist}");
        assert!(
            plist.contains("<key>Minute</key><integer>15</integer>"),
            "{plist}"
        );
        assert!(
            plist.contains("<key>Minute</key><integer>45</integer>"),
            "{plist}"
        );
        assert!(!plist.contains("<key>Hour</key>"), "{plist}");
        // An interval that does not divide the day (2h30m) keeps
        // StartInterval: cadence exact, phase load-anchored — a
        // calendar array would bunch at midnight.
        m.interval_hours = 2;
        m.interval_minutes = 30;
        let plist = launchd_plist(&m, "exe", 14, 30);
        assert!(
            plist.contains("<key>StartInterval</key><integer>9000</integer>"),
            "{plist}"
        );
    }

    #[test]
    fn plist_onetime_late_wake_fire_is_bounded() {
        // launchd runs a calendar job missed while asleep/off once
        // on wake/login however late — without a bound, a OneTime
        // pick slept through for a week plays on wake, where cron
        // deletes a block missed by more than a day unrun and the
        // startup heal cannot intervene (the wake fire launches
        // the app). The plist gates on boundary + run window,
        // mirroring the cron guard; entry() picks 2099-06-10 at
        // Time 14:30, so the last legitimate stamp is +1 day.
        let plist = launchd_plist(&entry(Frequency::OneTime), "exe", 14, 30);
        assert!(plist.contains("<string>/bin/sh</string>"), "{plist}");
        assert!(
            plist.contains("-le 209906111430"),
            "plist lacks late-fire bound: {plist}"
        );
        // The calendar keys still carry the picked boundary itself.
        assert_eq!(
            plist_onetime_datetime(&plist).to_string(),
            "2099-06-10 14:30:00"
        );
        // The real argv still follows the guard script.
        assert!(plist.contains("<string>exe</string>"), "{plist}");
    }

    #[test]
    fn calendar_edges_emit_unclamped_wall_clock_specs() {
        // Monthly day 31 / Feb 29: every backend emits the picked
        // day verbatim, so short months (and non-leap Februaries)
        // are skipped by the OS scheduler — never clamped to the
        // 28th/30th or a month-end the user did not pick.
        let mut m = entry(Frequency::Monthly);
        m.day_of_month = 31;
        assert_eq!(cron_schedule_exprs(&m, 14, 30).unwrap(), ["30 14 31 * *"]);
        assert!(launchd_plist(&m, "exe", 14, 30).contains("<key>Day</key><integer>31</integer>"));
        assert!(schtasks_create_args(&m, "exe", 14, 30).contains("/sc monthly /d 31 /m *"));
        m.day_of_month = 29;
        assert_eq!(cron_schedule_exprs(&m, 14, 30).unwrap(), ["30 14 29 * *"]);
        assert!(launchd_plist(&m, "exe", 14, 30).contains("<key>Day</key><integer>29</integer>"));
        assert!(schtasks_create_args(&m, "exe", 14, 30).contains("/sc monthly /d 29 /m *"));

        // OneTime on Feb 29 of a leap year: full date on every
        // backend (the cron year guard keeps it from firing in an
        // earlier leap year; see cron_onetime_command_*).
        let mut m = entry(Frequency::OneTime);
        m.first_run = "2096-02-29T14:30:00".into(); // 2096 is a leap year
        m.time = "14:30".into();
        assert_eq!(cron_schedule_exprs(&m, 14, 30).unwrap(), ["30 14 29 2 *"]);
        assert_eq!(
            plist_onetime_datetime(&launchd_plist(&m, "exe", 14, 30)).to_string(),
            "2096-02-29 14:30:00"
        );
        assert!(
            schtasks_create_args(&m, "exe", 14, 30).contains("/sc once /st 14:30 /sd 2096/02/29")
        );

        // Weekly across a year boundary: 2023-12-31 was a Sunday
        // and 2024-01-01 a Monday. The specs carry only the weekday
        // (0=Sunday on cron/launchd, SUN on schtasks) — no week
        // number exists to reset at New Year.
        let sun = ScheduledMacro::at_first_run(
            "/tmp/macros/test.mcr",
            Frequency::Weekly,
            2023,
            12,
            31,
            14,
            30,
            0,
            1,
        );
        assert_eq!(sun.day_of_week, 0);
        assert_eq!(cron_schedule_exprs(&sun, 14, 30).unwrap(), ["30 14 * * 0"]);
        assert!(
            launchd_plist(&sun, "exe", 14, 30).contains("<key>Weekday</key><integer>0</integer>")
        );
        assert!(schtasks_create_args(&sun, "exe", 14, 30).contains("/sc weekly /d SUN"));
        let mon = ScheduledMacro::at_first_run(
            "/tmp/macros/test.mcr",
            Frequency::Weekly,
            2024,
            1,
            1,
            14,
            30,
            0,
            1,
        );
        assert_eq!(mon.day_of_week, 1);

        // Recurring wall-clock times inside the DST gap (02:30) and
        // the fall-back repeated hour (01:30) stay verbatim on
        // every backend: the OS scheduler owns gap/ambiguous
        // handling for a recurring spec (only the concrete OneTime
        // boundary is shifted out of a gap — see
        // dst_gap_boundary_shifts_to_first_existing_minute).
        for (hh, mm) in [(2, 30), (1, 30)] {
            let m = entry(Frequency::Daily);
            assert_eq!(
                cron_schedule_exprs(&m, hh, mm).unwrap(),
                [format!("{mm} {hh} * * *")]
            );
            let plist = launchd_plist(&m, "exe", hh, mm);
            assert!(
                plist.contains(&format!("<key>Hour</key><integer>{hh}</integer>")),
                "{plist}"
            );
            assert!(
                schtasks_create_args(&m, "exe", hh, mm)
                    .contains(&format!("/sc daily /st {hh:02}:{mm:02}")),
                "schtasks daily {hh}:{mm}"
            );
        }
    }

    #[test]
    fn hourly_anchor_wraps_past_midnight_on_calendar_backends() {
        // Every 90 minutes anchored 23:30 wraps past midnight:
        // 23:30, 01:00, 02:30, ... — the same daily set on cron
        // lines and launchd calendar dicts (16 slots; the interval
        // divides the day, so the set repeats daily exactly).
        let mut m = entry(Frequency::Hourly);
        m.interval_hours = 1;
        m.interval_minutes = 30;
        let lines = cron_schedule_exprs(&m, 23, 30).unwrap();
        assert_eq!(lines.len(), 16);
        assert_eq!(lines[0], "30 23 * * *");
        assert_eq!(lines[1], "0 1 * * *");
        assert_eq!(lines[15], "0 22 * * *");
        let plist = launchd_plist(&m, "exe", 23, 30);
        assert_eq!(plist.matches("<key>Hour</key>").count(), 16, "{plist}");
        assert!(
            plist.contains(
                "<key>Hour</key><integer>23</integer>\n            \
                 <key>Minute</key><integer>30</integer>"
            ),
            "{plist}"
        );
        assert!(
            plist.contains(
                "<key>Hour</key><integer>1</integer>\n            \
                 <key>Minute</key><integer>0</integer>"
            ),
            "{plist}"
        );
    }
}
