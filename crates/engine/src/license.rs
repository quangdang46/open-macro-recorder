//! Licensing core — implementation of the specified `KeyGen` surface
//!.
//!
//! Serial format (`SerialGenerator.VerifyKey`):
//! 1. A serial matching `[A-Z0-9]{4}-[A-Z0-9]{4}-[A-Z0-9]{4}-[A-Z0-9]{4}`
//!    anywhere (`Regex.IsMatch` is unanchored) is the release-keygen
//!    bypass: always signature-valid, `releaseLimited = true`, expiry
//!    2014-01-31 — expired for every realistic build of this implementation.
//! 2. Otherwise the serial is Base64; the LAST two bytes are a
//!    big-endian `u16 v` where `v & 1` is `releaseLimited` and `v >> 1`
//!    is a month count: `expiration = 2000-01-01 + v months - 1 day`
//!    (.NET `AddMonths` semantics — the base day is 1 so no clamping
//!    can occur). The remaining bytes are a DSA-512/SHA-1 signature of
//!    the UTF-8 username.
//!
//! Signature encoding: `Encryption.SignData/VerifyData` go through
//! `DSACryptoServiceProvider`, i.e. CryptoAPI `CryptSignHash`/
//! `CryptVerifySignature` for `PROV_DSS`, which uses the IEEE P1363
//! fixed-width `r || s` concatenation (20 bytes each — `q` is 160-bit —
//! so 40 bytes total). Some interop sources describe DER; the verifier
//! accepts BOTH a 40-byte P1363 split and an ASN.1 DER
//! `SEQUENCE { INTEGER r, INTEGER s }`, trying P1363 first. Accepting
//! both is a harmless superset: either encoding unambiguously carries
//! the same `(r, s)` pair.
//!
//! Expiry (`VerifyResult`): `Wrong` = bad format/signature, `OK`,
//! `Expired` = the reference time is past the serial's expiry. For
//! `releaseLimited` serials the specified compares against the PE linker
//! timestamp of the calling assembly; this implementation reproduces the reference
//! binary's timestamp — see [`build_date_time`]. For
//! normal serials it is the wall clock, preserving the "free upgrades
//! for N months after purchase" semantics.
//!
//! Trial marker (`LicenseChecker.GetTrialDaysLeft`): the specified hides a
//! `config.ini` under
//! `%LocalAppData%\Microsoft.Windows\Installer\<app-guid>\` (the literal
//! reference path — note `Microsoft.Windows`, not `Microsoft\Windows`)
//! and uses `min(file creation, dir creation)` as the trial start. The
//! port mirrors that tail under the platform local-data dir:
//! `<data_local>/Microsoft.Windows/Installer/2d520a8f-af8a-4cfa-9798-e65cb5b6631e/config.ini`
//! (`BaseDirs::data_local_dir` ≈ `SpecialFolder.LocalApplicationData`).
//! Installs that ran this implementation while the marker lived at the legacy
//! `<config>/OpenMacroRecorder/.trial/config.ini` keep that marker —
//! it is adopted rather than silently restarting the clock.

use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use chrono::{
    offset::LocalResult, DateTime, Datelike, Duration, Local, NaiveDate, NaiveDateTime, NaiveTime,
    TimeZone, Utc,
};
use num_bigint::{BigInt, BigUint, Sign};
use num_traits::{One, Zero};
use regex::Regex;
use sha1::{Digest, Sha1};

use crate::settings_store;

// ===========================================================================
// Constants
// ===========================================================================

/// The `DSAKeyValue` XML embedded at every `LicenseChecker` call site.
/// Verify needs P/Q/G/Y; `<X>` (the private exponent) ships in the same
/// blob and is kept so tests can mint real serials — it is public
/// material already present in every shipped binary.
pub const PUBLIC_KEY_XML: &str = "<DSAKeyValue><P>3N35IcqKMJLdrg5HmSYa6duURBVDNZgj7BCnwcz/ufmuTgBqQSf3cxqHNTX31BTKJWBBdfF2LxA+uLRmTXZGzw==</P><Q>hEN4EgQsu/HHDcZh9Qwxg43wkL8=</Q><G>gYixcJeFwqXYS9td15uvi1o5Ontd6U00qjtvo7aPo4ccNB7jt5SGLEBM9RPsYPKnmC8PRBze5gm2MBgZIm4YsQ==</G><Y>RSijtNxu4sTZc50YrQLR19KX3PEsIGSrvcRYdAUKb1nWGJNY0aAdt/E5HtbMbSqIFPI3mLcOYdgxu9WyzGkRNw==</Y><J>AAAAAat+p7co8MRenHZUQ+BsY94gSFBLvhftoBGgwzmSBZZc+PRlV6daw3iAVN6y</J><Seed>J0VzBGcedEyNe+AWgq/mC/Wf9RU=</Seed><PgenCounter>pg==</PgenCounter><X>EaOoelpYoydZvGFMZHUobAPlfSY=</X></DSAKeyValue>";

/// `SerialGenerator` bypass regex — deliberately unanchored like C#
/// `Regex.IsMatch`.
const BYPASS_PATTERN: &str = "[A-Z0-9]{4}-[A-Z0-9]{4}-[A-Z0-9]{4}-[A-Z0-9]{4}";
/// Bypass serial expiry (`new DateTime(2014, 1, 31)`).
const BYPASS_EXPIRATION: NaiveDate = match NaiveDate::from_ymd_opt(2014, 1, 31) {
    Some(d) => d,
    None => NaiveDate::MIN,
};
/// `new DateTime(2000, 1, 1)` — base for the month-count expiry.
const EXPIRY_EPOCH: NaiveDate = match NaiveDate::from_ymd_opt(2000, 1, 1) {
    Some(d) => d,
    None => NaiveDate::MIN,
};
/// `DateTime.MinValue` stand-in for "no expiry computed".
const NO_EXPIRATION: NaiveDate = match NaiveDate::from_ymd_opt(1, 1, 1) {
    Some(d) => d,
    None => NaiveDate::MIN,
};

/// PE `TimeDateStamp` of the reference `MacroRecorder.exe` 0.1.0
/// (`extracted/app/app/MacroRecorder.exe`: e_lfanew = 0x80,
/// TimeDateStamp = 1670058832 = 2022-12-03 09:13:52 UTC — verified
/// against the binary). `SerialGenerator.RetrieveLinkerTimestamp`
/// anchors release-limited serials to this instant; this implementation is a
/// build of the same product version, so the same anchor is the
/// faithful default.
const REFERENCE_PE_TIMESTAMP: i64 = 1_670_058_832;

/// Reference trial marker tail — `LicenseChecker.GetTrialDaysLeft` builds
/// `Path.Combine(LocalApplicationData, "Microsoft.Windows\\Installer\\"
/// + _appGuid)` where `_appGuid` is the literal passed to every
/// `LicenseChecker` ctor (`"2d520a8f-af8a-4cfa-9798-e65cb5b6631e"`,
/// e.g. the specification, the specification). `data_local_dir` maps to
/// `%LOCALAPPDATA%` on Windows / `~/.local/share` on Linux /
/// `~/Library/Application Support` on macOS.
const TRIAL_APP_GUID: &str = "2d520a8f-af8a-4cfa-9798-e65cb5b6631e";
const TRIAL_MARKER_NAME: &str = "config.ini";
/// Legacy port marker dir (`<config>/OpenMacroRecorder/.trial`) —
/// kept ONLY so pre-fix installs adopt their existing marker instead
/// of restarting the trial clock. Not an reference path.
const TRIAL_DIR_NAME: &str = ".trial";
/// Verbatim C# marker content (obfuscated; only creation timestamps are
/// ever read).
const TRIAL_MARKER_CONTENT: &str = "[AuthSection]\r\nRGF0ZT1GRjMyU0FDMTI0MTI0RjtUaW1lPUYyMzcyMUY3MTI2NDIzNEYyMTM0RUFDRDMzMjRFODc2QUM7\r\n";

// ===========================================================================
// VerifyResult
// ===========================================================================

/// KeyGen `VerifyResult` (`Wrong = 0`, `OK = 1`, `Expired = -1`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VerifyResult {
    Wrong,
    Ok,
    Expired,
}

// ===========================================================================
// Serial classification + DSA-512 verify
// ===========================================================================

/// What `VerifyKey`'s out-parameters carry (`releaseLimited`,
/// `expirationDate`) regardless of signature validity —
/// `GetSerialExpirationDate` reads them even when the signature check
/// fails.
#[derive(Debug, Clone, Copy)]
pub struct KeyInfo {
    pub release_limited: bool,
    /// `0001-01-01` mirrors `DateTime.MinValue` (undecodable serial).
    pub expiration: NaiveDate,
}

enum SerialKind {
    /// XXXX-XXXX-XXXX-XXXX bypass: signature always "valid".
    Bypass,
    /// Base64 decoded; trailer decoded. Signature checked separately.
    Key {
        release_limited: bool,
        expiration: NaiveDate,
        signature: Vec<u8>,
    },
    /// Base64 decode failed or fewer than 2 trailer bytes (the specified would
    /// throw `IndexOutOfRange` on the latter; hostile input never
    /// crashes here).
    Bad,
}

fn bypass_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    // The pattern is a compile-time constant; it cannot fail to compile.
    RE.get_or_init(|| Regex::new(BYPASS_PATTERN).expect("bypass regex is a valid constant"))
}

/// A serial with paste artifacts removed. `Convert.FromBase64String`
/// ignores every char <= 0x20 — that includes VT (0x0B), which Rust's
/// `is_ascii_whitespace` misses. A serial pasted out of a PDF / web
/// page / rich-text email can also carry non-ASCII whitespace (NBSP,
/// ideographic space, ...), control characters, and the full shared
/// invisible set ([`crate::display_text`]): zero-width and bidi
/// format chars, the soft hyphen, tag chars, Hangul fillers, the
/// braille blank, variation selectors and the remaining
/// default-ignorables. A serial's alphabet (base64, or the bypass
/// pattern's `[A-Z0-9-]`) has no script spelling for any of those to
/// belong to — no serial char takes a variation selector or joins
/// with a ZWJ — so they are dropped unconditionally instead of
/// failing the decode as `Wrong`. Every visible char is kept, so a
/// lookalike from another script (a fullwidth letter, a Cyrillic
/// homoglyph, a typographic hyphen) still fails exactly as before,
/// and dropping artifacts cannot rescue an altered serial: the
/// signature bytes the decode yields are unchanged by their removal.
fn compact_serial(serial: &str) -> String {
    serial
        .chars()
        .filter(|c| {
            !c.is_whitespace()
                && !c.is_control()
                && !crate::display_text::is_invisible_or_contextual_blank(*c)
        })
        .collect()
}

/// Upper bound for one credential field, matching the register
/// form's paste cap: a real serial is well under a hundred
/// characters and a username is a name or email address. The
/// register path already rejects longer input, but a stored
/// record (hand-edited or sync-mangled `license.json`, up to the
/// store's multi-megabyte load cap) reached verification
/// uncapped — and verification runs repeatedly on the UI thread
/// (title, menu, compile gate), each time compacting, scanning
/// and base64-decoding the whole field. Over-cap stored
/// credentials are `Wrong` here exactly as the register form
/// reports them `Invalid`, so dialog and store agree.
pub const MAX_CREDENTIAL_CHARS: usize = 4096;

/// Whether a credential field is past [`MAX_CREDENTIAL_CHARS`].
/// Bounded scan: stops one char past the cap instead of counting
/// a multi-megabyte field on every verification.
fn credential_over_cap(field: &str) -> bool {
    field.chars().take(MAX_CREDENTIAL_CHARS + 1).count() > MAX_CREDENTIAL_CHARS
}

fn classify(serial: &str) -> SerialKind {
    if credential_over_cap(serial) {
        return SerialKind::Bad;
    }
    // Artifacts come out before either branch reads the serial, so
    // a bypass-pattern serial split by a line wrap or a zero-width
    // char classifies like the clean one instead of falling into
    // the base64 branch and failing on its dashes. This cannot
    // manufacture a bypass match out of a base64 serial: standard
    // base64 contains no `-`, and removal never inserts one.
    let compact = compact_serial(serial);
    // `Regex.IsMatch` — unanchored, same as the specified.
    if bypass_regex().is_match(&compact) {
        return SerialKind::Bypass;
    }
    // `.NET Convert.FromBase64String` also tolerates non-zero pad bits
    // (crafted-serial edge, documented L20e/L44); `STANDARD` rejects
    // them — accepted divergence.
    let Ok(bytes) = B64.decode(compact.as_bytes()) else {
        return SerialKind::Bad;
    };
    if bytes.len() < 2 {
        return SerialKind::Bad;
    }
    // Last two bytes big-endian: `array[num-2] << 8 | array[num-1]`.
    let v = ((bytes[bytes.len() - 2] as u32) << 8) | bytes[bytes.len() - 1] as u32;
    let release_limited = (v & 1) == 1;
    let months = v >> 1;
    let Some(expiration) = add_months_opt(EXPIRY_EPOCH, months).and_then(|d| d.pred_opt()) else {
        return SerialKind::Bad;
    };
    SerialKind::Key {
        release_limited,
        expiration,
        signature: bytes[..bytes.len() - 2].to_vec(),
    }
}

/// `VerifyKey(username, serial, pubkey, out releaseLimited, out
/// expirationDate)` — the out-parameter half (no expiry comparison).
pub fn verify_key_info(serial: &str) -> KeyInfo {
    match classify(serial) {
        SerialKind::Bypass => KeyInfo {
            release_limited: true,
            expiration: BYPASS_EXPIRATION,
        },
        SerialKind::Key {
            release_limited,
            expiration,
            ..
        } => KeyInfo {
            release_limited,
            expiration,
        },
        SerialKind::Bad => KeyInfo {
            release_limited: false,
            expiration: NO_EXPIRATION,
        },
    }
}

/// `VerifyKey(username, serial, pubkey)` → `VerifyResult`. `now` is the
/// wall clock; `release_reference` replaces the specified PE-linker timestamp
/// for release-limited serials.
pub fn verify_key_at(
    username: &str,
    serial: &str,
    now: NaiveDateTime,
    release_reference: NaiveDateTime,
) -> VerifyResult {
    let (release_limited, expiration, signature_valid) = match classify(serial) {
        SerialKind::Bypass => (true, BYPASS_EXPIRATION, true),
        SerialKind::Key {
            release_limited,
            expiration,
            signature,
        } => (
            release_limited,
            expiration,
            verify_signature(username.as_bytes(), &signature),
        ),
        SerialKind::Bad => return VerifyResult::Wrong,
    };
    if !signature_valid {
        return VerifyResult::Wrong;
    }
    let reference = if release_limited {
        release_reference
    } else {
        now
    };
    // `reference > expirationDate` — expiry is a midnight DateTime.
    match expiration.and_hms_opt(0, 0, 0) {
        Some(exp) if reference > exp => VerifyResult::Expired,
        Some(_) => VerifyResult::Ok,
        // Unreachable for real dates; expired is the safe answer.
        None => VerifyResult::Expired,
    }
}

/// Wall-clock [`verify_key_at`] — `now = Local::now()`, release-limited
/// serials anchored to [`build_date_time`].
pub fn verify_key(username: &str, serial: &str) -> VerifyResult {
    verify_key_at(
        username,
        serial,
        Local::now().naive_local(),
        build_date_time(),
    )
}

/// Whether a username is empty once whitespace, controls and
/// invisible/blank-placeholder chars outside their script context
/// (the shared set in [`crate::display_text`]) are set aside — a
/// field of nothing but tag chars, fillers, a braille blank, a
/// stray variation selector or bidi controls is empty in every
/// sense that matters, matching the register form's rule, even
/// though `trim` leaves it non-empty. Script-context spelling (a
/// flag tag sequence, braille spacing, a Hangul filler beside a
/// Hangul letter, a variation selector after a base, a joining
/// ZWNJ/ZWJ) counts as content, so a name spelled with those is
/// never gated away.
fn username_is_effectively_empty(email: &str) -> bool {
    cleaned_username(email).is_empty()
}

/// Username with paste artifacts removed — whitespace, controls and
/// invisible/blank-placeholder chars outside their script context
/// (the same set [`username_is_effectively_empty`] discounts, and
/// the register form's cleaned retry form). Script-context spelling
/// stays, so cleaning never decomposes a name spelled with it.
fn cleaned_username(email: &str) -> String {
    artifact_cleaned_username(email, false)
}

/// [`cleaned_username`] for a legitimately spaced name: artifacts
/// still come out, but whitespace is kept as one ASCII space per
/// run (an NBSP or tab pasted where the signed space belongs, or a
/// doubled space, normalises to that space) instead of deleting
/// the space and fusing the name into a different one. Leading and
/// trailing runs drop, like a trim.
fn spaced_cleaned_username(email: &str) -> String {
    artifact_cleaned_username(email, true)
}

fn artifact_cleaned_username(email: &str, keep_space: bool) -> String {
    let chars: Vec<char> = email.chars().collect();
    let keep_tag = crate::display_text::flag_tag_keep_mask(&chars);
    let mut out = String::with_capacity(email.len());
    for (i, c) in chars.iter().enumerate() {
        if c.is_whitespace() {
            if keep_space && !out.is_empty() && !out.ends_with(' ') {
                out.push(' ');
            }
            continue;
        }
        if c.is_control()
            || (!keep_tag[i]
                && crate::display_text::escapes_in_context(
                    *c,
                    i.checked_sub(1).map(|j| chars[j]),
                    chars.get(i + 1).copied(),
                    true,
                ))
        {
            continue;
        }
        out.push(*c);
    }
    if keep_space && out.ends_with(' ') {
        out.pop();
    }
    out
}

/// `LicenseChecker.VerifySerialNumber`: empty credentials are `Wrong`
/// before any crypto runs. Registration trims before persisting, but
/// a stored/imported record can still carry surrounding whitespace
/// (hand-edited license file, imported registry value) while the
/// signature is over the bare username — so a trimmed retry keeps
/// that user from being locked out. The same record can carry paste
/// artifacts in the username (a BOM or zero-width char copied into
/// the file/value) exactly as it can in the serial, which
/// [`compact_serial`] already strips — so the register form's
/// cleaned-username retry applies here too instead of reporting
/// `Wrong` for a serial that verifies under the bare name. A
/// legitimately spaced name needs the spaced variant of that
/// cleaning: deleting every whitespace char fuses it into a
/// different name, so artifacts come out while the real space is
/// kept (normalised from NBSP/tab/doubling). The exact form is
/// tried first, then trimmed, then cleaned, then spaced-cleaned,
/// and the first non-`Wrong` verdict stands (only one form can
/// carry the signature), making this a strict superset of the
/// exact check.
/// The empty gate counts an artifacts-only username or serial as
/// empty instead of letting the bypass pattern answer for it.
pub fn verify_credentials(email: &str, code: &str) -> VerifyResult {
    // Over-cap first: the empty checks below allocate per char,
    // which is exactly the work the cap exists to avoid on a
    // mangled stored record.
    if credential_over_cap(email) || credential_over_cap(code) {
        return VerifyResult::Wrong;
    }
    if username_is_effectively_empty(email) || compact_serial(code).is_empty() {
        return VerifyResult::Wrong;
    }
    let exact = verify_key(email, code);
    if exact != VerifyResult::Wrong {
        return exact;
    }
    let trimmed = email.trim();
    if trimmed != email {
        let result = verify_key(trimmed, code);
        if result != VerifyResult::Wrong {
            return result;
        }
    }
    let cleaned = cleaned_username(email);
    if cleaned != email && cleaned != trimmed {
        let result = verify_key(&cleaned, code);
        if result != VerifyResult::Wrong {
            return result;
        }
    }
    let spaced = spaced_cleaned_username(email);
    if spaced != email && spaced != trimmed && spaced != cleaned {
        return verify_key(&spaced, code);
    }
    VerifyResult::Wrong
}

/// `LicenseChecker.GetSerialExpirationDate()` — `None` mirrors C#
/// `DateTime.MinValue` (empty credentials). Release-limited serials
/// return the serial's own expiry; everything else returns
/// `now + 1 month` (the "1 year of free upgrades" window is one month
/// per call in the specified behaviour — implemented as-is).
pub fn serial_expiration_date(email: &str, code: &str) -> Option<NaiveDateTime> {
    // Over-cap counts as empty too, matching `verify_credentials`
    // (an over-cap serial must not fall through to the
    // non-release-limited `now + 1 month` answer).
    if credential_over_cap(email) || credential_over_cap(code) {
        return None;
    }
    // Whitespace- or artifacts-only counts as empty, matching
    // `verify_credentials`.
    if username_is_effectively_empty(email) || compact_serial(code).is_empty() {
        return None;
    }
    let info = verify_key_info(code);
    if info.release_limited {
        return info.expiration.and_hms_opt(0, 0, 0);
    }
    add_months_dt(Local::now().naive_local(), 1)
}

// ===========================================================================
// Build date (RetrieveLinkerTimestamp replacement)
// ===========================================================================

/// The C# anchors release-limited serials to the PE linker timestamp of
/// the calling assembly (`SerialGenerator.RetrieveLinkerTimestamp`).
/// This implementation reproduces the reference binary's anchor:
/// [`REFERENCE_PE_TIMESTAMP`] converted to local time with the specified
/// whole-hours-offset quirk — see [`reference_linker_timestamp_local`].
/// The anchor is deliberately a fixed constant, NOT this implementation's own
/// build time: the shipped product IS MacroRecorder 0.1.0, whose
/// assembly timestamp is exactly this value, so pinning it reproduces
/// the specified verdicts bit-for-bit. (A previous
/// `OPENRECORDER_BUILD_DATE` compile-time override was removed — the
/// C# has no such knob and it let a pre-2014 build date resurrect the
/// bypass serial.)
pub fn build_date_time() -> NaiveDateTime {
    reference_linker_timestamp_local()
}

/// `RetrieveLinkerTimestamp` for the reference binary. The C# builds a
/// `DateTime` of `1970-01-01 + TimeDateStamp` (UTC wall-clock fields,
/// `Kind=Unspecified`), looks up `TimeZone.CurrentTimeZone.GetUtcOffset`
/// treating those fields as LOCAL time, adds only the offset's whole
/// `.Hours` component, and returns the result as a local `DateTime`.
fn reference_linker_timestamp_local() -> NaiveDateTime {
    let utc_wall = NaiveDate::from_ymd_opt(1970, 1, 1)
        .and_then(|d| d.and_hms_opt(0, 0, 0))
        .map(|epoch| epoch + Duration::seconds(REFERENCE_PE_TIMESTAMP))
        .unwrap_or(NaiveDateTime::MIN);
    let offset_seconds = match Local.from_local_datetime(&utc_wall) {
        LocalResult::Single(dt) | LocalResult::Ambiguous(dt, _) => dt.offset().local_minus_utc(),
        // Local time skipped by a DST transition: the specified still returns
        // some offset; fall back to the offset at the true instant
        // (sub-hour difference at worst, and `.Hours` truncates anyway).
        LocalResult::None => DateTime::<Utc>::from_timestamp(REFERENCE_PE_TIMESTAMP, 0)
            .map(|u| u.with_timezone(&Local).offset().local_minus_utc())
            .unwrap_or(0),
    };
    // `TimeSpan.Hours` keeps only whole hours — truncates toward zero
    // for negative offsets (e.g. UTC-3:30 contributes -3h).
    utc_wall + Duration::hours(i64::from(offset_seconds / 3600))
}

// ===========================================================================
// DSA-512 parameters + signature verification
// ===========================================================================

struct DsaParams {
    p: BigUint,
    q: BigUint,
    g: BigUint,
    y: BigUint,
    /// Private exponent `<X>` — verify never uses it; tests mint real
    /// serials with it (it ships inside `PUBLIC_KEY_XML` already).
    #[cfg(test)]
    x: BigUint,
}

fn dsa_params() -> Option<&'static DsaParams> {
    static PARAMS: OnceLock<Option<DsaParams>> = OnceLock::new();
    PARAMS
        .get_or_init(|| {
            let field = |name: &str| -> Option<BigUint> {
                let open = format!("<{name}>");
                let close = format!("</{name}>");
                let start = PUBLIC_KEY_XML.find(&open)? + open.len();
                let end = PUBLIC_KEY_XML[start..].find(&close)? + start;
                B64.decode(&PUBLIC_KEY_XML.as_bytes()[start..end])
                    .ok()
                    .map(|b| BigUint::from_bytes_be(&b))
            };
            Some(DsaParams {
                p: field("P")?,
                q: field("Q")?,
                g: field("G")?,
                y: field("Y")?,
                #[cfg(test)]
                x: field("X")?,
            })
        })
        .as_ref()
}

/// `Encryption.VerifyData` — SHA-1 the message, DSA-verify `(r, s)`.
fn verify_signature(message: &[u8], signature: &[u8]) -> bool {
    let Some(params) = dsa_params() else {
        return false;
    };
    let digest = Sha1::digest(message);
    let z = BigUint::from_bytes_be(&digest);
    // P1363 first (the CryptoAPI format), DER as fallback.
    let mut candidates: Vec<(BigUint, BigUint)> = Vec::with_capacity(2);
    if signature.len() == P1363_SIGNATURE_LEN {
        let (r, s) = signature.split_at(P1363_FIELD_LEN);
        candidates.push((BigUint::from_bytes_be(r), BigUint::from_bytes_be(s)));
    }
    if let Some(pair) = parse_der_signature(signature) {
        candidates.push(pair);
    }
    candidates
        .iter()
        .any(|(r, s)| dsa_verify(&params.p, &params.q, &params.g, &params.y, &z, r, s))
}

/// IEEE P1363 fixed-width signature size for this key: `r || s`, each
/// `q`-sized (160-bit `q` → 20 bytes) = 40 bytes.
const P1363_FIELD_LEN: usize = 20;
const P1363_SIGNATURE_LEN: usize = P1363_FIELD_LEN * 2;

/// FIPS 186-2 DSA verify: `v = (g^u1 * y^u2 mod p) mod q == r` with
/// `u1 = z·w`, `u2 = r·w`, `w = s⁻¹ mod q`.
fn dsa_verify(
    p: &BigUint,
    q: &BigUint,
    g: &BigUint,
    y: &BigUint,
    z: &BigUint,
    r: &BigUint,
    s: &BigUint,
) -> bool {
    if r.is_zero() || s.is_zero() || r >= q || s >= q {
        return false;
    }
    let Some(w) = mod_inverse(s, q) else {
        return false;
    };
    let u1 = (z * &w) % q;
    let u2 = (r * &w) % q;
    let v = ((g.modpow(&u1, p) * y.modpow(&u2, p)) % p) % q;
    v == *r
}

/// Modular inverse via the extended Euclidean algorithm. `a`, `m`
/// positive; returns `None` when `gcd(a, m) != 1`.
fn mod_inverse(a: &BigUint, m: &BigUint) -> Option<BigUint> {
    // r/new_r walk remainders of (m, a); t/new_t track the coefficient
    // of `a`, so the surviving `t` satisfies `t*a ≡ gcd (mod m)`.
    let mut t = BigInt::zero();
    let mut new_t = BigInt::one();
    let mut r = BigInt::from_biguint(Sign::Plus, m.clone());
    let mut new_r = BigInt::from_biguint(Sign::Plus, a.clone());
    while !new_r.is_zero() {
        let quotient = &r / &new_r;
        let tmp = &t - &quotient * &new_t;
        t = new_t;
        new_t = tmp;
        let tmp = &r - &quotient * &new_r;
        r = new_r;
        new_r = tmp;
    }
    if r != BigInt::one() {
        return None;
    }
    let m_big = BigInt::from_biguint(Sign::Plus, m.clone());
    let mut residue = t % &m_big;
    if residue.sign() == Sign::Minus {
        residue += &m_big;
    }
    residue.to_biguint()
}

/// Minimal DER reader for `SEQUENCE { INTEGER r, INTEGER s }` — the
/// RFC 3279 signature shape. Returns `None` on any structural problem.
fn parse_der_signature(sig: &[u8]) -> Option<(BigUint, BigUint)> {
    fn read_len(b: &[u8], i: &mut usize) -> Option<usize> {
        let first = *b.get(*i)?;
        *i += 1;
        if first & 0x80 == 0 {
            return Some(first as usize);
        }
        let n = (first & 0x7f) as usize;
        if n == 0 || n > 4 {
            return None;
        }
        let mut len = 0usize;
        for _ in 0..n {
            len = len.checked_shl(8)? | (*b.get(*i)? as usize);
            *i += 1;
        }
        Some(len)
    }
    fn read_integer(b: &[u8], i: &mut usize) -> Option<BigUint> {
        if *b.get(*i)? != 0x02 {
            return None;
        }
        *i += 1;
        let len = read_len(b, i)?;
        if len == 0 {
            return None;
        }
        let end = i.checked_add(len)?;
        let bytes = b.get(*i..end)?;
        *i = end;
        Some(BigUint::from_bytes_be(bytes))
    }

    let mut i = 0usize;
    if *sig.get(i)? != 0x30 {
        return None;
    }
    i += 1;
    let seq_len = read_len(sig, &mut i)?;
    let seq_end = i.checked_add(seq_len)?;
    if seq_end != sig.len() {
        return None;
    }
    let r = read_integer(sig, &mut i)?;
    let s = read_integer(sig, &mut i)?;
    if i != seq_end {
        return None;
    }
    Some((r, s))
}

// ===========================================================================
// Date helpers (.NET AddMonths clamping compatibility)
// ===========================================================================

/// .NET `DateTime.AddMonths` on a date: clamps the day to the target
/// month's length (`Jan 31 + 1 month` -> `Feb 28/29`). Returns `None`
/// on year overflow.
fn add_months_opt(date: NaiveDate, months: u32) -> Option<NaiveDate> {
    let total = (date.year() as i64)
        .checked_mul(12)?
        .checked_add(i64::from(date.month()) - 1)?
        .checked_add(i64::from(months))?;
    let year = i32::try_from(total.div_euclid(12)).ok()?;
    let month = u32::try_from(total.rem_euclid(12)).ok()? + 1;
    let dim = days_in_month(year, month)?;
    let day = date.day().min(dim);
    NaiveDate::from_ymd_opt(year, month, day)
}

fn add_months_dt(dt: NaiveDateTime, months: u32) -> Option<NaiveDateTime> {
    add_months_opt(dt.date(), months).map(|d| d.and_time(dt.time()))
}

fn days_in_month(year: i32, month: u32) -> Option<u32> {
    let (ny, nm) = if month == 12 {
        (year.checked_add(1)?, 1)
    } else {
        (year, month + 1)
    };
    NaiveDate::from_ymd_opt(ny, nm, 1)?
        .pred_opt()
        .map(|d| d.day())
}

// ===========================================================================
// Trial marker (LicenseChecker.GetTrialDaysLeft)
// ===========================================================================

fn trial_dir() -> Option<PathBuf> {
    // A relative result (relative `HOME`, no absolute XDG data
    // home) counts as missing: accepting it would create the
    // trial marker under the launch cwd, restarting the trial
    // from every new directory.
    settings_store::absolute_base_dir(directories::BaseDirs::new().map(|b| {
        b.data_local_dir()
            .join("Microsoft.Windows")
            .join("Installer")
            .join(TRIAL_APP_GUID)
    }))
}

/// Legacy marker dir used by earlier builds before the reference-path fix
/// (`<config>/OpenMacroRecorder/.trial`).
fn legacy_trial_dir() -> Option<PathBuf> {
    settings_store::config_dir().map(|d| d.join(TRIAL_DIR_NAME))
}

/// `GetTrialDaysLeft(trialDays)` against the real config dir.
///
/// Panics when the trial marker cannot be created or no config dir can
/// be resolved — the specified `Directory.CreateDirectory`/`File.CreateText`
/// throws out of `GetTrialDaysLeft` → `TrialForm` ctor → `Program.Main`
/// catch → `ExceptionForm` + exit. `panic!` routes through the same
/// fatal boundary (`dialog_shell` installs the ExceptionForm panic
/// path); silently granting a fresh trial on IO failure would let an
/// unwritable config dir bypass expiry entirely. The exception is
/// a failure the app cannot heal: permission damage outside the
/// app-owned leaf — a symlinked leaf's target or an ancestor,
/// never chmod-ed (the target may be an unrelated directory
/// linked in), so that damage cannot be healed the way a real
/// app-owned leaf's can — or a read-only/full filesystem, a
/// symlink loop, an over-long path, or an I/O error. The trial
/// then reads as expired instead of panicking startup on every
/// launch — see [`trial_days_left_in`].
pub fn trial_days_left(trial_days: i32) -> i32 {
    // When the primary location is unresolvable (e.g. relative
    // `HOME` but an absolute `XDG_CONFIG_HOME`), the legacy
    // config-dir location still gives an honest marker instead
    // of the fatal no-directory path below.
    match trial_dir().or_else(legacy_trial_dir) {
        Some(dir) => {
            // Port-migration continuity: an install whose marker still
            // lives at the legacy `<config>/.../.trial/config.ini`
            // keeps it (the reference path never existed for it). Only
            // consulted while the reference-path marker is absent.
            let dir = match legacy_trial_dir() {
                Some(legacy)
                    if !dir.join(TRIAL_MARKER_NAME).is_file()
                        && legacy.join(TRIAL_MARKER_NAME).is_file() =>
                {
                    legacy
                }
                _ => dir,
            };
            trial_days_left_in(&dir, trial_days, Local::now().naive_local())
        }
        // `Environment.GetFolderPath(LocalApplicationData)` failure
        // leaves the specified with a relative path whose CreateDirectory
        // throws; with no config location at all there is no honest
        // trial answer — fatal like the specified behaviour.
        None => panic!("GetTrialDaysLeft: no local application data directory"),
    }
}

/// `DirectoryInfo.Attributes = Hidden | Directory` — Windows-only;
/// off Windows the marker dir simply isn't dot-hidden (accepted —
/// `GetTrialDaysLeft`'s `Attributes` set is itself Windows-only).
#[cfg(windows)]
fn mark_dir_hidden(dir: &Path) {
    use std::os::windows::ffi::OsStrExt;
    use windows::core::PCWSTR;
    use windows::Win32::Storage::FileSystem::{
        SetFileAttributesW, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_HIDDEN,
        FILE_FLAGS_AND_ATTRIBUTES,
    };
    let wide: Vec<u16> = dir
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    // SAFETY: `wide` is NUL-terminated and outlives the call.
    unsafe {
        let _ = SetFileAttributesW(
            PCWSTR(wide.as_ptr()),
            FILE_FLAGS_AND_ATTRIBUTES(FILE_ATTRIBUTE_HIDDEN.0 | FILE_ATTRIBUTE_DIRECTORY.0),
        );
    }
}

#[cfg(not(windows))]
fn mark_dir_hidden(_dir: &Path) {}

/// Best-effort fsync of one directory, following the sibling
/// stores' parent-directory sync: on unix a newly created entry is
/// only durable once its containing directory is synced, so a
/// power loss cannot roll the entry back. A sync failure must not
/// fail the caller — the entry already landed. Off unix there is
/// no directory handle to sync this way; the marker file's own
/// `sync_all` still flushes its data and metadata.
fn sync_dir_best_effort(dir: &Path) {
    #[cfg(unix)]
    {
        if let Ok(dir_file) = settings_store::open_directory(dir) {
            let _ = dir_file.sync_all();
        }
    }
    #[cfg(not(unix))]
    let _ = dir;
}

/// Sync `dir` and each ancestor up to and including `ceiling`
/// (the deepest directory that already existed before this run
/// created the marker chain, so every entry created since is
/// covered without syncing the whole path to the root).
fn sync_dir_chain(dir: &Path, ceiling: Option<&Path>, sync_dir: &mut dyn FnMut(&Path)) {
    for ancestor in dir.ancestors() {
        if !ancestor.as_os_str().is_empty() {
            sync_dir(ancestor);
        }
        if ceiling == Some(ancestor) {
            break;
        }
    }
}

/// Strip every group/other bit from the app-created trial
/// ancestors (`Microsoft.Windows` and its `Installer` child)
/// on unix, best-effort.
///
/// Fresh ancestors are created owner-only, but a chain an
/// older build created can still be `0755` (or `0777` under
/// a loose umask): write access to `Installer` lets another
/// local user rename or delete the owner-only leaf inside
/// it -- marker and all -- and restart the trial, write
/// access to `Microsoft.Windows` does the same one level
/// up, and mere traverse access lets them stat the leaf,
/// whose timestamps are trial state. Only the exact
/// reference chain above the GUID leaf is touched, only
/// real directories owned by the effective user, and only
/// the group/other bits are removed (owner and special
/// bits are preserved). A symlinked
/// `Microsoft.Windows` skips the whole chain (its target may
/// be unrelated); a symlinked `Installer` skips only itself.
/// The chmod goes through an opened fd whose identity is
/// re-checked against the named entry, like the leaf
/// tightening; an ancestor with no owner read bit cannot be
/// opened, so that case chmods the named entry under the
/// same guards, re-checked immediately before.
fn tighten_trial_ancestors_owner_only(dir: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        if dir.file_name() != Some(std::ffi::OsStr::new(TRIAL_APP_GUID)) {
            return;
        }
        let Some(installer) = dir.parent() else {
            return;
        };
        if installer.file_name() != Some(std::ffi::OsStr::new("Installer")) {
            return;
        }
        let Some(chain) = installer.parent() else {
            return;
        };
        if chain.file_name() != Some(std::ffi::OsStr::new("Microsoft.Windows")) {
            return;
        }
        // A symlinked (or non-directory) chain root means the
        // directories below it may be unrelated: touch nothing.
        match fs::symlink_metadata(chain) {
            Ok(md) if md.file_type().is_dir() => {}
            _ => return,
        }
        // SAFETY: geteuid has no preconditions.
        let euid = unsafe { libc::geteuid() };
        for ancestor in [installer, chain] {
            let Ok(named) = fs::symlink_metadata(ancestor) else {
                continue;
            };
            if !named.file_type().is_dir() || named.uid() != euid {
                continue;
            }
            let mode = named.permissions().mode() & 0o7777;
            if mode & 0o077 == 0 {
                continue;
            }
            match settings_store::open_directory(ancestor) {
                Ok(opened) => {
                    if let Ok(current) = opened.metadata() {
                        if current.dev() == named.dev()
                            && current.ino() == named.ino()
                            && current.uid() == named.uid()
                        {
                            let current_mode = current.permissions().mode() & 0o7777;
                            if current_mode & 0o077 != 0 {
                                let _ = opened.set_permissions(fs::Permissions::from_mode(
                                    current_mode & !0o077,
                                ));
                            }
                        }
                    }
                }
                Err(_) => {
                    if let Ok(rechecked) = fs::symlink_metadata(ancestor) {
                        let rechecked_mode = rechecked.permissions().mode() & 0o7777;
                        if rechecked.file_type().is_dir()
                            && rechecked.uid() == euid
                            && rechecked.dev() == named.dev()
                            && rechecked.ino() == named.ino()
                            && rechecked_mode & 0o077 != 0
                        {
                            let _ = fs::set_permissions(
                                ancestor,
                                fs::Permissions::from_mode(rechecked_mode & !0o077),
                            );
                        }
                    }
                }
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = dir;
    }
}

/// Open an already-existing marker for the best-effort sync,
/// stripping its group/other permission bits on unix first.
///
/// Only fresh markers were created `0600`; a marker an older
/// build left `0644`/`0666` kept that mode forever, so wherever
/// the leaf directory could not be tightened (a symlinked leaf
/// keeps its target's mode) another local user could still
/// reach — and with `0666`, write — the marker whose
/// timestamps are the trial state. The tightening mirrors the
/// leaf directory's guards: best-effort, owner bits preserved
/// (a read-only marker stays read-only), and only for a real
/// regular file owned by the effective user — never through a
/// symlink and never a hard-linked marker, whose other name is
/// not ours to chmod. The chmod goes through the opened fd,
/// whose identity is re-checked against the named entry, so a
/// swap between the check and the chmod cannot redirect it;
/// `O_NONBLOCK` keeps a swap to a FIFO from blocking the open
/// (the caller already proved a regular file, but only a
/// moment ago). A marker with no owner read/write bit (say
/// `0066`) cannot be opened at all, so fd-only tightening
/// would leave exactly that marker group/world-accessible
/// forever; the owner can still chmod it by path, so that
/// one case chmods the named entry instead — guards
/// re-checked immediately before, identity verified after,
/// and a swapper would need write access to the containing
/// directory, where they could already replace the marker
/// outright. Content and timestamps are untouched: neither
/// open mode truncates, and chmod moves neither mtime nor
/// birth time; the trial timestamps are read by stat, so a
/// marker tightened to `0000` still answers on later runs.
fn open_existing_trial_marker(target: &Path) -> Option<fs::File> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
        let open = |write: bool| {
            let mut opts = fs::OpenOptions::new();
            if write {
                opts.write(true);
            } else {
                opts.read(true);
            }
            opts.custom_flags(libc::O_NONBLOCK).open(target)
        };
        // The guards every tightening path shares: a real
        // regular file, ours, with no other name.
        let guarded = |named: &fs::Metadata| {
            // SAFETY: geteuid has no preconditions.
            named.file_type().is_file()
                && named.uid() == unsafe { libc::geteuid() }
                && named.nlink() == 1
        };
        // Read first (the historical sync open); a write-only
        // marker still opens for the sync and the tightening.
        let opened = match open(false).or_else(|_| open(true)) {
            Ok(opened) => opened,
            Err(_) => {
                // Unopenable (no owner read/write bit, or a
                // transient failure): no fd to sync or chmod
                // through, but the owner can still chmod the
                // named entry, so a `0066` marker does not
                // stay group/world-writable forever.
                if let Ok(named) = fs::symlink_metadata(target) {
                    let mode = named.permissions().mode() & 0o777;
                    if guarded(&named) && mode & 0o077 != 0 {
                        // Re-check the named entry immediately
                        // before the path chmod, and verify the
                        // same file is there afterwards.
                        if let Ok(rechecked) = fs::symlink_metadata(target) {
                            if guarded(&rechecked)
                                && rechecked.dev() == named.dev()
                                && rechecked.ino() == named.ino()
                            {
                                let _ = fs::set_permissions(
                                    target,
                                    fs::Permissions::from_mode(mode & 0o700),
                                );
                            }
                        }
                    }
                }
                return None;
            }
        };
        if let Ok(named) = fs::symlink_metadata(target) {
            if guarded(&named) {
                if let Ok(current) = opened.metadata() {
                    if current.dev() == named.dev()
                        && current.ino() == named.ino()
                        && current.uid() == named.uid()
                    {
                        let mode = current.permissions().mode() & 0o777;
                        if mode & 0o077 != 0 {
                            let _ =
                                opened.set_permissions(fs::Permissions::from_mode(mode & 0o700));
                        }
                    }
                }
            }
        }
        Some(opened)
    }
    #[cfg(not(unix))]
    {
        fs::File::open(target).ok()
    }
}

/// Make the trial marker at `file` (inside `dir`) exist durably.
///
/// The marker's creation timestamps ARE the trial state, so
/// creation must survive a crash or power loss: a marker that
/// vanishes on reboot restarts the trial from a fresh full term.
/// The plain truncating write this replaces synced nothing — the
/// file data, the file's directory entry, and the entries of any
/// directories created for it could all roll back together.
///
/// - Creation is exclusive (`create_new`): two processes racing
///   the first launch cannot truncate/rewrite each other's
///   marker and move the mtime-fallback trial start. The loser
///   treats the winner's marker as existing and never rewrites
///   it (content is never read; an empty or torn marker still
///   carries the start timestamps, the safe direction).
/// - A newly created marker is written and `sync_all`-ed before
///   success, like the sibling atomic stores; a sync failure is
///   an error, not a silently non-durable trial grant. The
///   containing directory chain is then synced best-effort up
///   to `ceiling`.
/// - An already-existing marker (including one created by an
///   older build that never synced) is synced best-effort so
///   this run makes it durable, but a sync failure there must
///   not break a launch that previously worked.
/// - A non-regular marker (directory, FIFO, device, socket —
///   including through a symlink) errors without opening it: a
///   truncating write on a FIFO would block until a reader
///   appears, hanging startup before the trial gate.
/// - A dangling symlink keeps its link: the target is created
///   exclusively instead, as a plain write through the link
///   would have created it, and the target's directory is
///   synced as well.
/// - Unix modes cap what a loose umask could grant: a fresh
///   marker is created `0600`, its leaf directory `0700` and
///   the app-created ancestors above it owner-only too (see
///   [`trial_days_left_in`]) — a group/world-writable marker
///   directory would let another local user delete the
///   marker and restart the trial, and a traversable one
///   lets them stat the leaf. A pre-existing marker is
///   never rewritten,
///   but its group/other bits are stripped best-effort (see
///   [`open_existing_trial_marker`]), as a pre-existing
///   app-owned leaf directory is tightened best-effort.
fn ensure_trial_marker(dir: &Path, file: &Path, ceiling: Option<&Path>) -> io::Result<()> {
    ensure_trial_marker_with(
        dir,
        file,
        ceiling,
        &mut |f| f.sync_all(),
        &mut sync_dir_best_effort,
    )
}

/// [`ensure_trial_marker`] with the file/dir syncs injected, so
/// tests can observe the sync order and fail a sync without a
/// power cut. `dir` must already exist.
fn ensure_trial_marker_with(
    dir: &Path,
    file: &Path,
    ceiling: Option<&Path>,
    sync_file: &mut dyn FnMut(&fs::File) -> io::Result<()>,
    sync_dir: &mut dyn FnMut(&Path),
) -> io::Result<()> {
    // Bounded retries for a marker that vanishes mid-check or a
    // chain of dangling symlinks; each pass either creates the
    // marker, accepts an existing one, follows one link, or
    // errors.
    let mut target = file.to_path_buf();
    for _ in 0..16 {
        let mut opts = fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        match opts.open(&target) {
            Ok(mut created) => {
                // On a write/sync failure the partial marker is
                // left in place: its timestamps already pin the
                // trial start, and removing it would let the
                // next launch restart the clock.
                created.write_all(TRIAL_MARKER_CONTENT.as_bytes())?;
                sync_file(&created)?;
                drop(created);
                sync_dir_chain(dir, ceiling, sync_dir);
                if target != file {
                    if let Some(parent) = target.parent() {
                        sync_dir_chain(parent, parent.parent(), sync_dir);
                    }
                }
                return Ok(());
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                match fs::metadata(&target) {
                    Ok(md) if md.is_file() => {
                        // Existing marker (or the race winner's):
                        // never rewrite it; tighten its mode and
                        // make it durable, both best-effort.
                        if let Some(existing) = open_existing_trial_marker(&target) {
                            let _ = sync_file(&existing);
                        }
                        sync_dir_chain(dir, ceiling, sync_dir);
                        if target != file {
                            if let Some(parent) = target.parent() {
                                sync_dir_chain(parent, parent.parent(), sync_dir);
                            }
                        }
                        return Ok(());
                    }
                    Ok(_) => {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidInput,
                            "not a regular file",
                        ));
                    }
                    Err(stat_err) => match fs::symlink_metadata(&target) {
                        Ok(md) if md.file_type().is_symlink() => {
                            let link = fs::read_link(&target)?;
                            let resolved = if link.is_absolute() {
                                link
                            } else {
                                target.parent().map(|p| p.join(&link)).unwrap_or(link)
                            };
                            if resolved == target {
                                return Err(stat_err);
                            }
                            target = resolved;
                        }
                        // Exists but cannot be stat-ed (e.g. a
                        // directory without execute permission):
                        // fatal, as the write it replaces was.
                        Ok(_) => return Err(stat_err),
                        // Vanished between create and stat: retry.
                        Err(_) => continue,
                    },
                }
            }
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::InvalidInput,
        "trial marker path did not settle",
    ))
}

/// Whether a trial-marker failure is an unhealable condition
/// of the environment rather than a shape the specified
/// behaviour treats as fatal: permission damage outside the
/// app-owned leaf, a read-only filesystem (EROFS — a config
/// home on a read-only mount, with the leaf or marker still
/// to create), a full filesystem or exceeded quota
/// (ENOSPC/EDQUOT, including the fresh marker's write/sync),
/// a symlink loop (ELOOP), an over-long path component
/// (ENAMETOOLONG), a stale network handle, a file-size limit,
/// or a plain I/O error (EIO). None of these can be healed
/// by the app; each would otherwise panic every launch
/// with no in-app recovery — not even entering a license —
/// and degrading grants nothing: the trial reads as
/// expired, and fixing
/// the condition resumes the real answer. Shape errors stay
/// fatal, as specified: a regular file where the leaf must
/// be (`AlreadyExists`), a non-regular marker
/// (`InvalidInput`), a missing path (`NotFound`).
fn trial_error_degrades(e: &io::Error) -> bool {
    use io::ErrorKind;
    if matches!(
        e.kind(),
        ErrorKind::PermissionDenied
            | ErrorKind::ReadOnlyFilesystem
            | ErrorKind::StorageFull
            | ErrorKind::QuotaExceeded
            | ErrorKind::InvalidFilename
            | ErrorKind::StaleNetworkFileHandle
            | ErrorKind::FileTooLarge
    ) {
        return true;
    }
    // ELOOP and EIO have no stable `ErrorKind` name to match
    // (their kinds exist but are unstable to name), so match
    // the raw codes on unix.
    #[cfg(unix)]
    if matches!(e.raw_os_error(), Some(libc::ELOOP) | Some(libc::EIO)) {
        return true;
    }
    false
}

/// A leaf that is itself a symlink loop: `create_dir_all`
/// masks the ELOOP as `AlreadyExists` (the link exists, but
/// is not a directory), which [`trial_error_degrades`]
/// deliberately keeps fatal for a regular file occupying the
/// leaf. Classify the loop by what is actually there; a
/// swap between the failed create and this check can at
/// worst pick the expired answer over the panic, never a
/// fresh grant.
fn trial_leaf_is_symlink_loop(dir: &Path) -> bool {
    #[cfg(unix)]
    {
        fs::symlink_metadata(dir)
            .map(|md| md.file_type().is_symlink())
            .unwrap_or(false)
            && matches!(
                fs::metadata(dir),
                Err(e) if e.raw_os_error() == Some(libc::ELOOP)
            )
    }
    #[cfg(not(unix))]
    {
        let _ = dir;
        false
    }
}

/// The degraded answer for a failure the app cannot heal
/// (see [`trial_error_degrades`]): an expired trial, with a
/// warning naming the leaf (see [`trial_days_left_in`]).
fn trial_unavailable_degraded(dir: &Path, file: &Path, e: &io::Error) -> i32 {
    crate::err_line!(
        "openrecorder: warning: trial marker {} could not be \
         created or reached through the trial directory {} \
         ({e}); treating the trial as expired — fix the \
         permissions, read-only filesystem, or free space \
         affecting the trial directory or its parents, or \
         enter a license",
        file.display(),
        dir.display()
    );
    0
}

/// Core of `GetTrialDaysLeft`, filesystem-injectable for tests.
///
/// C# quirks preserved:
/// - the marker `config.ini` (+ its hidden dir) is created on first
///   call; trial start = `min(file creation, dir creation)`;
/// - the clock-rollback guard compares `Now.Date` (today at midnight)
///   against the FILE creation minus one day WITH time-of-day kept
///   (the specified uses `creationTime`, the file timestamp — not the min —
///   here);
/// - remaining days = whole days of `(start + trialDays) - Now`
///   (`TimeSpan.Days` truncation == `num_days`).
///
/// Failure semantics: `Directory.CreateDirectory`/`File.CreateText`
/// failures panic (the specified behaviour throws → ExceptionForm). Timestamp
/// reads never throw in the specified — missing/unreadable paths yield the
/// 1601-01-01 file-time floor, i.e. a long-expired trial, never a
/// fresh one. The degraded case is a failure the app cannot
/// heal ([`trial_error_degrades`]): permission damage the
/// leaf healing cannot fix — a symlinked leaf's target is
/// never chmod-ed (the link is followed, a dotfiles-managed
/// relocation, but the target may be unrelated), and neither
/// is an ancestor, so a target or ancestor that lost owner
/// write (no leaf/marker yet) or owner execute (leaf/marker
/// unreachable) cannot be healed like a real app-owned leaf —
/// and likewise a read-only or full filesystem, a symlink
/// loop, an over-long path, or an I/O error while creating
/// the leaf or marker. Panicking would brick every launch
/// with no in-app recovery — not even entering a license.
/// It reads as an expired trial (the safe direction, like
/// the timestamp floor: never a fresh grant an unwritable
/// leaf could renew), with a warning naming the leaf; modes
/// and any existing marker are untouched, so fixing the
/// condition resumes the real answer. Shape failures keep
/// the fatal boundary.
fn trial_days_left_in(dir: &Path, trial_days: i32, now: NaiveDateTime) -> i32 {
    let file = dir.join(TRIAL_MARKER_NAME);
    // `File.Exists` is false for directories — `Path::exists` is
    // not; the marker ensure below still attempts creation for a
    // directory named `config.ini` and fails on it, as a plain
    // create would.
    // C# only sets `Attributes = Hidden | Directory` inside
    // `if (!Directory.Exists(text))` before CreateDirectory — a
    // pre-existing trial dir keeps its attributes.
    let dir_preexisting = dir.exists();
    // Deepest ancestor that already exists: after creation, the
    // directory chain is synced up to here so every entry this
    // run created (marker, its dir, any missing parents) is
    // durable. A pre-existing marker dir syncs itself and its
    // parent, making an older build's unsynced marker durable.
    let ceiling = if dir_preexisting {
        dir.parent().map(Path::to_path_buf)
    } else {
        dir.ancestors()
            .skip(1)
            .find(|a| a.exists())
            .map(Path::to_path_buf)
    };
    // A legacy app-created ancestor chain left group/world-
    // accessible would let another local user rename/delete
    // the leaf below it, or traverse in and stat it; strip
    // those bits first (best-effort, exact chain only -- see
    // [`tighten_trial_ancestors_owner_only`]).
    tighten_trial_ancestors_owner_only(dir);
    // Owner-only leaf on unix (fresh `0700`; a wide-open
    // GUID/`.trial` leaf an older build left at `0755` is
    // tightened best-effort when it is a real directory owned
    // by us — never through a symlink, never an unrelated
    // directory — and a leaf that lost its owner execute bit
    // has it restored, so permission damage degrades to a
    // healed leaf instead of a startup panic), and the exact
    // app-created ancestor chain is created owner-only too
    // (other ancestors capped at `0755`). A read-only leaf
    // stays read-only while its marker exists, but with no
    // marker inside it
    // the owner write bit is restored too, or the marker
    // create below would panic startup on every launch. A
    // symlinked leaf is never healed (its target may be
    // unrelated), and neither is an ancestor; permission
    // damage there degrades to an expired trial instead. The
    // marker's timestamps are the trial state, so another
    // local user must not be able to traverse in and reach
    // it, exactly like the config directory's stores.
    // Only the exact reference chain's ancestors are ours to
    // create owner-only; a `.trial` leaf (already inside the
    // owner-only config dir) or any other shape keeps the
    // generic capped ancestors.
    let owned_ancestors: &[&str] = if dir.file_name() == Some(std::ffi::OsStr::new(TRIAL_APP_GUID))
        && dir.parent().and_then(Path::file_name) == Some(std::ffi::OsStr::new("Installer"))
        && dir
            .parent()
            .and_then(Path::parent)
            .and_then(Path::file_name)
            == Some(std::ffi::OsStr::new("Microsoft.Windows"))
    {
        &["Installer", "Microsoft.Windows"]
    } else {
        &[]
    };
    if let Err(e) = settings_store::ensure_owner_only_dir_with_owned_ancestors(
        dir,
        &[TRIAL_APP_GUID, TRIAL_DIR_NAME],
        owned_ancestors,
    ) {
        // An ancestor without owner execute makes even stat-ing
        // the leaf answer EACCES, and one without owner write
        // makes creating a missing leaf answer EACCES; neither
        // is ours to chmod. The same holds for a read-only or
        // full filesystem under a missing leaf, a symlink loop
        // at or above the leaf, and an over-long leaf path:
        // degrade instead of panicking.
        if trial_error_degrades(&e) || trial_leaf_is_symlink_loop(dir) {
            return trial_unavailable_degraded(dir, &file, &e);
        }
        panic!(
            "GetTrialDaysLeft: Directory.CreateDirectory({}): {e}",
            dir.display()
        );
    }
    // Again after creation, so an ancestor a concurrent
    // creator minted wide-open in the meantime is tightened
    // in this run too (fresh ones are already owner-only).
    tighten_trial_ancestors_owner_only(dir);
    settings_store::restore_owner_write_for_missing_entry(
        dir,
        &[TRIAL_APP_GUID, TRIAL_DIR_NAME],
        TRIAL_MARKER_NAME,
    );
    if !dir_preexisting {
        mark_dir_hidden(dir);
    }
    if let Err(e) = ensure_trial_marker(dir, &file, ceiling.as_deref()) {
        // Any unhealable failure left after the leaf healing —
        // a symlinked leaf's target, an ancestor, a directory
        // another user owns, a read-only or full filesystem
        // with no marker yet, a marker symlink loop — degrades
        // the same way. An existing marker needs no write, so
        // it keeps answering on a read-only filesystem.
        if trial_error_degrades(&e) {
            return trial_unavailable_degraded(dir, &file, &e);
        }
        panic!("GetTrialDaysLeft: File.CreateText({}): {e}", file.display());
    }
    let file_ct = creation_local_or_floor(&file);
    let dir_ct = creation_local_or_floor(dir);
    let start = file_ct.min(dir_ct);
    // Rollback guard — `creationTime` is the FILE timestamp.
    let guard_base = file_ct;
    // `DateTime.Now.Date < creationTime.AddDays(-1.0)`: the left side
    // is today at 00:00; the right side is the file timestamp minus
    // 24h WITH its time-of-day preserved, so the threshold sits up to
    // ~24h earlier than a date-only comparison would place it.
    let today_midnight = now.date().and_time(NaiveTime::MIN);
    // Checked: a marker timestamp at the very bottom of the
    // representable range must read as long-expired below, not
    // panic on the guard subtraction.
    if let Some(guard_threshold) = guard_base.checked_sub_signed(Duration::days(1)) {
        if today_midnight < guard_threshold {
            return 0;
        }
    }
    // `trial_days` is caller-supplied; saturate instead of overflowing
    // `NaiveDateTime` addition on extreme values.
    let Some(end) = start.checked_add_signed(Duration::days(i64::from(trial_days))) else {
        return if trial_days >= 0 { i32::MAX } else { i32::MIN };
    };
    end.signed_duration_since(now)
        .num_days()
        .clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32
}

/// `File.GetCreationTime`/`Directory.GetCreationTime` equivalent:
/// birth time where the platform exposes it, mtime as fallback (the
/// marker is write-once so mtime ≈ creation). `None` when the metadata
/// cannot be read — the specified returns the 1601-01-01 file-time floor in
/// that case rather than throwing.
fn creation_local(path: &Path) -> Option<NaiveDateTime> {
    let md = fs::metadata(path).ok()?;
    pick_creation_local(md.created().ok(), md.modified().ok())
}

/// Pick the trial-start instant from a marker's birth/mtime pair.
///
/// Birth time wins when it is a real timestamp (touching the
/// write-once marker must not move the start), but two zero
/// sentinels count as "no birth time recorded" rather than as
/// the trial start: statx `btime` 0 (exactly the Unix epoch —
/// a zero create-time field, or a server that carries no
/// creation time) and a zero FILETIME (1601-01-01 UTC, e.g. a
/// redirected profile on such a share). Trusting either would
/// expire a fresh trial on its first launch; the mtime — the
/// same fallback used when birth time is unsupported — is the
/// creation instant of the write-once marker. A genuinely
/// pre-epoch birth time is not a sentinel and is kept. A
/// timestamp outside chrono's range (corrupt/far-future
/// filesystem metadata) likewise falls back instead of
/// panicking in the conversion; with nothing usable the
/// result is `None` and the caller applies the expired floor.
fn pick_creation_local(
    created: Option<std::time::SystemTime>,
    modified: Option<std::time::SystemTime>,
) -> Option<NaiveDateTime> {
    created
        .and_then(usable_birth_local)
        .or_else(|| modified.and_then(system_time_local))
}

/// [`system_time_local`] for a birth time, rejecting the zero
/// sentinels described on [`pick_creation_local`].
fn usable_birth_local(st: std::time::SystemTime) -> Option<NaiveDateTime> {
    use std::time::{Duration as StdDuration, UNIX_EPOCH};
    let zero_filetime = UNIX_EPOCH - StdDuration::from_secs(11_644_473_600);
    if st == UNIX_EPOCH || st == zero_filetime {
        return None;
    }
    system_time_local(st)
}

/// Checked `SystemTime` -> local naive conversion:
/// `DateTime::<Utc>::from` unwraps internally and panics on a
/// timestamp outside chrono's range.
fn system_time_local(st: std::time::SystemTime) -> Option<NaiveDateTime> {
    use std::time::UNIX_EPOCH;
    let (sec, nsec) = match st.duration_since(UNIX_EPOCH) {
        Ok(dur) => (i64::try_from(dur.as_secs()).ok()?, dur.subsec_nanos()),
        Err(e) => {
            let dur = e.duration();
            let sec = i64::try_from(dur.as_secs()).ok()?;
            let nsec = dur.subsec_nanos();
            if nsec == 0 {
                (sec.checked_neg()?, 0)
            } else {
                (sec.checked_neg()?.checked_sub(1)?, 1_000_000_000 - nsec)
            }
        }
    };
    Utc.timestamp_opt(sec, nsec)
        .single()
        .map(|dt| dt.with_timezone(&Local).naive_local())
}

/// [`creation_local`] with the .NET missing/unreadable-path floor:
/// `GetCreationTime` yields 1601-01-01 local, which pushes the trial
/// start so far back that the trial reads as long expired — the safe
/// direction (never a fresh 40 days from an unreadable marker).
fn creation_local_or_floor(path: &Path) -> NaiveDateTime {
    creation_local(path).unwrap_or_else(|| {
        NaiveDate::from_ymd_opt(1601, 1, 1)
            .and_then(|d| d.and_hms_opt(0, 0, 0))
            .unwrap_or(NaiveDateTime::MIN)
    })
}

// ===========================================================================
// Tests
// ===========================================================================

#[cfg(test)]
mod tests {
    use super::*;

    fn ymd(y: i32, m: u32, d: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(y, m, d).unwrap()
    }
    fn dt(y: i32, m: u32, d: u32) -> NaiveDateTime {
        ymd(y, m, d).and_hms_opt(0, 0, 0).unwrap()
    }

    // ---------------- bypass serial ------------------------------------

    #[test]
    fn bypass_serial_is_release_limited_and_expired() {
        // Matches anywhere (unanchored like `Regex.IsMatch`).
        for serial in [
            "AAAA-BBBB-CCCC-DDDD".to_string(),
            "prefix-AAAA-1111-BBBB-2222-suffix".to_string(),
        ] {
            let info = verify_key_info(&serial);
            assert!(info.release_limited, "{serial}");
            assert_eq!(info.expiration, ymd(2014, 1, 31));
        }
        // Realistic build/reference dates are all past 2014 -> Expired.
        assert_eq!(
            verify_key_at(
                "user",
                "AAAA-BBBB-CCCC-DDDD",
                dt(2020, 1, 1),
                dt(2020, 1, 1)
            ),
            VerifyResult::Expired
        );
        // A pre-2014 reference would be OK — proves the branch math.
        assert_eq!(
            verify_key_at(
                "user",
                "AAAA-BBBB-CCCC-DDDD",
                dt(2013, 6, 1),
                dt(2013, 6, 1)
            ),
            VerifyResult::Ok
        );
        // Lowercase does NOT match the regex ([A-Z0-9] only) -> base64 path.
        assert!(!verify_key_info("aaaa-bbbb-cccc-dddd").release_limited);
    }

    // ---------------- serial decode / expiry math ----------------------

    #[test]
    fn trailer_decodes_release_limited_and_expiry() {
        // Junk signature bytes: verify_key_info still exposes the trailer.
        // v = 0 -> releaseLimited=false, expiry = 1999-12-31.
        let info = verify_key_info(&B64.encode([0xAAu8, 0xBB, 0x00, 0x00]));
        assert!(!info.release_limited);
        assert_eq!(info.expiration, ymd(1999, 12, 31));
        // v = 1 -> releaseLimited=true, v>>=1 = 0 -> same expiry.
        let info = verify_key_info(&B64.encode([0xAAu8, 0xBB, 0x00, 0x01]));
        assert!(info.release_limited);
        assert_eq!(info.expiration, ymd(1999, 12, 31));
        // v = 2 -> not limited, months=1 -> 2000-01-31.
        let info = verify_key_info(&B64.encode([0xAAu8, 0xBB, 0x00, 0x02]));
        assert!(!info.release_limited);
        assert_eq!(info.expiration, ymd(2000, 1, 31));
        // v = 25 -> limited, months=12 -> 2000-12-31.
        let info = verify_key_info(&B64.encode([0xAAu8, 0xBB, 0x00, 25]));
        assert!(info.release_limited);
        assert_eq!(info.expiration, ymd(2000, 12, 31));
        // Month rollover across the year boundary: v=27 -> months=13 ->
        // 2000-01-01 + 13 months - 1 day = 2001-01-31.
        let info = verify_key_info(&B64.encode([0xAAu8, 0xBB, 0x00, 27]));
        assert_eq!(info.expiration, ymd(2001, 1, 31));
    }

    #[test]
    fn malformed_serials_are_bad() {
        assert_eq!(verify_key_info("!!!not-base64!!!").expiration, ymd(1, 1, 1));
        assert_eq!(verify_key_info("").expiration, ymd(1, 1, 1));
        // One byte only -> no trailer.
        assert_eq!(
            verify_key_info(&B64.encode([0x00u8])).expiration,
            ymd(1, 1, 1)
        );
        // Whitespace is ignored like `Convert.FromBase64String`.
        let serial = B64.encode([0xAAu8, 0xBB, 0x00, 0x02]);
        let spaced = format!("{} {}", &serial[..4], &serial[4..]);
        assert_eq!(verify_key_info(&spaced).expiration, ymd(2000, 1, 31));
        // VT (0x0B) is <= 0x20 too — `is_ascii_whitespace` would have
        // kept it and broken the decode.
        let vt = format!("{}\u{0B}{}", &serial[..4], &serial[4..]);
        assert_eq!(verify_key_info(&vt).expiration, ymd(2000, 1, 31));
        // Bad signature bytes -> Wrong (never a panic).
        assert_eq!(
            verify_key_at(
                "u",
                &B64.encode(vec![0u8; 42]),
                dt(2020, 1, 1),
                dt(2020, 1, 1)
            ),
            VerifyResult::Wrong
        );
    }

    // ---------------- DSA math -------------------------------------------

    #[test]
    fn mod_inverse_basic() {
        let a = BigUint::from(3u32);
        let m = BigUint::from(11u32);
        let inv = mod_inverse(&a, &m).unwrap();
        assert_eq!((&a * &inv) % &m, BigUint::from(1u32));
        assert!(mod_inverse(&BigUint::from(2u32), &BigUint::from(4u32)).is_none());
    }

    /// Toy DSA group with a real order-q subgroup: p = 47 (prime),
    /// q = 23 (prime, q | p-1), g = 2 has order 23 mod 47. Proves the
    /// verify equation end-to-end without needing 512-bit params.
    #[test]
    fn dsa_verify_toy_group_roundtrip() {
        let p = BigUint::from(47u32);
        let q = BigUint::from(23u32);
        let g = BigUint::from(2u32);
        let x = BigUint::from(7u32);
        let y = g.modpow(&x, &p);

        // Deterministic k sweep until r,s are non-degenerate.
        let z = BigUint::from(1234u32) % &q;
        let mut signed = None;
        for k_val in 1u32..30 {
            let k = BigUint::from(k_val);
            let Some(kinv) = mod_inverse(&k, &q) else {
                continue;
            };
            let r = (g.modpow(&k, &p) % &p) % &q;
            if r.is_zero() {
                continue;
            }
            let s = (&kinv * ((&z + &x * &r) % &q)) % &q;
            if s.is_zero() {
                continue;
            }
            signed = Some((r, s));
            break;
        }
        let (r, s) = signed.expect("toy group must produce a signature");
        assert!(dsa_verify(&p, &q, &g, &y, &z, &r, &s));
        // Wrong message hash fails.
        assert!(!dsa_verify(
            &p,
            &q,
            &g,
            &y,
            &(z.clone() + BigUint::from(1u32)),
            &r,
            &s
        ));
        // DER round-trip of the same (r, s).
        let mut der = vec![0x30];
        let rb = r.to_bytes_be();
        let sb = s.to_bytes_be();
        der.push((4 + rb.len() + sb.len()) as u8);
        der.push(0x02);
        der.push(rb.len() as u8);
        der.extend_from_slice(&rb);
        der.push(0x02);
        der.push(sb.len() as u8);
        der.extend_from_slice(&sb);
        let (dr, ds) = parse_der_signature(&der).unwrap();
        assert!(dsa_verify(&p, &q, &g, &y, &z, &dr, &ds));
        assert_eq!((dr, ds), (r, s));
        // Structural garbage is rejected.
        assert!(parse_der_signature(&[0x30, 0x80, 0x02]).is_none());
        assert!(parse_der_signature(&[0x31, 0x00]).is_none());
        assert!(parse_der_signature(&[]).is_none());
    }

    // ---------------- real-key end-to-end --------------------------------

    /// Mint a serial exactly like the specified KeyGen tool would:
    /// `base64(DSA-SHA1-sign(username) || trailer)`.
    /// Uses `<X>` from the embedded key XML — real DSA-512 params.
    fn mint_serial(username: &str, months: u32, release_limited: bool) -> String {
        let params = dsa_params().unwrap();
        let z = BigUint::from_bytes_be(&Sha1::digest(username.as_bytes()));
        let mut k = BigUint::from(1u32);
        let (r, s) = loop {
            let kinv = mod_inverse(&k, &params.q).expect("k coprime to q");
            let r = (params.g.modpow(&k, &params.p) % &params.p) % &params.q;
            let s = (&kinv * ((&z + &params.x * &r) % &params.q)) % &params.q;
            if !r.is_zero() && !s.is_zero() {
                break (r, s);
            }
            k += BigUint::from(1u32);
        };
        // P1363: r||s each padded to the 20-byte field width.
        let mut sig = Vec::with_capacity(P1363_SIGNATURE_LEN);
        for v in [&r, &s] {
            let bytes = v.to_bytes_be();
            assert!(bytes.len() <= P1363_FIELD_LEN);
            sig.extend(std::iter::repeat_n(0u8, P1363_FIELD_LEN - bytes.len()));
            sig.extend_from_slice(&bytes);
        }
        // Trailer: v = (months << 1) | releaseLimited, big-endian u16.
        let v = ((months << 1) | u32::from(release_limited)) as u16;
        sig.extend_from_slice(&v.to_be_bytes());
        B64.encode(&sig)
    }

    #[test]
    fn real_serial_verifies_ok_and_expires() {
        // months=2400 -> expiry ~year 2200, non-release-limited.
        let serial = mint_serial("alice@example.com", 2400, false);
        assert_eq!(
            verify_key_at("alice@example.com", &serial, dt(2020, 6, 1), dt(2020, 6, 1)),
            VerifyResult::Ok
        );
        // Wrong username -> signature invalid -> Wrong.
        assert_eq!(
            verify_key_at("bob@example.com", &serial, dt(2020, 6, 1), dt(2020, 6, 1)),
            VerifyResult::Wrong
        );
        // Past expiry -> Expired (non-release-limited uses wall clock).
        assert_eq!(
            verify_key_at("alice@example.com", &serial, dt(2300, 1, 1), dt(2020, 6, 1)),
            VerifyResult::Expired
        );
        // Release-limited: anchored to the build reference, not `now`.
        // months=252 -> 2000-01-01 + 252 months - 1 day = 2020-12-31.
        let rel = mint_serial("carol", 252, true);
        assert_eq!(
            verify_key_at("carol", &rel, dt(1999, 1, 1), dt(2020, 6, 1)),
            VerifyResult::Ok
        );
        assert_eq!(
            verify_key_at("carol", &rel, dt(1999, 1, 1), dt(2021, 1, 1)),
            VerifyResult::Expired
        );
        // info reflects the trailer.
        let info = verify_key_info(&rel);
        assert!(info.release_limited);
        assert_eq!(info.expiration, ymd(2020, 12, 31));
    }

    // ---------------- expiry comparison ---------------------------------

    #[test]
    fn expiry_boundary_is_strictly_after() {
        // Bypass expiry 2014-01-31 midnight: reference exactly at
        // midnight is NOT > expiry -> Ok; one second later -> Expired.
        let at = dt(2014, 1, 31);
        assert_eq!(
            verify_key_at("u", "AAAA-BBBB-CCCC-DDDD", at, at),
            VerifyResult::Ok
        );
        assert_eq!(
            verify_key_at("u", "AAAA-BBBB-CCCC-DDDD", at, at + Duration::seconds(1)),
            VerifyResult::Expired
        );
    }

    // ---------------- add_months .NET compatibility ----------------------------

    #[test]
    fn add_months_clamps_like_dotnet() {
        assert_eq!(add_months_opt(ymd(2000, 1, 31), 1), Some(ymd(2000, 2, 29)));
        assert_eq!(add_months_opt(ymd(2001, 1, 31), 1), Some(ymd(2001, 2, 28)));
        assert_eq!(add_months_opt(ymd(2000, 1, 1), 0), Some(ymd(2000, 1, 1)));
        assert_eq!(add_months_opt(ymd(2000, 12, 15), 2), Some(ymd(2001, 2, 15)));
    }

    // ---------------- serial_expiration_date ----------------------------

    #[test]
    fn serial_expiration_date_rules() {
        assert_eq!(serial_expiration_date("", "x"), None);
        assert_eq!(serial_expiration_date("x", ""), None);
        // Bypass -> release-limited -> serial expiry 2014-01-31.
        assert_eq!(
            serial_expiration_date("u", "AAAA-BBBB-CCCC-DDDD"),
            Some(dt(2014, 1, 31))
        );
        // Non-release-limited -> now + 1 month.
        let before = Local::now().naive_local();
        let exp = serial_expiration_date("u", &B64.encode([0u8, 0, 0, 0])).unwrap();
        let expected = add_months_dt(before, 1).unwrap();
        assert!((exp - expected).num_seconds().abs() <= 2);
    }

    // ---------------- trial days ----------------------------------------

    #[test]
    fn trial_days_counts_down_and_rolls_back_to_zero() {
        let dir =
            std::env::temp_dir().join(format!("openrecorder-license-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        // Fresh marker -> ~40 days left.
        let left = trial_days_left_in(&dir, 40, Local::now().naive_local());
        assert!((39..=40).contains(&left), "fresh trial left={left}");
        // 10 days later -> ~30.
        let later = Local::now().naive_local() + Duration::days(10);
        let left = trial_days_left_in(&dir, 40, later);
        assert!((29..=30).contains(&left), "10d later left={left}");
        // Past expiry -> <= 0.
        let past = Local::now().naive_local() + Duration::days(45);
        assert!(trial_days_left_in(&dir, 40, past) <= 0);
        // Clock rollback: `now` before file creation - 1 day -> 0.
        let file_ct = creation_local(&dir.join(TRIAL_MARKER_NAME)).unwrap();
        let rolled = file_ct - Duration::days(2);
        assert_eq!(trial_days_left_in(&dir, 40, rolled), 0);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn trial_days_exact_expiry_boundary() {
        // `TimeSpan.Days` truncation at the boundary: exactly 39 days
        // after the start one whole day remains (Evaluate still
        // enabled), one second later the remaining 23:59:59 truncates
        // to 0 (expired caption), and past the end the count goes
        // negative rather than clamping at 0.
        let dir = std::env::temp_dir().join(format!(
            "openrecorder-license-boundary-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = fs::remove_dir_all(&dir);
        let _ = trial_days_left_in(&dir, 40, Local::now().naive_local());
        let file_ct = creation_local(&dir.join(TRIAL_MARKER_NAME)).unwrap();
        let dir_ct = creation_local(&dir).unwrap();
        let start = file_ct.min(dir_ct);
        assert_eq!(trial_days_left_in(&dir, 40, start), 40);
        assert_eq!(trial_days_left_in(&dir, 40, start + Duration::days(39)), 1);
        assert_eq!(
            trial_days_left_in(&dir, 40, start + Duration::days(39) + Duration::seconds(1)),
            0
        );
        assert_eq!(trial_days_left_in(&dir, 40, start + Duration::days(40)), 0);
        assert_eq!(trial_days_left_in(&dir, 40, start + Duration::days(41)), -1);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn corrupt_or_empty_trial_marker_is_not_rewritten() {
        // Marker content is never read — only creation timestamps
        // count — so a garbled or truncated `config.ini` neither
        // resets nor extends the trial, and the file is left as-is
        // (creation is write-once; rewriting would move the mtime
        // fallback start on filesystems without birth times).
        for (tag, content) in [("garbage", "not an ini file\x00\x01"), ("empty", "")] {
            let dir = std::env::temp_dir().join(format!(
                "openrecorder-license-{tag}-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join(TRIAL_MARKER_NAME), content).unwrap();
            let left = trial_days_left_in(&dir, 40, Local::now().naive_local());
            assert!((39..=40).contains(&left), "{tag} marker left={left}");
            assert_eq!(
                fs::read_to_string(dir.join(TRIAL_MARKER_NAME)).unwrap(),
                content,
                "{tag} marker must not be rewritten"
            );
            let _ = fs::remove_dir_all(&dir);
        }
    }

    #[test]
    fn wrapped_serial_with_whitespace_still_verifies() {
        // A serial pasted from a wrapped email (CRLF + spaces + tabs
        // inside the Base64, padding around it) verifies like the
        // clean serial — `Convert.FromBase64String` ignores every
        // char <= 0x20.
        let serial = mint_serial("wrapped@example.com", 2400, false);
        let mut wrapped = String::from("  ");
        for (i, chunk) in serial.as_bytes().chunks(16).enumerate() {
            if i > 0 {
                wrapped.push_str("\r\n\t ");
            }
            wrapped.push_str(std::str::from_utf8(chunk).unwrap());
        }
        wrapped.push_str(" \n");
        assert_eq!(
            verify_key_at(
                "wrapped@example.com",
                &wrapped,
                dt(2020, 6, 1),
                dt(2020, 6, 1)
            ),
            VerifyResult::Ok
        );
    }

    #[test]
    fn unicode_whitespace_and_invisible_chars_in_serial_still_verify() {
        // A serial copied out of a PDF / web page / rich-text email can
        // pick up non-ASCII whitespace (NBSP, ideographic space, narrow
        // NBSP) and invisible format chars (BOM, zero-width space).
        // Those are paste artifacts, not part of the serial: they must
        // not turn a valid serial into `Wrong`.
        let serial = mint_serial("paste@example.com", 2400, false);
        let mut pasted = String::from("\u{feff}");
        for (i, chunk) in serial.as_bytes().chunks(8).enumerate() {
            if i > 0 {
                pasted.push_str(["\u{a0}", "\u{3000}", "\u{200b}", "\u{202f}"][i % 4]);
            }
            pasted.push_str(std::str::from_utf8(chunk).unwrap());
        }
        pasted.push('\u{a0}');
        assert_eq!(
            verify_key_at("paste@example.com", &pasted, dt(2020, 6, 1), dt(2020, 6, 1)),
            VerifyResult::Ok
        );
        assert_eq!(
            verify_key_info(&pasted).expiration,
            verify_key_info(&serial).expiration
        );
    }

    #[test]
    fn full_invisible_set_in_serial_still_verifies() {
        // The whole shared invisible set, not just BOM/zero-width:
        // a serial pasted from a web page or rich-text email can
        // carry tag chars, Hangul fillers, a braille blank, a
        // variation selector after a base64 char (no serial char
        // takes one, so every selector here is stray), bidi
        // overrides, a soft hyphen from line-wrap hyphenation,
        // space lookalikes and the remaining default-ignorables.
        // Each one alone, and all of them together, must leave the
        // verdict — and the decoded trailer — exactly the clean
        // serial's.
        let serial = mint_serial("artifacts@example.com", 2400, false);
        let artifacts = [
            '\u{00ad}',
            '\u{034f}',
            '\u{061c}',
            '\u{17b4}',
            '\u{17b5}',
            '\u{180b}',
            '\u{180e}',
            '\u{200b}',
            '\u{200c}',
            '\u{200d}',
            '\u{200e}',
            '\u{200f}',
            '\u{202a}',
            '\u{202e}',
            '\u{2060}',
            '\u{2065}',
            '\u{206f}',
            '\u{feff}',
            '\u{fff0}',
            '\u{fff9}',
            '\u{115f}',
            '\u{1160}',
            '\u{3164}',
            '\u{ffa0}',
            '\u{2800}',
            '\u{fe00}',
            '\u{fe0f}',
            '\u{e0100}',
            '\u{e0067}',
            '\u{e007f}',
            '\u{e0001}',
            '\u{13430}',
            '\u{1bca0}',
            '\u{1d173}',
            '\u{0080}',
            '\u{007f}',
            '\u{00a0}',
            '\u{2007}',
            '\u{202f}',
            '\u{3000}',
        ];
        for artifact in artifacts {
            let pasted = format!("{}{artifact}{}", &serial[..8], &serial[8..]);
            assert_eq!(
                verify_key_at(
                    "artifacts@example.com",
                    &pasted,
                    dt(2020, 6, 1),
                    dt(2020, 6, 1)
                ),
                VerifyResult::Ok,
                "artifact U+{:04X}",
                artifact as u32
            );
        }
        let mut pasted = String::new();
        for (i, chunk) in serial.as_bytes().chunks(4).enumerate() {
            if i > 0 {
                pasted.push(artifacts[i % artifacts.len()]);
            }
            pasted.push_str(std::str::from_utf8(chunk).unwrap());
        }
        assert_eq!(
            verify_key_at(
                "artifacts@example.com",
                &pasted,
                dt(2020, 6, 1),
                dt(2020, 6, 1)
            ),
            VerifyResult::Ok
        );
        assert_eq!(
            verify_key_info(&pasted).expiration,
            verify_key_info(&serial).expiration
        );
        // A bypass-pattern serial split by the same artifacts
        // classifies like the clean one (Expired, never Ok).
        let split = "AAAA\u{200b}-BBBB\u{e0067}-CCCC\u{00ad}-DDDD";
        assert!(verify_key_info(split).release_limited);
        assert_eq!(
            verify_key_at("u", split, dt(2020, 1, 1), dt(2020, 1, 1)),
            VerifyResult::Expired
        );
    }

    #[test]
    fn visible_lookalikes_and_altered_serials_still_fail() {
        // Cleanup drops only the invisible: a visible lookalike
        // from another script is a different serial, not a paste
        // artifact, and removing artifacts cannot rescue a serial
        // whose visible chars were altered — two serials differing
        // in a visible char never collide through the cleanup.
        let serial = mint_serial("lookalike@example.com", 2400, false);
        let fullwidth = format!("\u{ff21}{}", &serial[1..]);
        assert_eq!(
            verify_key_at(
                "lookalike@example.com",
                &fullwidth,
                dt(2020, 6, 1),
                dt(2020, 6, 1)
            ),
            VerifyResult::Wrong
        );
        // A typographic hyphen is not the bypass pattern's `-`.
        let hyphen = "AAAA\u{2010}BBBB\u{2010}CCCC\u{2010}DDDD";
        assert!(!verify_key_info(hyphen).release_limited);
        assert_eq!(
            verify_key_at("u", hyphen, dt(2020, 1, 1), dt(2020, 1, 1)),
            VerifyResult::Wrong
        );
        // One visible base64 char changed, artifacts added: still
        // Wrong — the signature the cleanup yields is the altered
        // one, and it does not verify.
        let flipped = if serial.starts_with('A') { 'B' } else { 'A' };
        let altered = format!("{flipped}\u{e0067}\u{3164}{}", &serial[1..]);
        assert_eq!(
            verify_key_at(
                "lookalike@example.com",
                &altered,
                dt(2020, 6, 1),
                dt(2020, 6, 1)
            ),
            VerifyResult::Wrong
        );
        // The same serial under a homoglyph username fails too:
        // the signature is over the exact username bytes.
        assert_eq!(
            verify_key_at(
                "look\u{0430}like@example.com",
                &serial,
                dt(2020, 6, 1),
                dt(2020, 6, 1)
            ),
            VerifyResult::Wrong
        );
    }

    #[test]
    fn artifacts_only_credentials_count_as_empty() {
        // A username or serial of nothing but invisible/blank
        // artifacts is empty, matching the register form: it must
        // not let the bypass pattern answer Expired for an
        // effectively blank field, and the expiration query
        // answers None for it like a whitespace-only field.
        for name in [
            "\u{e0067}",
            "\u{3164}\u{2800}",
            "\u{fe0f}",
            "\u{00ad}\u{202e}",
            " \u{200b}\u{2065} ",
        ] {
            assert_eq!(
                verify_credentials(name, "AAAA-BBBB-CCCC-DDDD"),
                VerifyResult::Wrong,
                "username {name:?}"
            );
            assert_eq!(serial_expiration_date(name, "AAAA-BBBB-CCCC-DDDD"), None);
        }
        for code in ["\u{e0067}\u{3164}", "\u{fe0f}\u{00ad}", " \u{2800} "] {
            assert_eq!(verify_credentials("jane", code), VerifyResult::Wrong);
            assert_eq!(serial_expiration_date("jane", code), None);
        }
        // Script-context spelling is content, not emptiness: a
        // flag sequence, braille spacing, a Hangul filler beside
        // a Hangul letter, a selector after a base and a joining
        // ZWNJ name all pass the gate (the bypass verdict proves
        // the gate let them through).
        for name in [
            "\u{1f3f4}\u{e0067}\u{e0062}\u{e0065}\u{e006e}\u{e0067}\u{e007f}",
            "\u{2801}\u{2800}\u{2803}",
            "\u{3131}\u{3164}",
            "\u{2764}\u{fe0f}",
            "\u{645}\u{6cc}\u{200c}\u{62e}",
        ] {
            assert_eq!(
                verify_credentials(name, "AAAA-BBBB-CCCC-DDDD"),
                VerifyResult::Expired,
                "username {name:?}"
            );
        }
    }

    #[test]
    fn over_cap_stored_credentials_are_wrong_like_the_register_form() {
        // The register form rejects a field past the cap as
        // Invalid even when it contains a serial-shaped substring;
        // a stored record of that size (hand-edited or
        // sync-mangled license file) must get the same verdict
        // from verification instead of being compacted, scanned
        // and decoded whole on every UI-thread check — and the
        // expiration query must not answer `now + 1 month` for it.
        let huge_name = "a".repeat(MAX_CREDENTIAL_CHARS + 1);
        assert_eq!(
            verify_credentials(&huge_name, "AAAA-BBBB-CCCC-DDDD"),
            VerifyResult::Wrong
        );
        assert_eq!(
            serial_expiration_date(&huge_name, "AAAA-BBBB-CCCC-DDDD"),
            None
        );
        let huge_serial = format!("{}AAAA-BBBB-CCCC-DDDD", "x".repeat(MAX_CREDENTIAL_CHARS));
        assert_eq!(
            verify_credentials("jane", &huge_serial),
            VerifyResult::Wrong
        );
        assert_eq!(serial_expiration_date("jane", &huge_serial), None);
        assert_eq!(verify_key_info(&huge_serial).expiration, ymd(1, 1, 1));
        // Exactly at the cap the field still verifies normally,
        // matching the register form's boundary.
        let at_cap_name = "a".repeat(MAX_CREDENTIAL_CHARS);
        assert_eq!(
            verify_credentials(&at_cap_name, "AAAA-BBBB-CCCC-DDDD"),
            VerifyResult::Expired
        );
    }

    #[test]
    fn stored_credentials_with_surrounding_whitespace_still_verify() {
        // Registration trims before persisting, but a stored/imported
        // record can still carry surrounding whitespace (hand-edited
        // license file, imported registry value). The signature is over
        // the bare username, so the padded form must not lock the user
        // out — while whitespace-only credentials stay `Wrong`/`None`
        // consistently across both query functions.
        let serial = mint_serial("stored@example.com", 2400, false);
        assert_eq!(
            verify_credentials("  stored@example.com\t", &serial),
            VerifyResult::Ok
        );
        assert_eq!(verify_credentials(" \u{a0}", &serial), VerifyResult::Wrong);
        assert_eq!(
            verify_credentials("stored@example.com", "  "),
            VerifyResult::Wrong
        );
        assert_eq!(serial_expiration_date(" ", &serial), None);
        assert_eq!(
            serial_expiration_date("stored@example.com", " \u{a0}"),
            None
        );
    }

    #[test]
    fn stored_username_with_paste_artifacts_still_verifies() {
        // The serial side of a stored record already drops paste
        // artifacts (BOM, zero-width, NBSP, controls), and the
        // register form retries a cleaned username — but a stored
        // username carrying the same artifacts (hand-edited license
        // file, imported value) only got a whitespace trim, so the
        // signature over the bare name failed as `Wrong` and locked
        // the user out. The cleaned retry must apply here too,
        // exact form first so a name legitimately containing spaces
        // is unaffected.
        let serial = mint_serial("stored@example.com", 2400, false);
        for stored in [
            "\u{feff}stored@example.com",
            "stored\u{200b}@example.com",
            "stored\u{a0}@example.com",
            "\u{feff} stored@example.com \u{202e}",
        ] {
            assert_eq!(
                verify_credentials(stored, &serial),
                VerifyResult::Ok,
                "stored username {stored:?}"
            );
        }
        // An expired serial under an artifact-carrying stored name
        // reports Expired, not Wrong.
        let expired = mint_serial("exp@example.com", 270, true);
        assert_eq!(
            verify_credentials("\u{feff}exp@example.com", &expired),
            VerifyResult::Expired
        );
        // Exact form wins: a serial signed for a name with a real
        // space still verifies, and cleaning cannot rescue a
        // different name into it.
        let spaced = mint_serial("Jane Smith", 2400, false);
        assert_eq!(verify_credentials("Jane Smith", &spaced), VerifyResult::Ok);
        assert_eq!(
            verify_credentials("Jane\u{200b}Smith", &spaced),
            VerifyResult::Wrong
        );
    }

    #[test]
    fn stored_spaced_username_with_paste_artifacts_still_verifies() {
        // The cleaned-username retry deletes every whitespace char,
        // which is right for an email-style name but destroys a
        // legitimately spaced one: a stored "Jane Smith" carrying a
        // BOM, a zero-width char beside its space, or an NBSP where
        // the space belongs cleans to "JaneSmith" and the serial
        // signed for the spaced name reports `Wrong`. Removing the
        // artifacts while keeping (and normalising) the real space
        // must verify, exact form first as before.
        let serial = mint_serial("Jane Smith", 2400, false);
        for stored in [
            "\u{feff}Jane Smith",
            "Jane \u{200b}Smith",
            "Jane\u{a0}Smith",
            "Jane Smith\u{202e}",
        ] {
            assert_eq!(
                verify_credentials(stored, &serial),
                VerifyResult::Ok,
                "stored username {stored:?}"
            );
        }
        // Artifact removal must not rescue a genuinely different
        // name: no space at all, or a different visible char, is
        // still `Wrong`.
        assert_eq!(
            verify_credentials("JaneSmith", &serial),
            VerifyResult::Wrong
        );
        assert_eq!(
            verify_credentials("Jane Smyth", &serial),
            VerifyResult::Wrong
        );
    }

    #[test]
    fn trial_days_extreme_values_saturate_instead_of_panicking() {
        // `trial_days` is a caller-supplied i32; extreme values must
        // saturate the day count, not overflow `NaiveDateTime` addition.
        let dir = std::env::temp_dir().join(format!(
            "openrecorder-license-extreme-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = fs::remove_dir_all(&dir);
        let now = Local::now().naive_local();
        assert_eq!(trial_days_left_in(&dir, i32::MAX, now), i32::MAX);
        assert_eq!(trial_days_left_in(&dir, i32::MIN, now), i32::MIN);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn trial_marker_content_matches_csharp() {
        assert!(TRIAL_MARKER_CONTENT.contains("[AuthSection]"));
        assert!(TRIAL_MARKER_CONTENT.contains("RGF0ZT1GRjMy"));
    }

    // ---------------- trial marker failure edges ------------------------

    #[test]
    #[should_panic(expected = "GetTrialDaysLeft")]
    fn trial_marker_dir_blocked_by_file_panics() {
        // A regular file where the trial dir must be created:
        // `Directory.CreateDirectory` throws in C# -> ExceptionForm.
        let base =
            std::env::temp_dir().join(format!("openrecorder-lic-block-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        let blocker = base.join("blocker");
        fs::write(&blocker, b"x").unwrap();
        let _ = trial_days_left_in(&blocker, 40, Local::now().naive_local());
    }

    #[test]
    #[should_panic(expected = "GetTrialDaysLeft")]
    fn trial_marker_config_ini_is_directory_panics() {
        // `config.ini` occupied by a directory: `File.Exists` is false,
        // `File.CreateText` throws in C# -> ExceptionForm.
        let dir = std::env::temp_dir().join(format!(
            "openrecorder-lic-dir-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(dir.join(TRIAL_MARKER_NAME)).unwrap();
        let _ = trial_days_left_in(&dir, 40, Local::now().naive_local());
    }

    /// A FIFO where the marker must be created: `File.Exists` is
    /// false and a plain write would block until a reader appears,
    /// hanging startup with no error. It must fail fast through
    /// the same fatal boundary as the directory case.
    #[cfg(unix)]
    #[test]
    #[should_panic(expected = "GetTrialDaysLeft")]
    fn trial_marker_config_ini_is_fifo_panics_instead_of_hanging() {
        let dir = std::env::temp_dir().join(format!(
            "openrecorder-lic-fifo-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        assert!(std::process::Command::new("mkfifo")
            .arg(dir.join(TRIAL_MARKER_NAME))
            .status()
            .unwrap()
            .success());
        let _ = trial_days_left_in(&dir, 40, Local::now().naive_local());
    }

    /// Regression: [`sync_dir_best_effort`] (and the
    /// trial-ancestor tightening open) used a plain blocking
    /// `File::open` on a path judged a directory moments
    /// earlier. A trial directory swapped for a FIFO between
    /// that judgement and the open parked startup in `open`
    /// forever. The sync must fail fast instead, while a real
    /// directory still syncs.
    #[cfg(unix)]
    #[test]
    fn trial_dir_sync_does_not_block_on_fifo() {
        let dir = std::env::temp_dir().join(format!(
            "openrecorder-lic-dir-sync-fifo-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        sync_dir_best_effort(&dir);
        fs::remove_dir_all(&dir).unwrap();
        assert!(std::process::Command::new("mkfifo")
            .arg(&dir)
            .status()
            .unwrap()
            .success());
        let (tx, rx) = std::sync::mpsc::channel::<()>();
        std::thread::spawn(move || {
            sync_dir_best_effort(&dir);
            let _ = tx.send(());
        });
        rx.recv_timeout(std::time::Duration::from_secs(5))
            .expect("trial-dir sync blocked on a swapped-in FIFO");
    }

    fn trial_test_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "openrecorder-lic-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn fresh_trial_marker_syncs_file_then_dir_chain() {
        // Durability order: the marker file is synced before the
        // directory entries that name it, and the chain covers
        // the marker dir plus its parent (the ceiling) — a power
        // loss after this must not roll the marker back and
        // restart the trial.
        let base = trial_test_dir("durable");
        let dir = base.join("marker-dir");
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join(TRIAL_MARKER_NAME);
        let events = std::cell::RefCell::new(Vec::new());
        ensure_trial_marker_with(
            &dir,
            &file,
            Some(&base),
            &mut |_| {
                events.borrow_mut().push("file".to_string());
                Ok(())
            },
            &mut |d| events.borrow_mut().push(format!("dir:{}", d.display())),
        )
        .unwrap();
        assert_eq!(
            events.into_inner(),
            vec![
                "file".to_string(),
                format!("dir:{}", dir.display()),
                format!("dir:{}", base.display()),
            ]
        );
        assert_eq!(fs::read_to_string(&file).unwrap(), TRIAL_MARKER_CONTENT);
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn fresh_trial_marker_sync_failure_is_an_error() {
        // A marker that could not be synced must not be reported
        // as created: the caller panics through the fatal
        // boundary instead of granting a trial that a power loss
        // could erase and restart. The partial marker stays, so
        // its timestamps still pin the start for the next launch.
        let base = trial_test_dir("syncfail");
        let dir = base.join("marker-dir");
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join(TRIAL_MARKER_NAME);
        let err = ensure_trial_marker_with(
            &dir,
            &file,
            Some(&base),
            &mut |_| Err(io::Error::other("sync failed")),
            &mut |_| {},
        )
        .unwrap_err();
        assert_eq!(err.to_string(), "sync failed");
        assert!(file.is_file(), "partial marker must be left in place");
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn existing_trial_marker_is_never_rewritten_and_sync_is_best_effort() {
        // The race loser (and every later launch) must not
        // truncate/rewrite the marker — that would move the
        // mtime-fallback trial start — and a sync failure on an
        // already-existing marker must not break the launch.
        let base = trial_test_dir("existing");
        let dir = base.join("marker-dir");
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join(TRIAL_MARKER_NAME);
        fs::write(&file, "winner marker").unwrap();
        let synced_dirs = std::cell::RefCell::new(Vec::new());
        ensure_trial_marker_with(
            &dir,
            &file,
            Some(&base),
            &mut |_| Err(io::Error::other("sync failed")),
            &mut |d| synced_dirs.borrow_mut().push(d.to_path_buf()),
        )
        .unwrap();
        assert_eq!(fs::read_to_string(&file).unwrap(), "winner marker");
        assert_eq!(synced_dirs.into_inner(), vec![dir.clone(), base.clone()]);
        let _ = fs::remove_dir_all(&base);
    }

    #[cfg(unix)]
    #[test]
    fn dangling_symlink_trial_marker_creates_target_and_keeps_link() {
        let base = trial_test_dir("dangling");
        let dir = base.join("marker-dir");
        let target_dir = base.join("elsewhere");
        fs::create_dir_all(&dir).unwrap();
        fs::create_dir_all(&target_dir).unwrap();
        let target = target_dir.join("real-marker.ini");
        let file = dir.join(TRIAL_MARKER_NAME);
        std::os::unix::fs::symlink(&target, &file).unwrap();
        ensure_trial_marker(&dir, &file, Some(&base)).unwrap();
        assert!(
            fs::symlink_metadata(&file)
                .unwrap()
                .file_type()
                .is_symlink(),
            "the link itself must be preserved"
        );
        assert_eq!(fs::read_to_string(&target).unwrap(), TRIAL_MARKER_CONTENT);
        // And the trial reads through the link as a fresh marker.
        let left = trial_days_left_in(&dir, 40, Local::now().naive_local());
        assert!((39..=40).contains(&left), "left={left}");
        let _ = fs::remove_dir_all(&base);
    }

    #[cfg(unix)]
    #[test]
    fn fresh_trial_marker_and_dir_are_not_group_or_world_writable() {
        // Even under a loose umask the created marker dir/file
        // must not be group/world-writable: another local user
        // who could delete the marker could restart the trial.
        use std::os::unix::fs::PermissionsExt;
        let base = trial_test_dir("modes");
        let dir = base.join("a").join("b");
        let left = trial_days_left_in(&dir, 40, Local::now().naive_local());
        assert!((39..=40).contains(&left), "left={left}");
        for path in [&dir, &dir.join(TRIAL_MARKER_NAME)] {
            let mode = fs::metadata(path).unwrap().permissions().mode();
            assert_eq!(
                mode & 0o022,
                0,
                "{} mode {mode:o} is group/world-writable",
                path.display()
            );
        }
        assert_eq!(
            fs::read_to_string(dir.join(TRIAL_MARKER_NAME)).unwrap(),
            TRIAL_MARKER_CONTENT
        );
        let _ = fs::remove_dir_all(&base);
    }

    #[cfg(unix)]
    #[test]
    fn trial_dir_is_owner_only() {
        // The trial leaf (reference GUID dir, or the legacy
        // `.trial` dir) holds the marker whose timestamps are the
        // trial state. Created `0755` (and left that way by older
        // builds) it is group/world-traversable, so another local
        // user can enumerate it and reach the marker. A fresh leaf
        // must be `0700` with a fresh marker `0600`, and a
        // wide-open legacy leaf owned by us must be tightened --
        // but a symlinked leaf keeps its target's mode, and an
        // unrelated existing directory is never chmod-ed.
        use std::os::unix::fs::PermissionsExt;
        let mode = |path: &Path| fs::symlink_metadata(path).unwrap().permissions().mode() & 0o777;
        let base = trial_test_dir("owner-only");

        // Fresh reference chain: leaf, marker and the
        // app-created ancestors all owner-only, so another
        // local user cannot traverse in to stat the leaf
        // (its timestamps are trial state).
        let fresh = base
            .join("Microsoft.Windows")
            .join("Installer")
            .join(TRIAL_APP_GUID);
        let left = trial_days_left_in(&fresh, 40, Local::now().naive_local());
        assert!((39..=40).contains(&left), "left={left}");
        assert_eq!(mode(&fresh), 0o700, "fresh trial dir is traversable");
        assert_eq!(
            mode(&fresh.join(TRIAL_MARKER_NAME)),
            0o600,
            "fresh trial marker is readable by others"
        );
        for ancestor in [
            base.join("Microsoft.Windows"),
            base.join("Microsoft.Windows").join("Installer"),
        ] {
            assert_eq!(
                mode(&ancestor),
                0o700,
                "ancestor {} is traversable by others",
                ancestor.display()
            );
        }

        // Wide-open legacy leaves (reference GUID and `.trial`)
        // with an existing marker: tightened, marker untouched.
        for (tag, leaf) in [
            ("legacy-guid", TRIAL_APP_GUID),
            ("legacy-dot", TRIAL_DIR_NAME),
        ] {
            let dir = base.join(tag).join(leaf);
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join(TRIAL_MARKER_NAME), "existing marker").unwrap();
            fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
            let left = trial_days_left_in(&dir, 40, Local::now().naive_local());
            assert!((39..=40).contains(&left), "{tag} left={left}");
            assert_eq!(mode(&dir), 0o700, "{tag} trial dir not tightened");
            assert_eq!(
                fs::read_to_string(dir.join(TRIAL_MARKER_NAME)).unwrap(),
                "existing marker"
            );
        }

        // A symlinked trial leaf is followed, but its target's
        // mode is never tightened through the link.
        let target = base.join("shared-target");
        fs::create_dir_all(&target).unwrap();
        fs::set_permissions(&target, fs::Permissions::from_mode(0o755)).unwrap();
        let link_parent = base.join("linked");
        fs::create_dir_all(&link_parent).unwrap();
        let link = link_parent.join(TRIAL_APP_GUID);
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let left = trial_days_left_in(&link, 40, Local::now().naive_local());
        assert!((39..=40).contains(&left), "left={left}");
        assert_eq!(mode(&target), 0o755, "symlink target was chmod-ed");

        // An unrelated existing directory is not ours to chmod,
        // even when the marker seam is pointed into it directly.
        let unrelated = base.join("unrelated");
        fs::create_dir_all(&unrelated).unwrap();
        fs::set_permissions(&unrelated, fs::Permissions::from_mode(0o755)).unwrap();
        let left = trial_days_left_in(&unrelated, 40, Local::now().naive_local());
        assert!((39..=40).contains(&left), "left={left}");
        assert_eq!(mode(&unrelated), 0o755, "unrelated dir was chmod-ed");

        let _ = fs::remove_dir_all(&base);
    }

    #[cfg(unix)]
    #[test]
    fn legacy_trial_ancestors_lose_group_other_write() {
        // A chain an older build created can be group/world-
        // writable under a loose umask, or merely traversable
        // (`0755`) under a typical one. Write access to
        // `Installer` lets another local user rename or delete
        // the owner-only leaf inside it and restart the trial,
        // and traverse access lets them stat the leaf, whose
        // timestamps are trial state. The app-created
        // `Microsoft.Windows`/`Installer` ancestors must lose
        // every group/other bit (owner bits preserved) --
        // never through a symlinked ancestor, and never for an
        // unrelated ancestor chain.
        use std::os::unix::fs::PermissionsExt;
        let mode = |path: &Path| fs::symlink_metadata(path).unwrap().permissions().mode() & 0o777;
        let base = trial_test_dir("legacy-ancestors");

        let chain = base.join("Microsoft.Windows");
        let installer = chain.join("Installer");
        let leaf = installer.join(TRIAL_APP_GUID);
        fs::create_dir_all(&leaf).unwrap();
        fs::write(leaf.join(TRIAL_MARKER_NAME), "existing marker").unwrap();
        fs::set_permissions(&leaf, fs::Permissions::from_mode(0o700)).unwrap();
        fs::set_permissions(&installer, fs::Permissions::from_mode(0o775)).unwrap();
        fs::set_permissions(&chain, fs::Permissions::from_mode(0o777)).unwrap();
        let left = trial_days_left_in(&leaf, 40, Local::now().naive_local());
        assert!((39..=40).contains(&left), "left={left}");
        assert_eq!(mode(&installer), 0o700, "Installer still group-accessible");
        assert_eq!(
            mode(&chain),
            0o700,
            "Microsoft.Windows still world-accessible"
        );

        // The typical legacy chain: merely traversable `0755`
        // ancestors with an existing marker are tightened too.
        let plain_chain = base.join("plain").join("Microsoft.Windows");
        let plain_installer = plain_chain.join("Installer");
        let plain_leaf = plain_installer.join(TRIAL_APP_GUID);
        fs::create_dir_all(&plain_leaf).unwrap();
        fs::write(plain_leaf.join(TRIAL_MARKER_NAME), "existing marker").unwrap();
        fs::set_permissions(&plain_leaf, fs::Permissions::from_mode(0o700)).unwrap();
        fs::set_permissions(&plain_installer, fs::Permissions::from_mode(0o755)).unwrap();
        fs::set_permissions(&plain_chain, fs::Permissions::from_mode(0o755)).unwrap();
        let left = trial_days_left_in(&plain_leaf, 40, Local::now().naive_local());
        assert!((39..=40).contains(&left), "left={left}");
        assert_eq!(
            mode(&plain_installer),
            0o700,
            "legacy Installer still traversable"
        );
        assert_eq!(
            mode(&plain_chain),
            0o700,
            "legacy Microsoft.Windows still traversable"
        );

        // A symlinked ancestor is followed, but neither it nor
        // the chain inside its target is chmod-ed.
        let target = base.join("linked-target");
        let target_installer = target.join("Installer");
        let target_leaf = target_installer.join(TRIAL_APP_GUID);
        fs::create_dir_all(&target_leaf).unwrap();
        fs::write(target_leaf.join(TRIAL_MARKER_NAME), "existing marker").unwrap();
        fs::set_permissions(&target_installer, fs::Permissions::from_mode(0o777)).unwrap();
        fs::set_permissions(&target, fs::Permissions::from_mode(0o777)).unwrap();
        let link_parent = base.join("linked");
        fs::create_dir_all(&link_parent).unwrap();
        let link = link_parent.join("Microsoft.Windows");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let linked_leaf = link.join("Installer").join(TRIAL_APP_GUID);
        let left = trial_days_left_in(&linked_leaf, 40, Local::now().naive_local());
        assert!((39..=40).contains(&left), "left={left}");
        assert_eq!(mode(&target), 0o777, "symlink target was chmod-ed");
        assert_eq!(
            mode(&target_installer),
            0o777,
            "chain inside symlink target was chmod-ed"
        );

        // An `Installer` under some other parent is not the
        // app-created chain and is never chmod-ed.
        let unrelated_installer = base.join("other").join("Installer");
        let unrelated_leaf = unrelated_installer.join(TRIAL_APP_GUID);
        fs::create_dir_all(&unrelated_leaf).unwrap();
        fs::write(unrelated_leaf.join(TRIAL_MARKER_NAME), "existing marker").unwrap();
        fs::set_permissions(&unrelated_installer, fs::Permissions::from_mode(0o777)).unwrap();
        let left = trial_days_left_in(&unrelated_leaf, 40, Local::now().naive_local());
        assert!((39..=40).contains(&left), "left={left}");
        assert_eq!(
            mode(&unrelated_installer),
            0o777,
            "unrelated Installer was chmod-ed"
        );

        let _ = fs::remove_dir_all(&base);
    }

    #[cfg(unix)]
    #[test]
    fn existing_trial_marker_mode_is_tightened_without_moving_trial_start() {
        // A marker an older build created `0644`/`0666` stays
        // group/world-accessible forever: only fresh markers
        // are created `0600`, and the existing-marker path
        // never rewrites it. Where the leaf cannot be
        // tightened (a symlinked leaf keeps its target's mode)
        // another local user can still reach and write the
        // marker. An existing regular marker owned by us must
        // lose its group/other bits best-effort, without
        // touching its content or the timestamps that are the
        // trial start — and never through a symlink or a
        // hard link, whose other name is not ours to chmod.
        use std::os::unix::fs::PermissionsExt;
        let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
        let base = trial_test_dir("existing-marker-mode");

        let dir = base.join("legacy").join(TRIAL_APP_GUID);
        fs::create_dir_all(&dir).unwrap();
        let marker = dir.join(TRIAL_MARKER_NAME);
        fs::write(&marker, "existing marker").unwrap();
        fs::set_permissions(&marker, fs::Permissions::from_mode(0o666)).unwrap();
        let mtime_before = fs::metadata(&marker).unwrap().modified().unwrap();
        let left = trial_days_left_in(&dir, 40, Local::now().naive_local());
        assert!((39..=40).contains(&left), "left={left}");
        assert_eq!(mode(&marker), 0o600, "existing marker not tightened");
        assert_eq!(fs::read_to_string(&marker).unwrap(), "existing marker");
        assert_eq!(
            fs::metadata(&marker).unwrap().modified().unwrap(),
            mtime_before,
            "tightening moved the trial start"
        );

        // Owner bits are preserved, as with the leaf directory:
        // a read-only marker stays read-only.
        let ro_dir = base.join("read-only").join(TRIAL_DIR_NAME);
        fs::create_dir_all(&ro_dir).unwrap();
        let ro_marker = ro_dir.join(TRIAL_MARKER_NAME);
        fs::write(&ro_marker, "existing marker").unwrap();
        fs::set_permissions(&ro_marker, fs::Permissions::from_mode(0o444)).unwrap();
        let left = trial_days_left_in(&ro_dir, 40, Local::now().naive_local());
        assert!((39..=40).contains(&left), "left={left}");
        assert_eq!(mode(&ro_marker), 0o400, "owner bits not preserved");

        // A symlinked marker keeps its target's mode, exactly
        // like a symlinked leaf directory.
        let target = base.join("shared-marker.ini");
        fs::write(&target, "existing marker").unwrap();
        fs::set_permissions(&target, fs::Permissions::from_mode(0o666)).unwrap();
        let link_dir = base.join("linked").join(TRIAL_APP_GUID);
        fs::create_dir_all(&link_dir).unwrap();
        std::os::unix::fs::symlink(&target, link_dir.join(TRIAL_MARKER_NAME)).unwrap();
        let left = trial_days_left_in(&link_dir, 40, Local::now().naive_local());
        assert!((39..=40).contains(&left), "left={left}");
        assert_eq!(mode(&target), 0o666, "symlink target was chmod-ed");

        // A hard-linked marker's other name is not ours to
        // chmod either.
        let hard_dir = base.join("hard").join(TRIAL_APP_GUID);
        fs::create_dir_all(&hard_dir).unwrap();
        let hard_marker = hard_dir.join(TRIAL_MARKER_NAME);
        fs::write(&hard_marker, "existing marker").unwrap();
        fs::hard_link(&hard_marker, base.join("marker-alias.ini")).unwrap();
        fs::set_permissions(&hard_marker, fs::Permissions::from_mode(0o666)).unwrap();
        let left = trial_days_left_in(&hard_dir, 40, Local::now().naive_local());
        assert!((39..=40).contains(&left), "left={left}");
        assert_eq!(mode(&hard_marker), 0o666, "hard-linked marker was chmod-ed");

        let _ = fs::remove_dir_all(&base);
    }

    #[cfg(unix)]
    #[test]
    fn existing_trial_marker_without_owner_access_is_still_tightened() {
        // A marker whose owner bits were stripped (`0066`,
        // `0044`) cannot be opened at all, so tightening that
        // only goes through an opened fd leaves it group/world
        // accessible forever — exactly the exposure the
        // tightening exists to remove, and worst where the
        // leaf directory cannot be tightened either. The
        // owner can still chmod such a file, and the trial
        // timestamps are read by stat, so the marker must end
        // up owner-only (owner bits preserved: none) with the
        // trial answer unchanged on this and later launches.
        // Write-only (`0200`) and no-access (`0000`) markers
        // already work and must keep their owner bits.
        use std::os::unix::fs::PermissionsExt;
        let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
        let base = trial_test_dir("existing-marker-no-owner-access");
        for (tag, before, after) in [
            ("group-world-rw", 0o066, 0o000),
            ("group-world-read", 0o044, 0o000),
            ("write-only", 0o200, 0o200),
            ("no-access", 0o000, 0o000),
        ] {
            let dir = base.join(tag).join(TRIAL_APP_GUID);
            fs::create_dir_all(&dir).unwrap();
            let marker = dir.join(TRIAL_MARKER_NAME);
            fs::write(&marker, "existing marker").unwrap();
            fs::set_permissions(&marker, fs::Permissions::from_mode(before)).unwrap();
            let mtime_before = fs::metadata(&marker).unwrap().modified().unwrap();
            for run in 0..2 {
                let left = trial_days_left_in(&dir, 40, Local::now().naive_local());
                assert!((39..=40).contains(&left), "{tag} run {run} left={left}");
                assert_eq!(
                    mode(&marker),
                    after,
                    "{tag} run {run}: marker mode not tightened"
                );
            }
            assert_eq!(
                fs::metadata(&marker).unwrap().modified().unwrap(),
                mtime_before,
                "{tag}: tightening moved the trial start"
            );
        }
        let _ = fs::remove_dir_all(&base);
    }

    #[cfg(unix)]
    #[test]
    fn trial_leaf_without_owner_execute_is_healed_instead_of_panicking() {
        // A trial leaf that lost its owner execute bit (a stray
        // recursive chmod, a backup restore, permission damage)
        // is unreachable by its owner: even with a valid marker
        // inside, the exclusive create answers EACCES instead
        // of AlreadyExists and startup panics through the fatal
        // boundary. The leaf is app-owned and the owner can
        // still chmod it, so the missing execute bit must be
        // restored best-effort — owner read/write bits preserved
        // (a read-only leaf stays read-only, no write is
        // granted), group/other bits stripped in the same pass
        // — and the trial answer must come from the existing
        // marker, untouched. A leaf with no owner read bit
        // cannot even be opened for an fd chmod, so that case
        // chmods by path under the same guards.
        use std::os::unix::fs::PermissionsExt;
        let mode = |path: &Path| fs::symlink_metadata(path).unwrap().permissions().mode() & 0o777;
        let base = trial_test_dir("leaf-no-owner-execute");
        for (tag, leaf, before, after, with_marker) in [
            ("lost-x", TRIAL_APP_GUID, 0o600, 0o700, true),
            ("lost-x-wide", TRIAL_DIR_NAME, 0o655, 0o700, true),
            ("read-only", TRIAL_APP_GUID, 0o400, 0o500, true),
            ("group-world-only", TRIAL_APP_GUID, 0o077, 0o100, true),
            ("write-only-fresh", TRIAL_DIR_NAME, 0o200, 0o300, false),
        ] {
            let dir = base.join(tag).join(leaf);
            fs::create_dir_all(&dir).unwrap();
            let marker = dir.join(TRIAL_MARKER_NAME);
            let mtime_before = if with_marker {
                fs::write(&marker, "existing marker").unwrap();
                Some(fs::metadata(&marker).unwrap().modified().unwrap())
            } else {
                None
            };
            fs::set_permissions(&dir, fs::Permissions::from_mode(before)).unwrap();
            for run in 0..2 {
                let left = trial_days_left_in(&dir, 40, Local::now().naive_local());
                assert!((39..=40).contains(&left), "{tag} run {run} left={left}");
                assert_eq!(
                    mode(&dir),
                    after,
                    "{tag} run {run}: leaf execute bit not healed"
                );
            }
            if let Some(mtime_before) = mtime_before {
                assert_eq!(
                    fs::metadata(&marker).unwrap().modified().unwrap(),
                    mtime_before,
                    "{tag}: healing moved the trial start"
                );
            }
            // Restore full access so cleanup can remove the tree
            // on a non-root test host too.
            fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
        }
        let _ = fs::remove_dir_all(&base);
    }

    #[cfg(unix)]
    #[test]
    fn trial_read_only_leaf_without_marker_heals_write_instead_of_panicking() {
        // A read-only trial leaf is fine while a marker exists
        // (the trial answer is read by stat, and the leaf stays
        // read-only — pinned above), but with NO marker inside
        // it the exclusive marker create answers EACCES and
        // startup panics through the fatal boundary on every
        // launch: the leaf was pre-created or restored without
        // its marker, or the marker was removed, and then a
        // stray recursive chmod / backup restore dropped the
        // owner write bit. The leaf is app-owned and the owner
        // can still chmod it, so exactly when the marker entry
        // is missing the owner write bit must be restored
        // best-effort (owner read preserved, execute restored,
        // group/other stripped in the same pass) and the fresh
        // marker created. Root masks EACCES, so this pins the
        // healed modes and the created marker.
        use std::os::unix::fs::PermissionsExt;
        let mode = |path: &Path| fs::symlink_metadata(path).unwrap().permissions().mode() & 0o777;
        let base = trial_test_dir("read-only-leaf-no-marker");
        for (tag, leaf, before, after) in [
            ("read-only", TRIAL_APP_GUID, 0o500, 0o700),
            ("lost-w-and-x", TRIAL_DIR_NAME, 0o400, 0o700),
            ("execute-only", TRIAL_APP_GUID, 0o100, 0o300),
            ("no-access", TRIAL_DIR_NAME, 0o000, 0o300),
            ("wide-read-only", TRIAL_APP_GUID, 0o555, 0o700),
        ] {
            let dir = base.join(tag).join(leaf);
            fs::create_dir_all(&dir).unwrap();
            fs::set_permissions(&dir, fs::Permissions::from_mode(before)).unwrap();
            for run in 0..2 {
                let left = trial_days_left_in(&dir, 40, Local::now().naive_local());
                assert!((39..=40).contains(&left), "{tag} run {run} left={left}");
                assert_eq!(
                    mode(&dir),
                    after,
                    "{tag} run {run}: leaf write bit not healed"
                );
                assert_eq!(
                    mode(&dir.join(TRIAL_MARKER_NAME)),
                    0o600,
                    "{tag} run {run}: fresh marker not owner-only"
                );
            }
            // Restore full access so cleanup can remove the tree
            // on a non-root test host too.
            fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
        }
        let _ = fs::remove_dir_all(&base);
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_trial_leaf_without_owner_access_degrades_instead_of_panicking() {
        // A symlinked trial leaf (a dotfiles-managed relocation)
        // is followed, but its target is never chmod-ed: the
        // target may be an unrelated directory that merely
        // happens to be linked in, exactly as with a symlinked
        // config dir. So when the target lost its owner write
        // bit (no marker yet: the exclusive create answers
        // EACCES) or its owner execute bit (even an existing
        // marker answers EACCES instead of AlreadyExists), the
        // leaf cannot be healed the way a real app-owned leaf
        // is — and panicking startup on every launch leaves no
        // in-app recovery, not even entering a license. The
        // safe degradation is an expired trial (never a fresh
        // grant an unwritable leaf could renew) with the target
        // mode and any existing marker untouched, so fixing the
        // target's permissions resumes the real trial answer.
        // A read-only target whose marker already exists needs
        // no write and must keep answering normally. Root masks
        // EACCES, so the degraded assertions only bite on a
        // non-root test host; the mode-unchanged pin holds
        // either way.
        use std::os::unix::fs::PermissionsExt;
        // SAFETY: geteuid has no preconditions.
        let root = unsafe { libc::geteuid() } == 0;
        let mode = |path: &Path| fs::symlink_metadata(path).unwrap().permissions().mode() & 0o777;
        let base = trial_test_dir("symlinked-leaf-no-owner-access");
        for (tag, leaf, target_mode, with_marker, degraded) in [
            ("no-write-no-marker", TRIAL_APP_GUID, 0o555, false, true),
            ("no-execute-with-marker", TRIAL_DIR_NAME, 0o644, true, true),
            ("no-access-with-marker", TRIAL_APP_GUID, 0o000, true, true),
            ("execute-only-no-marker", TRIAL_DIR_NAME, 0o100, false, true),
            ("read-only-with-marker", TRIAL_APP_GUID, 0o500, true, false),
            (
                "write-execute-no-marker",
                TRIAL_DIR_NAME,
                0o300,
                false,
                false,
            ),
        ] {
            let case = base.join(tag);
            let target = case.join("relocated-target");
            fs::create_dir_all(&target).unwrap();
            let marker = target.join(TRIAL_MARKER_NAME);
            let mtime_before = if with_marker {
                fs::write(&marker, "existing marker").unwrap();
                Some(fs::metadata(&marker).unwrap().modified().unwrap())
            } else {
                None
            };
            let link = case.join(leaf);
            std::os::unix::fs::symlink(&target, &link).unwrap();
            fs::set_permissions(&target, fs::Permissions::from_mode(target_mode)).unwrap();
            for run in 0..2 {
                let left = trial_days_left_in(&link, 40, Local::now().naive_local());
                if degraded && !root {
                    assert_eq!(left, 0, "{tag} run {run}: expected expired trial");
                } else {
                    assert!((39..=40).contains(&left), "{tag} run {run} left={left}");
                }
                assert_eq!(
                    mode(&target),
                    target_mode,
                    "{tag} run {run}: symlink target was chmod-ed"
                );
            }
            // Restore access, then verify nothing was created or
            // rewritten behind the degraded answer, and that
            // the real trial answer resumes once the target is
            // reachable again.
            fs::set_permissions(&target, fs::Permissions::from_mode(0o700)).unwrap();
            if let Some(mtime_before) = mtime_before {
                assert_eq!(
                    fs::metadata(&marker).unwrap().modified().unwrap(),
                    mtime_before,
                    "{tag}: degradation moved the trial start"
                );
            } else if degraded && !root {
                assert!(
                    !marker.exists(),
                    "{tag}: marker created despite no owner write"
                );
            }
            let left = trial_days_left_in(&link, 40, Local::now().naive_local());
            assert!((39..=40).contains(&left), "{tag} recovered left={left}");
            assert_eq!(mode(&target), 0o700, "{tag}: recovered target chmod-ed");
        }
        let _ = fs::remove_dir_all(&base);
    }

    #[cfg(unix)]
    #[test]
    fn trial_ancestor_without_owner_access_degrades_instead_of_panicking() {
        // Permission damage on an ANCESTOR of the trial leaf
        // (the `Installer`/`Microsoft.Windows` chain, the config
        // dir, or a relocated ancestor target) cannot be healed
        // the way the app-owned leaf can: ancestors are not
        // ours to chmod. An ancestor that lost owner execute
        // makes even stat-ing the leaf answer EACCES, and one
        // that lost owner write makes creating a missing leaf
        // answer EACCES — both panicked startup on every
        // launch, with no in-app recovery, not even entering a
        // license. Like a symlinked leaf whose target denies
        // access, that reads as an expired trial (the safe
        // direction, never a fresh grant), with the ancestor
        // mode and any existing marker untouched, so fixing
        // the ancestor's permissions resumes the real answer.
        // An execute-only ancestor still traverses to an
        // existing marker and must keep answering normally.
        // Root masks EACCES, so the degraded assertions only
        // bite on a non-root test host; the mode-unchanged pin
        // holds either way.
        use std::os::unix::fs::PermissionsExt;
        // SAFETY: geteuid has no preconditions.
        let root = unsafe { libc::geteuid() } == 0;
        let mode = |path: &Path| fs::symlink_metadata(path).unwrap().permissions().mode() & 0o777;
        let base = trial_test_dir("ancestor-no-owner-access");
        for (tag, leaf, ancestor_mode, with_leaf, with_marker, degraded) in [
            (
                "no-execute-with-marker",
                TRIAL_APP_GUID,
                0o600,
                true,
                true,
                true,
            ),
            (
                "no-access-with-marker",
                TRIAL_DIR_NAME,
                0o000,
                true,
                true,
                true,
            ),
            (
                "no-write-no-leaf",
                TRIAL_APP_GUID,
                0o555,
                false,
                false,
                true,
            ),
            (
                "read-only-no-leaf",
                TRIAL_DIR_NAME,
                0o500,
                false,
                false,
                true,
            ),
            (
                "execute-only-with-marker",
                TRIAL_APP_GUID,
                0o100,
                true,
                true,
                false,
            ),
        ] {
            let case = base.join(tag);
            let ancestor = case.join("ancestor");
            let dir = ancestor.join(leaf);
            let marker = dir.join(TRIAL_MARKER_NAME);
            let mtime_before = if with_leaf {
                fs::create_dir_all(&dir).unwrap();
                if with_marker {
                    fs::write(&marker, "existing marker").unwrap();
                    Some(fs::metadata(&marker).unwrap().modified().unwrap())
                } else {
                    None
                }
            } else {
                fs::create_dir_all(&ancestor).unwrap();
                None
            };
            fs::set_permissions(&ancestor, fs::Permissions::from_mode(ancestor_mode)).unwrap();
            for run in 0..2 {
                let left = trial_days_left_in(&dir, 40, Local::now().naive_local());
                if degraded && !root {
                    assert_eq!(left, 0, "{tag} run {run}: expected expired trial");
                } else {
                    assert!((39..=40).contains(&left), "{tag} run {run} left={left}");
                }
                assert_eq!(
                    mode(&ancestor),
                    ancestor_mode,
                    "{tag} run {run}: ancestor was chmod-ed"
                );
            }
            // Restore access, then verify nothing was created or
            // rewritten behind the degraded answer, and that
            // the real trial answer resumes once the ancestor
            // is reachable again.
            fs::set_permissions(&ancestor, fs::Permissions::from_mode(0o700)).unwrap();
            if let Some(mtime_before) = mtime_before {
                assert_eq!(
                    fs::metadata(&marker).unwrap().modified().unwrap(),
                    mtime_before,
                    "{tag}: degradation moved the trial start"
                );
            } else if degraded && !root {
                assert!(!dir.exists(), "{tag}: leaf created despite no owner write");
            }
            let left = trial_days_left_in(&dir, 40, Local::now().naive_local());
            assert!((39..=40).contains(&left), "{tag} recovered left={left}");
            assert_eq!(mode(&ancestor), 0o700, "{tag}: recovered ancestor chmod-ed");
        }
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn trial_error_degrades_only_unhealable_environment_failures() {
        // The classification seam behind the degraded trial
        // answer: environmental failures the app cannot heal
        // degrade, shape failures keep the fatal boundary.
        // EROFS/ENOSPC/EDQUOT cannot be staged portably in a
        // unit test (a read-only mount, a full filesystem), so
        // pin them here by kind and, on unix, by raw errno —
        // the exact values the leaf/marker creates return.
        use io::ErrorKind;
        for kind in [
            ErrorKind::PermissionDenied,
            ErrorKind::ReadOnlyFilesystem,
            ErrorKind::StorageFull,
            ErrorKind::QuotaExceeded,
            ErrorKind::InvalidFilename,
            ErrorKind::StaleNetworkFileHandle,
            ErrorKind::FileTooLarge,
        ] {
            assert!(
                trial_error_degrades(&io::Error::new(kind, "probe")),
                "{kind:?} must degrade"
            );
        }
        for kind in [
            ErrorKind::AlreadyExists,
            ErrorKind::InvalidInput,
            ErrorKind::NotFound,
            ErrorKind::NotADirectory,
            ErrorKind::IsADirectory,
            ErrorKind::Interrupted,
            ErrorKind::Other,
        ] {
            assert!(
                !trial_error_degrades(&io::Error::new(kind, "probe")),
                "{kind:?} must stay fatal"
            );
        }
        #[cfg(unix)]
        for errno in [
            libc::EACCES,
            libc::EROFS,
            libc::ENOSPC,
            libc::EDQUOT,
            libc::ELOOP,
            libc::ENAMETOOLONG,
            libc::EIO,
        ] {
            assert!(
                trial_error_degrades(&io::Error::from_raw_os_error(errno)),
                "errno {errno} must degrade"
            );
        }
        #[cfg(unix)]
        for errno in [libc::EEXIST, libc::ENOENT, libc::ENOTDIR, libc::EISDIR] {
            assert!(
                !trial_error_degrades(&io::Error::from_raw_os_error(errno)),
                "errno {errno} must stay fatal"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn trial_symlink_loop_degrades_instead_of_panicking() {
        // A symlink loop at the marker or at the leaf itself
        // answers ELOOP on every launch and cannot be healed
        // by the app (it must not delete or retarget a link it
        // does not own). Panicking bricks startup with no
        // in-app recovery, not even entering a license, so it
        // reads as an expired trial like unhealable permission
        // damage; the link is untouched, and removing it
        // resumes the real answer.
        let base = trial_test_dir("symlink-loop");
        // Marker loop: `config.ini` -> itself.
        let dir = base.join(TRIAL_APP_GUID);
        fs::create_dir_all(&dir).unwrap();
        let marker = dir.join(TRIAL_MARKER_NAME);
        std::os::unix::fs::symlink(TRIAL_MARKER_NAME, &marker).unwrap();
        for run in 0..2 {
            assert_eq!(
                trial_days_left_in(&dir, 40, Local::now().naive_local()),
                0,
                "marker loop run {run}: expected expired trial"
            );
            assert_eq!(
                fs::read_link(&marker).unwrap(),
                Path::new(TRIAL_MARKER_NAME),
                "marker loop run {run}: link was retargeted"
            );
        }
        fs::remove_file(&marker).unwrap();
        let left = trial_days_left_in(&dir, 40, Local::now().naive_local());
        assert!(
            (39..=40).contains(&left),
            "marker loop recovered left={left}"
        );
        // Leaf loop: the trial dir itself -> itself.
        let leaf_parent = base.join("leaf-loop");
        fs::create_dir_all(&leaf_parent).unwrap();
        let leaf = leaf_parent.join(TRIAL_DIR_NAME);
        std::os::unix::fs::symlink(TRIAL_DIR_NAME, &leaf).unwrap();
        for run in 0..2 {
            assert_eq!(
                trial_days_left_in(&leaf, 40, Local::now().naive_local()),
                0,
                "leaf loop run {run}: expected expired trial"
            );
            assert_eq!(
                fs::read_link(&leaf).unwrap(),
                Path::new(TRIAL_DIR_NAME),
                "leaf loop run {run}: link was retargeted"
            );
        }
        fs::remove_file(&leaf).unwrap();
        let left = trial_days_left_in(&leaf, 40, Local::now().naive_local());
        assert!((39..=40).contains(&left), "leaf loop recovered left={left}");
        let _ = fs::remove_dir_all(&base);
    }

    #[cfg(unix)]
    #[test]
    fn trial_overlong_leaf_path_degrades_instead_of_panicking() {
        // A leaf component past the filesystem's name limit
        // (a very deep relocated config home) answers
        // ENAMETOOLONG on every launch; nothing the app does
        // can shorten the path, so it degrades to an expired
        // trial instead of panicking startup.
        let base = trial_test_dir("overlong-leaf");
        fs::create_dir_all(&base).unwrap();
        let dir = base.join("a".repeat(300));
        for run in 0..2 {
            assert_eq!(
                trial_days_left_in(&dir, 40, Local::now().naive_local()),
                0,
                "overlong run {run}: expected expired trial"
            );
        }
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn unreadable_marker_time_is_1601_floor_not_fresh_trial() {
        // .NET GetCreationTime on a missing path -> 1601-01-01 local,
        // which reads as long expired — never a fresh 40 days.
        let missing = Path::new("/nonexistent/openrecorder-license/config.ini");
        assert_eq!(creation_local_or_floor(missing), dt(1601, 1, 1));
    }

    #[test]
    fn zero_birth_time_sentinel_falls_back_to_mtime() {
        // Some filesystems report a birth time of exactly zero
        // instead of reporting it unsupported: statx `btime` 0 on
        // Linux (zero create-time field / server with no creation
        // time) and a zero FILETIME (1601-01-01 UTC) on Windows
        // (e.g. a redirected profile on a share that carries no
        // creation time). Trusting either sentinel as the trial
        // start expires a fresh 40-day trial on its first launch
        // even though the write-once marker's mtime is the real
        // creation instant — the same instant the mtime fallback
        // already uses when birth time is unsupported.
        use std::time::{Duration as StdDuration, UNIX_EPOCH};
        let mtime = UNIX_EPOCH + StdDuration::from_secs(1_700_000_000);
        let expected = DateTime::<Utc>::from(mtime)
            .with_timezone(&Local)
            .naive_local();
        assert_eq!(
            pick_creation_local(Some(UNIX_EPOCH), Some(mtime)),
            Some(expected)
        );
        let zero_filetime = UNIX_EPOCH - StdDuration::from_secs(11_644_473_600);
        assert_eq!(
            pick_creation_local(Some(zero_filetime), Some(mtime)),
            Some(expected)
        );
        // With no mtime to fall back to, a sentinel birth time is
        // no timestamp at all (the caller applies the expired
        // floor) — never a fresh trial.
        assert_eq!(pick_creation_local(Some(UNIX_EPOCH), None), None);
        assert_eq!(pick_creation_local(None, None), None);
    }

    #[test]
    fn out_of_range_birth_time_falls_back_instead_of_panicking() {
        // A corrupt or far-future filesystem timestamp outside
        // chrono's range must not panic at startup (the
        // `DateTime::<Utc>::from` conversion unwraps internally):
        // the sane mtime answers instead, and with no usable
        // timestamp at all the result is `None` (expired floor).
        use std::time::{Duration as StdDuration, UNIX_EPOCH};
        let mtime = UNIX_EPOCH + StdDuration::from_secs(1_700_000_000);
        let expected = DateTime::<Utc>::from(mtime)
            .with_timezone(&Local)
            .naive_local();
        let far_future = UNIX_EPOCH + StdDuration::from_secs(1 << 62);
        assert_eq!(
            pick_creation_local(Some(far_future), Some(mtime)),
            Some(expected)
        );
        assert_eq!(pick_creation_local(Some(far_future), None), None);
        assert_eq!(pick_creation_local(None, Some(far_future)), None);
    }

    #[test]
    fn real_birth_time_still_wins_over_mtime() {
        // The sentinel fallback must not weaken the anti-reset
        // shape: a real birth time answers even when the marker
        // was touched later, and a genuinely pre-epoch birth time
        // (clock set back at first launch — not a zero sentinel)
        // is kept as-is.
        use std::time::{Duration as StdDuration, UNIX_EPOCH};
        let birth = UNIX_EPOCH + StdDuration::from_secs(1_600_000_000);
        let touched = UNIX_EPOCH + StdDuration::from_secs(1_700_000_000);
        let expected = DateTime::<Utc>::from(birth)
            .with_timezone(&Local)
            .naive_local();
        assert_eq!(
            pick_creation_local(Some(birth), Some(touched)),
            Some(expected)
        );
        let pre_epoch = UNIX_EPOCH - StdDuration::from_secs(315_532_800); // ~1960
        let expected = DateTime::<Utc>::from(pre_epoch)
            .with_timezone(&Local)
            .naive_local();
        assert_eq!(
            pick_creation_local(Some(pre_epoch), Some(touched)),
            Some(expected)
        );
    }

    // ---------------- release-limited anchor ----------------------------

    #[test]
    fn build_date_matches_reference_linker_timestamp() {
        // The anchor is always the reference PE timestamp path (the old
        // `OPENRECORDER_BUILD_DATE` override was removed — see
        // `build_date_time`).
        // The anchor must be the reference PE TimeDateStamp expressed in
        // local time: UTC wall 2022-12-03 09:13:52 plus a whole-hours
        // offset (the specified `.Hours` truncation).
        let expected_utc_wall = ymd(2022, 12, 3).and_hms_opt(9, 13, 52).unwrap();
        let got = build_date_time();
        let delta = got - expected_utc_wall;
        let hours = delta.num_hours();
        assert_eq!(delta, Duration::hours(hours), "offset must be whole hours");
        assert!(
            (-12..=14).contains(&hours),
            "local UTC offset out of range: {hours}h"
        );
    }

    #[test]
    fn release_limited_serial_anchors_to_reference_build_date() {
        // months=282 -> expiry 2023-06-30, after the 2022-12-03 reference
        // stamp in every real timezone -> OK.
        let ok_serial = mint_serial("rl-ok", 282, true);
        assert_eq!(verify_key("rl-ok", &ok_serial), VerifyResult::Ok);
        // months=270 -> expiry 2022-06-30, before the stamp -> Expired.
        // (Under the old 2025-01-01 fallback both would be Expired.)
        let exp_serial = mint_serial("rl-exp", 270, true);
        assert_eq!(verify_key("rl-exp", &exp_serial), VerifyResult::Expired);
    }
}
