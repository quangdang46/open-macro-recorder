//! System-tray icon for the Hotkey Macro Launcher — the `NotifyIcon` +
//! `ContextMenuStrip` port (the reference design the specification
//! `InitializeComponent`, lines ~299-322).
//!
//! behaviour compatibility:
//! - `_notifyIcon1.Text = "Hotkey Macro Launcher"` -> [`TRAY_TOOLTIP`].
//! - `_notifyIcon1.Icon = Icons.LoadAppIcon()` (the launcher `app.ico`)
//!   -> decoded to RGBA via the `image` crate (`ico` feature) and handed
//!   to `tray_icon::Icon::from_rgba`.
//! - `_contextMenuStrip1.Items`: `"Show Hotkey Macro Launcher tool"` /
//!   separator / `"Exit"` — verbatim, no shortcuts in C#.
//! - `notifyIcon1_DoubleClick` and the Show item both restore the window
//!   (`Show()` + `WindowState = Normal`); `Exit` -> `Application.Exit`,
//!   surfaced as [`TrayEvent::Exit`] for the host to map onto
//!   `LauncherRuntime::request_exit`. On macOS `tray-icon` never emits
//!   `TrayIconEvent::DoubleClick` (Windows-only per its docs), so
//!   [`LauncherTray::poll_events`] pairs left-button `Click`
//!   `Down`/`Up` events into the same [`TrayEvent::ShowWindow`].
//! - `MainForm_Resize`: minimise hides the form and sets
//!   `_notifyIcon1.Visible = true`; any restore hides the icon. The host
//!   maps that onto [`LauncherTray::set_visible`].
//!
//! Threading: `tray_icon::TrayIcon` is `!Send`, so the icon is created
//! and owned on the UI thread next to the Slint event loop. Menu and
//! tray-icon events are drained with [`LauncherTray::poll_events`] from
//! a `slint::Timer` tick — the same pattern `main.rs` uses for the
//! instance-server request queue. `LauncherRuntime::request_show` /
//! `request_exit` remain the contract; tray events and second-instance
//! `ShowMe` requests converge on the same host commands.
//!
//! Explorer restart (Windows): when `explorer.exe` restarts, every
//! notification-area icon is dropped and the shell broadcasts the
//! registered `TaskbarCreated` message; an app that does not
//! re-add its icon on that message loses the tray slot — and, for
//! this launcher hidden to the tray, its restore path — until
//! restart. `tray-icon` 0.26 handles this itself: its hidden
//! window registers for `TaskbarCreated` (allowed through UIPI so
//! an elevated launcher still hears it), and on receipt re-adds
//! the icon with the stored tooltip/icon and the current
//! visibility state, so an icon hidden while the window is shown
//! stays hidden and a shown icon returns. No host code is needed,
//! but the workspace `tray-icon` pin must not drop below the
//! verified 0.26 line without re-checking this (guarded by
//! `tray_icon_pin_keeps_explorer_restart_readd` below). Real
//! Explorer-restart behaviour still needs a real Windows machine
//! to verify (DOC-20).
//!
//! Platform coverage: Windows/macOS use `tray-icon`; Linux uses a
//! StatusNotifierItem backend via `ksni` (the same crate build
//! i-slint-core already pulls into the lockfile). [`LauncherTray`]
//! is therefore `cfg(any(windows, target_os = "macos",
//! target_os = "linux"))` with the same `new`/`set_visible`/
//! `is_available`/`poll_events` surface on every platform; the menu model above is
//! platform-free so it stays unit-testable everywhere. On Linux the
//! icon only exists while a StatusNotifier host is running —
//! `LauncherTray::new` fails without one and the launcher keeps its
//! minimise-instead-of-hide fallback. On other platforms the
//! launcher still runs windowed.

/// The launcher `app.ico`, embedded in the binary. The tray icon
/// must not be read from the build machine's source tree at runtime:
/// on any other machine that path does not exist, the tray slot
/// renders blank, and the launcher — which starts minimized to the
/// tray by default — looks like it never started. Same embedding
/// the Dock icon already uses (`include_bytes!` in the launcher
/// bin).
pub const TRAY_ICON_ICO: &[u8] = include_bytes!("../../../assets/launcher/app.ico");

/// `_notifyIcon1.Text` — verbatim.
pub const TRAY_TOOLTIP: &str = "Hotkey Macro Launcher";

/// One `_contextMenuStrip1.Items` entry, in designer order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayMenuItem {
    /// `showHotkeyMacroLauncherToolToolStripMenuItem` —
    /// `"Show Hotkey Macro Launcher tool"`.
    Show,
    /// `toolStripMenuItem1` — the 6px `ToolStripSeparator`.
    Separator,
    /// `exitToolStripMenuItem` — `"Exit"`.
    Exit,
}

/// `_contextMenuStrip1.Items.AddRange(...)` order.
pub fn tray_menu_items() -> [TrayMenuItem; 3] {
    [
        TrayMenuItem::Show,
        TrayMenuItem::Separator,
        TrayMenuItem::Exit,
    ]
}

/// `ToolStripMenuItem.Text` for the non-separator items, verbatim.
/// Returns `None` for [`TrayMenuItem::Separator`].
pub fn tray_menu_label(item: TrayMenuItem) -> Option<&'static str> {
    match item {
        TrayMenuItem::Show => Some("Show Hotkey Macro Launcher tool"),
        TrayMenuItem::Separator => None,
        TrayMenuItem::Exit => Some("Exit"),
    }
}

/// What the tray layer asks the host to do. The host maps
/// [`TrayEvent::ShowWindow`] onto `LauncherRuntime::request_show` and
/// [`TrayEvent::Exit`] onto `LauncherRuntime::request_exit` (then
/// `runtime.save()` + `slint::quit_event_loop()` — the specified
/// `Application.Exit` -> `MainForm_FormClosing` ->
/// `SaveHotkeysToRegistry` path).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayEvent {
    /// Tray-icon double-click or the "Show" menu item
    /// (`notifyIcon1_DoubleClick` / `showHotkeyMacroLauncherTool..._Click`).
    ShowWindow,
    /// The "Exit" menu item (`exitToolStripMenuItem_Click`).
    Exit,
}

/// Tray artwork target edge in pixels. The shell draws the icon at
/// ~16-24px logical (Windows notification area, macOS menu bar,
/// Linux StatusNotifier hosts), i.e. up to ~48px physical on HiDPI —
/// a 48px frame downscales cleanly at every scale, while the largest
/// frame in the embedded `.ico` (128px) goes through the shell's
/// low-quality icon scaler and, on Linux, ships a 16x larger
/// StatusNotifier pixmap than any host displays.
const TRAY_ICON_TARGET_PX: u32 = 48;

/// Rebuild `bytes` as a single-entry `.ico` holding only the frame
/// closest to `target` px (smallest frame at or above the target,
/// else the largest; higher bit depth breaks ties), so the `image`
/// decoder — whose `IcoDecoder` always picks the largest frame and
/// exposes no frame-selection API — decodes that frame instead.
/// Returns `None` for non-ICO input or a malformed/truncated
/// directory; callers fall back to decoding the original bytes.
fn ico_frame_for_target(bytes: &[u8], target: u32) -> Option<Vec<u8>> {
    fn u16le(b: &[u8]) -> Option<u16> {
        Some(u16::from_le_bytes(b.get(..2)?.try_into().ok()?))
    }
    fn u32le(b: &[u8]) -> Option<u32> {
        Some(u32::from_le_bytes(b.get(..4)?.try_into().ok()?))
    }
    // ICONDIR: reserved(0), type(1 = icon), count.
    if u16le(bytes)? != 0 || u16le(bytes.get(2..)?)? != 1 {
        return None;
    }
    let count = usize::from(u16le(bytes.get(4..)?)?);
    if count == 0 {
        return None;
    }
    // (rank, entry index): frames at/above target rank by ascending
    // size, smaller frames after them by descending size; bit depth
    // descending breaks size ties.
    let mut best: Option<((u8, i64, i64), usize, usize, usize)> = None;
    for i in 0..count {
        let entry = bytes.get(6 + i * 16..6 + (i + 1) * 16)?;
        // Width/height bytes of 0 mean 256.
        let width = match entry[0] {
            0 => 256,
            w => u32::from(w),
        };
        let bpp = i64::from(u16le(entry.get(6..)?)?);
        let size = usize::try_from(u32le(entry.get(8..)?)?).ok()?;
        let offset = usize::try_from(u32le(entry.get(12..)?)?).ok()?;
        if size == 0 || offset.checked_add(size)? > bytes.len() {
            return None;
        }
        let rank = if width >= target {
            (0, i64::from(width), -bpp)
        } else {
            (1, -i64::from(width), -bpp)
        };
        if best.is_none_or(|(r, ..)| rank < r) {
            best = Some((rank, i, offset, size));
        }
    }
    let (_, index, offset, size) = best?;
    let mut out = Vec::with_capacity(6 + 16 + size);
    out.extend_from_slice(&bytes[..4]); // reserved + type
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&bytes[6 + index * 16..6 + (index + 1) * 16]);
    // The copied entry still points at its old offset; the frame now
    // follows the single-entry directory directly.
    out[6 + 12..6 + 16].copy_from_slice(&22u32.to_le_bytes());
    out.extend_from_slice(bytes.get(offset..offset + size)?);
    Some(out)
}

/// Decode `.ico`/image bytes to the RGBA buffer `tray_icon::Icon`
/// wants, selecting the tray-sized ICO frame (see
/// [`TRAY_ICON_TARGET_PX`]) instead of the largest one the `image`
/// decoder would pick on its own. Non-ICO or malformed input decodes
/// as-is, preserving the previous behaviour.
pub fn icon_rgba_from_bytes(bytes: &[u8]) -> Result<(Vec<u8>, u32, u32), String> {
    let framed = ico_frame_for_target(bytes, TRAY_ICON_TARGET_PX);
    let image = match &framed {
        Some(single) => image::load_from_memory(single)
            .or_else(|_| image::load_from_memory(bytes))
            .map_err(|e| format!("decode icon: {e}"))?,
        None => image::load_from_memory(bytes).map_err(|e| format!("decode icon: {e}"))?,
    };
    let rgba = image.to_rgba8();
    let (w, h) = rgba.dimensions();
    Ok((rgba.into_raw(), w, h))
}

/// The embedded [`TRAY_ICON_ICO`] decoded for the tray — no
/// filesystem access, so the icon exists wherever the binary runs.
pub fn embedded_icon_rgba() -> Result<(Vec<u8>, u32, u32), String> {
    icon_rgba_from_bytes(TRAY_ICON_ICO)
}

/// RGBA8 -> ARGB32 (network byte order), the pixmap layout the
/// StatusNotifierItem specification carries. Trailing partial pixels
/// are dropped rather than padded with invented alpha.
pub fn argb32_from_rgba(rgba: &[u8]) -> Vec<u8> {
    let mut data = Vec::with_capacity(rgba.len() / 4 * 4);
    for px in rgba.chunks_exact(4) {
        data.extend_from_slice(&[px[3], px[0], px[1], px[2]]);
    }
    data
}

#[cfg(any(windows, target_os = "macos"))]
mod imp {
    use super::{icon_rgba_from_bytes, TrayEvent, TrayMenuItem, TRAY_ICON_ICO, TRAY_TOOLTIP};
    use std::cell::Cell;
    #[cfg(target_os = "macos")]
    use std::time::{Duration, Instant};
    use tray_icon::menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem};
    use tray_icon::{Icon, TrayIcon, TrayIconBuilder, TrayIconEvent};
    #[cfg(target_os = "macos")]
    use tray_icon::{MouseButton, MouseButtonState};

    /// macOS-only double-click window. `tray-icon` exposes no
    /// `DoubleClick` event on macOS (the backend maps
    /// `NSEvent` mouse down/up pairs straight to
    /// `TrayIconEvent::Click`), so `poll_events` pairs two
    /// left-button `Click { button_state: Down }` events that
    /// arrive within this interval. 500ms matches the default
    /// `NSEvent.doubleClickInterval`.
    #[cfg(target_os = "macos")]
    const MACOS_DOUBLE_CLICK_INTERVAL: Duration = Duration::from_millis(500);

    /// macOS-only pairing check: `now` is a left-button down edge and
    /// `last` is the previous left-button down edge's instant. Returns
    /// `true` when the two clicks fall inside
    /// [`MACOS_DOUBLE_CLICK_INTERVAL`].
    #[cfg(target_os = "macos")]
    fn is_double_click(last: Option<Instant>, now: Instant) -> bool {
        last.is_some_and(|t| {
            // `saturating_duration_since` alone would treat a
            // backwards "now" as zero elapsed; require `now >= t`
            // so a skewed clock can't fake a double-click.
            now >= t && now.duration_since(t) <= MACOS_DOUBLE_CLICK_INTERVAL
        })
    }

    /// Live `NotifyIcon` equivalent. `!Send` — create, poll and drop it
    /// on the UI thread only.
    pub struct LauncherTray {
        icon: TrayIcon,
        show_item: MenuItem,
        exit_item: MenuItem,
        /// macOS-only: instant of the last left-button `Click` down
        /// edge, for pairing into `TrayEvent::ShowWindow` (see
        /// `is_double_click`). `Cell` because `poll_events` takes
        /// `&self`.
        #[cfg(target_os = "macos")]
        last_left_click: Cell<Option<Instant>>,
        /// Latched when showing the icon failed (macOS status-item
        /// creation is the fallible path): `is_available` reports
        /// false so the host plain-minimises instead of hiding
        /// behind an icon that never appeared, and the tick's
        /// minimise poll does not retry (and re-log) every 50ms.
        /// Cleared by the next `set_visible(false)` — the restore
        /// path — so a later minimise tries showing again.
        show_failed: Cell<bool>,
    }

    impl LauncherTray {
        /// Build with the embedded `app.ico` ([`TRAY_ICON_ICO`]). An
        /// undecodable icon logs to stderr and builds without one
        /// rather than failing startup (the specified
        /// `Icons.LoadAppIcon` would throw, but a tray icon is
        /// non-essential chrome).
        pub fn new() -> Result<Self, String> {
            Self::with_icon_bytes(Some(TRAY_ICON_ICO))
        }

        /// `with_icon_bytes(None)` skips the icon entirely.
        pub fn with_icon_bytes(bytes: Option<&[u8]>) -> Result<Self, String> {
            let icon = match bytes {
                Some(b) => match icon_rgba_from_bytes(b).and_then(|(rgba, w, h)| {
                    Icon::from_rgba(rgba, w, h).map_err(|e| format!("icon rgba: {e}"))
                }) {
                    Ok(icon) => Some(icon),
                    Err(e) => {
                        openrecorder_engine::err_line!(
                            "openrecorder-launcher: tray icon unavailable: {e}"
                        );
                        None
                    }
                },
                None => None,
            };

            // `_contextMenuStrip1.Items` — verbatim order and labels.
            // `MenuItem::with_id` gives each item a stable id so
            // `MenuEvent`s can be matched without stringly text compares.
            let show_item = MenuItem::with_id(
                "launcher.show",
                super::tray_menu_label(TrayMenuItem::Show).unwrap_or_default(),
                true,
                None,
            );
            let exit_item = MenuItem::with_id(
                "launcher.exit",
                super::tray_menu_label(TrayMenuItem::Exit).unwrap_or_default(),
                true,
                None,
            );
            let menu = Menu::new();
            menu.append(&show_item).map_err(|e| e.to_string())?;
            menu.append(&PredefinedMenuItem::separator())
                .map_err(|e| e.to_string())?;
            menu.append(&exit_item).map_err(|e| e.to_string())?;

            // the desktop UI NotifyIcon shows its ContextMenuStrip on right-click
            // only; tray-icon's default also opens it on left-click.
            let mut builder = TrayIconBuilder::new()
                .with_tooltip(TRAY_TOOLTIP)
                .with_menu_on_left_click(false)
                .with_menu(Box::new(menu));
            if let Some(icon) = icon {
                builder = builder.with_icon(icon);
            }
            let icon = builder.build().map_err(|e| e.to_string())?;
            Ok(Self {
                icon,
                show_item,
                exit_item,
                #[cfg(target_os = "macos")]
                last_left_click: Cell::new(None),
                show_failed: Cell::new(false),
            })
        }

        /// `MainForm_Resize`: `_notifyIcon1.Visible = minimized`. The C#
        /// keeps the icon hidden while the window is shown. Returns
        /// whether the requested state was applied: the host shows
        /// the icon BEFORE hiding the window and only hides on
        /// `true`, so a failed show (macOS status-item creation)
        /// degrades to a plain minimise instead of stranding the
        /// window behind an icon that never appeared.
        pub fn set_visible(&self, visible: bool) -> bool {
            if visible && self.show_failed.get() {
                return false;
            }
            match self.icon.set_visible(visible) {
                Ok(()) => {
                    self.show_failed.set(false);
                    true
                }
                Err(e) => {
                    if visible && !self.show_failed.replace(true) {
                        openrecorder_engine::err_line!(
                            "openrecorder-launcher: tray icon cannot be shown: {e}"
                        );
                    }
                    if !visible {
                        self.show_failed.set(false);
                    }
                    false
                }
            }
        }

        /// Whether a tray icon can actually be displayed right now —
        /// the host's strand guard keys minimise-to-tray on this, not
        /// mere construction. The Windows/macOS shell tray exists
        /// once built, unless showing the icon has already failed
        /// (see `show_failed`); the Linux backend reports watcher
        /// presence instead (see its `is_available`).
        pub fn is_available(&self) -> bool {
            !self.show_failed.get()
        }

        /// Drain pending tray-icon + menu events. Call on the UI thread
        /// (e.g. from a `slint::Timer` tick); each returned event maps to
        /// one `LauncherRuntime::request_show`/`request_exit`.
        pub fn poll_events(&self) -> Vec<TrayEvent> {
            let mut events = Vec::new();
            // `notifyIcon1_DoubleClick` — the desktop UI `NotifyIcon.WndProc`
            // routes WM_L/R/MBUTTONDBLCLK to `WmMouseDown(_, 2)` ->
            // `OnDoubleClick` for ANY button, so right/middle
            // double-clicks restore the window too.
            while let Ok(event) = TrayIconEvent::receiver().try_recv() {
                if matches!(event, TrayIconEvent::DoubleClick { .. }) {
                    events.push(TrayEvent::ShowWindow);
                }
                // macOS: `tray-icon` never emits `DoubleClick` (the
                // backend reports every `NSEvent` mouse down/up as a
                // `Click`). Pair two left-button `Down` edges within
                // `MACOS_DOUBLE_CLICK_INTERVAL` into the same
                // `ShowWindow` the Windows `DoubleClick` path yields.
                // `Up` edges and right/middle clicks don't count; a
                // right/middle `Down` breaks the pairing so a stray
                // right-click can't glue two left clicks together.
                #[cfg(target_os = "macos")]
                if let TrayIconEvent::Click {
                    button,
                    button_state,
                    ..
                } = event
                {
                    match (button, button_state) {
                        (MouseButton::Left, MouseButtonState::Down) => {
                            let now = Instant::now();
                            if is_double_click(self.last_left_click.get(), now) {
                                // Consume the pair so a third click
                                // can't chain off the second.
                                self.last_left_click.set(None);
                                events.push(TrayEvent::ShowWindow);
                            } else {
                                self.last_left_click.set(Some(now));
                            }
                        }
                        (_, MouseButtonState::Down) => {
                            self.last_left_click.set(None);
                        }
                        _ => {}
                    }
                }
            }
            while let Ok(event) = MenuEvent::receiver().try_recv() {
                if event.id == *self.show_item.id() {
                    events.push(TrayEvent::ShowWindow);
                } else if event.id == *self.exit_item.id() {
                    events.push(TrayEvent::Exit);
                }
            }
            events
        }
    }

    #[cfg(all(test, target_os = "macos"))]
    mod tests {
        use super::{is_double_click, MACOS_DOUBLE_CLICK_INTERVAL};
        use std::time::{Duration, Instant};

        #[test]
        fn single_click_is_not_double() {
            let now = Instant::now();
            assert!(!is_double_click(None, now));
        }

        #[test]
        fn paired_clicks_within_interval_are_double() {
            let first = Instant::now();
            let second = first + Duration::from_millis(100);
            assert!(is_double_click(Some(first), second));
        }

        #[test]
        fn clicks_at_interval_boundary_count() {
            let first = Instant::now();
            let second = first + MACOS_DOUBLE_CLICK_INTERVAL;
            assert!(is_double_click(Some(first), second));
        }

        #[test]
        fn clicks_beyond_interval_are_not_double() {
            let first = Instant::now();
            let second = first + MACOS_DOUBLE_CLICK_INTERVAL + Duration::from_millis(1);
            assert!(!is_double_click(Some(first), second));
        }

        #[test]
        fn clock_going_backwards_is_not_double() {
            let first = Instant::now();
            let second = first - Duration::from_secs(1);
            assert!(!is_double_click(Some(first), second));
        }
    }
}

#[cfg(any(windows, target_os = "macos"))]
pub use imp::LauncherTray;

#[cfg(target_os = "linux")]
mod linux_imp {
    use super::{
        argb32_from_rgba, icon_rgba_from_bytes, tray_menu_items, tray_menu_label, TrayEvent,
        TrayMenuItem, TRAY_ICON_ICO, TRAY_TOOLTIP,
    };
    use ksni::blocking::{Handle, TrayMethods};
    use ksni::menu::StandardItem;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{mpsc, Arc};

    /// The StatusNotifierItem itself. Runs on ksni's service thread;
    /// every user action is forwarded to the UI thread over `events`
    /// and drained by [`LauncherTray::poll_events`], mirroring the
    /// Windows/macOS event-queue shape.
    struct SniTray {
        events: mpsc::Sender<TrayEvent>,
        icon: Option<ksni::Icon>,
        /// Shared with [`LauncherTray::set_visible`]: `true` while the
        /// launcher window is hidden to the tray (icon shown).
        visible: Arc<AtomicBool>,
        /// Shared with [`LauncherTray::is_available`]: `true` while a
        /// StatusNotifierWatcher/host is present to display the icon.
        /// `spawn` only succeeds with a watcher up, so this starts
        /// `true`; `watcher_offline`/`watcher_online` track it after.
        online: Arc<AtomicBool>,
    }

    impl SniTray {
        fn send(&self, event: TrayEvent) {
            let _ = self.events.send(event);
        }
    }

    impl ksni::Tray for SniTray {
        fn id(&self) -> String {
            "openrecorder-launcher".into()
        }

        fn title(&self) -> String {
            TRAY_TOOLTIP.into()
        }

        /// `NotifyIcon.Visible`: Active while the window is hidden
        /// to the tray, Passive (hosts hide the item) while shown.
        fn status(&self) -> ksni::Status {
            if self.visible.load(Ordering::Relaxed) {
                ksni::Status::Active
            } else {
                ksni::Status::Passive
            }
        }

        fn icon_pixmap(&self) -> Vec<ksni::Icon> {
            self.icon.clone().into_iter().collect()
        }

        fn tool_tip(&self) -> ksni::ToolTip {
            ksni::ToolTip {
                title: TRAY_TOOLTIP.into(),
                ..Default::default()
            }
        }

        /// Left click. StatusNotifierItem has no double-click event;
        /// a single activate restores the window, which is the same
        /// end state as the double-click restore on Windows.
        fn activate(&mut self, _x: i32, _y: i32) {
            self.send(TrayEvent::ShowWindow);
        }

        /// Middle click — the Windows double-click restore fires for
        /// any button, so secondary activation restores too.
        fn secondary_activate(&mut self, _x: i32, _y: i32) {
            self.send(TrayEvent::ShowWindow);
        }

        fn menu(&self) -> Vec<ksni::MenuItem<Self>> {
            tray_menu_items()
                .into_iter()
                .map(|item| match item {
                    TrayMenuItem::Separator => ksni::MenuItem::Separator,
                    TrayMenuItem::Show | TrayMenuItem::Exit => {
                        let event = match item {
                            TrayMenuItem::Show => TrayEvent::ShowWindow,
                            _ => TrayEvent::Exit,
                        };
                        StandardItem {
                            label: tray_menu_label(item).unwrap_or_default().into(),
                            activate: Box::new(move |tray: &mut Self| tray.send(event)),
                            ..Default::default()
                        }
                        .into()
                    }
                })
                .collect()
        }

        /// The host went away (shell restart, tray plugin disabled).
        /// If the window is currently hidden to this icon, ask the
        /// host to show it again so it is not stranded with no
        /// restore path; keep the service alive so the icon returns
        /// when a watcher does. Until then `online` stays `false` so
        /// the host's minimise-to-tray strand guard falls back to a
        /// normal minimise instead of hiding the window into an icon
        /// no host displays.
        fn watcher_offline(&self, _reason: ksni::OfflineReason) -> bool {
            self.online.store(false, Ordering::Relaxed);
            if self.visible.load(Ordering::Relaxed) {
                self.send(TrayEvent::ShowWindow);
            }
            true
        }

        /// A watcher/host is back — the icon can be displayed again,
        /// so minimise-to-tray may hide to it once more.
        fn watcher_online(&self) {
            self.online.store(true, Ordering::Relaxed);
        }
    }

    /// Whether a request to show the icon must be refused because
    /// no watcher/host can display it right now. Hiding is never
    /// refused: the Passive state must apply even while offline so
    /// a returning watcher does not resurrect the icon over a shown
    /// window.
    fn icon_show_refused(visible: bool, available: bool) -> bool {
        visible && !available
    }

    /// Whether a show that just transitioned the icon Passive ->
    /// Active must roll the flag back because availability was lost
    /// during the show. The host hides the window only when
    /// `set_visible(true)` reports success, so a failed transition
    /// leaves the window shown (plain-minimised) and nobody calls
    /// `set_visible(false)` for it: leaving Active latched would
    /// pop the icon up over the shown window when a watcher
    /// returns, and a later watcher death would queue a spurious
    /// restore. An already-Active icon is NOT rolled back: the
    /// window is genuinely hidden to the tray then, and
    /// `watcher_offline` must still see the latched flag to queue
    /// the restore (the host's show path clears it).
    fn show_must_roll_back(previous: bool, requested: bool, available_after: bool) -> bool {
        requested && !previous && !available_after
    }

    /// Live StatusNotifierItem equivalent of the tray icon. The
    /// service runs on its own thread; this handle is UI-thread only
    /// by convention, like the Windows/macOS backend.
    pub struct LauncherTray {
        handle: Handle<SniTray>,
        events: mpsc::Receiver<TrayEvent>,
        visible: Arc<AtomicBool>,
        online: Arc<AtomicBool>,
    }

    impl LauncherTray {
        /// Register with the StatusNotifierWatcher. Fails (so the
        /// launcher keeps its minimise fallback) when no watcher or
        /// host exists, e.g. stock GNOME without an AppIndicator
        /// extension.
        pub fn new() -> Result<Self, String> {
            Self::with_icon_bytes(Some(TRAY_ICON_ICO))
        }

        pub fn with_icon_bytes(bytes: Option<&[u8]>) -> Result<Self, String> {
            let icon = match bytes {
                Some(b) => match icon_rgba_from_bytes(b) {
                    Ok((rgba, w, h)) => Some(ksni::Icon {
                        width: w as i32,
                        height: h as i32,
                        data: argb32_from_rgba(&rgba),
                    }),
                    Err(e) => {
                        openrecorder_engine::err_line!(
                            "openrecorder-launcher: tray icon unavailable: {e}"
                        );
                        None
                    }
                },
                None => None,
            };
            let (tx, rx) = mpsc::channel();
            let visible = Arc::new(AtomicBool::new(false));
            let online = Arc::new(AtomicBool::new(true));
            let tray = SniTray {
                events: tx,
                icon,
                visible: Arc::clone(&visible),
                online: Arc::clone(&online),
            };
            let handle = tray.spawn().map_err(|e| e.to_string())?;
            Ok(Self {
                handle,
                events: rx,
                visible,
                online,
            })
        }

        /// Whether a watcher/host is present to display the icon
        /// right now. Construction succeeding is not enough: the
        /// watcher can die mid-session (shell restart, tray plugin
        /// disabled) while the window is shown, and hiding to the
        /// tray then would strand it — the host keys its
        /// minimise-to-tray strand guard on this. A shut-down tray
        /// service (its update channel closed) is likewise
        /// unavailable even if no `watcher_offline` ever fired.
        pub fn is_available(&self) -> bool {
            self.online.load(Ordering::Relaxed) && !self.handle.is_closed()
        }

        /// Icon shown iff the launcher window is hidden to the tray.
        /// Returns whether the requested state is actually in
        /// effect: the host shows the icon BEFORE hiding the window
        /// and only hides on `true`. Showing is refused outright
        /// while no watcher/host can display the icon — latching
        /// the Active flag then would pop the icon up when a watcher
        /// returns, while the window is shown. The flag is set
        /// before the ksni update so a watcher dying mid-show sees
        /// "icon shown" in `watcher_offline` and queues a restore;
        /// the availability re-check after the update then reports
        /// `false` so the host does not hide in the first place —
        /// and a show this call transitioned rolls the flag back
        /// (see `show_must_roll_back`), because the host's
        /// plain-minimise fallback never calls `set_visible(false)`
        /// to clear it.
        pub fn set_visible(&self, visible: bool) -> bool {
            if icon_show_refused(visible, self.is_available()) {
                return false;
            }
            let previous = self.visible.swap(visible, Ordering::Relaxed);
            if previous != visible && self.handle.update(|_| {}).is_none() {
                // Tray service is gone: report unavailable from now
                // on so the strand guard plain-minimises, and do not
                // leave the shown flag latched for a dead service.
                self.online.store(false, Ordering::Relaxed);
                if visible {
                    self.visible.store(false, Ordering::Relaxed);
                }
                return false;
            }
            if show_must_roll_back(previous, visible, self.is_available()) {
                self.visible.store(false, Ordering::Relaxed);
                // Push the Passive status out too, in case the
                // watcher is already back by the time this lands.
                let _ = self.handle.update(|_| {});
                return false;
            }
            !visible || self.is_available()
        }

        /// Drain pending activate/menu events for the UI tick.
        pub fn poll_events(&self) -> Vec<TrayEvent> {
            self.events.try_iter().collect()
        }
    }

    impl Drop for LauncherTray {
        fn drop(&mut self) {
            self.handle.shutdown().wait();
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use ksni::Tray as _;

        fn tray() -> (SniTray, mpsc::Receiver<TrayEvent>) {
            let (tx, rx) = mpsc::channel();
            (
                SniTray {
                    events: tx,
                    icon: None,
                    visible: Arc::new(AtomicBool::new(false)),
                    online: Arc::new(AtomicBool::new(true)),
                },
                rx,
            )
        }

        #[test]
        fn activate_and_secondary_activate_restore() {
            let (mut t, rx) = tray();
            t.activate(0, 0);
            t.secondary_activate(0, 0);
            assert_eq!(
                rx.try_iter().collect::<Vec<_>>(),
                [TrayEvent::ShowWindow, TrayEvent::ShowWindow]
            );
        }

        #[test]
        fn menu_matches_shared_model_and_fires_events() {
            let (mut t, rx) = tray();
            let menu = t.menu();
            assert_eq!(menu.len(), 3);
            let labels: Vec<Option<String>> = menu
                .iter()
                .map(|item| match item {
                    ksni::MenuItem::Standard(s) => Some(s.label.clone()),
                    ksni::MenuItem::Separator => None,
                    _ => panic!("unexpected menu item kind"),
                })
                .collect();
            assert_eq!(
                labels,
                [
                    Some("Show Hotkey Macro Launcher tool".to_string()),
                    None,
                    Some("Exit".to_string())
                ]
            );
            for item in menu {
                if let ksni::MenuItem::Standard(s) = item {
                    (s.activate)(&mut t);
                }
            }
            assert_eq!(
                rx.try_iter().collect::<Vec<_>>(),
                [TrayEvent::ShowWindow, TrayEvent::Exit]
            );
        }

        #[test]
        fn status_tracks_visibility() {
            let (t, _rx) = tray();
            assert_eq!(t.status(), ksni::Status::Passive);
            t.visible.store(true, Ordering::Relaxed);
            assert_eq!(t.status(), ksni::Status::Active);
        }

        #[test]
        fn watcher_offline_restores_only_when_hidden_to_tray() {
            let (t, rx) = tray();
            assert!(t.watcher_offline(ksni::OfflineReason::No));
            assert!(rx.try_recv().is_err());
            t.visible.store(true, Ordering::Relaxed);
            assert!(t.watcher_offline(ksni::OfflineReason::No));
            assert_eq!(rx.try_recv(), Ok(TrayEvent::ShowWindow));
        }

        #[test]
        fn showing_icon_is_refused_while_watcher_offline() {
            // The host hides the window only when showing the icon
            // reports success; refusing here (instead of latching
            // Active for a watcher that may return later, over a
            // shown window) is what keeps minimise-to-tray from
            // stranding the window when the watcher died between
            // the host's availability guard and the hide.
            assert!(icon_show_refused(true, false));
            assert!(!icon_show_refused(true, true));
            assert!(!icon_show_refused(false, false));
            assert!(!icon_show_refused(false, true));
        }

        #[test]
        fn failed_show_transition_rolls_back_but_latched_show_does_not() {
            // Watcher dies during a show the host has not acted on
            // yet (previous = Passive): `set_visible` reports
            // failure and the host plain-minimises without ever
            // calling `set_visible(false)`, so the Active flag must
            // roll back or the icon pops up over the shown window
            // when a watcher returns.
            assert!(show_must_roll_back(false, true, false));
            // Show landed while a watcher can display it: keep.
            assert!(!show_must_roll_back(false, true, true));
            // Already Active (window genuinely hidden to the tray)
            // and the watcher just died: keep the flag latched so
            // `watcher_offline` still sees "hidden to tray" and
            // queues the restore; the host's show path clears it.
            assert!(!show_must_roll_back(true, true, false));
            // Hiding never rolls back, whatever availability says.
            assert!(!show_must_roll_back(true, false, false));
            assert!(!show_must_roll_back(false, false, false));
        }

        #[test]
        fn watcher_presence_tracks_availability() {
            // The host's minimise-to-tray strand guard keys on this:
            // a watcher that dies while the window is shown must make
            // the tray unavailable (normal minimise fallback) until a
            // watcher returns, or the window hides into an icon no
            // host displays.
            let (t, _rx) = tray();
            assert!(t.online.load(Ordering::Relaxed));
            assert!(t.watcher_offline(ksni::OfflineReason::No));
            assert!(!t.online.load(Ordering::Relaxed));
            t.watcher_online();
            assert!(t.online.load(Ordering::Relaxed));
        }
    }
}

#[cfg(target_os = "linux")]
pub use linux_imp::LauncherTray;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn menu_model_is_verbatim() {
        assert_eq!(
            tray_menu_items(),
            [
                TrayMenuItem::Show,
                TrayMenuItem::Separator,
                TrayMenuItem::Exit
            ]
        );
        assert_eq!(
            tray_menu_label(TrayMenuItem::Show),
            Some("Show Hotkey Macro Launcher tool")
        );
        assert_eq!(tray_menu_label(TrayMenuItem::Exit), Some("Exit"));
        assert_eq!(tray_menu_label(TrayMenuItem::Separator), None);
        assert_eq!(TRAY_TOOLTIP, "Hotkey Macro Launcher");
    }

    #[test]
    fn argb32_conversion_reorders_and_drops_partial_pixel() {
        assert_eq!(
            argb32_from_rgba(&[10, 20, 30, 40, 1, 2, 3, 4, 9, 9]),
            [40, 10, 20, 30, 4, 1, 2, 3]
        );
        assert!(argb32_from_rgba(&[]).is_empty());
    }

    #[test]
    fn embedded_tray_icon_decodes_without_filesystem() {
        // The shipped binary must carry the tray icon itself: reading
        // it from the build machine's source tree leaves a blank
        // tray slot on every other machine (and the launcher starts
        // minimized to that slot by default).
        let (rgba, w, h) = embedded_icon_rgba().expect("embedded tray icon decodes");
        assert!(w > 0 && h > 0);
        assert_eq!(rgba.len(), (w * h * 4) as usize);
        assert!(rgba.chunks_exact(4).any(|px| px[3] > 0));
    }

    #[test]
    fn embedded_tray_icon_uses_tray_sized_frame() {
        // The embedded .ico carries frames up to 128px; handing the
        // largest to the tray leaves downscaling to the shell's icon
        // scaler (and bloats the Linux StatusNotifier pixmap). The
        // tray-sized 48px frame must be selected instead.
        let (_rgba, w, h) = embedded_icon_rgba().expect("embedded tray icon decodes");
        assert_eq!((w, h), (TRAY_ICON_TARGET_PX, TRAY_ICON_TARGET_PX));
    }

    #[test]
    fn tray_icon_pin_keeps_explorer_restart_readd() {
        // Windows Explorer restart drops every tray icon and
        // broadcasts `TaskbarCreated`; tray-icon 0.26 re-adds the
        // icon (with current visibility) on that message, which is
        // the launcher's only restore path while hidden to the
        // tray. Guard the workspace pin against a downgrade below
        // the verified line; a deliberate bump past it should
        // re-verify the re-add behaviour and update this floor.
        let manifest = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../Cargo.toml");
        let text = std::fs::read_to_string(manifest).unwrap();
        let pin = text
            .lines()
            .find_map(|line| line.trim().strip_prefix("tray-icon = \""))
            .and_then(|rest| rest.split('"').next())
            .expect("workspace Cargo.toml pins tray-icon");
        let mut parts = pin.split('.');
        let major: u32 = parts.next().unwrap().parse().unwrap();
        let minor: u32 = parts.next().unwrap_or("0").parse().unwrap();
        assert!(
            (major, minor) >= (0, 26),
            "tray-icon pin {pin} is below the verified 0.26 explorer-restart line"
        );
    }

    #[test]
    fn ico_frame_selection_rejects_non_ico_and_truncated() {
        assert!(ico_frame_for_target(b"", 48).is_none());
        assert!(ico_frame_for_target(b"\x89PNG\r\n\x1a\n", 48).is_none());
        // Header promises one entry the bytes do not contain.
        assert!(ico_frame_for_target(&[0, 0, 1, 0, 1, 0], 48).is_none());
        // Entry points past the end of the buffer.
        let mut bogus = vec![0u8; 6 + 16];
        bogus[2] = 1;
        bogus[4] = 1;
        bogus[6] = 48;
        bogus[6 + 8..6 + 12].copy_from_slice(&100u32.to_le_bytes());
        bogus[6 + 12..6 + 16].copy_from_slice(&22u32.to_le_bytes());
        assert!(ico_frame_for_target(&bogus, 48).is_none());
    }
}
