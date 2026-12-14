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
//! Platform coverage: `tray-icon` is only a dependency on Windows and
//! macOS (on Linux it requires libappindicator/ksni, which we
//! deliberately don't pull). [`LauncherTray`] is therefore
//! `cfg(any(windows, target_os = "macos"))`; the menu model above is
//! platform-free so it stays unit-testable everywhere. On other
//! platforms the launcher still runs windowed — documented in
//! internal design notes E6.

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

/// Decode `.ico`/image bytes to the RGBA buffer `tray_icon::Icon`
/// wants. the desktop UI `NotifyIcon` picks a size-appropriate frame (~16-32px
/// for the tray); `image` 0.25's `IcoDecoder::new` always selects the
/// highest-bpp/largest `DirEntry` (`best_entry` is private — no frame
/// selection API is exposed), so `load_from_memory` hands the tray a
/// larger frame than the desktop UI would. Residual: the OS downscales it;
/// picking a ~32px frame would need a hand-rolled ICO directory parse.
pub fn icon_rgba_from_bytes(bytes: &[u8]) -> Result<(Vec<u8>, u32, u32), String> {
    let image = image::load_from_memory(bytes).map_err(|e| format!("decode icon: {e}"))?;
    let rgba = image.to_rgba8();
    let (w, h) = rgba.dimensions();
    Ok((rgba.into_raw(), w, h))
}

/// The embedded [`TRAY_ICON_ICO`] decoded for the tray — no
/// filesystem access, so the icon exists wherever the binary runs.
pub fn embedded_icon_rgba() -> Result<(Vec<u8>, u32, u32), String> {
    icon_rgba_from_bytes(TRAY_ICON_ICO)
}

#[cfg(any(windows, target_os = "macos"))]
mod imp {
    use super::{icon_rgba_from_bytes, TrayEvent, TrayMenuItem, TRAY_ICON_ICO, TRAY_TOOLTIP};
    #[cfg(target_os = "macos")]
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
                        openrecorder_engine::err_line!("openrecorder-launcher: tray icon unavailable: {e}");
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
            })
        }

        /// `MainForm_Resize`: `_notifyIcon1.Visible = minimized`. The C#
        /// keeps the icon hidden while the window is shown.
        pub fn set_visible(&self, visible: bool) {
            let _ = self.icon.set_visible(visible);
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
}
