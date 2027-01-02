//! Glue between the engine (`PlaybackEngine` / `Recorder`) and the
//! `PlaybackStrip` / `RecordStrip` Slint windows — ports the UI-side state
//! updates the specification and the specification perform.
//!
//! The `.slint` files own pixels and callbacks; this module owns the
//! verbatim strings, the progress/count math and the button-state machine,
//! all unit-testable without a running engine or a display.
//!
//! C# references (cross-platform design ports, which mirror the specified behaviour reference code):
//! - the specification: `NotifyStarted`, `PauseResume`, `OnEngineStopped`,
//!   `UpdatePlayCount`, the `ProgressChanged`/`PlaybackIterationChanged`/
//!   `StatusChanged`/`PlaybackFinished` handlers and `IPlaybackHost`.
//! - the specification: `TogglePause`-equivalent pause/resume caption
//!   swaps, `StopRecording` (MouseUp -> trim clicks -> owner stop) and
//!   the tooltip strings.

use openrecorder_engine::{hotkey_string, PlaybackEvent, Settings};

/// OS dark-mode flag for the custom caption chrome. Snapshotted at
/// startup BEFORE `force_light_appearance` pins the app to Aqua, then
/// kept current by `refresh_chrome_dark` so flipping the system
/// theme mid-session (GNOME/KDE/macOS dark toggle, sunset auto mode)
/// recolours the caption without a restart — native titlebars track
/// the system appearance live. The custom caption follows the SYSTEM
/// appearance — the Wine reference's titlebar goes dark under macOS
/// dark mode even though its client stays light.
/// Caption colours used while a high-contrast theme is active:
/// the operating system's own palette where it exposes one
/// (Windows `GetSysColor`), otherwise a maximum-contrast neutral
/// palette (macOS Increase Contrast, Linux high-contrast GTK/KDE
/// themes expose no caption palette to mirror). The custom
/// caption is drawn by us, so without these it kept its light
/// face and ink under a high-contrast theme that recolours every
/// native caption. RGB triples; converted to Slint colours at
/// the apply site.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct CaptionColors {
    pub bg: [u8; 3],
    pub text: [u8; 3],
    pub edge: [u8; 3],
    pub hover_bg: [u8; 3],
    pub hover_text: [u8; 3],
}

/// Win32 `COLORREF` (0x00BBGGRR) to an RGB triple.
#[cfg(any(windows, test))]
fn colorref_rgb(colorref: u32) -> [u8; 3] {
    [
        (colorref & 0xff) as u8,
        ((colorref >> 8) & 0xff) as u8,
        ((colorref >> 16) & 0xff) as u8,
    ]
}

impl CaptionColors {
    /// Map Win32 `COLORREF` system colours onto the caption
    /// palette: active-caption face/text for the bar, active
    /// border for its bottom edge, highlight pair for
    /// caption-button hover (including close — high-contrast
    /// themes do not keep the red close hover).
    #[cfg(any(windows, test))]
    fn from_sys_colors(
        active_caption: u32,
        caption_text: u32,
        active_border: u32,
        highlight: u32,
        highlight_text: u32,
    ) -> Self {
        Self {
            bg: colorref_rgb(active_caption),
            text: colorref_rgb(caption_text),
            edge: colorref_rgb(active_border),
            hover_bg: colorref_rgb(highlight),
            hover_text: colorref_rgb(highlight_text),
        }
    }

    /// Maximum-contrast neutral caption palette for platforms
    /// whose high-contrast setting carries no caption colours of
    /// its own (macOS Increase Contrast, Linux `HighContrast` /
    /// `HighContrastInverse` GTK themes, KDE high-contrast
    /// schemes): black on white for the light variant, white on
    /// black for the dark/inverse one, caption-button hover
    /// inverting the pair. This is an approximation of the
    /// native caption, not a sampled system palette.
    #[cfg(any(not(windows), test))]
    fn high_contrast_default(dark: bool) -> Self {
        let (bg, text) = if dark {
            ([0, 0, 0], [255, 255, 255])
        } else {
            ([255, 255, 255], [0, 0, 0])
        };
        Self {
            bg,
            text,
            edge: text,
            hover_bg: text,
            hover_text: bg,
        }
    }
}

/// Client-area colours from the operating system while a
/// high-contrast theme is active (Windows `GetSysColor`). The
/// client area is custom-drawn with a hardcoded light palette
/// (dialog face, white lists, blue selection), which a
/// high-contrast theme would otherwise leave unreadable against
/// the recoloured native windows around it. Only the main
/// surfaces consume these so far (main window + command list,
/// launcher list, dialog client background/title/buttons);
/// menus, the palette rail and per-form label/widget colours
/// still use the hardcoded palette under high contrast.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct ClientColors {
    /// Dialog/toolbar face (`COLOR_BTNFACE`).
    pub face: [u8; 3],
    /// Text on the face (`COLOR_BTNTEXT`).
    pub face_text: [u8; 3],
    /// List/text-field background (`COLOR_WINDOW`).
    pub window: [u8; 3],
    /// Text on the window background (`COLOR_WINDOWTEXT`).
    pub window_text: [u8; 3],
    /// Selection background (`COLOR_HIGHLIGHT`).
    pub highlight: [u8; 3],
    /// Selected text (`COLOR_HIGHLIGHTTEXT`).
    pub highlight_text: [u8; 3],
    /// Disabled text (`COLOR_GRAYTEXT`).
    pub gray_text: [u8; 3],
    /// Control/list borders and grid lines (`COLOR_WINDOWFRAME`).
    pub border: [u8; 3],
}

impl ClientColors {
    /// Max-contrast neutral client palette for platforms that
    /// expose a high-contrast flag but no system palette
    /// (macOS Increase Contrast, Linux HC themes).
    #[cfg(not(windows))]
    fn high_contrast_default(dark: bool) -> Self {
        let (bg, text) = if dark {
            ([0, 0, 0], [255, 255, 255])
        } else {
            ([255, 255, 255], [0, 0, 0])
        };
        Self {
            face: bg,
            face_text: text,
            window: bg,
            window_text: text,
            highlight: text,
            highlight_text: bg,
            gray_text: text,
            border: text,
        }
    }
    /// Map Win32 `COLORREF` system colours onto the client
    /// palette, in field order: button face/text, window
    /// background/text, highlight pair, gray text, window frame.
    #[cfg(any(windows, test))]
    fn from_sys_colors(sys: [u32; 8]) -> Self {
        Self {
            face: colorref_rgb(sys[0]),
            face_text: colorref_rgb(sys[1]),
            window: colorref_rgb(sys[2]),
            window_text: colorref_rgb(sys[3]),
            highlight: colorref_rgb(sys[4]),
            highlight_text: colorref_rgb(sys[5]),
            gray_text: colorref_rgb(sys[6]),
            border: colorref_rgb(sys[7]),
        }
    }
}

/// Caption + client palettes of an active high-contrast theme.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct HighContrastColors {
    pub caption: CaptionColors,
    pub client: ClientColors,
}

impl HighContrastColors {
    #[cfg(not(windows))]
    fn high_contrast_default(dark: bool) -> Self {
        Self {
            caption: CaptionColors::high_contrast_default(dark),
            client: ClientColors::high_contrast_default(dark),
        }
    }
}

/// One snapshot of the system appearance the chrome follows:
/// dark-mode flag plus, when a high-contrast theme is active, the
/// system caption/client palettes that override the hardcoded
/// light/dark caption and light client colours.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct ChromeTheme {
    pub dark: bool,
    pub high_contrast: Option<HighContrastColors>,
}

impl ChromeTheme {
    const LIGHT: Self = Self {
        dark: false,
        high_contrast: None,
    };
    #[cfg(test)]
    const DARK: Self = Self {
        dark: true,
        high_contrast: None,
    };
}

/// Cached caption theme snapshot + last detection time.
struct ChromeDarkState {
    value: ChromeTheme,
    last_check: Option<std::time::Instant>,
}

impl ChromeDarkState {
    /// Re-detect at most once per `CHROME_DARK_REFRESH_INTERVAL`
    /// (the Linux detector spawns `gsettings`); returns the current
    /// value and whether it flipped.
    fn refresh_changed(
        &mut self,
        now: std::time::Instant,
        detect: impl FnOnce() -> ChromeTheme,
    ) -> (ChromeTheme, bool) {
        let due = self
            .last_check
            .is_none_or(|last| now.duration_since(last) >= CHROME_DARK_REFRESH_INTERVAL);
        let mut changed = false;
        if due {
            let detected = detect();
            changed = detected != self.value;
            self.value = detected;
            self.last_check = Some(now);
        }
        (self.value, changed)
    }

    /// Forget the last check so the next refresh re-detects
    /// immediately, bypassing the throttle. The portal
    /// `SettingChanged` watcher calls this when the desktop reports
    /// an appearance change, so a flip recolours the caption at
    /// once instead of up to `CHROME_DARK_REFRESH_INTERVAL` later.
    #[cfg(any(target_os = "linux", test))]
    fn invalidate(&mut self) {
        self.last_check = None;
    }
}

/// How often the long-lived windows re-check the system theme. A few
/// seconds of latency on a theme flip is invisible next to the cost
/// of spawning `gsettings` on every 50ms UI tick.
const CHROME_DARK_REFRESH_INTERVAL: std::time::Duration = std::time::Duration::from_secs(3);

static CHROME_DARK: std::sync::Mutex<ChromeDarkState> = std::sync::Mutex::new(ChromeDarkState {
    value: ChromeTheme::LIGHT,
    last_check: None,
});

/// Call once at startup on the main thread, before
/// `force_light_appearance`. Always light on Windows (parity — see
/// `detect_dark_mode_inner`); macOS/Linux follow the system theme.
pub fn init_chrome_dark() {
    let mut state = CHROME_DARK.lock().unwrap_or_else(|e| e.into_inner());
    state.value = detect_chrome_theme();
    state.last_check = Some(std::time::Instant::now());
    drop(state);
    #[cfg(target_os = "linux")]
    start_portal_settings_watcher();
}

/// Whether custom caption chrome should render dark (system dark mode).
pub fn chrome_dark() -> bool {
    CHROME_DARK
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .value
        .dark
}

/// Current caption theme snapshot (dark flag + high-contrast
/// system palette when active).
pub fn chrome_theme() -> ChromeTheme {
    CHROME_DARK.lock().unwrap_or_else(|e| e.into_inner()).value
}

/// The desktop reported an appearance change (portal
/// `SettingChanged` on Linux): drop the throttle and refresh on
/// the UI thread right away. The refresh re-runs the full
/// detection, so the existing source precedence (GTK_THEME,
/// gsettings, settings.ini, kdeglobals) still decides the value —
/// the signal is only a wake-up, never the source of truth. A
/// second wake-up shortly after covers a detector read racing the
/// desktop's own settings write. Safe to call from any thread;
/// when no event loop is running yet the invalidation alone makes
/// the next tick/timer refresh pick the flip up.
#[cfg(target_os = "linux")]
fn note_system_theme_changed() {
    CHROME_DARK
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .invalidate();
    let _ = slint::invoke_from_event_loop(|| {
        refresh_chrome_dark();
    });
}

/// Re-check the system theme (throttled) and return the current
/// value. The main-window and launcher ticks call this and push the
/// result into their caption property when it changes; a flip also
/// pushes live into every open dialog registered via
/// `bind_chrome_dark!`, so a dialog opened before the flip recolours
/// instead of keeping its creation-time caption until reopened.
pub fn refresh_chrome_dark() -> bool {
    let mut state = CHROME_DARK.lock().unwrap_or_else(|e| e.into_inner());
    CHROME_DARK_TARGETS
        .with(|targets| {
            push_chrome_dark_if_changed(
                &mut state,
                &mut targets.borrow_mut(),
                std::time::Instant::now(),
                detect_chrome_theme_live,
            )
        })
        .dark
}

/// Weak setters of the currently open dialogs' `chrome-dark`
/// properties. Each returns `false` once its dialog is gone, so a
/// push prunes dead entries. UI-thread only (Slint weak handles are
/// not `Send`), hence thread-local storage.
#[derive(Default)]
struct ChromeDarkTargets {
    targets: Vec<Box<dyn FnMut(ChromeTheme) -> bool>>,
}

impl ChromeDarkTargets {
    fn register(&mut self, target: impl FnMut(ChromeTheme) -> bool + 'static) {
        self.targets.push(Box::new(target));
    }

    /// Push `theme` to every live target, dropping dead ones.
    fn apply(&mut self, theme: ChromeTheme) {
        self.targets.retain_mut(|target| target(theme));
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.targets.len()
    }
}

/// Refresh `state` (throttled) and, only on a flip, push the new
/// value to the open-dialog targets. Returns the current value.
fn push_chrome_dark_if_changed(
    state: &mut ChromeDarkState,
    targets: &mut ChromeDarkTargets,
    now: std::time::Instant,
    detect: impl FnOnce() -> ChromeTheme,
) -> ChromeTheme {
    let (value, changed) = state.refresh_changed(now, detect);
    if changed {
        targets.apply(value);
    }
    value
}

thread_local! {
    static CHROME_DARK_TARGETS: std::cell::RefCell<ChromeDarkTargets> =
        std::cell::RefCell::new(ChromeDarkTargets::default());
    static CHROME_DARK_TIMER: std::cell::RefCell<Option<slint::Timer>> =
        const { std::cell::RefCell::new(None) };
}

/// Register an open dialog's `chrome-dark` setter for live theme
/// flips (see `bind_chrome_dark!`). Registering also prunes setters
/// of dialogs closed since the last flip, so the registry cannot
/// grow unboundedly in a session where the theme never changes, and
/// starts the refresh timer: dialogs can be the only window alive
/// (startup Trial gate, the fallback-prompt helper process), where
/// no main-window/launcher tick exists to drive `refresh_chrome_dark`.
pub fn register_chrome_dark_target(target: impl FnMut(ChromeTheme) -> bool + 'static) {
    let current = chrome_theme();
    CHROME_DARK_TARGETS.with(|targets| {
        let mut targets = targets.borrow_mut();
        targets.register(target);
        targets.apply(current);
    });
    CHROME_DARK_TIMER.with(|timer| {
        let mut timer = timer.borrow_mut();
        if timer.is_none() {
            let refresh = slint::Timer::default();
            refresh.start(
                slint::TimerMode::Repeated,
                std::time::Duration::from_secs(1),
                || {
                    refresh_chrome_dark();
                },
            );
            *timer = Some(refresh);
        }
    });
}

/// Set a dialog form's `chrome-dark` caption property now and keep
/// it following live system theme flips while the dialog stays open.
/// Use instead of a one-shot `set_chrome_dark(chrome_dark())`, which
/// froze the caption at its creation-time theme.
#[macro_export]
macro_rules! bind_chrome_dark {
    ($form:ident) => {{
        $crate::apply_chrome_theme!($form, $crate::strips::chrome_theme());
        let weak = slint::ComponentHandle::as_weak(&$form);
        $crate::strips::register_chrome_dark_target(move |theme| match weak.upgrade() {
            Some(form) => {
                $crate::apply_chrome_theme!(form, theme);
                true
            }
            None => false,
        });
    }};
}

/// Push a caption theme snapshot into a dialog form: the
/// `chrome-dark` flag and high-contrast caption palette
/// properties the form declares itself (forwarded to
/// `DialogWindow` in its `.slint` file). A macro because every generated form type
/// exposes the same inherent setter names but no shared trait.
#[macro_export]
macro_rules! apply_chrome_theme {
    ($form:ident, $theme:expr) => {{
        let theme = $theme;
        $form.set_chrome_dark(theme.dark);
        $form.set_chrome_high_contrast(theme.high_contrast.is_some());
        if let Some(colors) = theme.high_contrast {
            let caption = colors.caption;
            $form.set_chrome_caption_hc_bg($crate::strips::caption_slint_color(caption.bg));
            $form.set_chrome_caption_hc_text($crate::strips::caption_slint_color(caption.text));
            $form.set_chrome_caption_hc_edge($crate::strips::caption_slint_color(caption.edge));
            $form.set_chrome_caption_hc_hover_bg($crate::strips::caption_slint_color(
                caption.hover_bg,
            ));
            $form.set_chrome_caption_hc_hover_text($crate::strips::caption_slint_color(
                caption.hover_text,
            ));
            let client = colors.client;
            $form.set_chrome_client_hc_face($crate::strips::caption_slint_color(client.face));
            $form.set_chrome_client_hc_face_text($crate::strips::caption_slint_color(
                client.face_text,
            ));
            $form.set_chrome_client_hc_window($crate::strips::caption_slint_color(client.window));
            $form.set_chrome_client_hc_window_text($crate::strips::caption_slint_color(
                client.window_text,
            ));
            $form.set_chrome_client_hc_highlight($crate::strips::caption_slint_color(
                client.highlight,
            ));
            $form.set_chrome_client_hc_highlight_text($crate::strips::caption_slint_color(
                client.highlight_text,
            ));
            $form.set_chrome_client_hc_gray_text($crate::strips::caption_slint_color(
                client.gray_text,
            ));
            $form.set_chrome_client_hc_border($crate::strips::caption_slint_color(client.border));
        }
    }};
}

/// RGB triple to a Slint colour (caption palette apply sites).
pub fn caption_slint_color(rgb: [u8; 3]) -> slint::Color {
    slint::Color::from_rgb_u8(rgb[0], rgb[1], rgb[2])
}

fn detect_chrome_theme() -> ChromeTheme {
    ChromeTheme {
        dark: detect_dark_mode_inner(),
        high_contrast: detect_high_contrast_colors(),
    }
}

/// High-contrast caption palette, when a high-contrast theme is
/// active. Windows: `SPI_GETHIGHCONTRAST` reports the flag and
/// `GetSysColor` supplies the theme's caption/highlight colours
/// so the custom caption matches the native captions around it.
/// macOS Increase Contrast and Linux high-contrast GTK/KDE
/// themes expose no caption palette, so detection there pairs
/// the platform flag/theme name with
/// `HighContrastColors::high_contrast_default` (caption + client).
#[cfg(windows)]
fn detect_high_contrast_colors() -> Option<HighContrastColors> {
    use windows_sys::Win32::Graphics::Gdi::{
        GetSysColor, COLOR_ACTIVEBORDER, COLOR_ACTIVECAPTION, COLOR_BTNFACE, COLOR_BTNTEXT,
        COLOR_CAPTIONTEXT, COLOR_GRAYTEXT, COLOR_HIGHLIGHT, COLOR_HIGHLIGHTTEXT, COLOR_WINDOW,
        COLOR_WINDOWFRAME, COLOR_WINDOWTEXT,
    };
    use windows_sys::Win32::UI::Accessibility::{HCF_HIGHCONTRASTON, HIGHCONTRASTW};
    use windows_sys::Win32::UI::WindowsAndMessaging::{SystemParametersInfoW, SPI_GETHIGHCONTRAST};
    let mut hc = HIGHCONTRASTW {
        cbSize: std::mem::size_of::<HIGHCONTRASTW>() as u32,
        dwFlags: 0,
        lpszDefaultScheme: std::ptr::null_mut(),
    };
    // SAFETY: `hc` is a valid HIGHCONTRASTW out-pointer with
    // cbSize set; SPI_GETHIGHCONTRAST only writes dwFlags (and
    // the scheme pointer, which we never read or free — it
    // points into system-owned storage for this query).
    let ok = unsafe {
        SystemParametersInfoW(
            SPI_GETHIGHCONTRAST,
            std::mem::size_of::<HIGHCONTRASTW>() as u32,
            &mut hc as *mut HIGHCONTRASTW as *mut _,
            0,
        )
    };
    if ok == 0 || hc.dwFlags & HCF_HIGHCONTRASTON == 0 {
        return None;
    }
    // SAFETY: GetSysColor takes a plain index and returns a
    // COLORREF; no preconditions.
    let sys = |index| unsafe { GetSysColor(index) };
    Some(HighContrastColors {
        caption: CaptionColors::from_sys_colors(
            sys(COLOR_ACTIVECAPTION),
            sys(COLOR_CAPTIONTEXT),
            sys(COLOR_ACTIVEBORDER),
            sys(COLOR_HIGHLIGHT),
            sys(COLOR_HIGHLIGHTTEXT),
        ),
        client: ClientColors::from_sys_colors([
            sys(COLOR_BTNFACE),
            sys(COLOR_BTNTEXT),
            sys(COLOR_WINDOW),
            sys(COLOR_WINDOWTEXT),
            sys(COLOR_HIGHLIGHT),
            sys(COLOR_HIGHLIGHTTEXT),
            sys(COLOR_GRAYTEXT),
            sys(COLOR_WINDOWFRAME),
        ]),
    })
}

/// macOS Increase Contrast (System Settings > Accessibility >
/// Display). `NSWorkspace` reports the live setting, so the
/// throttled refresh picks a mid-session toggle up like the
/// dark-mode flip; the palette variant follows the system dark
/// flag. Called only from the UI thread (startup init, window
/// ticks, dialog refresh timer).
#[cfg(target_os = "macos")]
fn detect_high_contrast_colors() -> Option<HighContrastColors> {
    use objc2_app_kit::NSWorkspace;
    let workspace = NSWorkspace::sharedWorkspace();
    if !workspace.accessibilityDisplayShouldIncreaseContrast() {
        return None;
    }
    Some(HighContrastColors::high_contrast_default(
        detect_dark_mode_live(),
    ))
}

#[cfg(target_os = "linux")]
fn detect_high_contrast_colors() -> Option<HighContrastColors> {
    linux_high_contrast().map(HighContrastColors::high_contrast_default)
}

#[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
fn detect_high_contrast_colors() -> Option<HighContrastColors> {
    None
}

#[cfg(target_os = "macos")]
fn detect_dark_mode_inner() -> bool {
    use objc2::MainThreadMarker;
    use objc2_app_kit::{NSAppearanceNameDarkAqua, NSApplication};
    let Some(mtm) = MainThreadMarker::new() else {
        return false;
    };
    let app = NSApplication::sharedApplication(mtm);
    let name = app.effectiveAppearance().name();
    // `NSAppearanceNameDarkAqua` is an extern static — reading it is unsafe.
    let dark = unsafe { NSAppearanceNameDarkAqua };
    name.isEqualToString(dark)
}

#[cfg(target_os = "linux")]
fn detect_dark_mode_inner() -> bool {
    linux_dark_mode()
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn detect_dark_mode_inner() -> bool {
    // Windows: the reference is a WinForms app whose native caption
    // stays light under Windows dark mode (no immersive-dark opt-in),
    // so the custom caption stays light too — parity, not a gap.
    false
}

/// Live re-detection for `refresh_chrome_dark`. Linux re-runs the
/// same desktop checks as startup; Windows stays light outside
/// high-contrast themes (parity), whose palette is re-read so
/// toggling high contrast mid-session recolours the caption
/// (same for macOS Increase Contrast below). macOS cannot
/// re-read `effectiveAppearance` — `force_light_appearance`
/// pinned it to Aqua — so read the system-wide `AppleInterfaceStyle`
/// default instead ("Dark" when dark mode is on, absent when light;
/// it tracks the auto/sunset schedule too).
#[cfg(target_os = "macos")]
fn detect_chrome_theme_live() -> ChromeTheme {
    ChromeTheme {
        dark: detect_dark_mode_live(),
        // Increase Contrast is not pinned by
        // `force_light_appearance`, so re-read it live: toggling
        // it mid-session recolours open captions.
        high_contrast: detect_high_contrast_colors(),
    }
}

#[cfg(not(target_os = "macos"))]
fn detect_chrome_theme_live() -> ChromeTheme {
    detect_chrome_theme()
}

#[cfg(target_os = "macos")]
fn detect_dark_mode_live() -> bool {
    use objc2_foundation::{NSString, NSUserDefaults};
    let defaults = NSUserDefaults::standardUserDefaults();
    defaults
        .stringForKey(&NSString::from_str("AppleInterfaceStyle"))
        .is_some_and(|style| style.to_string() == "Dark")
}

/// Whether a portal `SettingChanged(namespace, key, value)` signal
/// reports an appearance change worth re-detecting for. The
/// standard namespace is `org.freedesktop.appearance` with keys
/// `color-scheme` and `contrast` (the high-contrast preference);
/// some portal backends also mirror the GNOME namespaces, which
/// are equally authoritative as a wake-up.
#[cfg(any(target_os = "linux", test))]
fn is_appearance_setting_changed(namespace: &str, key: &str) -> bool {
    matches!(
        (namespace, key),
        ("org.freedesktop.appearance", "color-scheme")
            | ("org.freedesktop.appearance", "contrast")
            | ("org.gnome.desktop.interface", "color-scheme")
            | ("org.gnome.desktop.interface", "gtk-theme")
            | ("org.gnome.desktop.a11y.interface", "high-contrast")
    )
}

/// Watch the session bus for portal appearance changes and call
/// `on_change` for each one. Blocks until the signal stream ends
/// (bus gone, portal restarted); returns `false` without blocking
/// when the bus or the match rule is unavailable, in which case
/// the throttled polling in `refresh_chrome_dark` remains the only
/// path, exactly as before. `address` overrides the session bus
/// (the fake-portal test drives a private bus).
#[cfg(target_os = "linux")]
fn portal_settings_watch_loop(address: Option<&str>, mut on_change: impl FnMut() + Send) -> bool {
    let builder = match address {
        Some(address) => zbus::blocking::connection::Builder::address(address),
        None => zbus::blocking::connection::Builder::session(),
    };
    let Ok(builder) = builder else { return false };
    let Ok(conn) = builder.build() else {
        return false;
    };
    let Ok(rule) = zbus::MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .interface("org.freedesktop.portal.Settings")
        .and_then(|b| b.member("SettingChanged"))
        .and_then(|b| b.path("/org/freedesktop/portal/desktop"))
        .map(|b| b.build())
    else {
        return false;
    };
    let Ok(iter) = zbus::blocking::MessageIterator::for_match_rule(rule, &conn, Some(16)) else {
        return false;
    };
    for msg in iter {
        let Ok(msg) = msg else { break };
        if let Ok((namespace, key, _value)) = msg
            .body()
            .deserialize::<(String, String, zbus::zvariant::OwnedValue)>()
        {
            if is_appearance_setting_changed(&namespace, &key) {
                on_change();
            }
        }
    }
    true
}

/// Start the portal `SettingChanged` watcher thread (once per
/// process). Signal-driven flips land immediately; if the bus or
/// portal is absent, or the stream later ends (portal restart),
/// the thread reconnects after a pause and the throttled polling
/// covers the gap meanwhile — no consent or desktop interaction is
/// involved, this is a plain settings signal subscription.
#[cfg(target_os = "linux")]
fn start_portal_settings_watcher() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        std::thread::spawn(|| loop {
            portal_settings_watch_loop(None, || {
                note_system_theme_changed();
                // Re-check shortly after in case the first
                // detection raced the desktop's settings write.
                std::thread::spawn(|| {
                    std::thread::sleep(std::time::Duration::from_millis(250));
                    note_system_theme_changed();
                });
            });
            std::thread::sleep(std::time::Duration::from_secs(5));
        });
    });
}

/// The per-user config directory the Linux theme probes read
/// (`$XDG_CONFIG_HOME`, else `~/.config`), or `None` when neither
/// is absolute: a relative `XDG_CONFIG_HOME` is invalid per the
/// XDG spec, and a relative (or empty) `HOME` would root the
/// probe under the launch directory, where a stray
/// `gtk-3.0/settings.ini`/`kdeglobals` could flip the caption
/// theme (the same rule the base-dir lookups apply).
#[cfg(target_os = "linux")]
fn linux_config_dir() -> Option<std::path::PathBuf> {
    linux_config_dir_from(
        std::env::var_os("XDG_CONFIG_HOME").as_deref(),
        std::env::var_os("HOME").as_deref(),
    )
}

/// Pure core of [`linux_config_dir`].
#[cfg(any(target_os = "linux", test))]
fn linux_config_dir_from(
    xdg_config_home: Option<&std::ffi::OsStr>,
    home: Option<&std::ffi::OsStr>,
) -> Option<std::path::PathBuf> {
    xdg_config_home
        .map(std::path::PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| {
            home.filter(|h| std::path::Path::new(h).is_absolute())
                .map(|h| std::path::PathBuf::from(h).join(".config"))
        })
}

/// Upper bound on bytes retained from a GTK/KDE theme config file
/// (`settings.ini`, `kdeglobals`). Real files are a few KiB; the
/// keys the probes read sit near the top, so 256 KiB is generous
/// headroom while keeping a huge or corrupt file from being loaded
/// whole on startup and every theme-refresh tick.
#[cfg(any(target_os = "linux", test))]
const THEME_FILE_MAX_BYTES: usize = 256 * 1024;

/// Read a theme config file, retaining at most `cap` bytes.
/// Only regular files are read: a FIFO, device, or directory at
/// the config path (or symlinked there) would block on open or
/// stream without end, hanging startup / a theme-refresh tick;
/// metadata follows symlinks without opening, so it rejects
/// those up front. A file past the cap keeps its prefix with
/// the partial final line dropped, so a truncated value cannot
/// parse as a complete one. Non-UTF-8 bytes decode lossily
/// instead of discarding the whole file, so parseable lines
/// around them still count. Missing/unreadable reads as `None`,
/// exactly like the previous `read_to_string(..).ok()`.
#[cfg(any(target_os = "linux", test))]
fn read_theme_file_capped(path: &std::path::Path, cap: usize) -> Option<String> {
    use std::io::Read as _;
    if !std::fs::metadata(path).ok()?.is_file() {
        return None;
    }
    let file = std::fs::File::open(path).ok()?;
    let mut bytes = Vec::new();
    // One byte past the cap distinguishes "exactly cap" from
    // "truncated" without reading the rest of a huge file.
    file.take((cap as u64).saturating_add(1))
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() > cap {
        bytes.truncate(cap);
        match bytes.iter().rposition(|b| *b == b'\n') {
            Some(last_newline) => bytes.truncate(last_newline + 1),
            None => bytes.clear(),
        }
    }
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

/// Linux has no single dark-mode API: GNOME exposes
/// `org.gnome.desktop.interface color-scheme`, GTK honours the
/// `GTK_THEME` override and `gtk-application-prefer-dark-theme` in
/// settings.ini, KDE records its scheme in kdeglobals. Native Linux
/// titlebars follow the system theme, so the custom caption does too
/// (same rule as macOS above); the client area stays light.
#[cfg(target_os = "linux")]
fn linux_dark_mode() -> bool {
    // An explicit GTK_THEME is what GTK apps themselves render with,
    // light or dark — it wins over every desktop setting.
    if let Ok(theme) = std::env::var("GTK_THEME") {
        if !theme.trim().is_empty() {
            return gtk_theme_name_is_dark(&theme);
        }
    }
    if gsettings_prefers_dark() {
        return true;
    }
    let config = linux_config_dir();
    let Some(config) = config else {
        return false;
    };
    for ini in ["gtk-4.0/settings.ini", "gtk-3.0/settings.ini"] {
        if let Some(text) = read_theme_file_capped(&config.join(ini), THEME_FILE_MAX_BYTES) {
            if gtk_settings_ini_prefers_dark(&text) {
                return true;
            }
        }
    }
    if let Some(text) = read_theme_file_capped(&config.join("kdeglobals"), THEME_FILE_MAX_BYTES) {
        if kdeglobals_is_dark(&text) {
            return true;
        }
    }
    false
}

/// `gsettings get org.gnome.desktop.interface color-scheme` prints
/// `'prefer-dark'` / `'prefer-light'` / `'default'`. Only the dark
/// answer is authoritative here: on a KDE session gsettings happily
/// reports `'default'` while the desktop is dark, so a non-dark
/// answer falls through to the file checks.
#[cfg(target_os = "linux")]
fn gsettings_prefers_dark() -> bool {
    gsettings_get("org.gnome.desktop.interface", "color-scheme")
        .is_some_and(|out| gsettings_color_scheme_is_dark(&out))
}

/// One bounded `gsettings get <schema> <key>` read. Bounded wait —
/// a wedged dconf service must not hang startup or a theme
/// refresh tick. Stdout is drained on a thread from spawn and
/// collected incrementally: reading it only after exit held the
/// probe open until EOF, which a grandchild inheriting stdout (a
/// backgrounded process in a wrapper script) could delay without
/// limit past the deadline, and a chatty helper could block on a
/// full pipe until the deadline killed it and its already-printed
/// answer was lost. Only one short line is ever used, so
/// retention is capped and the rest is drained and discarded;
/// collecting after exit is bounded by a short grace, after which
/// whatever arrived stands.
#[cfg(target_os = "linux")]
fn gsettings_get(schema: &str, key: &str) -> Option<String> {
    gsettings_get_with("gsettings", schema, key)
}

#[cfg(target_os = "linux")]
fn gsettings_get_with(program: &str, schema: &str, key: &str) -> Option<String> {
    let mut child = std::process::Command::new(program)
        .args(["get", schema, key])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .ok()?;
    const RETAIN: usize = 4096;
    let stdout_rx = child.stdout.take().map(|mut stdout| {
        let (tx, rx) = std::sync::mpsc::channel::<Vec<u8>>();
        std::thread::spawn(move || {
            use std::io::Read as _;
            let mut retained = 0usize;
            let mut buf = [0u8; 1024];
            loop {
                match stdout.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        if retained < RETAIN {
                            let keep = n.min(RETAIN - retained);
                            retained += keep;
                            if tx.send(buf[..keep].to_vec()).is_err() {
                                // Receiver gone (probe abandoned):
                                // keep draining silently so the
                                // helper never blocks on us.
                                retained = RETAIN;
                            }
                        }
                    }
                }
            }
        });
        rx
    });
    let mut out: Vec<u8> = Vec::new();
    let collect = |out: &mut Vec<u8>| {
        if let Some(rx) = &stdout_rx {
            while let Ok(chunk) = rx.try_recv() {
                out.extend_from_slice(&chunk);
            }
        }
    };
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(300);
    loop {
        collect(&mut out);
        match child.try_wait() {
            Ok(Some(_)) => {
                // Bounded grace for output still in flight: a
                // complete line needs no wait, EOF ends it at
                // once, and a grandchild holding the pipe open
                // cannot stretch it past the grace.
                let grace_deadline =
                    std::time::Instant::now() + std::time::Duration::from_millis(100);
                loop {
                    collect(&mut out);
                    if out.contains(&b'\n') {
                        break;
                    }
                    let Some(rx) = &stdout_rx else { break };
                    match rx.recv_timeout(std::time::Duration::from_millis(10)) {
                        Ok(chunk) => out.extend_from_slice(&chunk),
                        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                            if std::time::Instant::now() >= grace_deadline {
                                break;
                            }
                        }
                    }
                }
                return Some(String::from_utf8_lossy(&out).into_owned());
            }
            Ok(None) if std::time::Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
}

/// Linux high-contrast theme, mirroring `linux_dark_mode`'s
/// sources and precedence: an explicit `GTK_THEME` wins outright
/// (GNOME's accessibility toggle simply sets the `HighContrast`
/// GTK theme), then the GNOME `gtk-theme` / accessibility
/// `high-contrast` settings, GTK settings.ini `gtk-theme-name`,
/// and the KDE colour-scheme name in kdeglobals. Returns the
/// palette variant (`true` = dark/inverse) when a high-contrast
/// theme is active.
#[cfg(target_os = "linux")]
fn linux_high_contrast() -> Option<bool> {
    if let Ok(theme) = std::env::var("GTK_THEME") {
        if !theme.trim().is_empty() {
            return gtk_theme_name_high_contrast(&theme);
        }
    }
    if let Some(theme) = gsettings_get("org.gnome.desktop.interface", "gtk-theme") {
        if let Some(dark) = gtk_theme_name_high_contrast(theme.trim().trim_matches('\'')) {
            return Some(dark);
        }
    }
    if gsettings_get("org.gnome.desktop.a11y.interface", "high-contrast")
        .is_some_and(|out| gsettings_bool_is_true(&out))
    {
        // The accessibility toggle pairs with the light
        // `HighContrast` theme unless a dark scheme is also on.
        return Some(linux_dark_mode());
    }
    let config = linux_config_dir();
    let config = config?;
    for ini in ["gtk-4.0/settings.ini", "gtk-3.0/settings.ini"] {
        if let Some(text) = read_theme_file_capped(&config.join(ini), THEME_FILE_MAX_BYTES) {
            if let Some(dark) = gtk_settings_ini_theme_name(&text)
                .and_then(|name| gtk_theme_name_high_contrast(&name))
            {
                return Some(dark);
            }
        }
    }
    if let Some(text) = read_theme_file_capped(&config.join("kdeglobals"), THEME_FILE_MAX_BYTES) {
        if let Some(dark) = kdeglobals_high_contrast(&text) {
            return Some(dark);
        }
    }
    None
}

/// GTK theme names carry the variant as a suffix: `Adwaita:dark`
/// (GTK_THEME syntax), `Adwaita-dark`, `Yaru-dark`, `Breeze-Dark`.
#[cfg(any(target_os = "linux", test))]
fn gtk_theme_name_is_dark(name: &str) -> bool {
    let name = name.trim().to_ascii_lowercase();
    name == "dark" || name.ends_with(":dark") || name.ends_with("-dark") || name.ends_with("_dark")
}

#[cfg(any(target_os = "linux", test))]
fn gsettings_color_scheme_is_dark(stdout: &str) -> bool {
    stdout.trim().trim_matches('\'') == "prefer-dark"
}

/// Whether a GTK/KDE theme name is a high-contrast theme, and if
/// so which palette variant: `HighContrast` (light),
/// `HighContrastInverse` (dark), KDE's `BreezeHighContrast`,
/// `Adwaita-high-contrast` spellings. Separators and case vary by
/// desktop, so compare on the alphanumeric skeleton.
#[cfg(any(target_os = "linux", test))]
fn gtk_theme_name_high_contrast(name: &str) -> Option<bool> {
    let skeleton: String = name
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .flat_map(|c| c.to_lowercase())
        .collect();
    if !skeleton.contains("highcontrast") {
        return None;
    }
    Some(skeleton.contains("inverse") || skeleton.ends_with("dark"))
}

/// `gsettings get ... high-contrast` prints `true` / `false`.
#[cfg(any(target_os = "linux", test))]
fn gsettings_bool_is_true(stdout: &str) -> bool {
    stdout.trim() == "true"
}

/// `gtk-theme-name=HighContrast` in GTK settings.ini.
#[cfg(any(target_os = "linux", test))]
fn gtk_settings_ini_theme_name(text: &str) -> Option<String> {
    text.lines().find_map(|line| {
        let line = line.trim();
        if line.starts_with('#') || line.starts_with(';') {
            return None;
        }
        match line.split_once('=') {
            Some((key, value)) if key.trim() == "gtk-theme-name" => {
                Some(value.trim().trim_matches('"').to_string())
            }
            _ => None,
        }
    })
}

/// KDE high-contrast scheme: `[General] ColorScheme=` naming a
/// high-contrast scheme. The variant follows the window
/// background KDE records under `[Colors:Window]
/// BackgroundNormal=r,g,b` (the stock high-contrast scheme is
/// dark); without it, default to the dark variant KDE ships.
#[cfg(any(target_os = "linux", test))]
fn kdeglobals_high_contrast(text: &str) -> Option<bool> {
    let mut section = "";
    let mut scheme_is_hc = false;
    let mut background_dark: Option<bool> = None;
    for line in text.lines() {
        let line = line.trim();
        if let Some(name) = line.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
            section = name;
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let (key, value) = (key.trim(), value.trim());
        if section == "General" && key == "ColorScheme" {
            scheme_is_hc = gtk_theme_name_high_contrast(value).is_some();
        }
        if section == "Colors:Window" && key == "BackgroundNormal" {
            let rgb: Vec<f32> = value
                .split(',')
                .filter_map(|p| p.trim().parse::<f32>().ok())
                .collect();
            if rgb.len() == 3 {
                let luma = 0.299 * rgb[0] + 0.587 * rgb[1] + 0.114 * rgb[2];
                background_dark = Some(luma < 128.0);
            }
        }
    }
    scheme_is_hc.then(|| background_dark.unwrap_or(true))
}

#[cfg(any(target_os = "linux", test))]
fn gtk_settings_ini_prefers_dark(text: &str) -> bool {
    text.lines().any(|line| {
        let line = line.trim();
        if line.starts_with('#') || line.starts_with(';') {
            return false;
        }
        match line.split_once('=') {
            Some((key, value)) => {
                key.trim() == "gtk-application-prefer-dark-theme"
                    && matches!(value.trim().to_ascii_lowercase().as_str(), "true" | "1")
            }
            None => false,
        }
    })
}

/// KDE: `[General] ColorScheme=BreezeDark` names the scheme; custom
/// schemes may not say "dark", so also read the window background
/// colour KDE writes under `[Colors:Window] BackgroundNormal=r,g,b`
/// and treat a dark background as a dark scheme.
#[cfg(any(target_os = "linux", test))]
fn kdeglobals_is_dark(text: &str) -> bool {
    let mut section = "";
    for line in text.lines() {
        let line = line.trim();
        if let Some(name) = line.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
            section = name;
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let (key, value) = (key.trim(), value.trim());
        if section == "General" && key == "ColorScheme" {
            if value.to_ascii_lowercase().contains("dark") {
                return true;
            }
        }
        if section == "Colors:Window" && key == "BackgroundNormal" {
            let rgb: Vec<f32> = value
                .split(',')
                .filter_map(|p| p.trim().parse::<f32>().ok())
                .collect();
            if rgb.len() == 3 {
                // Rec. 601 luma; Breeze dark is ~35, light ~239.
                let luma = 0.299 * rgb[0] + 0.587 * rgb[1] + 0.114 * rgb[2];
                if luma < 128.0 {
                    return true;
                }
            }
        }
    }
    false
}

/// `playbackProgress.Maximum = 50` (PlaybackForm designer).
pub const PLAYBACK_PROGRESS_MAX: i32 = 50;
/// PlaybackForm: `ClientSize 547x44`, `Height = toolStrip1.Height` (31) on
/// Load; `Width = toolStrip1.Width` on every StatusText set — the strip
/// tracks the ToolStrip's autosized content width (designer 345x31 for
/// the default "Playing..." status), NOT the 547 designer client width.
#[allow(dead_code)]
pub const PLAYBACK_STRIP_WIDTH: i32 = 345;
#[allow(dead_code)]
pub const PLAYBACK_STRIP_HEIGHT: i32 = 31;
/// PlaybackForm ctor runs BEFORE Load/StatusText: borderless
/// (`FormBorderStyle.None`) so `Width == ClientSize.Width == 547`, and
/// `Left = WorkingArea.Width - Width` uses that stale 547 — the strip's
/// right edge lands `547 - toolStrip.Width` px LEFT of the working-area
/// edge for short statuses (quirk kept). The 547 is logical px — it
/// is scaled by [`designer_width_px`] before the subtraction whenever
/// the working-area basis is physical px (`AutoScaleMode.Font`).
pub const PLAYBACK_STRIP_DESIGNER_WIDTH: i32 = 547;
/// RecordForm: `ClientSize 268x30`, then `Width = toolStrip1.Width` (~249 —
/// reference_recordform.png measures the autosized strip at 249px) and
/// `Height = toolStrip1.Height` (31) on Load.
#[allow(dead_code)]
pub const RECORD_STRIP_WIDTH: i32 = 249;
#[allow(dead_code)]
pub const RECORD_STRIP_HEIGHT: i32 = 31;
/// RecordForm ctor runs BEFORE Load: `Left = Bounds.Width - Width` still
/// sees the designer `Width` (268), then Load resizes the form to the
/// ~249px toolStrip width — the strip's right edge lands ~19px LEFT of
/// `Bounds.Width` (quirk kept). Unlike PlaybackForm, RecordForm sets
/// `AutoScaleMode.None` so the desktop UI NEVER
/// DPI-scales `Width` — the 268 is already device px and is subtracted
/// RAW (see [`record_strip_origin`]).
pub const RECORD_STRIP_DESIGNER_WIDTH: i32 = 268;

/// The designer `ClientSize.Width` constants are LOGICAL px (96-DPI
/// units). The Slint strip renders at `logical * scale_factor`
/// PHYSICAL px on every platform, so when the width basis the origin
/// subtracts from is PHYSICAL px (Windows PER_MONITOR_AWARE
/// `SPI_GETWORKAREA`/`SM_CXSCREEN`, Linux X11 root/`_NET_WORKAREA`)
/// the designer width must be scaled by the STRIP WINDOW's own scale
/// factor to share units — subtracting the raw designer width parks
/// the strip's right edge `width * (sf - 1)` px too far right, off
/// the working area entirely at 200% (audit 2026-12-16: the old code
/// scaled only on Windows, via `GetDpiForSystem`, which also missed
/// mixed-DPI secondaries and the `UiScalePercent` override; Linux
/// X11 at >100% and any `UiScalePercent` >100% overflowed). When the
/// basis is logical (macOS points, Wayland portal geometry) the
/// designer width already shares its units at native scale and passes
/// through. Callers must pass the strip's CURRENT scale factor and
/// recompute while pinning: pre-show `scale_factor()` can still be
/// the 1.0 default.
pub fn designer_width_px(width: i32, scale_factor: f32, basis_physical: bool) -> i32 {
    if basis_physical {
        (width as f32 * scale_factor.max(f32::EPSILON)).round() as i32
    } else {
        width
    }
}

// ---------- PlaybackForm progress / count math ----------

/// Port of the `engine.ProgressChanged` handler:
/// `num = total > 0 ? cur * Maximum / total + 1 : 0`, applied only while
/// `num <= Maximum` (otherwise the bar keeps its previous value — hence
/// `Option`: `None` means "don't touch the bar").
pub fn playback_progress_value(current: usize, total: usize) -> Option<i32> {
    // u128 so `current * 50` can't overflow on 32-bit targets — and the
    // compare stays in u128 so huge quotients can't wrap negative.
    let num = if total > 0 {
        current as u128 * PLAYBACK_PROGRESS_MAX as u128 / total as u128 + 1
    } else {
        // `curr * 50 / total` throws DivideByZeroException inside the
        // BeginInvoke progress delegate — only reachable with an empty
        // cmdCollection. Returning 0 (bar sits empty) is an accepted
        // divergence; no engine path produces total == 0.
        0
    };
    (num <= PLAYBACK_PROGRESS_MAX as u128).then_some(num as i32)
}

/// Port of `PlaybackForm.UpdatePlayCount` / `lblPlayCount`:
/// `(PlaybackCount + 1)` plus `" of N"` when `NumberOfPlaybacks > 1`.
/// `playback_count` is the engine's 0-based `PlaybackCount`.
/// Test-only: mirrors cross-platform design's `UpdatePlayCount`, which does NOT exist
/// in the reference behaviour — the faithful path is
/// [`iteration_count_text`] (the label update is inline in C#
/// `ProcessCommandChain`).
#[cfg(test)]
pub fn play_count_text(playback_count: i64, number_of_playbacks: i32) -> String {
    let mut text = (playback_count + 1).to_string();
    if number_of_playbacks > 1 {
        text += &format!(" of {number_of_playbacks}");
    }
    text
}

/// Same label for `PlaybackEvent::IterationChanged`, whose `iteration`
/// field is already the 1-based `PlaybackCount + 1` the engine emits.
pub fn iteration_count_text(iteration: usize, total_playbacks: i32) -> String {
    let mut text = iteration.to_string();
    if total_playbacks > 1 {
        text += &format!(" of {total_playbacks}");
    }
    text
}

/// `PlaybackForm.StatusText` setter resizes the form to
/// `toolStrip1.Width` on every update, and `toolStrip1` is an AutoSize
/// ToolStrip: `lblStatus` is an autosized `ToolStripLabel`
/// (`MiddleLeft`) so the strip GROWS with the status text — the tail
/// items (separator + play count) are never clipped, they just move
/// right. Returns the strip width in px for a given status/count text.
///
/// Width estimate: the strip labels render in the component's
/// `default-font-family: "Microsoft Sans Serif"` at 11px — measure
/// with that face's real advance widths (the specified AutoSize ToolStrip
/// uses its own font metrics; MSSansSerif is NOT metric-identical to
/// Tahoma, so measuring Tahoma skews strip/popup widths). Falls back
/// to Arial metrics, then a per-class heuristic.
fn est_text_width(text: &str) -> f32 {
    font_text_width(text).unwrap_or_else(|| text.chars().map(char_width_heuristic).sum())
}

/// Per-char width estimate at the 11px menu font, for hosts without
/// a measuring face and for chars that face has no glyph for (the
/// renderer falls back to a system face for those, so pricing them
/// at the measuring face's `.notdef` advance under-sizes the popup
/// and the row elides). Wide scripts/emoji render a full em;
/// combining marks add nothing.
fn char_width_heuristic(c: char) -> f32 {
    let cp = c as u32;
    if (0x0300..=0x036f).contains(&cp) || (0x20d0..=0x20f0).contains(&cp) {
        0.0 // combining mark — rides on the previous glyph
    } else if (0x1100..=0x115f).contains(&cp) // Hangul Jamo
        || (0x2e80..=0xa4cf).contains(&cp) // CJK radicals/ideographs, kana
        || (0xac00..=0xd7a3).contains(&cp) // Hangul syllables
        || (0xf900..=0xfaff).contains(&cp) // CJK compatibility ideographs
        || (0xfe30..=0xfe6f).contains(&cp) // CJK compatibility forms
        || (0xff00..=0xff60).contains(&cp) // fullwidth forms
        || (0xffe0..=0xffe6).contains(&cp)
        || (0x1f300..=0x1faff).contains(&cp) // emoji
        || (0x20000..=0x3fffd).contains(&cp)
    {
        11.0
    } else if c == ' ' {
        4.0
    } else if matches!(c, 'm' | 'w' | 'M' | 'W') {
        10.0
    } else if c.is_ascii_uppercase() || c.is_ascii_digit() {
        8.0
    } else {
        6.0
    }
}

fn ui_font() -> Option<&'static ab_glyph::FontVec> {
    static FONT: std::sync::OnceLock<Option<ab_glyph::FontVec>> = std::sync::OnceLock::new();
    FONT.get_or_init(|| {
        // the desktop UI `Control.DefaultFont` = Microsoft Sans Serif
        // 8.25pt — measure with the REAL face (macOS ships
        // `Microsoft Sans Serif.ttf`; it is not metric-identical to
        // Tahoma). Tahoma then Arial are fallbacks for hosts lacking it.
        let candidates: &[&str] = if cfg!(windows) {
            &[
                r"C:\Windows\Fonts\micross.ttf",
                r"C:\Windows\Fonts\tahoma.ttf",
                r"C:\Windows\Fonts\arial.ttf",
            ]
        } else if cfg!(target_os = "macos") {
            &[
                "/System/Library/Fonts/Supplemental/Microsoft Sans Serif.ttf",
                "/System/Library/Fonts/Supplemental/Tahoma.ttf",
                "/System/Library/Fonts/Supplemental/Arial.ttf",
            ]
        } else {
            &[
                "/usr/share/fonts/truetype/msttcorefonts/arial.ttf",
                "/usr/share/fonts/truetype/msttcorefonts/Arial.ttf",
            ]
        };
        load_ui_font(candidates)
    })
    .as_ref()
}

/// First candidate that reads and parses as a font. Reads go
/// through the bounded font reader: these are fixed system paths,
/// but a huge/corrupt file there — or a FIFO/device squatting on
/// the path — must read as absent (width heuristic fallback), not
/// load whole into memory or block first strip sizing.
fn load_ui_font(candidates: &[&str]) -> Option<ab_glyph::FontVec> {
    candidates.iter().find_map(|p| {
        crate::fonts::read_font_file(std::path::Path::new(p))
            .and_then(|b| ab_glyph::FontVec::try_from_vec(b).ok())
    })
}

fn font_text_width(text: &str) -> Option<f32> {
    use ab_glyph::{Font, ScaleFont};
    let font = ui_font()?;
    // Slint `default-font-size: 11px` = 11px em; `pt_to_px_scale` works
    // in points at 96dpi, so 8.25pt lands exactly on 11px/em.
    let scaled = font.as_scaled(font.pt_to_px_scale(8.25)?);
    let mut w = 0.0f32;
    for c in text.chars() {
        let glyph = font.glyph_id(c);
        // Glyph 0 is `.notdef`: the measuring face has no glyph for
        // this char (CJK/emoji in a Latin face), but the renderer
        // falls back to a system face that does — price the char
        // by the heuristic instead of the narrow `.notdef` advance.
        w += if glyph.0 == 0 && c != '\0' {
            scaled.h_advance(glyph).max(char_width_heuristic(c))
        } else {
            scaled.h_advance(glyph)
        };
    }
    Some(w)
}

/// File > Recent popup width — `RecentFiles.LoadMenu` items are plain
/// auto-sized `ToolStripMenuItem`s, so the `ToolStripDropDownMenu`
/// auto-sizes to the longest path (or "Clear recent items"). Row chrome
/// is the 43px text offset + 14px right pad the panel lays out
/// (`MenuRecentPanel` in menu_strip.slint, whose rows elide overflow)
/// plus 1px of rounding slack; 240px is the fallback for an empty
/// list (the row is disabled then anyway). The panel clamps the
/// result to the viewport, so a very long path elides there instead
/// of pushing the popup off-screen.
pub fn recent_popup_width(files: &[String]) -> f32 {
    let mut widest = est_text_width("Clear recent items");
    for f in files {
        widest = widest.max(est_text_width(f));
    }
    if files.is_empty() {
        240.0
    } else {
        widest + 58.0
    }
}

// ---------- Strip placement (both forms share the ctor pattern) ----------

/// Shared strip origin: `Top = wa.Top`,
/// `Left = PlayRecFormsOnTheRight ? width_basis - strip_width : wa.Left`.
/// `width_basis` differs per form — see the wrappers below.
pub fn strip_origin(
    top: i32,
    left: i32,
    width_basis: i32,
    strip_width: i32,
    on_the_right: bool,
) -> (i32, i32) {
    let x = if on_the_right {
        width_basis - strip_width
    } else {
        left
    };
    (x, top)
}

/// PlaybackForm ctor: the right-edge basis is
/// `Screen.PrimaryScreen.WorkingArea.Width` (`wa.Width`), `Top = wa.Top`,
/// `Left = wa.Left` when not on the right. The ctor's `Width` read still
/// sees the borderless designer `ClientSize.Width` (547) — `StatusText`
/// only shrinks the form later, so `PLAYBACK_STRIP_DESIGNER_WIDTH` is
/// the basis, not the live strip width.
pub fn playback_strip_origin(
    wa_left: i32,
    wa_top: i32,
    wa_width: i32,
    on_the_right: bool,
    scale_factor: f32,
    basis_physical: bool,
) -> (i32, i32) {
    strip_origin(
        wa_top,
        wa_left,
        wa_width,
        designer_width_px(PLAYBACK_STRIP_DESIGNER_WIDTH, scale_factor, basis_physical),
        on_the_right,
    )
}

/// `Screen.PrimaryScreen.WorkingArea` — `(left, top, width, height)` in
/// top-left-origin coordinates, the same units `screen_width()`
/// returns. `None` on unsupported platforms; callers then fall back to
/// the full screen rect (the previous approximation).
#[cfg(target_os = "macos")]
pub fn primary_working_area() -> Option<(i32, i32, i32, i32)> {
    use objc2::MainThreadMarker;
    use objc2_app_kit::NSScreen;
    // `screens[0]` is the primary display (the menu-bar screen) —
    // `NSScreen::mainScreen` would return the ACTIVE screen instead,
    // which diverges from `Screen.PrimaryScreen` on multi-monitor
    // setups. `screens` is main-thread-only; callers run on the UI
    // thread.
    let mtm = MainThreadMarker::new()?;
    let screen = NSScreen::screens(mtm).firstObject()?;
    let visible = screen.visibleFrame();
    let frame = screen.frame();
    // Cocoa screen coordinates are bottom-left origin; flip Y using the
    // primary screen's full height (like `Screen.PrimaryScreen`).
    let top = frame.size.height - visible.origin.y - visible.size.height;
    Some((
        visible.origin.x as i32,
        top as i32,
        visible.size.width as i32,
        visible.size.height as i32,
    ))
}

/// `SystemParametersInfo(SPI_GETWORKAREA)` — primary-monitor work area
/// (excludes the taskbar), top-left origin like `GetSystemMetrics`.
#[cfg(windows)]
pub fn primary_working_area() -> Option<(i32, i32, i32, i32)> {
    use windows_sys::Win32::Foundation::RECT;
    use windows_sys::Win32::UI::WindowsAndMessaging::{SystemParametersInfoW, SPI_GETWORKAREA};
    let mut rc = RECT::default();
    // SAFETY: `rc` is a valid out-pointer; SPI_GETWORKAREA has no
    // preconditions and cannot meaningfully fail.
    let ok =
        unsafe { SystemParametersInfoW(SPI_GETWORKAREA, 0, &mut rc as *mut RECT as *mut _, 0) };
    (ok != 0).then_some((rc.left, rc.top, rc.right - rc.left, rc.bottom - rc.top))
}

/// EWMH `_NET_WORKAREA` on X11 (physical px, top-left origin), root
/// geometry as fallback; `None` on Wayland-native/headless. Without
/// this every `CenterScreen` dialog (startup TrialForm gate, Register,
/// About) stayed at (0, 0) on Linux (UI-2 finding, 2026-12-13).
#[cfg(target_os = "linux")]
pub fn primary_working_area() -> Option<(i32, i32, i32, i32)> {
    openrecorder_engine::backends::linux_x11_primary_working_area()
}

#[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
pub fn primary_working_area() -> Option<(i32, i32, i32, i32)> {
    None
}

/// `(left, top, width)` for strip placement — `primary_working_area()`
/// with the full screen width as fallback. `screen_w` is the
/// `PlatformHost::screen_width()` value.
pub fn working_area_origin_extent(screen_w: i32) -> (i32, i32, i32) {
    primary_working_area()
        .map(|(l, t, w, _)| (l, t, w))
        .unwrap_or((0, 0, screen_w.max(0)))
}

/// Convert a strip origin to `PhysicalPosition` pixels. On Windows the
/// process runs `PER_MONITOR_AWARE`, so `SPI_GETWORKAREA` /
/// `GetSystemMetrics` already return physical pixels — multiplying by
/// `scale_factor` again would double-scale the strip at >100% DPI.
/// On macOS the working-area/screen values are points and must be
/// scaled (Retina `scale_factor` = 2). Linux/X11 working-area values
/// are physical pixels too (`_NET_WORKAREA`/root geometry), so they
/// take the same no-scale path as Windows.
#[cfg(any(windows, target_os = "linux"))]
pub fn strip_position_pixels(x: i32, y: i32, _scale_factor: f32) -> (i32, i32) {
    (x, y)
}

/// See the Windows variant — non-Windows origins are logical units
/// (points on macOS). The passed `scale_factor` MUST be the strip
/// window's own current scale: winit's macOS backend converts
/// `PhysicalPosition` to Cocoa points by dividing by the scale of the
/// screen the window is CURRENTLY on (`window().backingScaleFactor()`),
/// so `points × window_scale` lands at exactly `points` in the global
/// Cocoa space regardless of which display the window sits on. Using
/// the primary screen's scale instead misplaces strips on mixed-DPI
/// setups (the error re-pins every tick).
#[cfg(not(any(windows, target_os = "linux")))]
pub fn strip_position_pixels(x: i32, y: i32, scale_factor: f32) -> (i32, i32) {
    (
        (x as f32 * scale_factor) as i32,
        (y as f32 * scale_factor) as i32,
    )
}

/// RecordForm ctor — same shape but the right-edge basis is the quirk:
/// `Screen.PrimaryScreen.Bounds.Width` (FULL screen width, not the
/// working area). Preserved verbatim from the specified behaviour.
pub fn record_strip_origin(
    wa_left: i32,
    wa_top: i32,
    screen_bounds_width: i32,
    on_the_right: bool,
    scale_factor: f32,
    basis_physical: bool,
) -> (i32, i32) {
    strip_origin(
        wa_top,
        wa_left,
        screen_bounds_width,
        // The ctor reads `Width` before Load resizes the form to ~249.
        // C#'s RecordForm is `AutoScaleMode.None`, so it subtracts a raw
        // 268 DEVICE px and renders 249 device px at any DPI. Our strip
        // renders 249 LOGICAL px * scale_factor, so subtracting the raw
        // 268 from a physical basis pushed its right edge off-screen at
        // >100% scaling (the old documented residual). Scaling the 268
        // by the same factor keeps the ~19-logical-px quirk inset
        // proportional and the strip on screen; at sf=1 this is exactly
        // the C# placement.
        designer_width_px(RECORD_STRIP_DESIGNER_WIDTH, scale_factor, basis_physical),
        on_the_right,
    )
}

// ---------- Tooltips ("Stop (Ctrl+Q)" style, cross-platform design RecordForm/PlaybackForm) --

/// `tbtnPlayPause.Text` verb — C# mutates the button text with
/// `Replace` calls, so the reachable
/// strings are `"Pause(<hk>)"`, `"Resume(<hk>)"` and `"Play(<hk>)"`.
/// `"Play"` is absorbing (no `Replace` pattern matches it), but
/// `"Resume"` is not: a stop-while-paused leaves `"Resume"`, and a
/// later `ResumePlayback` flips it back to `"Pause"`. Only a fresh
/// `PlaybackForm` (new `Replay()`) resets the text to `"Pause"`.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum PauseButtonText {
    #[default]
    Pause,
    Resume,
    Play,
}

impl PauseButtonText {
    /// `Text.Replace("Pause", "Resume")` — `PausePlayback`.
    fn pause_pressed(self) -> Self {
        match self {
            Self::Pause => Self::Resume,
            other => other,
        }
    }

    /// `Text.Replace("Resume", "Pause")` — `ResumePlayback`.
    fn resume_pressed(self) -> Self {
        match self {
            Self::Resume => Self::Pause,
            other => other,
        }
    }

    /// `Text.Replace("Pause", "Play")` — `StopPlayback`. No-op on
    /// `"Resume"` (stop-while-paused keeps `"Resume"`) and on `"Play"`.
    fn stopped(self) -> Self {
        match self {
            Self::Pause => Self::Play,
            other => other,
        }
    }
}

/// PlaybackForm tooltips: the specified `AutoToolTip` shows the button `Text`,
/// which `PlaybackForm_Load` mutates to `"<verb>(<hotkey>)"` — NO space
/// before the paren. The verb IS the [`PauseButtonText`] state — C#
/// never recomputes it from paused/finished flags.
pub fn playback_button_tips(settings: &Settings) -> (String, String) {
    (
        playback_pause_tip(PauseButtonText::Pause, settings),
        format!(
            "Stop({})",
            hotkey_string(settings.abort_play_key, settings.abort_play_key_mod)
        ),
    )
}

/// The play/pause button's tooltip — `AutoToolTip` = button `Text`,
/// verb tracked by [`PauseButtonText`].
pub fn playback_pause_tip(pause_text: PauseButtonText, settings: &Settings) -> String {
    let verb = match pause_text {
        PauseButtonText::Pause => "Pause",
        PauseButtonText::Resume => "Resume",
        PauseButtonText::Play => "Play",
    };
    format!(
        "{verb}({})",
        hotkey_string(settings.pause_play_key, settings.pause_play_key_mod)
    )
}

/// `tbtnExit.Text` = `"Close"` — its AutoToolTip is just `"Close"`.
pub const PLAYBACK_CLOSE_TIP: &str = "Close";

/// RecordForm tooltips — verbatim quirk: `.resx` sets no ToolTipText, so
/// `RecordForm_Load` produces `null + " (<hotkey>)"` = `" (<hotkey>)"`
/// (leading space, no button text). AutoToolTip shows that literal.
pub fn record_button_tips(settings: &Settings) -> (String, String) {
    (
        format!(
            " ({})",
            hotkey_string(settings.record_key, settings.record_key_mod)
        ),
        format!(
            " ({})",
            hotkey_string(settings.abort_rec_key, settings.abort_rec_key_mod)
        ),
    )
}

// ---------- PlaybackStripState ----------

/// Engine snapshot `PlaybackForm` reads live while handling events
/// (`IsPaused`, `PlaybackCount`, `Settings.NumberOfPlaybacks`,
/// `Settings.HidePlayWnd`). Passing it in keeps `apply_event` testable
/// without a `PlaybackEngine`.
#[derive(Debug, Clone)]
pub struct StripEnv {
    /// `PlaybackEngine.is_paused()`.
    pub is_paused: bool,
    /// `PlaybackEngine.is_stopped()`.
    pub is_stopped: bool,
    /// `Settings.HidePlayWnd` — visibility while running/resumed.
    pub hide_play_wnd: bool,
}

impl StripEnv {
    /// Snapshot for tests / one-shot updates.
    pub fn new() -> Self {
        Self {
            is_paused: false,
            is_stopped: false,
            hide_play_wnd: false,
        }
    }
}

/// Status text while a WAIT FOR USER command blocks — set by the host
/// wait callback and re-emitted engine-side as a `StatusChanged`.
const WAITING_FOR_USER_STATUS: &str = "Waiting for user...";

/// Every dynamic `PlaybackStrip` property — mirrors the fields
/// `PlaybackForm` mutates. Feed it to the `.slint` component's in-properties.
#[derive(Debug, Clone, PartialEq)]
pub struct PlaybackStripState {
    /// lblStatus.Text.
    pub status_text: String,
    /// playbackProgress.Value, 0..=50.
    pub progress_value: i32,
    /// lblPlayCount.Text ("-" until the first iteration event).
    pub play_count: String,
    /// `_engine.IsPaused` — with `finished`, drives the pause/play icon
    /// swap (`_btnPause.Image = _pauseImg` / `_playImg`).
    pub paused: bool,
    /// `OnEngineStopped` ran — pause button shows the "Play" icon and a
    /// click restarts playback (C# tbtnPlayPause_Click -> PauseResume ->
    /// Start). Cleared by `notify_started` / a fresh `StatusChanged`.
    pub finished: bool,
    /// `tbtnPlayPause.Text` verb state — see [`PauseButtonText`].
    pub pause_text: PauseButtonText,
    /// tbtnPlayPause.Enabled.
    pub pause_enabled: bool,
    /// tbtnAbort.Enabled.
    pub abort_enabled: bool,
    /// tbtnExit.Enabled.
    pub exit_enabled: bool,
    /// Form Visible — C# toggles it on start/pause/resume/finish.
    pub visible: bool,
}

impl Default for PlaybackStripState {
    /// Designer defaults: status "Playing...", count "-", all buttons
    /// enabled, bar empty.
    fn default() -> Self {
        Self {
            status_text: "Playing...".to_string(),
            progress_value: 0,
            play_count: "-".to_string(),
            paused: false,
            finished: false,
            pause_text: PauseButtonText::Pause,
            pause_enabled: true,
            abort_enabled: true,
            exit_enabled: true,
            visible: true,
        }
    }
}

impl PlaybackStripState {
    /// `PlaybackForm.NotifyStarted` — called by the glue when playback
    /// begins (`MainForm.Play`). `play_status` is `engine.play_status()`.
    pub fn notify_started(&mut self, play_status: &str, hide_play_wnd: bool) {
        self.status_text = play_status.to_string();
        self.pause_enabled = true;
        self.exit_enabled = false;
        self.abort_enabled = true;
        self.paused = false;
        self.finished = false;
        self.progress_value = 0;
        // C# creates a NEW PlaybackForm per Replay() — designer defaults
        // restore lblPlayCount="-" and tbtnPlayPause.Text="Pause", so the
        // sticky Replace quirk does not survive sessions.
        self.play_count = "-".to_string();
        self.pause_text = PauseButtonText::Pause;
        self.visible = !hide_play_wnd;
    }

    /// `IPlaybackHost.PausePlayWaitForUser` — status text, pause button and
    /// playback hotkeys disabled while a WAIT FOR USER command blocks.
    /// The strip shows even under `HidePlayWnd`, like the paused state:
    /// playback is blocked on the user, so the "Waiting for user..."
    /// status and the still-enabled Stop button must be reachable —
    /// hidden, the macro just looks hung with no stop control. The
    /// resume path hides it again via the following playing
    /// `StatusChanged` (`Visible = !HidePlayWnd`).
    pub fn pause_play_wait_for_user(&mut self) {
        self.status_text = WAITING_FOR_USER_STATUS.to_string();
        self.pause_enabled = false;
        self.visible = true;
    }

    /// `IPlaybackHost.ResumePlayWaitForUser`.
    pub fn resume_play_wait_for_user(&mut self, play_status: &str) {
        self.status_text = play_status.to_string();
        self.pause_enabled = true;
    }

    /// Apply one `PlaybackEvent` — ports the four `engine.* +=` handlers in
    /// the PlaybackForm ctor plus `OnEngineStopped` for `Finished`.
    /// `env` supplies the engine/settings reads the specified does inline.
    pub fn apply_event(&mut self, event: &PlaybackEvent, env: &StripEnv) {
        match event {
            PlaybackEvent::ProgressChanged { current, total } => {
                // `SetProgeressBar` early-returns on `IsStopped` — the
                // command aborted mid-flight never ticks the bar.
                if !env.is_stopped {
                    if let Some(value) = playback_progress_value(*current, *total) {
                        self.progress_value = value;
                    }
                }
            }
            PlaybackEvent::IterationChanged {
                iteration,
                total_playbacks,
            } => {
                self.play_count = iteration_count_text(*iteration, *total_playbacks);
            }
            PlaybackEvent::StatusChanged(status) => {
                self.status_text = status.clone();
                // A StatusChanged right after Finished is `StartPlayback`
                // (strip-button restart on the SAME form) — C# does NOT
                // run the Resume→Pause Replace there, so the text state
                // must not move.
                let was_finished = self.finished;
                if self.finished {
                    // C# PauseResumePlayback -> StartPlayback resets the
                    // whole strip: progress bar, button enables and the
                    // pause icon (play_count is NOT reset — lblPlayCount
                    // only updates on the next iteration).
                    self.progress_value = 0;
                    self.pause_enabled = true;
                    self.abort_enabled = true;
                    self.exit_enabled = false;
                }
                // A live status means playback is running again — clears the
                // finished "Play" state (C# NotifyStarted/PauseResume paths).
                self.finished = false;
                self.paused = env.is_paused;
                // C# PausePlayback/ResumePlayback mutate tbtnPlayPause.Text
                // via Replace — StatusChanged is the engine-side signal for
                // both (pause() emits PauseStatus, resume() emits PlayStatus).
                // `StartPlayback` (restart after finish) writes no text.
                if env.is_paused {
                    self.pause_text = self.pause_text.pause_pressed();
                } else if !was_finished {
                    self.pause_text = self.pause_text.resume_pressed();
                }
                // C# PausePlayback sets Visible = true, ResumePlayback sets
                // Visible = !HidePlayWnd — StatusChanged is the engine-side
                // signal for both (pause() emits PauseStatus, resume() emits
                // PlayStatus). The waiting status is emitted right after
                // the host wait callback and must not re-hide the strip
                // that callback just showed under HidePlayWnd.
                self.visible = if env.is_paused || status == WAITING_FOR_USER_STATUS {
                    true
                } else {
                    !env.hide_play_wnd
                };
            }
            PlaybackEvent::Finished { .. } => {
                // OnEngineStopped/StopPlayback: abort off, "Stopped.", play
                // icon, exit on, visible. lblPlayCount is NOT recomputed —
                // C# leaves the last iteration's text in place.
                self.abort_enabled = false;
                self.status_text = "Stopped.".to_string();
                self.paused = false;
                self.finished = true;
                // C# StopPlayback: Text.Replace("Pause","Play") — no-op
                // when the text was "Resume" (stop while paused) or
                // already "Play".
                self.pause_text = self.pause_text.stopped();
                self.exit_enabled = true;
                // Stop during WAIT FOR USER never runs the resume
                // hook that re-enables the pause button — without
                // this the stopped strip's Play (restart) button
                // stays dead until the strip is closed/reopened.
                self.pause_enabled = true;
                self.visible = true;
            }
        }
    }
}

// ---------- Native window chrome (PlaybackForm/RecordForm compatibility) ----------
//
// Both specified forms share the same chrome: `FormBorderStyle.None`,
// `TopMost = true`, `ShowInTaskbar = false`. Slint windows have no
// borderless/topmost/taskbar flags, so this goes through the platform
// window handle exposed by `slint::Window::window_handle()`
// (`raw-window-handle-06` feature, enabled in the workspace `slint`
// dependency).
//
// IMPORTANT: the raw handle only exists after the window manager has
// created the window — i.e. after at least one event-loop iteration
// following `show()`. Call [`apply_strip_chrome`] from a one-shot
// `slint::Timer` (see [`install_strip_chrome`]) rather than right after
// `ComponentHandle::new()`, or it will return `false`.

/// How long [`install_strip_chrome`] waits before the first attempt and
/// between retries — comfortably past the first event-loop iteration.
const CHROME_RETRY_DELAY: std::time::Duration = std::time::Duration::from_millis(100);
/// Max deferred attempts — the handle should exist well before this.
const CHROME_MAX_ATTEMPTS: u8 = 10;

/// Apply the specified strip chrome (`FormBorderStyle.None` + `TopMost` +
/// `ShowInTaskbar=false`) to `window`'s native window. Returns `true`
/// when the platform chrome was applied, `false` when the raw handle is
/// unavailable (window not yet realised, unsupported platform/backend).
///
/// - Windows: clears `WS_CAPTION|WS_THICKFRAME|WS_MINIMIZEBOX|
///   WS_MAXIMIZEBOX|WS_SYSMENU` from `GWL_STYLE`, then `GWL_EXSTYLE`
///   gains `WS_EX_TOOLWINDOW|WS_EX_NOACTIVATE|WS_EX_TOPMOST` and loses
///   `WS_EX_APPWINDOW`, followed by `SetWindowPos(HWND_TOPMOST,
///   SWP_FRAMECHANGED)` — the `TopMost = true` equivalent (the exstyle
///   bit alone does not raise the window into the topmost band).
///   `WS_EX_TOOLWINDOW` is the `ShowInTaskbar=false` equivalent and
///   `WS_EX_NOACTIVATE` keeps the strip from stealing focus
///   (PlaybackForm/RecordForm never take activation).
/// - macOS: `NSWindow.styleMask = NSWindowStyleMaskBorderless |
///   NSWindowStyleMaskNonactivatingPanel` and `NSWindow.level =
///   NSFloatingWindowLevel` (the `TopMost` equivalent; there is no
///   taskbar concept), plus the DOC-5/AC21 non-key isa-swizzle in
///   [`make_strip_window_non_key`] — the style mask alone is
///   NSPanel-only and winit's window class forces
///   `canBecomeKeyWindow`/`canBecomeMainWindow` to `true`, so without
///   the swizzle showing/clicking the strip stole key status from the
///   macro's target app. `ShowInTaskbar` is a no-op.
/// - Other platforms: no-op returning `false`.
pub fn apply_strip_chrome(window: &slint::Window) -> bool {
    apply_strip_chrome_handle(&window.window_handle())
}

/// Deferred variant of [`apply_strip_chrome`]: retries on chained
/// `slint::Timer::single_shot`s until the raw window handle exists (or
/// [`CHROME_MAX_ATTEMPTS`] is exhausted). This is the form callers
/// should use — it must run on the UI thread, which `slint::Timer`
/// guarantees. Single-shots delete themselves after firing, so nothing
/// leaks or needs keeping alive.
pub fn install_strip_chrome<T: slint::ComponentHandle + 'static>(form: &T) {
    schedule_chrome_attempt(
        form.as_weak(),
        apply_strip_chrome_window,
        std::rc::Rc::new(std::cell::Cell::new(0)),
    );
}

fn schedule_chrome_attempt<T: slint::ComponentHandle + 'static>(
    weak: slint::Weak<T>,
    apply: fn(&slint::Window) -> bool,
    attempts: std::rc::Rc<std::cell::Cell<u8>>,
) {
    slint::Timer::single_shot(CHROME_RETRY_DELAY, move || {
        // Unguarded Slint timer bodies unwind through the i-slint
        // trampoline — same panic boundary as the dialog `on_*` guards.
        crate::dialog_shell::guard_dialog_action(move || {
            // Re-fetch `window().window_handle()` on every attempt: a
            // `WindowHandle` captured before the OS window exists resolves
            // to `HandleError::Unavailable` forever (the winit backend only
            // exposes the raw handle through the `HandleByRcRWH` fast path,
            // which is sampled once at `Window::window_handle()` time).
            let applied = weak.upgrade().is_some_and(|form| apply(form.window()));
            if applied {
                #[cfg(target_os = "macos")]
                record_chrome_owner(&weak);
                return;
            }
            let n = attempts.get() + 1;
            attempts.set(n);
            if n < CHROME_MAX_ATTEMPTS {
                schedule_chrome_attempt(weak, apply, attempts);
            }
        });
    });
}

fn apply_strip_chrome_window(window: &slint::Window) -> bool {
    apply_strip_chrome_handle(&window.window_handle())
}

fn apply_dialog_chrome_window(window: &slint::Window) -> bool {
    apply_dialog_chrome_handle(&window.window_handle(), DialogChrome::Resizable)
}

fn apply_csharp_editor_dialog_chrome_window(window: &slint::Window) -> bool {
    apply_dialog_chrome_handle(&window.window_handle(), DialogChrome::CSharpEditor)
}

fn apply_fixed_dialog_chrome_window(window: &slint::Window) -> bool {
    apply_dialog_chrome_handle(&window.window_handle(), DialogChrome::Fixed)
}

fn apply_fixed_taskbar_dialog_chrome_window(window: &slint::Window) -> bool {
    apply_dialog_chrome_handle(&window.window_handle(), DialogChrome::FixedTaskbar)
}

fn apply_fixed_taskbar_plain_dialog_chrome_window(window: &slint::Window) -> bool {
    apply_dialog_chrome_handle(&window.window_handle(), DialogChrome::FixedTaskbarPlain)
}

/// Modal-equivalent raise with NO style change and a kept taskbar
/// entry — `ImageOverlayForm` (`FormBorderStyle.None`,
/// `ShowInTaskbar` unset → true, `ShowDialog`).
pub fn install_raised_dialog_chrome<T: slint::ComponentHandle + 'static>(form: &T) {
    schedule_chrome_attempt(
        form.as_weak(),
        apply_raised_dialog_chrome_window,
        std::rc::Rc::new(std::cell::Cell::new(0)),
    );
}

fn apply_raised_dialog_chrome_window(window: &slint::Window) -> bool {
    apply_dialog_chrome_handle(&window.window_handle(), DialogChrome::Raised)
}

/// Registers the RECORD strip's native HWND with the engine so the
/// `Host.IsForegroundWindowSpecial` check can exempt exactly this window —
/// the specified `foregroundWindow == this.Handle` comparison in `RecordForm`.
/// Only the record strip qualifies; the playback strip and dialogs do
/// not (`this.Handle` there is a different Form). Retries like
/// [`install_strip_chrome`] because the OS window only exists after
/// `show()`.
pub fn install_record_strip_hwnd<T: slint::ComponentHandle + 'static>(form: &T) {
    #[cfg(windows)]
    schedule_chrome_attempt(
        form.as_weak(),
        register_record_strip_hwnd_window,
        std::rc::Rc::new(std::cell::Cell::new(0)),
    );
    #[cfg(not(windows))]
    let _ = form;
}

#[cfg(windows)]
fn register_record_strip_hwnd_window(window: &slint::Window) -> bool {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    let handle = window.window_handle();
    let Ok(rwh) = handle.window_handle() else {
        return false;
    };
    let RawWindowHandle::Win32(win) = rwh.as_raw() else {
        return false;
    };
    openrecorder_engine::backends::windows::window::set_record_strip_hwnd(win.hwnd.get() as isize);
    true
}

/// Core of [`apply_strip_chrome`], split out so [`install_strip_chrome`]
/// can retry against a captured [`slint::WindowHandle`] (which is
/// `Clone` and does not borrow the window).
#[cfg(any(windows, target_os = "macos"))]
fn apply_strip_chrome_handle(handle: &slint::WindowHandle) -> bool {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    let Ok(rwh) = handle.window_handle() else {
        return false;
    };
    match rwh.as_raw() {
        #[cfg(windows)]
        RawWindowHandle::Win32(win) => chrome_win32(win.hwnd.get() as *mut core::ffi::c_void),
        #[cfg(target_os = "macos")]
        RawWindowHandle::AppKit(appkit) => chrome_appkit(appkit.ns_view.as_ptr()),
        _ => false,
    }
}

#[cfg(windows)]
fn chrome_win32(hwnd: *mut core::ffi::c_void) -> bool {
    use windows_sys::Win32::Foundation::HWND;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetWindowLongPtrW, SetWindowLongPtrW, SetWindowPos, GWL_EXSTYLE, GWL_STYLE, HWND_TOPMOST,
        SWP_FRAMECHANGED, SWP_NOMOVE, SWP_NOSIZE, WS_CAPTION, WS_EX_APPWINDOW, WS_EX_NOACTIVATE,
        WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_MAXIMIZEBOX, WS_MINIMIZEBOX, WS_SYSMENU, WS_THICKFRAME,
    };
    let hwnd = hwnd as HWND;
    unsafe {
        // Borderless: FormBorderStyle.None drops caption + sizing frame
        // + the min/max/sysmenu buttons (a borderless the desktop UI form has
        // no non-client area at all).
        let style = GetWindowLongPtrW(hwnd, GWL_STYLE) as u32;
        let new_style =
            style & !(WS_CAPTION | WS_THICKFRAME | WS_MINIMIZEBOX | WS_MAXIMIZEBOX | WS_SYSMENU);
        SetWindowLongPtrW(hwnd, GWL_STYLE, new_style as isize);
        // TopMost + no-taskbar + no-activate. `TopMost = true` in C#
        // issues `SetWindowPos(HWND_TOPMOST)` — merely setting the
        // `WS_EX_TOPMOST` exstyle bit does NOT move the window into the
        // topmost band, so the z-order raise below is required. Clear
        // `WS_EX_APPWINDOW` too: winit sets it on normal windows, and a
        // tool-window strip must not appear in the taskbar/Alt-Tab.
        let exstyle = GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32;
        let new_exstyle =
            (exstyle | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_TOPMOST) & !WS_EX_APPWINDOW;
        SetWindowLongPtrW(hwnd, GWL_EXSTYLE, new_exstyle as isize);
        // Single SetWindowPos does both jobs: HWND_TOPMOST raises into
        // the topmost band (no SWP_NOZORDER) and SWP_FRAMECHANGED applies
        // the new style/exstyle.
        SetWindowPos(
            hwnd,
            HWND_TOPMOST as HWND,
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_FRAMECHANGED,
        );
    }
    true
}

#[cfg(target_os = "macos")]
fn chrome_appkit(ns_view: *mut core::ffi::c_void) -> bool {
    use objc2_app_kit::{NSFloatingWindowLevel, NSView, NSWindowStyleMask};
    // raw-window-handle exposes the NSView*, not the NSWindow* — walk up
    // via `-[NSView window]` (borrowed references only; both objects
    // outlive this call).
    unsafe {
        let view = &*(ns_view as *const NSView);
        let Some(window) = view.window() else {
            return false;
        };
        window.setStyleMask(NSWindowStyleMask::Borderless | NSWindowStyleMask::NonactivatingPanel);
        window.setLevel(NSFloatingWindowLevel);
        make_strip_window_non_key(&window);
    }
    true
}
/// DOC-5/AC21: keep the strip from ever becoming the key/main window.
///
/// `NSWindowStyleMaskNonactivatingPanel` is documented meaningful only
/// for `NSPanel`; Slint/winit windows are plain `NSWindow`s whose
/// `WinitWindow` subclass overrides `canBecomeKeyWindow` /
/// `canBecomeMainWindow` to unconditionally return `true` (winit
/// 0.30 `platform_impl/macos/window.rs`), and winit's
/// `set_visible(true)` calls `makeKeyAndOrderFront:` — so showing or
/// clicking the strip stole key status from the macro's target app,
/// the exact failure C#'s `WS_EX_NOACTIVATE` exists to prevent.
///
/// Fix: isa-swizzle the strip window onto a dynamically registered
/// subclass of its own (winit) class that overrides both selectors to
/// `false`. The subclass adds no ivars, so instance layout is
/// unchanged (`AnyObject::set_class` requires equal instance size)
/// and every other winit behaviour is inherited untouched. If the
/// strip already became key on `show()` (chrome is applied from a
/// deferred timer, after the window exists), drop key status with an
/// `orderOut`/`orderFront` pair in the same tick — `orderFront:`
/// re-shows without making key, and there is no public
/// `resignKeyWindow` to call directly.
///
/// Residual (NSPanel-only, needs a real-device probe, DOC-20):
/// clicking the strip may still *activate* this app even though the
/// strip itself can no longer become key — only a true
/// non-activating `NSPanel` suppresses app activation on click, and
/// winit owns the window class, so that part cannot be fixed here.
#[cfg(target_os = "macos")]
fn make_strip_window_non_key(window: &objc2_app_kit::NSWindow) {
    use objc2::runtime::{AnyClass, AnyObject, Bool, ClassBuilder, Sel};
    use objc2::sel;

    extern "C-unwind" fn never_key_or_main(_this: &AnyObject, _cmd: Sel) -> Bool {
        Bool::NO
    }

    static NON_KEY_CLASS: std::sync::OnceLock<Option<&'static AnyClass>> =
        std::sync::OnceLock::new();
    let obj: &AnyObject = window;
    let cls = NON_KEY_CLASS.get_or_init(|| {
        // Superclass is whatever class winit gave this window
        // (`WinitWindow`); every strip in the process shares it.
        let mut builder = ClassBuilder::new(c"OpenRecorderNonKeyWindow", obj.class())?;
        // SAFETY: both selectors are `NSWindow` methods returning
        // `BOOL` with no arguments, matching `never_key_or_main`.
        unsafe {
            builder.add_method(
                sel!(canBecomeKeyWindow),
                never_key_or_main as extern "C-unwind" fn(_, _) -> _,
            );
            builder.add_method(
                sel!(canBecomeMainWindow),
                never_key_or_main as extern "C-unwind" fn(_, _) -> _,
            );
        }
        Some(builder.register())
    });
    if let Some(cls) = cls {
        // SAFETY: the subclass adds no ivars over the window's own
        // class, so instance size/layout are identical; the window
        // keeps responding to every winit/NSWindow selector.
        unsafe { AnyObject::set_class(obj, cls) };
    }
    if window.isKeyWindow() {
        window.orderOut(None);
        window.orderFront(None);
    }
}

#[cfg(not(any(windows, target_os = "macos")))]
fn apply_strip_chrome_handle(_handle: &slint::WindowHandle) -> bool {
    // No portable chrome API on Linux (no taskbar concept; CSD
    // decorations are the window manager's). Documented in F4.
    false
}

// ---------- Window alpha (`Form.Opacity`) ----------

/// `ImageOverlayForm.Opacity = 0.3` — uniform alpha over the whole
/// native window so the desktop shows through the region picker.
/// Retries like [`install_strip_chrome`] until the raw handle exists.
/// Platforms without a uniform-alpha API keep the window opaque —
/// the overlay slint paints the specified `BackColor` #ffffc0 fullscreen, so
/// the fallback is an opaque pale-yellow sheet (documented
/// divergence; only Linux hits it).
pub fn install_window_alpha<T: slint::ComponentHandle + 'static>(form: &T, alpha: f32) {
    let apply = std::rc::Rc::new(move |window: &slint::Window| {
        apply_window_alpha_handle(&window.window_handle(), alpha)
    });
    schedule_alpha_attempt(
        form.as_weak(),
        apply,
        std::rc::Rc::new(std::cell::Cell::new(0)),
    );
}

fn schedule_alpha_attempt<T: slint::ComponentHandle + 'static>(
    weak: slint::Weak<T>,
    apply: std::rc::Rc<dyn Fn(&slint::Window) -> bool>,
    attempts: std::rc::Rc<std::cell::Cell<u8>>,
) {
    slint::Timer::single_shot(CHROME_RETRY_DELAY, move || {
        crate::dialog_shell::guard_dialog_action(move || {
            let applied = weak.upgrade().is_some_and(|form| apply(form.window()));
            if applied {
                #[cfg(target_os = "macos")]
                record_chrome_owner(&weak);
                return;
            }
            let n = attempts.get() + 1;
            attempts.set(n);
            if n < CHROME_MAX_ATTEMPTS {
                schedule_alpha_attempt(weak, apply, attempts);
            }
        });
    });
}

#[cfg(any(windows, target_os = "macos"))]
fn apply_window_alpha_handle(handle: &slint::WindowHandle, alpha: f32) -> bool {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    let Ok(rwh) = handle.window_handle() else {
        return false;
    };
    match rwh.as_raw() {
        #[cfg(windows)]
        RawWindowHandle::Win32(win) => alpha_win32(win.hwnd.get() as *mut core::ffi::c_void, alpha),
        #[cfg(target_os = "macos")]
        RawWindowHandle::AppKit(appkit) => alpha_appkit(appkit.ns_view.as_ptr(), alpha),
        _ => false,
    }
}

#[cfg(not(any(windows, target_os = "macos")))]
fn apply_window_alpha_handle(_handle: &slint::WindowHandle, _alpha: f32) -> bool {
    // No portable uniform-alpha API on Linux.
    false
}

/// Uniform alpha via `WS_EX_LAYERED` + `SetLayeredWindowAttributes
/// (LWA_ALPHA)` — the `Form.Opacity` equivalent for the whole window.
#[cfg(windows)]
fn alpha_win32(hwnd: *mut core::ffi::c_void, alpha: f32) -> bool {
    use windows_sys::Win32::Foundation::HWND;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetWindowLongPtrW, SetLayeredWindowAttributes, SetWindowLongPtrW, GWL_EXSTYLE, LWA_ALPHA,
        WS_EX_LAYERED,
    };
    let hwnd = hwnd as HWND;
    unsafe {
        let exstyle = GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32;
        SetWindowLongPtrW(hwnd, GWL_EXSTYLE, (exstyle | WS_EX_LAYERED) as isize);
        SetLayeredWindowAttributes(
            hwnd,
            0,
            (alpha.clamp(0.0, 1.0) * 255.0).round() as u8,
            LWA_ALPHA,
        ) != 0
    }
}

/// `NSWindow.setAlphaValue` — `Form.Opacity` equivalent.
#[cfg(target_os = "macos")]
fn alpha_appkit(ns_view: *mut core::ffi::c_void, alpha: f32) -> bool {
    use objc2_app_kit::NSView;
    unsafe {
        let view = &*(ns_view as *const NSView);
        let Some(window) = view.window() else {
            return false;
        };
        window.setAlphaValue(f64::from(alpha.clamp(0.0, 1.0)));
    }
    true
}

// ---------- Dialog modal chrome ----------
//
// The C# edit/misc dialogs are `ShowDialog()` — modal: they sit above
// the owner and take keyboard focus. Slint windows are all modeless and
// share the normal window level, so a centred dialog can render *behind*
// the main window (observed: Welcome centred inside the main bounds was
// fully occluded — clicks/Esc never reached it). [`install_dialog_chrome`]
// approximates modality: raise the dialog above normal-level windows and
// give it key focus. It does NOT disable the owner window — that part of
// `ShowDialog` remains a documented gap.

/// Deferred dialog-chrome apply with the same retry pattern as
/// [`install_strip_chrome`]. Call once per dialog `show()`.
///
/// This is the plain resizable variant (taskbar entry + min/max/close)
/// — this implementation's `HotkeyBindDialog`. `EditCSharpForm` uses
/// [`install_csharp_editor_dialog_chrome`] instead.
///
/// Takes the component handle (not a `slint::Window`) because the raw
/// window handle is only obtainable *after* the OS window exists — a
/// `WindowHandle` captured before then permanently resolves to
/// `HandleError::Unavailable`. Each retry re-fetches
/// `window().window_handle()` on the upgraded handle so the
/// `HandleByRcRWH` fast path engages once winit has created the window.
pub fn install_dialog_chrome<T: slint::ComponentHandle + 'static>(form: &T) {
    schedule_chrome_attempt(
        form.as_weak(),
        apply_dialog_chrome_window,
        std::rc::Rc::new(std::cell::Cell::new(0)),
    );
}

/// [`install_dialog_chrome`] for `EditCSharpForm` — C# inherits
/// `ShowInTaskbar=false`/`MinimizeBox=false` from `BaseEditForm`
/// (`MaximizeBox=true` re-enabled): resizable, max/close caption only,
/// `WS_EX_TOOLWINDOW`. This implementation's HotkeyBindDialog uses the plain
/// [`install_dialog_chrome`] variant instead (taskbar entry + min
/// button kept).
pub fn install_csharp_editor_dialog_chrome<T: slint::ComponentHandle + 'static>(form: &T) {
    schedule_chrome_attempt(
        form.as_weak(),
        apply_csharp_editor_dialog_chrome_window,
        std::rc::Rc::new(std::cell::Cell::new(0)),
    );
}

/// [`install_dialog_chrome`] for the FixedDialog family — every C#
/// dialog except `EditCSharpForm` (the only `Sizable` form). See
/// [`apply_fixed_dialog_chrome`].
pub fn install_fixed_dialog_chrome<T: slint::ComponentHandle + 'static>(form: &T) {
    schedule_chrome_attempt(
        form.as_weak(),
        apply_fixed_dialog_chrome_window,
        std::rc::Rc::new(std::cell::Cell::new(0)),
    );
}

/// [`install_fixed_dialog_chrome`] for `ShowInTaskbar=true` specified forms —
/// same fixed sizing chrome but the window keeps its taskbar entry
/// (no `WS_EX_TOOLWINDOW`).
pub fn install_fixed_taskbar_dialog_chrome<T: slint::ComponentHandle + 'static>(form: &T) {
    schedule_chrome_attempt(
        form.as_weak(),
        apply_fixed_taskbar_dialog_chrome_window,
        std::rc::Rc::new(std::cell::Cell::new(0)),
    );
}

/// [`install_fixed_taskbar_dialog_chrome`] without the topmost/modal
/// raise — `UpdateProgressForm` is `TopMost=false` and modeless.
pub fn install_fixed_taskbar_plain_dialog_chrome<T: slint::ComponentHandle + 'static>(form: &T) {
    schedule_chrome_attempt(
        form.as_weak(),
        apply_fixed_taskbar_plain_dialog_chrome_window,
        std::rc::Rc::new(std::cell::Cell::new(0)),
    );
}

/// Fixed-size variant of the dialog chrome — the specified
/// `FormBorderStyle.FixedDialog` equivalent (`FixedSingle` and
/// `FixedToolWindow` behave the same for our purposes): the window
/// loses its resize edge and min/max buttons, and `ShowInTaskbar=false`
/// maps to `WS_EX_TOOLWINDOW` on Windows.
///
/// - Windows: `GWL_STYLE` loses `WS_THICKFRAME|WS_MAXIMIZEBOX|
///   WS_MINIMIZEBOX`; `GWL_EXSTYLE` gains `WS_EX_TOOLWINDOW` (in
///   addition to the TOPMOST/foreground raise).
/// - macOS: `styleMask` loses `NSWindowStyleMaskResizable` and
///   `NSWindowStyleMaskMiniaturizable` (no green/yellow buttons), then
///   the same modal-level raise.
pub fn apply_fixed_dialog_chrome(window: &slint::Window) -> bool {
    apply_dialog_chrome_handle(&window.window_handle(), DialogChrome::Fixed)
}

/// `WelcomeForm` chrome: `FormBorderStyle.Sizable` (resizable) with
/// `MaximizeBox = MinimizeBox = false` and `ShowInTaskbar = false` —
/// keeps `WS_THICKFRAME` but loses the min/max boxes, plus toolwindow.
/// Deferred like [`install_fixed_dialog_chrome`].
pub fn install_welcome_dialog_chrome<T: slint::ComponentHandle + 'static>(form: &T) {
    schedule_chrome_attempt(
        form.as_weak(),
        apply_welcome_dialog_chrome_window,
        std::rc::Rc::new(std::cell::Cell::new(0)),
    );
}

fn apply_welcome_dialog_chrome_window(window: &slint::Window) -> bool {
    apply_dialog_chrome_handle(&window.window_handle(), DialogChrome::Welcome)
}

/// `ColorPickerForm` chrome — `FormBorderStyle.FixedToolWindow` (5):
/// fixed size, toolwindow, modal raise, close-only caption: the style
/// never shows min/max buttons (`MinimizeBox`/`MaximizeBox` are ignored
/// by FixedToolWindow in the desktop UI), matching the Slint caption, which
/// draws the close button only.
pub fn install_fixed_toolwindow_dialog_chrome<T: slint::ComponentHandle + 'static>(form: &T) {
    schedule_chrome_attempt(
        form.as_weak(),
        apply_fixed_toolwindow_dialog_chrome_window,
        std::rc::Rc::new(std::cell::Cell::new(0)),
    );
}

fn apply_fixed_toolwindow_dialog_chrome_window(window: &slint::Window) -> bool {
    apply_dialog_chrome_handle(&window.window_handle(), DialogChrome::FixedToolWindow)
}

/// `FormBorderStyle.SizableToolWindow` (6) chrome — resizable,
/// toolwindow, modal raise, min/max/close buttons. No specified form in 0.1.0
/// uses this border style; kept for completeness.
pub fn install_sizable_toolwindow_dialog_chrome<T: slint::ComponentHandle + 'static>(form: &T) {
    schedule_chrome_attempt(
        form.as_weak(),
        apply_sizable_toolwindow_dialog_chrome_window,
        std::rc::Rc::new(std::cell::Cell::new(0)),
    );
}

fn apply_sizable_toolwindow_dialog_chrome_window(window: &slint::Window) -> bool {
    apply_dialog_chrome_handle(&window.window_handle(), DialogChrome::SizableToolWindow)
}

/// Toggle zoom for a custom-caption window (dialog caption max button
/// or double-click). Returns the new maximized state so the caller can
/// update its `caption-maximized` property for the restore glyph.
/// Same `is_maximized`-unreliable-on-borderless caveat as the main
/// window — callers OR the OS query with their Slint-side flag.
pub fn toggle_window_maximize(window: &slint::Window, was_maximized: bool) -> bool {
    let maximized = !(was_maximized || window.is_maximized());
    window.set_maximized(maximized);
    maximized
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DialogChrome {
    /// `FormBorderStyle.FixedDialog` family — no sizing frame, no min/max.
    /// Also the `ShowInTaskbar=false` forms (all `BaseEditForm`
    /// descendants): `WS_EX_TOOLWINDOW` on Windows.
    Fixed,
    /// FixedDialog chrome but `ShowInTaskbar` stays true (AboutForm,
    /// TrialForm, SettingsForm, ScheduleForm, PromptForm,
    /// BulkEditTimeoutsForm, UpdateFailForm, ExceptionForm): no
    /// `WS_EX_TOOLWINDOW`, still raised topmost like a modal.
    FixedTaskbar,
    /// `UpdateProgressForm` — `FixedSingle`, `ShowInTaskbar` true,
    /// `TopMost` false, shown modeless: fixed chrome, taskbar entry,
    /// and NO topmost/foreground raise.
    FixedTaskbarPlain,
    /// `FormBorderStyle.Sizable` — resizable with min/max buttons.
    /// Used by resizable dialogs that keep a taskbar entry (this implementation's
    /// HotkeyBindDialog).
    Resizable,
    /// `EditCSharpForm` — `FormBorderStyle.Sizable` with `MaximizeBox=true`
    /// but `MinimizeBox=false` and `ShowInTaskbar=false` (both inherited
    /// from `BaseEditForm`): resizable, max/close caption only, no
    /// taskbar entry (`WS_EX_TOOLWINDOW`).
    CSharpEditor,
    /// `ColorPickerForm` — `FormBorderStyle.FixedToolWindow` (5):
    /// fixed size, tool caption, close-only: the style ignores
    /// `MinimizeBox`/`MaximizeBox`, so no min/max buttons ever show.
    FixedToolWindow,
    /// `FormBorderStyle.SizableToolWindow` (6) — resizable tool
    /// window. No 0.1.0 form uses it.
    SizableToolWindow,
    /// `WelcomeForm` — `Sizable` but `MaximizeBox = MinimizeBox = false`.
    Welcome,
    /// Modal raise only — no style change, keeps taskbar
    /// (`ImageOverlayForm`: borderless fullscreen, `ShowInTaskbar`
    /// default true, shown via `ShowDialog`).
    Raised,
}

#[cfg(any(windows, target_os = "macos"))]
fn apply_dialog_chrome_handle(handle: &slint::WindowHandle, mode: DialogChrome) -> bool {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    let Ok(rwh) = handle.window_handle() else {
        return false;
    };
    match rwh.as_raw() {
        #[cfg(windows)]
        RawWindowHandle::Win32(win) => {
            chrome_dialog_win32(win.hwnd.get() as *mut core::ffi::c_void, mode)
        }
        #[cfg(target_os = "macos")]
        RawWindowHandle::AppKit(appkit) => chrome_dialog_appkit(appkit.ns_view.as_ptr(), mode),
        _ => false,
    }
}

#[cfg(windows)]
fn chrome_dialog_win32(hwnd: *mut core::ffi::c_void, mode: DialogChrome) -> bool {
    use windows_sys::Win32::Foundation::HWND;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetWindowLongPtrW, SetForegroundWindow, SetWindowLongPtrW, SetWindowPos, GWL_EXSTYLE,
        GWL_STYLE, HWND_TOPMOST, SWP_FRAMECHANGED, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER,
        WS_EX_TOOLWINDOW, WS_MAXIMIZEBOX, WS_MINIMIZEBOX, WS_SYSMENU, WS_THICKFRAME,
    };
    let hwnd = hwnd as HWND;
    unsafe {
        // Style drops per C# FormBorderStyle/box flags:
        //  - Fixed*/FixedDialog family: no sizing frame, no min/max.
        //  - WelcomeForm (Sizable, Max/MinBox=false): keeps thickframe,
        //    loses both boxes.
        //  - FixedToolWindow (ColorPickerForm): no sizing frame; the
        //    caption buttons are ours (no-frame), so box bits are moot.
        //  - SizableToolWindow: keeps thickframe.
        //  - Resizable: untouched.
        let drop = match mode {
            // UpdateProgressForm has `ControlBox=false`: no caption
            // buttons at all — WS_SYSMENU goes too (it owns the X).
            DialogChrome::FixedTaskbarPlain => {
                WS_THICKFRAME | WS_MAXIMIZEBOX | WS_MINIMIZEBOX | WS_SYSMENU
            }
            DialogChrome::Fixed | DialogChrome::FixedTaskbar | DialogChrome::FixedToolWindow => {
                WS_THICKFRAME | WS_MAXIMIZEBOX | WS_MINIMIZEBOX
            }
            DialogChrome::Welcome => WS_MAXIMIZEBOX | WS_MINIMIZEBOX,
            // EditCSharpForm `MinimizeBox=false`: keep the thick frame
            // and max box, drop only the minimize box (`BaseEditForm`
            // never re-enables it).
            DialogChrome::CSharpEditor => WS_MINIMIZEBOX,
            DialogChrome::SizableToolWindow | DialogChrome::Resizable | DialogChrome::Raised => 0,
        };
        if drop != 0 {
            let style = GetWindowLongPtrW(hwnd, GWL_STYLE) as u32;
            SetWindowLongPtrW(hwnd, GWL_STYLE, (style & !drop) as isize);
        }
        // Modal-equivalent raise — skipped only for the modeless,
        // non-topmost UpdateProgressForm.
        if mode != DialogChrome::FixedTaskbarPlain {
            // HWND_TOPMOST = -1 (windows_sys exposes it as a constant).
            SetWindowPos(
                hwnd,
                HWND_TOPMOST as HWND,
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE,
            );
            let _ = SetForegroundWindow(hwnd);
        }
        // ShowInTaskbar=false -> tool window (Fixed family + Welcome +
        // both ToolWindow border styles + EditCSharpForm, which inherits
        // ShowInTaskbar=false from BaseEditForm). The taskbar variants
        // keep their entry.
        let toolwindow = matches!(
            mode,
            DialogChrome::Fixed
                | DialogChrome::Welcome
                | DialogChrome::FixedToolWindow
                | DialogChrome::SizableToolWindow
                | DialogChrome::CSharpEditor
        );
        if toolwindow {
            let exstyle = GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32;
            SetWindowLongPtrW(hwnd, GWL_EXSTYLE, (exstyle | WS_EX_TOOLWINDOW) as isize);
            SetWindowPos(
                hwnd,
                core::ptr::null_mut(),
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_FRAMECHANGED,
            );
        }
    }
    true
}

/// Chrome facts the bin's NSEvent monitor needs for a registered
/// no-frame dialog window.
#[cfg(target_os = "macos")]
#[derive(Clone, Copy)]
pub struct DialogWindowChrome {
    /// Caption shows the close X (`ControlBox=false` → false).
    pub has_close: bool,
    /// Caption shows the minimize button (C# MinimizeBox).
    pub has_min: bool,
    /// Caption shows the maximize/restore button (C# MaximizeBox).
    pub has_max: bool,
    /// Sizable specified form — edges/corners resize via the monitor.
    pub sizable: bool,
    /// Caption strip height in points — 32 for normal forms, ~23 for
    /// the smaller Windows tool-window caption (Fixed/SizableToolWindow).
    pub caption_h: f64,
    /// Resize floor in points; 0 = read `NSWindow.contentMinSize`.
    pub min_w: f64,
    pub min_h: f64,
}

/// NSWindow pointers (as `usize`) of no-frame dialog windows eligible
/// for AppKit caption drag/close/resize handling — populated by
/// [`chrome_dialog_appkit`] once the native window resolves and only
/// for windows whose styleMask lacks `Titled` (i.e. the custom-chrome
/// dialogs). Read by the bin's NSEvent local monitor.
#[cfg(target_os = "macos")]
/// `Retained<NSWindow>` is `!Send`/`!Sync`, but every access to
/// `DIALOG_CHROME_WINDOWS` happens on the main thread (Slint timers +
/// the NSEvent local monitor), so the wrapper is sound.
#[cfg(target_os = "macos")]
pub struct ChromeWindowEntry(
    pub objc2::rc::Retained<objc2_app_kit::NSWindow>,
    pub DialogWindowChrome,
);
#[cfg(target_os = "macos")]
unsafe impl Send for ChromeWindowEntry {}

#[cfg(target_os = "macos")]
pub static DIALOG_CHROME_WINDOWS: std::sync::Mutex<
    std::collections::BTreeMap<usize, ChromeWindowEntry>,
> = std::sync::Mutex::new(std::collections::BTreeMap::new());

/// Owner-liveness probes for [`DIALOG_CHROME_WINDOWS`] entries, keyed
/// by the same NSWindow address. `hide()` maps to `orderOut` (no
/// NSWindowWillClose), so an invisible entry can be either a dead
/// dialog (leak) or a live dialog temporarily hidden by a capture
/// picker — only the component `Weak` can tell them apart.
#[cfg(target_os = "macos")]
pub static DIALOG_CHROME_OWNERS: std::sync::Mutex<
    std::collections::BTreeMap<usize, Box<dyn Fn() -> bool + Send + Sync>>,
> = std::sync::Mutex::new(std::collections::BTreeMap::new());

#[cfg(target_os = "macos")]
fn chrome_dialog_appkit(ns_view: *mut core::ffi::c_void, mode: DialogChrome) -> bool {
    use objc2_app_kit::{NSModalPanelWindowLevel, NSView, NSWindowStyleMask};
    unsafe {
        let view = &*(ns_view as *const NSView);
        let Some(window) = view.window() else {
            return false;
        };
        // Custom-chrome (no-frame) dialogs get caption drag/close from
        // the bin's NSEvent monitor; titled windows keep native chrome.
        // `Raised` is the fullscreen borderless overlay — no caption.
        // The button flags mirror the specified MinimizeBox/MaximizeBox/
        // ControlBox settings so the monitor can tell caption drags
        // apart from button presses (min/max fall through to Slint).
        if mode != DialogChrome::Raised && !window.styleMask().contains(NSWindowStyleMask::Titled) {
            let (has_min, has_max, sizable) = match mode {
                // EditCSharpForm: MaximizeBox=true, MinimizeBox=false.
                DialogChrome::CSharpEditor => (false, true, true),
                DialogChrome::Resizable | DialogChrome::SizableToolWindow => (true, true, true),
                // FixedToolWindow (ColorPickerForm): close-only caption —
                // the style ignores MinimizeBox/MaximizeBox and the Slint
                // caption draws no min/max buttons. (true, true) widened
                // the monitor's no-drag button band to 138pt and left a
                // 92pt dead strip where caption drags never armed.
                DialogChrome::FixedToolWindow => (false, false, false),
                DialogChrome::Welcome => (false, false, true),
                _ => (false, false, false),
            };
            // Tool-window border styles use the smaller Windows caption.
            let caption_h = if matches!(
                mode,
                DialogChrome::FixedToolWindow | DialogChrome::SizableToolWindow
            ) {
                23.0
            } else {
                32.0
            };
            // winit mirrors Slint min-* into contentMinSize; keep a
            // copy so the monitor doesn't depend on it staying set.
            let cms = window.contentMinSize();
            register_chrome_window(
                &window,
                DialogWindowChrome {
                    has_close: mode != DialogChrome::FixedTaskbarPlain,
                    has_min,
                    has_max,
                    sizable,
                    caption_h,
                    min_w: cms.width,
                    min_h: cms.height,
                },
            );
        }
        // macOS keeps the full traffic-light set even for FixedDialog
        // forms: the reference app under Wine-on-macOS renders all
        // three buttons on every window, and the .slint min==max size
        // locks make zoom/resize no-ops anyway. (Windows strips the
        // buttons per `mode`; macOS keeps them as the documented
        // approximation.)
        if mode == DialogChrome::FixedTaskbarPlain {
            // UpdateProgressForm: modeless, TopMost=false — no raise.
            // `ControlBox=false` maps to hiding every standard button;
            // the titled bar itself stays (C# keeps the caption text).
            for b in [
                objc2_app_kit::NSWindowButton::CloseButton,
                objc2_app_kit::NSWindowButton::MiniaturizeButton,
                objc2_app_kit::NSWindowButton::ZoomButton,
            ] {
                if let Some(btn) = window.standardWindowButton(b) {
                    btn.setHidden(true);
                }
            }
            return true;
        }
        let _ = mode;
        window.setLevel(NSModalPanelWindowLevel);
        // `makeKeyAndOrderFront:` both raises and makes the dialog the
        // key window — required for key events (Esc/Enter) to reach the
        // DialogKeyScope inside it.
        window.makeKeyAndOrderFront(None);
    }
    true
}

/// NSWindow address for a Slint window on macOS — the same key
/// [`register_chrome_window`] uses. `None` off-AppKit or pre-realisation.
#[cfg(target_os = "macos")]
fn appkit_window_key(window: &slint::Window) -> Option<usize> {
    use objc2_app_kit::NSView;
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    let handle = window.window_handle();
    let Ok(rwh) = handle.window_handle() else {
        return None;
    };
    let RawWindowHandle::AppKit(appkit) = rwh.as_raw() else {
        return None;
    };
    unsafe {
        let view = &*(appkit.ns_view.as_ptr() as *const NSView);
        view.window()
            .map(|w| objc2::rc::Retained::as_ptr(&w) as usize)
    }
}

/// Store a component-liveness probe for the window `weak` owns, so the
/// chrome-map sweep can distinguish a dead dialog (orderOut, never
/// `close`) from a live one temporarily hidden by a capture picker.
#[cfg(target_os = "macos")]
fn record_chrome_owner<T: slint::ComponentHandle + 'static>(weak: &slint::Weak<T>) {
    let Some(key) = weak.upgrade().and_then(|f| appkit_window_key(f.window())) else {
        return;
    };
    // Only windows that actually entered `DIALOG_CHROME_WINDOWS` get a
    // probe — strips, the raised overlay and titled dialogs apply chrome
    // without registering, and probing them would leak an owner entry
    // per show (no WillClose observer exists for unregistered windows).
    let registered = DIALOG_CHROME_WINDOWS
        .lock()
        .map(|set| set.contains_key(&key))
        .unwrap_or_else(|e| e.into_inner().contains_key(&key));
    if !registered {
        return;
    }
    let probe_weak = weak.clone();
    DIALOG_CHROME_OWNERS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(
            key,
            Box::new(move || probe_weak.upgrade().is_some()) as Box<dyn Fn() -> bool + Send + Sync>,
        );
}

#[cfg(target_os = "macos")]
fn register_chrome_window(
    window: &objc2::rc::Retained<objc2_app_kit::NSWindow>,
    chrome: DialogWindowChrome,
) {
    // `ChromeWindowEntry` is `Send`-only because every map access is on
    // the main thread (Slint timers + the NSEvent local monitor); enforce
    // the invariant at the registration site.
    debug_assert!(objc2::MainThreadMarker::new().is_some());
    let key = objc2::rc::Retained::as_ptr(window) as usize;
    let mut set = DIALOG_CHROME_WINDOWS
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    // Retain the window: while the entry lives its address can't be
    // recycled by AppKit for an unrelated window. The entry is
    // removed on NSWindowWillClose below so the retained window
    // (and its view tree) doesn't leak for the process lifetime.
    //
    // `hide()` maps to `orderOut`, which does NOT post
    // NSWindowWillClose — a closed-but-never-`close`d dialog would
    // keep its entry (and retained window) forever. Sweep entries
    // that are BOTH invisible and owner-dead: a live dialog
    // temporarily hidden by a capture picker (`parent.Hide()`)
    // must keep its entry or it loses caption drag on restore.
    // Entries with no probe are kept (can't prove they're dead).
    let owners = DIALOG_CHROME_OWNERS
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    set.retain(|k, e| e.0.isVisible() || owners.get(k).map(|alive| alive()).unwrap_or(true));
    drop(owners);
    set.insert(key, ChromeWindowEntry(window.clone(), chrome));
    // Drop the map entry when THIS window closes; afterwards the
    // entry's own retain was the last one, so AppKit deallocs normally.
    // The observer is registered unfiltered (the block form takes no
    // object), so it must check the notification's object — otherwise
    // the first window close would fire every block and wipe ALL
    // entries. Token + block are intentionally leaked (one per dialog,
    // tiny); NSNotificationCenter does NOT auto-remove block observers
    // on window dealloc — they persist for the process lifetime
    // (harmless: each checks its own window key).
    let block = block2::RcBlock::new(
        move |note: std::ptr::NonNull<objc2_foundation::NSNotification>| {
            let ours = unsafe {
                (*note.as_ptr())
                    .object()
                    .map(|o| objc2::rc::Retained::as_ptr(&o) as usize == key)
                    .unwrap_or(false)
            };
            if !ours {
                return;
            }
            // ObjC callback — a panic would unwind across the boundary.
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                DIALOG_CHROME_WINDOWS
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&key);
                DIALOG_CHROME_OWNERS
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&key);
            }));
        },
    );
    unsafe {
        let _token = objc2_foundation::NSNotificationCenter::defaultCenter()
            .addObserverForName_object_queue_usingBlock(
                Some(objc2_app_kit::NSWindowWillCloseNotification),
                None,
                None,
                &block,
            );
        std::mem::forget(_token);
    }
    std::mem::forget(block);
}

/// Register a no-frame TOP-LEVEL window (the launcher's main window)
/// for AppKit caption drag/close/resize — the same custom chrome the
/// dialogs get, but WITHOUT the modal raise or any style change: this
/// is an application window, not a `ShowDialog`.
#[cfg(target_os = "macos")]
pub fn install_custom_caption_window<T: slint::ComponentHandle + 'static>(form: &T) {
    schedule_chrome_attempt(
        form.as_weak(),
        apply_custom_caption_window,
        std::rc::Rc::new(std::cell::Cell::new(0)),
    );
}

#[cfg(target_os = "macos")]
fn apply_custom_caption_window(window: &slint::Window) -> bool {
    use objc2_app_kit::{NSView, NSWindowStyleMask};
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    let handle = window.window_handle();
    let Ok(rwh) = handle.window_handle() else {
        return false;
    };
    let RawWindowHandle::AppKit(appkit) = rwh.as_raw() else {
        return false;
    };
    unsafe {
        let view = &*(appkit.ns_view.as_ptr() as *const NSView);
        let Some(ns_window) = view.window() else {
            return false;
        };
        if ns_window.styleMask().contains(NSWindowStyleMask::Titled) {
            return false;
        }
        let cms = ns_window.contentMinSize();
        register_chrome_window(
            &ns_window,
            DialogWindowChrome {
                has_close: true,
                // Sizable FormBorderStyle + default boxes -> the full
                // min/max/close set (launcher MainForm).
                has_min: true,
                has_max: true,
                sizable: true,
                caption_h: 32.0,
                // `MinimumSize = 423x290` is an OUTER floor that only
                // applies to manual resize (the desktop UI does not enforce
                // it on the initial show). Slint `min-width: 417px` keeps
                // the open size faithful; the monitor-driven resize
                // floor below carries the extra 6px.
                min_w: cms.width.max(423.0),
                min_h: cms.height.max(290.0),
            },
        );
    }
    true
}

#[cfg(not(any(windows, target_os = "macos")))]
fn apply_dialog_chrome_handle(_handle: &slint::WindowHandle, _mode: DialogChrome) -> bool {
    false
}

/// `ShowMe`'s `TopMost` pulse: raise the
/// window and activate the app so a second-instance launch visibly
/// brings the recorder forward. Best-effort — returns `false` where no
/// native handle is available.
pub fn foreground_window(window: &slint::Window) -> bool {
    foreground_window_handle(&window.window_handle())
}

#[cfg(any(windows, target_os = "macos"))]
fn foreground_window_handle(handle: &slint::WindowHandle) -> bool {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    let Ok(rwh) = handle.window_handle() else {
        return false;
    };
    match rwh.as_raw() {
        #[cfg(windows)]
        RawWindowHandle::Win32(win) => foreground_win32(win.hwnd.get() as *mut core::ffi::c_void),
        #[cfg(target_os = "macos")]
        RawWindowHandle::AppKit(appkit) => foreground_appkit(appkit.ns_view.as_ptr()),
        _ => false,
    }
}

#[cfg(windows)]
fn foreground_win32(hwnd: *mut core::ffi::c_void) -> bool {
    use windows_sys::Win32::Foundation::HWND;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        AllowSetForegroundWindow, SetForegroundWindow,
    };
    let hwnd = hwnd as HWND;
    unsafe {
        // ASFW_ANY = (uint)-1: permit the foreground grab — the specified
        // TopMost pulse achieves the same via the z-order flicker.
        AllowSetForegroundWindow(u32::MAX);
        let _ = SetForegroundWindow(hwnd);
    }
    true
}

#[cfg(target_os = "macos")]
fn foreground_appkit(ns_view: *mut core::ffi::c_void) -> bool {
    use objc2::MainThreadMarker;
    use objc2_app_kit::{NSApplication, NSView};
    let Some(mtm) = MainThreadMarker::new() else {
        return false;
    };
    unsafe {
        let view = &*(ns_view as *const NSView);
        if let Some(window) = view.window() {
            // `makeKeyAndOrderFront:` does not restore a miniaturized
            // (Dock-hidden) window — `deminiaturize:` first. winit does
            // not report miniaturize on macOS, so probe
            // `NSWindow.isMiniaturized` directly, the same check
            // `native_window_minimized` / `handle_show_me` use.
            if window.isMiniaturized() {
                window.deminiaturize(None);
            }
            window.makeKeyAndOrderFront(None);
        }
        // `activate` (the modern `activateIgnoringOtherApps: YES`
        // equivalent) — the specified TopMost toggle activates the app.
        NSApplication::sharedApplication(mtm).activate();
    }
    true
}

#[cfg(not(any(windows, target_os = "macos")))]
fn foreground_window_handle(_handle: &slint::WindowHandle) -> bool {
    false
}

/// C# launcher `ShowMe`'s `TopMost` pulse (`MacroLauncher.the desktop UI/
/// the specification`): `TopMost = true` then restore the previous value
/// — a z-order flicker that does NOT activate the app or steal key
/// status. This is deliberately weaker than [`foreground_window`], which
/// serves the recorder's `_mainForm.Show() + Focus()` /
/// `RecordForm_FormClosing` paths where activation IS the specified behavior.
/// Best-effort — returns `false` where no native handle is available.
pub fn pulse_topmost(window: &slint::Window) -> bool {
    pulse_topmost_handle(&window.window_handle())
}

#[cfg(any(windows, target_os = "macos"))]
fn pulse_topmost_handle(handle: &slint::WindowHandle) -> bool {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    let Ok(rwh) = handle.window_handle() else {
        return false;
    };
    match rwh.as_raw() {
        #[cfg(windows)]
        RawWindowHandle::Win32(win) => {
            pulse_topmost_win32(win.hwnd.get() as *mut core::ffi::c_void)
        }
        #[cfg(target_os = "macos")]
        RawWindowHandle::AppKit(appkit) => pulse_topmost_appkit(appkit.ns_view.as_ptr()),
        _ => false,
    }
}

#[cfg(windows)]
fn pulse_topmost_win32(hwnd: *mut core::ffi::c_void) -> bool {
    use windows_sys::Win32::Foundation::HWND;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetWindowLongPtrW, SetWindowPos, GWL_EXSTYLE, HWND_NOTOPMOST, HWND_TOPMOST, SWP_NOACTIVATE,
        SWP_NOMOVE, SWP_NOSIZE, WS_EX_TOPMOST,
    };
    let hwnd = hwnd as HWND;
    unsafe {
        // the desktop UI `TopMost` setter = `SetWindowPos` into/out of the
        // topmost band; `SWP_NOACTIVATE` keeps the pulse from stealing
        // foreground, matching the specified toggle which never calls Activate.
        // Read `WS_EX_TOPMOST` first so an already-topmost window is
        // restored to topmost, like `TopMost = topMost`.
        let was_topmost = (GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32) & WS_EX_TOPMOST != 0;
        let _ = SetWindowPos(
            hwnd,
            HWND_TOPMOST,
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
        );
        let restore = if was_topmost {
            HWND_TOPMOST
        } else {
            HWND_NOTOPMOST
        };
        let _ = SetWindowPos(
            hwnd,
            restore,
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
        );
    }
    true
}

#[cfg(target_os = "macos")]
fn pulse_topmost_appkit(ns_view: *mut core::ffi::c_void) -> bool {
    use objc2_app_kit::{NSFloatingWindowLevel, NSView};
    unsafe {
        let view = &*(ns_view as *const NSView);
        if let Some(window) = view.window() {
            // `WindowState = Normal` in `ShowMe` — winit does not report
            // miniaturize on macOS, so probe `isMiniaturized` like
            // `foreground_appkit` does.
            if window.isMiniaturized() {
                window.deminiaturize(None);
            }
            // `TopMost = true; TopMost = old`: the desktop UI' TopMost on
            // macOS raises `NSWindow.level` into the floating band — a
            // z-order flicker only. No `makeKeyAndOrderFront` and no
            // `NSApplication.activate`: the specified pulse never steals key
            // status.
            let old_level = window.level();
            window.setLevel(NSFloatingWindowLevel);
            window.setLevel(old_level);
        }
    }
    true
}

#[cfg(not(any(windows, target_os = "macos")))]
fn pulse_topmost_handle(_handle: &slint::WindowHandle) -> bool {
    false
}

/// Native minimize probe for the launcher's `MainForm_Resize` compatibility.
/// `slint::Window::is_minimized` is fed by winit, which does not report
/// miniaturize on macOS — read `NSWindow.isMiniaturized` directly there.
/// Windows already reports through `is_minimized`, so this is a no-op.
pub fn native_window_minimized(window: &slint::Window) -> bool {
    native_window_minimized_handle(&window.window_handle())
}

#[cfg(target_os = "macos")]
fn native_window_minimized_handle(handle: &slint::WindowHandle) -> bool {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    let Ok(rwh) = handle.window_handle() else {
        return false;
    };
    let RawWindowHandle::AppKit(appkit) = rwh.as_raw() else {
        return false;
    };
    unsafe {
        let view = &*(appkit.ns_view.as_ptr() as *const objc2_app_kit::NSView);
        view.window().is_some_and(|w| w.isMiniaturized())
    }
}

#[cfg(not(target_os = "macos"))]
fn native_window_minimized_handle(_handle: &slint::WindowHandle) -> bool {
    false
}

/// rfd dialog-parent fallback for macOS: the recorder hides its main
/// window during recording/playback, and an `NSAlert` sheet parented
/// to a hidden `NSWindow` never appears (rfd's `runModal` then blocks
/// the UI thread). Returns the `NSView*` of the first *visible*
/// `NSWindow` this app owns — in practice the record/playback strip —
/// for [`crate::dialog_shell::message_dialog`] to hand to rfd's
/// `set_parent`. `None` off macOS or when no window is visible.
///
/// The pointer is borrowed, not retained: the owning `NSWindow` keeps
/// its `contentView` alive, and the strip stays up for as long as the
/// dialog can appear.
#[cfg(target_os = "macos")]
pub fn visible_appkit_dialog_parent_view() -> Option<*mut core::ffi::c_void> {
    use objc2::MainThreadMarker;
    use objc2_app_kit::{NSApplication, NSView};
    let mtm = MainThreadMarker::new()?;
    let windows = NSApplication::sharedApplication(mtm).windows();
    for i in 0..windows.count() {
        let window = windows.objectAtIndex(i);
        if !window.isVisible() {
            continue;
        }
        if let Some(view) = window.contentView() {
            return Some(&*view as *const NSView as *mut core::ffi::c_void);
        }
    }
    None
}

/// Emulated Windows non-client frame (logical px) that C#
/// `Form.Width`/`Height` include but our borderless window does not:
/// ~4px side borders each (+8 width) and ~31px caption + ~3px bottom
/// vs our in-window 32px caption (+2 height net). Measured against the
/// Wine reference: stored `WindowWidth/Height` 900x700 renders 892x698.
/// Applied symmetrically in `apply_startup_geometry` (subtract) and
/// `save_window_geometry` (add) so persisted values stay in C#'s
/// outer-dims semantics.
pub const WIN_FRAME_EMU: (f32, f32) = (8.0, 2.0);

/// Non-client chrome (titlebar + borders) of a window in *physical* px.
/// `slint::Window::size()` reports the content size for natively-framed
/// windows but the whole rect for `no-frame` ones, so CenterParent-style
/// math must add this back or the dialog lands half a titlebar low.
/// macOS reads `NSWindow.frame` (points × scale factor); borderless
/// windows naturally measure 0. Other platforms return 0 until their
/// frame metrics are wired.
pub fn native_frame_extra(window: &slint::Window) -> (f32, f32) {
    native_frame_extra_handle(
        &window.window_handle(),
        window.size(),
        window.scale_factor(),
    )
}

#[cfg(target_os = "macos")]
fn native_frame_extra_handle(
    handle: &slint::WindowHandle,
    content: slint::PhysicalSize,
    scale_factor: f32,
) -> (f32, f32) {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    let Ok(rwh) = handle.window_handle() else {
        return (0.0, 0.0);
    };
    let RawWindowHandle::AppKit(appkit) = rwh.as_raw() else {
        return (0.0, 0.0);
    };
    // SAFETY: winit guarantees `ns_view` is a live NSView for the
    // lifetime of the window handle.
    unsafe {
        let view = &*(appkit.ns_view.as_ptr() as *const objc2_app_kit::NSView);
        let Some(nswin) = view.window() else {
            return (0.0, 0.0);
        };
        let f = nswin.frame().size;
        (
            f.width as f32 * scale_factor - content.width as f32,
            f.height as f32 * scale_factor - content.height as f32,
        )
    }
}

#[cfg(not(target_os = "macos"))]
fn native_frame_extra_handle(
    _handle: &slint::WindowHandle,
    _content: slint::PhysicalSize,
    _scale_factor: f32,
) -> (f32, f32) {
    (0.0, 0.0)
}

// ---------- RecordStripState ----------

/// Dynamic `RecordStrip` state — the specified behaviour has no status text, only the
/// pause button's label follows `recorder.IsPaused`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RecordStripState {
    /// `_recorder.IsPaused` — drives the pause/resume caption swap.
    pub paused: bool,
}

impl RecordStripState {
    /// `RecordForm.PauseRecording`/`ResumeRecording` — verbatim button
    /// captions (`"Resume recording"` while `_bPause`, else
    /// `"Pause recording"`; 0.1.0 sets `tbtnPause.Text` inline, there is
    /// no `UpdatePauseText` method).
    pub fn pause_button_text(&self) -> &'static str {
        if self.paused {
            "Resume recording"
        } else {
            "Pause recording"
        }
    }

    /// `RecordForm.tbtnPause_Click`/`_hkPause_Pressed`: paused ->
    /// `ResumeRecording()`, else `PauseRecording()` + trim — returns the
    /// trim flag so the
    /// caller knows whether to call `trim_last_mouse_clicks` before pausing.
    /// (The actual recorder calls stay in the glue; this only encodes the
    /// branch + caption.)
    pub fn toggle_pause(&mut self) -> RecordPauseAction {
        if self.paused {
            self.paused = false;
            RecordPauseAction::Resume
        } else {
            self.paused = true;
            RecordPauseAction::PauseAndTrimClicks
        }
    }
}

/// What `RecordStripState::toggle_pause` decided — mirrors the two
/// branches of `RecordForm.tbtnPause_Click`/`_hkPause_Pressed`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecordPauseAction {
    /// `_recorder.Resume()`.
    Resume,
    /// `_recorder.Pause()` then `_recorder.TrimLastMouseClicks()`.
    PauseAndTrimClicks,
}

// ---------- Keepalive anchor ----------
//
// Slint quits the event loop when the last shown window hides:
// `WindowInner::hide` -> `release_keepalive` -> `quit_event_loop` when
// the keepalive count reaches zero. Legitimate flows hide EVERY window
// at once — spy-mode recording (`record_strip_visible == false` while
// `main_window_visible == false`) and the record/play window swap —
// so a permanent 1x1 anchor holds one keepalive for the app's lifetime.
// Its OS window is ordered out / hidden so nothing is visible; real
// exits still go through `quit_event_loop` (`close_app`), never through
// keepalive exhaustion.

slint::slint! {
    export component KeepAliveAnchor inherits Window {
        width: 1px;
        height: 1px;
    }
}

/// Show [`KeepAliveAnchor`] and hide its OS window while keeping the
/// Slint-side "shown" state (and therefore its keepalive). Returns the
/// component handle — the caller must keep it alive for the event
/// loop's lifetime. `None` when the window can't be created.
pub fn spawn_keepalive_anchor() -> Option<KeepAliveAnchor> {
    use slint::ComponentHandle;
    let anchor = KeepAliveAnchor::new().ok()?;
    anchor.show().ok()?;
    schedule_chrome_attempt(
        anchor.as_weak(),
        hide_anchor_window,
        std::rc::Rc::new(std::cell::Cell::new(0)),
    );
    Some(anchor)
}

/// Order the anchor's OS window out without touching Slint's
/// `strong_component_ref` — `Window::hide()` would release the
/// keepalive this window exists to hold.
#[cfg(any(windows, target_os = "macos"))]
fn hide_anchor_window(window: &slint::Window) -> bool {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    let handle = window.window_handle();
    let Ok(rwh) = handle.window_handle() else {
        return false;
    };
    match rwh.as_raw() {
        #[cfg(windows)]
        RawWindowHandle::Win32(win) => hide_anchor_win32(win.hwnd.get() as *mut core::ffi::c_void),
        #[cfg(target_os = "macos")]
        RawWindowHandle::AppKit(appkit) => hide_anchor_appkit(appkit.ns_view.as_ptr()),
        _ => false,
    }
}

#[cfg(not(any(windows, target_os = "macos")))]
fn hide_anchor_window(_window: &slint::Window) -> bool {
    // No portable "hide OS window only" API — on Linux the anchor stays
    // a 1x1 window (documented divergence; the keepalive still works).
    false
}

#[cfg(windows)]
fn hide_anchor_win32(hwnd: *mut core::ffi::c_void) -> bool {
    use windows_sys::Win32::Foundation::HWND;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        SetWindowLongPtrW, SetWindowPos, ShowWindow, GWL_EXSTYLE, SWP_FRAMECHANGED, SWP_NOMOVE,
        SWP_NOSIZE, SWP_NOZORDER, SW_HIDE, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
    };
    let hwnd = hwnd as HWND;
    unsafe {
        ShowWindow(hwnd, SW_HIDE);
        let exstyle =
            windows_sys::Win32::UI::WindowsAndMessaging::GetWindowLongPtrW(hwnd, GWL_EXSTYLE)
                as u32;
        SetWindowLongPtrW(
            hwnd,
            GWL_EXSTYLE,
            (exstyle | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE) as isize,
        );
        SetWindowPos(
            hwnd,
            core::ptr::null_mut(),
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_FRAMECHANGED,
        );
    }
    true
}

#[cfg(target_os = "macos")]
fn hide_anchor_appkit(ns_view: *mut core::ffi::c_void) -> bool {
    use objc2_app_kit::{NSView, NSWindowStyleMask};
    unsafe {
        let view = &*(ns_view as *const NSView);
        let Some(window) = view.window() else {
            return false;
        };
        window.setStyleMask(NSWindowStyleMask::Borderless);
        window.setAlphaValue(0.0);
        window.setIgnoresMouseEvents(true);
        window.orderOut(None);
    }
    true
}

/// Force the Aqua (light) appearance app-wide on macOS. This implementation is a
/// light-themed the desktop UI clone; without this, macOS dark mode renders
/// every window's titlebar and traffic-light buttons dark — chrome the
/// specified (a light-theme app) never has. Call once after the event
/// loop starts (NSApplication must exist). No-op elsewhere.
pub fn force_light_appearance() {
    force_light_appearance_inner();
}

#[cfg(target_os = "macos")]
fn force_light_appearance_inner() {
    use objc2::MainThreadMarker;
    use objc2_app_kit::{NSAppearance, NSAppearanceNameAqua, NSApplication};
    let Some(mtm) = MainThreadMarker::new() else {
        return;
    };
    let app = NSApplication::sharedApplication(mtm);
    // `NSAppearanceNameAqua` is an extern static — reading it is unsafe.
    let aqua_name = unsafe { NSAppearanceNameAqua };
    if let Some(aqua) = NSAppearance::appearanceNamed(aqua_name) {
        app.setAppearance(Some(&aqua));
    }
}

#[cfg(not(target_os = "macos"))]
fn force_light_appearance_inner() {}

#[cfg(test)]
mod tests {
    use super::*;
    use openrecorder_engine::HotkeyModifiers;

    #[test]
    fn linux_config_dir_from_ignores_relative_home_and_xdg() {
        use std::ffi::OsStr;
        assert_eq!(
            linux_config_dir_from(None, Some(OsStr::new("/home/tester"))),
            Some(std::path::PathBuf::from("/home/tester/.config"))
        );
        assert_eq!(
            linux_config_dir_from(Some(OsStr::new("/xdg")), Some(OsStr::new("home/tester"))),
            Some(std::path::PathBuf::from("/xdg"))
        );
        // Relative HOME (with no absolute XDG override) is missing,
        // not a cwd-relative config probe.
        for rel in ["home/tester", ".", ""] {
            assert_eq!(
                linux_config_dir_from(None, Some(OsStr::new(rel))),
                None,
                "{rel:?}"
            );
            assert_eq!(
                linux_config_dir_from(Some(OsStr::new("rel/xdg")), Some(OsStr::new(rel))),
                None,
                "{rel:?}"
            );
        }
        assert_eq!(linux_config_dir_from(None, None), None);
    }

    fn settings() -> Settings {
        Settings::default()
    }

    // ---- progress math (PlaybackForm ProgressChanged handler) ----

    #[test]
    fn progress_value_scales_to_fifty() {
        // cur=5,total=10 -> 5*50/10+1 = 26
        assert_eq!(playback_progress_value(5, 10), Some(26));
        // cur=0 -> 1 (the +1 quirk)
        assert_eq!(playback_progress_value(0, 10), Some(1));
        // cur=total -> 51 > Maximum -> don't update
        assert_eq!(playback_progress_value(10, 10), None);
        // total == 0 -> 0
        assert_eq!(playback_progress_value(3, 0), Some(0));
    }

    #[test]
    fn progress_value_never_exceeds_max() {
        assert_eq!(playback_progress_value(1, 1), None);
        assert_eq!(playback_progress_value(usize::MAX, 1), None);
    }

    // ---- play count label (UpdatePlayCount) ----

    #[test]
    fn play_count_single_playback() {
        assert_eq!(play_count_text(0, 1), "1");
        assert_eq!(play_count_text(4, 1), "5");
        // NumberOfPlaybacks <= 1 -> no suffix (0 = infinite, 1 = once)
        assert_eq!(play_count_text(2, 0), "3");
        assert_eq!(play_count_text(2, -3), "3");
    }

    #[test]
    fn play_count_looping_appends_total() {
        assert_eq!(play_count_text(0, 3), "1 of 3");
        assert_eq!(play_count_text(2, 3), "3 of 3");
    }

    #[test]
    fn iteration_count_uses_event_iteration() {
        // IterationChanged.iteration is already count+1.
        assert_eq!(iteration_count_text(1, 1), "1");
        assert_eq!(iteration_count_text(2, 5), "2 of 5");
    }

    // ---- recent popup width ----

    #[test]
    fn recent_popup_width_covers_row_chrome_and_wide_chars() {
        // MenuRecentPanel places the path text at x=43px with a 14px
        // right pad and elides overflow, so the popup must be at
        // least the widest path plus 57px of chrome or the longest
        // recent path always loses its tail.
        let path = "/home/user/macros/a-very-long-macro-file-name.mcr".to_string();
        let width = recent_popup_width(std::slice::from_ref(&path));
        assert!(
            width >= est_text_width(&path) + 57.0,
            "popup {width} clips longest path (text {})",
            est_text_width(&path)
        );
        // Wide (CJK) glyphs render a full 11px em at the 11px menu
        // font; the estimate must not price them as narrow Latin
        // (or as the measuring face's .notdef advance), or a CJK
        // filename's popup comes up far too narrow and elides.
        let cjk = "マクロファイル名テスト";
        assert!(
            est_text_width(cjk) >= 11.0 * cjk.chars().count() as f32,
            "CJK estimate {} too narrow",
            est_text_width(cjk)
        );
    }

    // ---- placement ----

    #[test]
    fn playback_origin_left_and_right() {
        // wa: left=0, top=0, width=1920; not on right -> (0,0)
        assert_eq!(playback_strip_origin(0, 0, 1920, false, 1.0, true), (0, 0));
        // on right -> 1920 - 547 = 1373 at 96 DPI (ctor sees the
        // borderless designer ClientSize.Width, WorkingArea.Width
        // basis).
        assert_eq!(
            playback_strip_origin(0, 0, 1920, true, 1.0, true),
            (1373, 0)
        );
        // HiDPI physical basis (200% X11/Windows, 3840px working area):
        // the designer width scales with the strip or its right edge
        // lands 547px past the working area. Fractional 150% rounds.
        assert_eq!(
            playback_strip_origin(0, 0, 3840, true, 2.0, true),
            (3840 - 1094, 0)
        );
        assert_eq!(
            playback_strip_origin(0, 0, 2880, true, 1.5, true),
            (2880 - 821, 0)
        );
        // Logical basis (macOS points / Wayland): no scaling, the
        // designer width already shares the basis units.
        assert_eq!(
            playback_strip_origin(0, 0, 1920, true, 2.0, false),
            (1373, 0)
        );
        // non-zero working-area origin is preserved on the left side
        // (wa_left=30, wa_top=40 -> x=30, y=40)
        assert_eq!(
            playback_strip_origin(30, 40, 1880, false, 2.0, true),
            (30, 40)
        );
    }

    #[test]
    fn record_origin_uses_screen_bounds_quirk() {
        // RecordForm basis is Bounds.Width (full screen), e.g. 1920 even
        // though the working area is narrower (taskbar/dock). The ctor
        // subtracts the DESIGNER width (268) — Load later shrinks the form
        // to the ~249px toolStrip width, so the right edge lands ~19px
        // LEFT of the screen edge.
        assert_eq!(
            record_strip_origin(0, 0, 1920, true, 1.0, true),
            (1920 - 268, 0)
        );
        assert_eq!(record_strip_origin(0, 0, 1920, false, 1.0, true), (0, 0));
        // HiDPI physical basis: 268 scales with the rendered strip
        // (249 logical * sf) so the ~19px quirk inset stays
        // proportional instead of the right edge overflowing.
        assert_eq!(
            record_strip_origin(0, 0, 3840, true, 2.0, true),
            (3840 - 536, 0)
        );
        // Logical basis passes through unscaled.
        assert_eq!(
            record_strip_origin(0, 0, 1920, true, 2.0, false),
            (1920 - 268, 0)
        );
    }

    // ---- tooltips ----

    #[test]
    fn playback_tips_include_hotkeys() {
        let s = settings(); // defaults: pause=Ctrl+P, abort=Ctrl+Q
        let (pause, stop) = playback_button_tips(&s);
        // `Text + "(" + hk + ")"` — no space before the paren.
        assert_eq!(pause, "Pause(Ctrl+P)");
        assert_eq!(stop, "Stop(Ctrl+Q)");
    }

    #[test]
    fn playback_tip_verb_stays_play_after_first_finish() {
        // C# StopPlayback's Text.Replace("Pause","Play") is absorbing:
        // "Play(hk)" matches none of the later Replace patterns, so the
        // tooltip verb remains "Play" for the form's life.
        let s = settings();
        let mut st = PlaybackStripState::default();
        let env = StripEnv {
            is_stopped: true,
            ..StripEnv::new()
        };
        st.apply_event(&PlaybackEvent::Finished { last_cmd_played: 0 }, &env);
        assert_eq!(st.pause_text, PauseButtonText::Play);
        assert_eq!(playback_pause_tip(st.pause_text, &s), "Play(Ctrl+P)");
        // Pause/resume replaces are no-ops on "Play".
        st.apply_event(
            &PlaybackEvent::StatusChanged("Paused.".into()),
            &StripEnv {
                is_paused: true,
                ..StripEnv::new()
            },
        );
        assert_eq!(st.pause_text, PauseButtonText::Play);
        // A genuinely NEW session (`new PlaybackForm()` per Replay)
        // goes through notify_started and resets the text — the paused
        // tooltip now reads "Resume" like a fresh form would.
        st.notify_started("Playing...", false);
        assert_eq!(st.pause_text, PauseButtonText::Pause);
        assert_eq!(st.play_count, "-");
        st.apply_event(
            &PlaybackEvent::StatusChanged("Paused.".into()),
            &StripEnv {
                is_paused: true,
                ..StripEnv::new()
            },
        );
        assert_eq!(st.pause_text, PauseButtonText::Resume);
        assert_eq!(playback_pause_tip(st.pause_text, &s), "Resume(Ctrl+P)");
    }

    #[test]
    fn stop_while_paused_keeps_resume_text() {
        // C# quirk: StopPlayback's Replace("Pause","Play") does NOT
        // match "Resume(hk)", so stopping while paused leaves the
        // tooltip at "Resume" — and a strip-button restart
        // (StartPlayback writes no text) keeps it there.
        let s = settings();
        let mut st = PlaybackStripState::default();
        st.apply_event(
            &PlaybackEvent::StatusChanged("Paused.".into()),
            &StripEnv {
                is_paused: true,
                ..StripEnv::new()
            },
        );
        assert_eq!(st.pause_text, PauseButtonText::Resume);
        st.apply_event(
            &PlaybackEvent::Finished { last_cmd_played: 0 },
            &StripEnv::new(),
        );
        assert_eq!(st.pause_text, PauseButtonText::Resume);
        assert_eq!(playback_pause_tip(st.pause_text, &s), "Resume(Ctrl+P)");
        // Restart on the same form: StatusChanged after Finished is
        // StartPlayback — no Replace runs, text stays "Resume".
        st.apply_event(
            &PlaybackEvent::StatusChanged("Playing...".into()),
            &StripEnv::new(),
        );
        assert_eq!(st.pause_text, PauseButtonText::Resume);
        // A real ResumePlayback DOES flip it back to "Pause".
        st.apply_event(
            &PlaybackEvent::StatusChanged("Paused.".into()),
            &StripEnv {
                is_paused: true,
                ..StripEnv::new()
            },
        );
        st.apply_event(
            &PlaybackEvent::StatusChanged("Playing...".into()),
            &StripEnv::new(),
        );
        assert_eq!(st.pause_text, PauseButtonText::Pause);
    }

    #[test]
    fn record_tips_include_hotkeys() {
        let mut s = settings(); // record=Ctrl+R, abort_rec=Ctrl+Q
                                // Verbatim C# quirk: ToolTipText was null, so the tooltip is just
                                // " (<hotkey>)" — leading space, no button text.
        let (pause, stop) = record_button_tips(&s);
        assert_eq!(pause, " (Ctrl+R)");
        assert_eq!(stop, " (Ctrl+Q)");
        s.record_key_mod = HotkeyModifiers::NONE;
        assert_eq!(record_button_tips(&s).0, " (R)");
    }

    // ---- PlaybackStripState ----

    #[test]
    fn notify_started_resets_and_hides() {
        let mut st = PlaybackStripState {
            abort_enabled: false,
            exit_enabled: true,
            progress_value: 42,
            paused: true,
            finished: true,
            visible: true,
            play_count: "3 of 5".to_string(),
            pause_text: PauseButtonText::Play,
            ..Default::default()
        };
        st.notify_started("Playing... Ctrl+Q to abort, Ctrl+P to pause", true);
        assert_eq!(
            st.status_text,
            "Playing... Ctrl+Q to abort, Ctrl+P to pause"
        );
        assert!(st.pause_enabled && st.abort_enabled);
        assert!(!st.exit_enabled);
        assert!(!st.paused && !st.finished);
        assert_eq!(st.progress_value, 0);
        assert!(!st.visible); // HidePlayWnd
                              // New PlaybackForm per session: play count and button text
                              // reset to designer defaults.
        assert_eq!(st.play_count, "-");
        assert_eq!(st.pause_text, PauseButtonText::Pause);
    }

    #[test]
    fn apply_progress_and_iteration_events() {
        let mut st = PlaybackStripState::default();
        let env = StripEnv::new();
        st.apply_event(
            &PlaybackEvent::ProgressChanged {
                current: 1,
                total: 4,
            },
            &env,
        );
        assert_eq!(st.progress_value, 13); // 1*50/4+1
        st.apply_event(
            &PlaybackEvent::IterationChanged {
                iteration: 2,
                total_playbacks: 3,
            },
            &env,
        );
        assert_eq!(st.play_count, "2 of 3");
        st.apply_event(
            &PlaybackEvent::StatusChanged("Paused. Ctrl+P to resume, Ctrl+Q to abort".into()),
            &StripEnv {
                is_paused: true,
                ..StripEnv::new()
            },
        );
        assert_eq!(st.status_text, "Paused. Ctrl+P to resume, Ctrl+Q to abort");
        assert!(st.paused); // paused -> play icon via slint `paused` prop
        assert!(st.visible); // paused -> Visible = true
        assert_eq!(st.pause_text, PauseButtonText::Resume);

        // Resume clears the icon state again (C# Image = _pauseImg).
        st.apply_event(
            &PlaybackEvent::StatusChanged("Playing... Ctrl+Q to abort, Ctrl+P to pause".into()),
            &StripEnv::new(),
        );
        assert!(!st.paused && !st.finished);
        assert_eq!(st.pause_text, PauseButtonText::Pause);
    }

    #[test]
    fn finished_event_runs_on_engine_stopped() {
        let mut st = PlaybackStripState::default();
        st.notify_started("Playing...", false);
        let env = StripEnv {
            is_stopped: true,
            ..StripEnv::new()
        };
        st.apply_event(&PlaybackEvent::Finished { last_cmd_played: 7 }, &env);
        assert_eq!(st.status_text, "Stopped.");
        assert!(!st.abort_enabled);
        assert!(st.exit_enabled);
        assert!(st.finished && !st.paused); // -> play icon
        assert!(st.visible);
        assert_eq!(st.pause_text, PauseButtonText::Play);
        // C# StopPlayback never calls UpdatePlayCount — the label keeps
        // the last iteration's text ("-" here since none ran).
        assert_eq!(st.play_count, "-");
    }

    #[test]
    fn wait_for_user_disables_pause_button() {
        let mut st = PlaybackStripState::default();
        st.pause_play_wait_for_user();
        assert_eq!(st.status_text, "Waiting for user...");
        assert!(!st.pause_enabled);
        st.resume_play_wait_for_user("Playing...");
        assert_eq!(st.status_text, "Playing...");
        assert!(st.pause_enabled);
    }

    #[test]
    fn wait_for_user_shows_strip_hidden_by_hide_play_wnd() {
        // HidePlayWnd hides the strip while running, but WAIT FOR
        // USER blocks on the user: the status and the Stop button
        // must show (like the paused state), or the macro looks
        // hung with no stop control. The engine re-emits the
        // waiting status right after the host callback — that
        // StatusChanged must not re-hide the strip — and the
        // playing status after the resume callback hides it again.
        let mut st = PlaybackStripState::default();
        st.notify_started("Playing...", true);
        assert!(!st.visible);
        let env = StripEnv {
            hide_play_wnd: true,
            ..StripEnv::new()
        };
        st.pause_play_wait_for_user();
        assert!(st.visible, "waiting strip stayed hidden");
        assert!(!st.pause_enabled && st.abort_enabled);
        st.apply_event(
            &PlaybackEvent::StatusChanged("Waiting for user...".into()),
            &env,
        );
        assert!(st.visible, "waiting status re-hid the strip");
        assert!(!st.pause_enabled);
        st.resume_play_wait_for_user("Playing...");
        assert!(st.pause_enabled);
        st.apply_event(&PlaybackEvent::StatusChanged("Playing...".into()), &env);
        assert!(!st.visible, "strip stayed up after the wait resumed");
    }

    #[test]
    fn finished_during_wait_for_user_reenables_pause_button() {
        // Stop pressed during WAIT FOR USER: the wait's resume hook
        // never runs, so Finished itself must restore pause_enabled
        // or the stopped strip's Play (restart) button stays dead
        // until the strip is closed and reopened.
        let mut st = PlaybackStripState::default();
        st.notify_started("Playing...", false);
        st.pause_play_wait_for_user();
        assert!(!st.pause_enabled);
        st.apply_event(
            &PlaybackEvent::Finished { last_cmd_played: 0 },
            &StripEnv::new(),
        );
        assert!(st.finished);
        assert!(
            st.pause_enabled,
            "Play restart button dead after stop-in-wait"
        );
    }

    // ---- RecordStripState ----

    // ---- Linux dark-mode detection parsers ----

    #[test]
    fn chrome_dark_refresh_follows_live_theme_change_throttled() {
        // Startup snapshot: light. The user then flips the OS to
        // dark mid-session — a refresh past the throttle window must
        // pick it up (previously the snapshot never changed, so the
        // caption stayed light until restart), while refreshes
        // inside the window must not re-run detection (the Linux
        // detector spawns gsettings).
        let t0 = std::time::Instant::now();
        let mut state = ChromeDarkState {
            value: ChromeTheme::LIGHT,
            last_check: Some(t0),
        };
        let detects = std::cell::Cell::new(0);
        let detect = || {
            detects.set(detects.get() + 1);
            ChromeTheme::DARK
        };
        // Inside the throttle window: stale value, no detection.
        assert!(
            !state
                .refresh_changed(t0 + std::time::Duration::from_millis(100), detect)
                .0
                .dark
        );
        assert_eq!(detects.get(), 0);
        // Past the window: live change picked up.
        assert!(
            state
                .refresh_changed(
                    t0 + CHROME_DARK_REFRESH_INTERVAL + std::time::Duration::from_millis(1),
                    detect
                )
                .0
                .dark
        );
        assert_eq!(detects.get(), 1);
        // Flipping back to light is picked up the same way.
        let t1 = t0 + CHROME_DARK_REFRESH_INTERVAL * 2 + std::time::Duration::from_millis(10);
        assert!(!state.refresh_changed(t1, || ChromeTheme::LIGHT).0.dark);
    }

    #[test]
    fn chrome_dark_flip_pushes_to_open_dialog_targets() {
        // A dialog opened before an OS theme flip kept its creation-
        // time caption theme until closed/reopened: only the main
        // window and launcher captions tracked the live value. Open
        // dialogs now register a weak setter; a flip must push to
        // every live target, prune dead ones, and stay silent when
        // the value did not change.
        let t0 = std::time::Instant::now();
        let mut state = ChromeDarkState {
            value: ChromeTheme::LIGHT,
            last_check: Some(t0),
        };
        let mut targets = ChromeDarkTargets::default();
        let open_dialog = std::rc::Rc::new(std::cell::Cell::new(false));
        let seen = std::rc::Rc::clone(&open_dialog);
        targets.register(move |theme| {
            seen.set(theme.dark);
            true
        });
        // A dialog closed before the flip: its weak handle is dead.
        targets.register(|_| false);
        assert_eq!(targets.len(), 2);

        // No flip: no push, dead target not yet pruned by a push.
        let t1 = t0 + CHROME_DARK_REFRESH_INTERVAL + std::time::Duration::from_millis(1);
        assert!(
            !push_chrome_dark_if_changed(&mut state, &mut targets, t1, || ChromeTheme::LIGHT).dark
        );
        assert!(!open_dialog.get());

        // Flip to dark: the open dialog recolours live, dead pruned.
        let t2 = t1 + CHROME_DARK_REFRESH_INTERVAL + std::time::Duration::from_millis(1);
        assert!(
            push_chrome_dark_if_changed(&mut state, &mut targets, t2, || ChromeTheme::DARK).dark
        );
        assert!(open_dialog.get(), "open dialog caption stayed light");
        assert_eq!(targets.len(), 1);

        // Flip back to light reaches it too.
        let t3 = t2 + CHROME_DARK_REFRESH_INTERVAL + std::time::Duration::from_millis(1);
        assert!(
            !push_chrome_dark_if_changed(&mut state, &mut targets, t3, || ChromeTheme::LIGHT).dark
        );
        assert!(!open_dialog.get());
    }

    #[test]
    fn chrome_dark_invalidate_bypasses_throttle() {
        // The portal SettingChanged watcher invalidates the state
        // when the desktop flips appearance: the very next refresh
        // must re-detect even inside the throttle window, instead
        // of waiting out the remaining seconds.
        let t0 = std::time::Instant::now();
        let mut state = ChromeDarkState {
            value: ChromeTheme::LIGHT,
            last_check: Some(t0),
        };
        let inside = t0 + std::time::Duration::from_millis(100);
        assert!(!state.refresh_changed(inside, || ChromeTheme::DARK).0.dark);
        state.invalidate();
        let (value, changed) = state.refresh_changed(inside, || ChromeTheme::DARK);
        assert!(
            value.dark && changed,
            "invalidated refresh kept stale light"
        );
        // The throttle re-arms from the forced check.
        assert!(!state.refresh_changed(inside, || ChromeTheme::LIGHT).1);
    }

    #[test]
    fn caption_colors_map_colorref_bgr_to_rgb() {
        // COLORREF is 0x00BBGGRR: a pure-red system colour arrives
        // as 0x000000FF and must land as RGB [255, 0, 0], not blue.
        let colors = CaptionColors::from_sys_colors(
            0x0000_0000, // black caption face (HC black theme)
            0x00FF_FFFF, // white caption text
            0x00FF_FFFF, // white active border
            0x00FF_FF00, // cyan highlight (B=FF,G=FF,R=00)
            0x0000_0000, // black highlight text
        );
        assert_eq!(colors.bg, [0, 0, 0]);
        assert_eq!(colors.text, [255, 255, 255]);
        assert_eq!(colors.edge, [255, 255, 255]);
        assert_eq!(colors.hover_bg, [0, 255, 255]);
        assert_eq!(colors.hover_text, [0, 0, 0]);
    }

    #[test]
    fn client_colors_map_sys_color_order() {
        // Field order is button face/text, window background/text,
        // highlight pair, gray text, window frame — a swapped pair
        // would paint e.g. selected text in the highlight colour.
        // Distinct COLORREFs (0x00BBGGRR) pin every slot.
        let colors = ClientColors::from_sys_colors([
            0x0000_0000, // face: black
            0x00FF_FFFF, // face text: white
            0x0000_00FF, // window: red
            0x0000_FF00, // window text: green
            0x00FF_0000, // highlight: blue
            0x0000_FFFF, // highlight text: yellow
            0x0080_8080, // gray text
            0x00FF_FF00, // border: cyan
        ]);
        assert_eq!(colors.face, [0, 0, 0]);
        assert_eq!(colors.face_text, [255, 255, 255]);
        assert_eq!(colors.window, [255, 0, 0]);
        assert_eq!(colors.window_text, [0, 255, 0]);
        assert_eq!(colors.highlight, [0, 0, 255]);
        assert_eq!(colors.highlight_text, [255, 255, 0]);
        assert_eq!(colors.gray_text, [128, 128, 128]);
        assert_eq!(colors.border, [0, 255, 255]);
    }

    #[test]
    fn high_contrast_default_palette_is_max_contrast() {
        // macOS/Linux expose no caption palette, so the fallback
        // must at least be maximum contrast with hover inverting
        // the pair, in both variants.
        let light = CaptionColors::high_contrast_default(false);
        assert_eq!(light.bg, [255, 255, 255]);
        assert_eq!(light.text, [0, 0, 0]);
        assert_eq!(light.edge, light.text);
        assert_eq!(light.hover_bg, light.text);
        assert_eq!(light.hover_text, light.bg);
        let dark = CaptionColors::high_contrast_default(true);
        assert_eq!(dark.bg, [0, 0, 0]);
        assert_eq!(dark.text, [255, 255, 255]);
        assert_eq!(dark.hover_bg, dark.text);
        assert_eq!(dark.hover_text, dark.bg);
    }

    #[test]
    fn gtk_theme_name_high_contrast_variants() {
        assert_eq!(gtk_theme_name_high_contrast("HighContrast"), Some(false));
        assert_eq!(
            gtk_theme_name_high_contrast("HighContrastInverse"),
            Some(true)
        );
        assert_eq!(
            gtk_theme_name_high_contrast("Adwaita-high-contrast"),
            Some(false)
        );
        assert_eq!(
            gtk_theme_name_high_contrast("BreezeHighContrast"),
            Some(false)
        );
        assert_eq!(gtk_theme_name_high_contrast("Yaru-dark"), None);
        assert_eq!(gtk_theme_name_high_contrast("Adwaita"), None);
        assert_eq!(gtk_theme_name_high_contrast(""), None);
    }

    #[test]
    fn linux_high_contrast_parsers() {
        assert!(gsettings_bool_is_true("true\n"));
        assert!(!gsettings_bool_is_true("false\n"));
        assert!(!gsettings_bool_is_true(""));
        assert_eq!(
            gtk_settings_ini_theme_name(
                "[Settings]\ngtk-theme-name=HighContrast\ngtk-font-name=Sans 11\n"
            )
            .as_deref(),
            Some("HighContrast")
        );
        // Commented-out theme must not count.
        assert_eq!(
            gtk_settings_ini_theme_name("#gtk-theme-name=HighContrast\n"),
            None
        );
        assert_eq!(
            gtk_settings_ini_theme_name("[Settings]\ngtk-font-name=Sans 11\n"),
            None
        );
        // KDE: scheme name decides, window background the variant.
        assert_eq!(
            kdeglobals_high_contrast(
                "[General]\nColorScheme=BreezeHighContrast\n[Colors:Window]\nBackgroundNormal=0,0,0\n"
            ),
            Some(true)
        );
        assert_eq!(
            kdeglobals_high_contrast(
                "[General]\nColorScheme=BreezeHighContrast\n[Colors:Window]\nBackgroundNormal=255,255,255\n"
            ),
            Some(false)
        );
        assert_eq!(
            kdeglobals_high_contrast("[General]\nColorScheme=BreezeDark\n"),
            None
        );
    }

    #[test]
    fn high_contrast_flip_pushes_palette_to_open_dialogs() {
        // Toggling a Windows high-contrast theme mid-session must
        // push the system caption palette into open dialogs (and
        // clear it again when the theme turns off), even though
        // the dark flag itself never changes on Windows.
        let hc = ChromeTheme {
            dark: false,
            high_contrast: Some(HighContrastColors {
                caption: CaptionColors::from_sys_colors(
                    0,
                    0x00FF_FFFF,
                    0x00FF_FFFF,
                    0x00FF_FF00,
                    0,
                ),
                client: ClientColors::from_sys_colors([
                    0,
                    0x00FF_FFFF,
                    0,
                    0x00FF_FFFF,
                    0x00FF_FF00,
                    0,
                    0x0080_8080,
                    0x00FF_FFFF,
                ]),
            }),
        };
        let t0 = std::time::Instant::now();
        let mut state = ChromeDarkState {
            value: ChromeTheme::LIGHT,
            last_check: Some(t0),
        };
        let mut targets = ChromeDarkTargets::default();
        let seen = std::rc::Rc::new(std::cell::Cell::new(ChromeTheme::LIGHT));
        let sink = std::rc::Rc::clone(&seen);
        targets.register(move |theme| {
            sink.set(theme);
            true
        });
        let t1 = t0 + CHROME_DARK_REFRESH_INTERVAL + std::time::Duration::from_millis(1);
        let value = push_chrome_dark_if_changed(&mut state, &mut targets, t1, || hc);
        assert_eq!(value, hc);
        assert_eq!(seen.get(), hc, "open dialog never got HC palette");
        // Same palette again: no change, no push needed.
        let t2 = t1 + CHROME_DARK_REFRESH_INTERVAL + std::time::Duration::from_millis(1);
        push_chrome_dark_if_changed(&mut state, &mut targets, t2, || hc);
        // HC off: palette clears live.
        let t3 = t2 + CHROME_DARK_REFRESH_INTERVAL + std::time::Duration::from_millis(1);
        push_chrome_dark_if_changed(&mut state, &mut targets, t3, || ChromeTheme::LIGHT);
        assert_eq!(seen.get(), ChromeTheme::LIGHT);
    }

    #[test]
    fn appearance_setting_changed_namespaces() {
        assert!(is_appearance_setting_changed(
            "org.freedesktop.appearance",
            "color-scheme"
        ));
        assert!(is_appearance_setting_changed(
            "org.gnome.desktop.interface",
            "color-scheme"
        ));
        assert!(is_appearance_setting_changed(
            "org.gnome.desktop.interface",
            "gtk-theme"
        ));
        // High-contrast toggles wake a re-detection too.
        assert!(is_appearance_setting_changed(
            "org.freedesktop.appearance",
            "contrast"
        ));
        assert!(is_appearance_setting_changed(
            "org.gnome.desktop.a11y.interface",
            "high-contrast"
        ));
        // Unrelated settings must not wake a re-detection.
        assert!(!is_appearance_setting_changed(
            "org.gnome.desktop.interface",
            "font-name"
        ));
        assert!(!is_appearance_setting_changed(
            "org.freedesktop.portal.FileChooser",
            "color-scheme"
        ));
    }

    /// Signal-driven flip against a private bus: a fake portal
    /// emitting `SettingChanged` for the appearance namespace must
    /// reach the watcher callback; other namespaces must not.
    /// Skips where dbus-daemon is unavailable. This proves the
    /// subscription path only — a real GNOME/KDE desktop flip is
    /// still real-machine verification.
    #[cfg(target_os = "linux")]
    #[test]
    fn portal_setting_changed_reaches_watcher_on_private_bus() {
        use std::io::{BufRead, BufReader};
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct FakeSettings;
        #[zbus::interface(name = "org.freedesktop.portal.Settings")]
        impl FakeSettings {
            async fn test_emit(
                &self,
                namespace: String,
                key: String,
                value: u32,
                #[zbus(connection)] conn: &zbus::Connection,
            ) {
                let _ = conn
                    .emit_signal(
                        None::<&str>,
                        "/org/freedesktop/portal/desktop",
                        "org.freedesktop.portal.Settings",
                        "SettingChanged",
                        &(namespace, key, zbus::zvariant::Value::from(value)),
                    )
                    .await;
            }
        }

        let Ok(mut daemon) = std::process::Command::new("dbus-daemon")
            .args([
                "--session",
                "--print-address=1",
                "--print-pid=1",
                "--nofork",
            ])
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .spawn()
        else {
            return;
        };
        let mut lines = BufReader::new(daemon.stdout.take().unwrap()).lines();
        let Some(Ok(address)) = lines.next() else {
            let _ = daemon.kill();
            return;
        };

        let _server = zbus::blocking::connection::Builder::address(address.as_str())
            .unwrap()
            .name("org.freedesktop.portal.Desktop")
            .unwrap()
            .serve_at("/org/freedesktop/portal/desktop", FakeSettings)
            .unwrap()
            .build()
            .unwrap();

        let fires = std::sync::Arc::new(AtomicUsize::new(0));
        let seen = std::sync::Arc::clone(&fires);
        let watch_address = address.clone();
        std::thread::spawn(move || {
            portal_settings_watch_loop(Some(&watch_address), move || {
                seen.fetch_add(1, Ordering::SeqCst);
            });
        });
        // Let the watcher subscribe before emitting.
        std::thread::sleep(std::time::Duration::from_millis(300));

        let emitter = zbus::blocking::connection::Builder::address(address.as_str())
            .unwrap()
            .build()
            .unwrap();
        let emit = |namespace: &str, key: &str, value: u32| {
            emitter
                .call_method(
                    Some("org.freedesktop.portal.Desktop"),
                    "/org/freedesktop/portal/desktop",
                    Some("org.freedesktop.portal.Settings"),
                    "TestEmit",
                    &(namespace, key, value),
                )
                .unwrap();
        };
        // Unrelated namespace first: must not fire.
        emit("org.gnome.desktop.interface", "font-name", 0);
        std::thread::sleep(std::time::Duration::from_millis(300));
        assert_eq!(fires.load(Ordering::SeqCst), 0);
        // Appearance flip: must fire promptly.
        emit("org.freedesktop.appearance", "color-scheme", 1);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while fires.load(Ordering::SeqCst) == 0 && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert_eq!(fires.load(Ordering::SeqCst), 1);

        let _ = daemon.kill();
    }

    #[test]
    fn gtk_theme_dark_variants() {
        for dark in [
            "Adwaita:dark",
            "Adwaita-dark",
            "Yaru-dark",
            "Breeze-Dark",
            "dark",
        ] {
            assert!(gtk_theme_name_is_dark(dark), "{dark}");
        }
        for light in ["Adwaita", "Yaru", "Breeze", "Adwaita:light", "Darkroom"] {
            assert!(!gtk_theme_name_is_dark(light), "{light}");
        }
    }

    #[test]
    fn gsettings_color_scheme_dark_only_on_prefer_dark() {
        assert!(gsettings_color_scheme_is_dark("'prefer-dark'\n"));
        assert!(!gsettings_color_scheme_is_dark("'prefer-light'\n"));
        assert!(!gsettings_color_scheme_is_dark("'default'\n"));
        assert!(!gsettings_color_scheme_is_dark(""));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn gsettings_grandchild_holding_stdout_does_not_hang_theme_probe() {
        // A `gsettings` wrapper that prints its answer, backgrounds
        // a sleeper inheriting stdout, and exits 0: reading stdout
        // to EOF after the exit blocks until the sleeper ends
        // (here 8s), far past the probe's 300ms bound — freezing
        // startup / a theme-refresh tick on the UI thread. The
        // answer already printed must come back promptly.
        let dir = std::env::temp_dir().join(format!(
            "openrecorder-gsettings-grandchild-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let script = dir.join("gsettings");
        std::fs::write(
            &script,
            "#!/bin/sh\necho \"'prefer-dark'\"\nsleep 8 &\nexit 0\n",
        )
        .unwrap();
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let started = std::time::Instant::now();
        let got = gsettings_get_with(
            script.to_str().unwrap(),
            "org.gnome.desktop.interface",
            "color-scheme",
        );
        let elapsed = started.elapsed();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(got.as_deref(), Some("'prefer-dark'\n"));
        assert!(
            elapsed < std::time::Duration::from_secs(4),
            "probe took {elapsed:?}"
        );

        // A chatty helper whose output exceeds the pipe buffer
        // must not block on it until the deadline kills it and
        // the already-printed answer is lost: stdout is drained
        // from spawn, retaining only the first bytes.
        let dir = std::env::temp_dir().join(format!(
            "openrecorder-gsettings-chatty-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let script = dir.join("gsettings");
        std::fs::write(
            &script,
            "#!/bin/sh\necho \"'prefer-dark'\"\nyes padding | head -c 200000\nexit 0\n",
        )
        .unwrap();
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let got = gsettings_get_with(
            script.to_str().unwrap(),
            "org.gnome.desktop.interface",
            "color-scheme",
        );
        let _ = std::fs::remove_dir_all(&dir);
        assert!(
            got.as_deref()
                .is_some_and(|out| out.starts_with("'prefer-dark'\n")),
            "{got:?}"
        );
    }

    #[test]
    fn theme_file_read_is_capped_and_prefix_still_parses() {
        // A huge/corrupt settings.ini or kdeglobals must not be
        // loaded whole on startup or a theme-refresh tick: only a
        // bounded prefix is retained, and the keys near the top
        // (where GTK/KDE write them) still parse from it. A key
        // past the cap is missed — the accepted tradeoff for a
        // generous cap real files never approach.
        let dir =
            std::env::temp_dir().join(format!("openrecorder-theme-capped-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let ini = dir.join("settings.ini");
        let mut text = String::from("[Settings]\ngtk-theme-name=HighContrast\n");
        text.push_str(&"x".repeat(10_000));
        text.push_str("\ngtk-application-prefer-dark-theme=true\n");
        std::fs::write(&ini, &text).unwrap();
        let got = read_theme_file_capped(&ini, 64).expect("prefix retained");
        assert!(got.len() <= 64, "retained {} bytes over cap", got.len());
        assert_eq!(
            gtk_settings_ini_theme_name(&got).as_deref(),
            Some("HighContrast")
        );
        assert!(!gtk_settings_ini_prefers_dark(&got));
        // Missing file and a directory both read as absent, and
        // non-UTF-8 bytes do not discard the parseable lines.
        assert_eq!(read_theme_file_capped(&dir.join("missing"), 64), None);
        assert_eq!(read_theme_file_capped(&dir, 64), None);
        let bad = dir.join("kdeglobals");
        std::fs::write(
            &bad,
            b"\xff\xfe\n[General]\nColorScheme=BreezeDark\n".as_slice(),
        )
        .unwrap();
        let got = read_theme_file_capped(&bad, THEME_FILE_MAX_BYTES).expect("lossy prefix");
        assert!(kdeglobals_is_dark(&got));
        // A FIFO at the config path must read as absent at once,
        // not block on open waiting for a writer.
        #[cfg(unix)]
        {
            let fifo = dir.join("fifo");
            if std::process::Command::new("mkfifo")
                .arg(&fifo)
                .status()
                .is_ok_and(|s| s.success())
            {
                assert_eq!(read_theme_file_capped(&fifo, 64), None);
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ui_font_load_rejects_oversized_and_non_regular() {
        // The measuring face is read from fixed system paths at
        // first strip sizing. A huge/corrupt file there (or a
        // FIFO/device squatting on the path) must read as absent
        // — falling back to the width heuristic — not load whole
        // into memory or block opening. Real faces are well under
        // the 32 MiB cap fonts.rs already applies.
        let real =
            std::path::Path::new("/usr/share/fonts/truetype/liberation/LiberationSans-Regular.ttf");
        if !real.exists() {
            return;
        }
        let dir = std::env::temp_dir().join(format!("openrecorder-ui-font-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        // A valid face padded past the cap still parses if read
        // whole, so only a bounded read rejects it.
        let huge = dir.join("arial.ttf");
        std::fs::copy(real, &huge).unwrap();
        std::fs::OpenOptions::new()
            .write(true)
            .open(&huge)
            .unwrap()
            .set_len(32 * 1024 * 1024 + 1)
            .unwrap();
        let huge = huge.to_str().unwrap().to_owned();
        assert!(load_ui_font(&[&huge]).is_none(), "oversized face loaded");
        // A directory carrying a font name reads as absent.
        let subdir = dir.join("tahoma.ttf");
        std::fs::create_dir_all(&subdir).unwrap();
        let subdir = subdir.to_str().unwrap().to_owned();
        assert!(load_ui_font(&[&subdir]).is_none());
        // A FIFO at the font path must not block on open.
        #[cfg(unix)]
        {
            let fifo = dir.join("micross.ttf");
            if std::process::Command::new("mkfifo")
                .arg(&fifo)
                .status()
                .is_ok_and(|s| s.success())
            {
                let fifo = fifo.to_str().unwrap().to_owned();
                assert!(load_ui_font(&[&fifo]).is_none());
            }
        }
        // Positive control: an ordinary face still loads, and an
        // oversized first candidate falls through to it.
        let good = dir.join("good.ttf");
        std::fs::copy(real, &good).unwrap();
        let good = good.to_str().unwrap().to_owned();
        assert!(load_ui_font(&[&good]).is_some());
        assert!(load_ui_font(&[&huge, &good]).is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn gtk_settings_ini_prefer_dark() {
        assert!(gtk_settings_ini_prefers_dark(
            "[Settings]\ngtk-application-prefer-dark-theme=true\n"
        ));
        assert!(gtk_settings_ini_prefers_dark(
            "gtk-application-prefer-dark-theme = 1"
        ));
        assert!(!gtk_settings_ini_prefers_dark(
            "gtk-application-prefer-dark-theme=false"
        ));
        assert!(!gtk_settings_ini_prefers_dark(
            "#gtk-application-prefer-dark-theme=true"
        ));
        assert!(!gtk_settings_ini_prefers_dark(
            "[Settings]\ngtk-theme-name=Adwaita"
        ));
    }

    #[test]
    fn kdeglobals_dark_scheme_and_background() {
        assert!(kdeglobals_is_dark("[General]\nColorScheme=BreezeDark\n"));
        assert!(!kdeglobals_is_dark("[General]\nColorScheme=BreezeLight\n"));
        // Custom scheme name without "dark": dark window background wins.
        assert!(kdeglobals_is_dark(
            "[General]\nColorScheme=MyScheme\n[Colors:Window]\nBackgroundNormal=35,38,41\n"
        ));
        assert!(!kdeglobals_is_dark(
            "[Colors:Window]\nBackgroundNormal=239,240,241\n"
        ));
        // BackgroundNormal outside Colors:Window (e.g. a dark tooltip
        // in a light scheme) must not flip the caption.
        assert!(!kdeglobals_is_dark(
            "[Colors:Tooltip]\nBackgroundNormal=35,38,41\n"
        ));
    }

    #[test]
    fn record_pause_text_follows_state() {
        let mut st = RecordStripState::default();
        assert_eq!(st.pause_button_text(), "Pause recording");
        assert_eq!(st.toggle_pause(), RecordPauseAction::PauseAndTrimClicks);
        assert_eq!(st.pause_button_text(), "Resume recording");
        assert_eq!(st.toggle_pause(), RecordPauseAction::Resume);
        assert_eq!(st.pause_button_text(), "Pause recording");
    }

    /// A press on a strip button must not survive the strip
    /// losing activation or being hidden: Slint keeps the
    /// TouchArea pressed across deactivation (the button-up
    /// lands in the other app) and across hide/show (the
    /// button-up lands while the strip is gone), so a release
    /// over pause/stop/close after Alt+Tab back — or after the
    /// strip re-shows for the next recording/playback — fired
    /// it with no fresh press, pausing/stopping/closing a
    /// session the user never touched. Same latch class as the
    /// toolbar/caption buttons; the strips are standalone
    /// windows with no host funnel, so each strip cancels its
    /// own presses on deactivation and hosts cancel them on
    /// the show transition (`cancel-presses`, mirrored below).
    /// The record strip's stop keeps its
    /// deliberate `tbtnStop.MouseUp` semantics (a release over
    /// Stop whose press started elsewhere still stops) — only
    /// a press that started on Stop and was then cancelled by
    /// deactivation/hide is suppressed.
    #[test]
    fn strip_presses_do_not_survive_deactivation_or_hide() {
        crate::ui_test_harness::run_on_ui_thread(
            strip_presses_do_not_survive_deactivation_or_hide_body,
        );
    }

    fn strip_presses_do_not_survive_deactivation_or_hide_body() {
        use slint::platform::{PointerEventButton, WindowEvent};
        use slint::ComponentHandle as _;
        use std::cell::RefCell;
        use std::rc::Rc;
        fn wait(ms: u64) {
            let step = 20;
            for _ in 0..(ms / step) {
                slint::platform::update_timers_and_animations();
                std::thread::sleep(std::time::Duration::from_millis(step));
            }
            slint::platform::update_timers_and_animations();
        }
        fn press(win: &slint::Window, at: slint::LogicalPosition) {
            win.dispatch_event(WindowEvent::PointerPressed {
                position: at,
                button: PointerEventButton::Left,
            });
            wait(60);
        }
        fn release(win: &slint::Window, at: slint::LogicalPosition) {
            win.dispatch_event(WindowEvent::PointerReleased {
                position: at,
                button: PointerEventButton::Left,
            });
            wait(60);
        }
        fn set_active(win: &slint::Window, active: bool) {
            win.dispatch_event(WindowEvent::WindowActiveChanged(active));
            wait(60);
        }

        // ---- record strip: pause x 9..123, stop x 129..244 ----
        let rec = crate::RecordStrip::new().unwrap();
        let rec_actions: Rc<RefCell<Vec<&'static str>>> = Rc::new(RefCell::new(Vec::new()));
        {
            let actions = Rc::clone(&rec_actions);
            rec.on_toggle_pause(move || actions.borrow_mut().push("pause"));
        }
        {
            let actions = Rc::clone(&rec_actions);
            rec.on_stop(move || actions.borrow_mut().push("stop"));
        }
        let rec_pause = slint::LogicalPosition::new(66.0, 15.0);
        let rec_stop = slint::LogicalPosition::new(186.0, 15.0);
        rec.show().unwrap();
        wait(100);
        // Stale release after deactivation fires neither button.
        press(rec.window(), rec_pause);
        set_active(rec.window(), false);
        set_active(rec.window(), true);
        release(rec.window(), rec_pause);
        assert!(
            rec_actions.borrow().is_empty(),
            "stale release after deactivation must not pause recording: {:?}",
            rec_actions.borrow()
        );
        press(rec.window(), rec_stop);
        set_active(rec.window(), false);
        set_active(rec.window(), true);
        release(rec.window(), rec_stop);
        assert!(
            rec_actions.borrow().is_empty(),
            "stale release after deactivation must not stop recording: {:?}",
            rec_actions.borrow()
        );
        // Stale release after hide/show (next recording) neither.
        press(rec.window(), rec_pause);
        rec.hide().unwrap();
        wait(60);
        // Host show transition (main.rs): hiding a no-activate
        // strip may produce no deactivation event, so the host
        // cancels presses as it re-shows the strip.
        rec.invoke_cancel_presses();
        rec.show().unwrap();
        wait(60);
        release(rec.window(), rec_pause);
        assert!(
            rec_actions.borrow().is_empty(),
            "stale release after hide/show must not pause recording: {:?}",
            rec_actions.borrow()
        );
        press(rec.window(), rec_stop);
        rec.hide().unwrap();
        wait(60);
        rec.invoke_cancel_presses();
        rec.show().unwrap();
        wait(60);
        release(rec.window(), rec_stop);
        assert!(
            rec_actions.borrow().is_empty(),
            "stale release after hide/show must not stop recording: {:?}",
            rec_actions.borrow()
        );
        // Fresh presses still work, and stop's MouseUp semantics
        // survive: a release over Stop with no press on it (the
        // press started elsewhere) still stops.
        press(rec.window(), rec_pause);
        release(rec.window(), rec_pause);
        assert_eq!(rec_actions.borrow().as_slice(), ["pause"]);
        release(rec.window(), rec_stop);
        assert_eq!(rec_actions.borrow().as_slice(), ["pause", "stop"]);
        press(rec.window(), rec_stop);
        release(rec.window(), rec_stop);
        assert_eq!(rec_actions.borrow().as_slice(), ["pause", "stop", "stop"]);
        rec.hide().unwrap();

        // ---- playback strip: pause x 2..30, stop x 46..74,
        // close x 90..118 ----
        let play = crate::PlaybackStrip::new().unwrap();
        let play_actions: Rc<RefCell<Vec<&'static str>>> = Rc::new(RefCell::new(Vec::new()));
        {
            let actions = Rc::clone(&play_actions);
            play.on_pause_resume(move || actions.borrow_mut().push("pause"));
        }
        {
            let actions = Rc::clone(&play_actions);
            play.on_stop(move || actions.borrow_mut().push("stop"));
        }
        {
            let actions = Rc::clone(&play_actions);
            play.on_close_strip(move || actions.borrow_mut().push("close"));
        }
        let buttons = [
            ("pause", slint::LogicalPosition::new(16.0, 15.0)),
            ("stop", slint::LogicalPosition::new(60.0, 15.0)),
            ("close", slint::LogicalPosition::new(104.0, 15.0)),
        ];
        play.show().unwrap();
        wait(100);
        for (name, at) in buttons {
            press(play.window(), at);
            set_active(play.window(), false);
            set_active(play.window(), true);
            release(play.window(), at);
            assert!(
                play_actions.borrow().is_empty(),
                "stale release after deactivation must not fire playback {name}: {:?}",
                play_actions.borrow()
            );
        }
        for (name, at) in buttons {
            press(play.window(), at);
            play.hide().unwrap();
            wait(60);
            // Host show transition, as in main.rs / the launcher.
            play.invoke_cancel_presses();
            play.show().unwrap();
            wait(60);
            release(play.window(), at);
            assert!(
                play_actions.borrow().is_empty(),
                "stale release after hide/show must not fire playback {name}: {:?}",
                play_actions.borrow()
            );
        }
        // Fresh presses after returning still work.
        for (_, at) in buttons {
            press(play.window(), at);
            release(play.window(), at);
        }
        assert_eq!(play_actions.borrow().as_slice(), ["pause", "stop", "close"]);
        play.hide().unwrap();
    }
}
