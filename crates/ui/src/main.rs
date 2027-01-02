// The recorder is a GUI app: build it as a Windows-subsystem binary so
// launching it on Windows does not flash a console window (the specified
// specified is `WinExe`). Ignored on non-Windows targets. `not(test)`
// keeps the test harness on a console so `cargo test` output still
// works on Windows. The CLI bins (`openrecorder-run`,
// `openrecorder-compile`) stay console-subsystem deliberately
// (internal design notes E5). APP-6.
#![cfg_attr(not(test), windows_subsystem = "windows")]

//! `openrecorder` — the recorder application entry point: the Rust implementation of
//! the specification `Main` plus the `MainForm` startup argument
//! handling (`.mcr` positional, `/a`, `/c`, `/sched`, headless `--play`).
//!
//! Startup flow (mirrors the specified order):
//!
//! 1. `--play file.mcr` -> headless `PlaybackEngine` + `HeadlessHost`,
//!    exit when finished (scheduler path — the specified behaviour has no headless
//!    mode; accepted divergence E4/F2, same flag as the reference design).
//! 2. Single-instance guard (C# named mutex -> engine file lock). A second
//!    instance forwards a [`ShowMeRequest`] to the running one (the
//!    `LastOpenFile` + `WM_SHOWME` equivalent) and exits 0 when the
//!    forward is delivered, failure when it never reaches it.
//! 3. `.mcr` file association registration (`FileAssociate` HKCU
//!    writes on every first-instance start — internal design notes E2).
//! 4. Interactive shell: load the `.mcr` argument, apply
//!    `IsAutoPlayFileOnStart` / `_bAutoClose`, open the scheduler for
//!    `/sched`, then run the Slint event loop.
//!
//! - `MenuOutcome` handling lives in [`ui::dialog_shell`]: every edit
//!   dialog (batches 1-4), misc dialog (settings/schedule/hotkey-bind/
//!   about/register/check-updates), prompt, file picker, playback
//!   request and confirm outcome is dispatched there. PLAY/RECORD
//!   *hotkeys* already work through [`RecorderApp`].
//! - The scheduler dialog's OK builds a [`app::scheduler::ScheduledMacro`]
//!   and registers the OS task through the `openrecorder-app` scheduler
//!   backend (`scheduled.json` store + launchd on macOS / `schtasks` on
//!   Windows — the the reference design `ScheduledMacros` port).

use std::cell::{Cell, RefCell};
use std::path::Path;
use std::process::ExitCode;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use openrecorder_app as app;
use openrecorder_engine as eng;
use openrecorder_ui as ui;
use openrecorder_ui::dialog_shell::{self, ShellCtx};
use openrecorder_ui::edit_flow::{AppState, FileOutcome};
use openrecorder_ui::record_play::RecorderApp;
use openrecorder_ui::{bounded_display_line, bounded_error_line};
use raw_window_handle::HasWindowHandle;
use slint::{ComponentHandle, Model as _};

/// How often the shell timer drains forwarded-instance requests, playback
/// `UiRequest`s and the playback-finished edge. 50 ms keeps the
/// autoplay->autoclose exit prompt enough without busy-polling.
const SHELL_TICK: Duration = Duration::from_millis(50);

/// Designer `ClientSize` 1476x1172 rendered in Slint
/// logical px — the ~0.667x autoscaled figure, same as the
/// never-realised-window fallback in the shell tick. This is the specified
/// `RestoreBounds` a `StartMaximized` window un-maximizes to (W3-M7).
const DESIGNER_WINDOW_LOGICAL: (f32, f32) = (984.0, 781.0);

/// Type-ahead buffers for the three dropdown surfaces, keyed by
/// each surface's open-dropdown identity tuple (see
/// `menu_nav::TypeAheadBuffer`): menu (`menu-open-index`,
/// `menu-sub1`, `menu-sub2`), context (`context-nav-sub1`,
/// `context-nav-sub2`), popup (`open-menu`,
/// `palette-open-index`, `palette-overflow-open`).
type MenuTypeAhead = ui::menu_nav::TypeAheadBuffer<(i32, i32, i32)>;
type ContextTypeAhead = ui::menu_nav::TypeAheadBuffer<(i32, i32)>;
type PopupTypeAhead = ui::menu_nav::TypeAheadBuffer<(i32, i32, bool)>;

/// Gather the `menu_nav` inputs from the live window: current nav state,
/// drop-level rows for all seven titles, and mid/leaf rows for the open
/// sub1/sub2 popups. Shared by `menu-nav-key` and `menu-nav-char`.
fn gather_menu_nav_ctx(
    win: &ui::MainWindow,
) -> (
    ui::menu_nav::MenuNavState,
    Vec<Vec<ui::menu_nav::NavRow>>,
    Vec<ui::menu_nav::NavRow>,
    Vec<ui::menu_nav::NavRow>,
) {
    let recent: Vec<String> = {
        let m = win.get_recent_files();
        (0..m.row_count())
            .filter_map(|i| m.row_data(i))
            .map(|s| s.to_string())
            .collect()
    };
    let st = ui::menu_nav::MenuNavState {
        menu_kb: win.get_menu_kb(),
        open_index: win.get_menu_open_index(),
        sel_top: win.get_menu_sel_top(),
        sel_drop: win.get_menu_sel_drop(),
        sel_mid: win.get_menu_sel_mid(),
        sel_leaf: win.get_menu_sel_leaf(),
        sub1: win.get_menu_sub1(),
        sub2: win.get_menu_sub2(),
    };
    // Drop-level row sets for all seven titles (menu cycling).
    let models = [
        win.get_menu_items_file(),
        win.get_menu_items_edit(),
        win.get_menu_items_view(),
        win.get_menu_items_insert(),
        win.get_menu_items_actions(),
        win.get_menu_items_tools(),
        win.get_menu_items_help(),
    ];
    let menus: Vec<Vec<ui::menu_nav::NavRow>> = models
        .iter()
        .map(|m| ui::menu_nav::drop_rows(m, &recent))
        .collect();
    // Mid/leaf rows for the currently open sub1/sub2 popups.
    let drop_idx = if st.open_index >= 0 {
        st.open_index
    } else {
        st.sel_top.max(0)
    }
    .clamp(0, ui::menu_nav::TITLES as i32 - 1) as usize;
    let (mid, leaf): (Vec<ui::menu_nav::NavRow>, Vec<ui::menu_nav::NavRow>) = if st.sub1 >= 0 {
        match models[drop_idx].row_data(st.sub1 as usize) {
            Some(node) if node.recent => (ui::menu_nav::recent_rows(&recent), Vec::new()),
            Some(node) => {
                let mid_model = node.children;
                let mid_rows = ui::menu_nav::mid_rows(&mid_model);
                let leaf_rows = if st.sub2 >= 0 {
                    mid_model
                        .row_data(st.sub2 as usize)
                        .map(|m| ui::menu_nav::leaf_rows(&m.children))
                        .unwrap_or_default()
                } else {
                    Vec::new()
                };
                (mid_rows, leaf_rows)
            }
            None => (Vec::new(), Vec::new()),
        }
    } else {
        (Vec::new(), Vec::new())
    };
    (st, menus, mid, leaf)
}

/// Push a `menu_nav` result state back onto the window's `menu-*`
/// properties.
fn push_menu_nav_state(win: &ui::MainWindow, ns: &ui::menu_nav::MenuNavState) {
    win.set_menu_kb(ns.menu_kb);
    win.set_menu_open_index(ns.open_index);
    win.set_menu_sel_top(ns.sel_top);
    win.set_menu_sel_drop(ns.sel_drop);
    win.set_menu_sel_mid(ns.sel_mid);
    win.set_menu_sel_leaf(ns.sel_leaf);
    win.set_menu_sub1(ns.sub1);
    win.set_menu_sub2(ns.sub2);
}

/// Bump the panels' reveal request after a menu/context
/// navigation key or type-ahead character. A key clamped at a
/// panel edge leaves the selection unchanged, so no
/// selection-change reveal fires — yet wheel scrolling may have
/// left the highlighted row outside the viewport. The panels
/// answer every bump with the same minimum-scroll reveal, a
/// no-op when the row is already visible.
fn bump_nav_reveal(win: &ui::MainWindow) {
    win.set_nav_reveal_request(win.get_nav_reveal_request().wrapping_add(1));
}

/// Gather the `context_nav` inputs from the live window: current nav
/// state, top-level rows, and sub/leaf rows for the open sub1/sub2
/// popups. Shared by `context-nav-key` and `context-nav-char`.
fn gather_context_nav_ctx(
    win: &ui::MainWindow,
) -> (
    ui::context_nav::ContextNavState,
    Vec<ui::menu_nav::NavRow>,
    Vec<ui::menu_nav::NavRow>,
    Vec<ui::menu_nav::NavRow>,
) {
    let st = ui::context_nav::ContextNavState {
        sel_top: win.get_context_nav_sel_top(),
        sel_sub: win.get_context_nav_sel_sub(),
        sel_leaf: win.get_context_nav_sel_leaf(),
        sub1: win.get_context_nav_sub1(),
        sub2: win.get_context_nav_sub2(),
    };
    let items = win.get_context_menu_items();
    let top = ui::context_nav::top_rows(&items);
    // Sub/leaf rows for the currently open sub1/sub2 popups.
    let (sub, leaf): (Vec<ui::menu_nav::NavRow>, Vec<ui::menu_nav::NavRow>) = if st.sub1 >= 0 {
        match items.row_data(st.sub1 as usize) {
            Some(node) => {
                let sub_model = node.children;
                let sub_rows = ui::context_nav::sub_rows(&sub_model);
                let leaf_rows = if st.sub2 >= 0 {
                    sub_model
                        .row_data(st.sub2 as usize)
                        .map(|m| ui::context_nav::leaf_rows(&m.children))
                        .unwrap_or_default()
                } else {
                    Vec::new()
                };
                (sub_rows, leaf_rows)
            }
            None => (Vec::new(), Vec::new()),
        }
    } else {
        (Vec::new(), Vec::new())
    };
    (st, top, sub, leaf)
}

/// Push a `context_nav` result state back onto the window's
/// `context-nav-*` properties.
fn push_context_nav_state(win: &ui::MainWindow, ns: &ui::context_nav::ContextNavState) {
    win.set_context_nav_sel_top(ns.sel_top);
    win.set_context_nav_sel_sub(ns.sel_sub);
    win.set_context_nav_sel_leaf(ns.sel_leaf);
    win.set_context_nav_sub1(ns.sub1);
    win.set_context_nav_sub2(ns.sub2);
}

/// Gather the `popup_nav` inputs from the live window: which of the
/// three `ToolStripDropDown` popups owns the keyboard (caret > palette >
/// overflow — the states are mutually exclusive in practice), its row
/// set, the current highlight and the overflow-parent flag. Shared by
/// `popup-nav-key` and `popup-nav-char`.
fn gather_popup_nav(
    win: &ui::MainWindow,
) -> Option<(
    ui::popup_nav::Surface,
    Vec<ui::popup_nav::PopupRow>,
    i32,
    bool,
)> {
    let open_menu = win.get_open_menu();
    if open_menu >= 0 {
        let items = if open_menu == 0 {
            win.get_caret_rec_items()
        } else {
            win.get_caret_play_items()
        };
        return Some((
            ui::popup_nav::Surface::Caret,
            ui::popup_nav::caret_rows(&items),
            win.get_caret_hl(),
            false,
        ));
    }
    let pal = win.get_palette_open_index();
    if pal >= 0 {
        let rows = win
            .get_palette_entries()
            .row_data(pal as usize)
            .map(|e| ui::popup_nav::palette_rows(&e.children))
            .unwrap_or_default();
        return Some((
            ui::popup_nav::Surface::Palette,
            rows,
            win.get_palette_hl(),
            win.get_palette_popup_from_overflow(),
        ));
    }
    if win.get_palette_overflow_open() {
        return Some((
            ui::popup_nav::Surface::Overflow,
            ui::popup_nav::overflow_rows(&win.get_palette_overflow_entries()),
            win.get_overflow_hl(),
            false,
        ));
    }
    None
}

/// Write a `popup_nav` highlight back onto the active surface's `*-hl`
/// property.
fn push_popup_hl(win: &ui::MainWindow, surface: ui::popup_nav::Surface, hl: i32) {
    match surface {
        ui::popup_nav::Surface::Caret => win.set_caret_hl(hl),
        ui::popup_nav::Surface::Palette => win.set_palette_hl(hl),
        ui::popup_nav::Surface::Overflow => win.set_overflow_hl(hl),
    }
}

/// Close the active popup's open-state (Esc / item activation).
fn close_popup(win: &ui::MainWindow, surface: ui::popup_nav::Surface) {
    match surface {
        ui::popup_nav::Surface::Caret => win.set_open_menu(-1),
        ui::popup_nav::Surface::Palette => win.set_palette_open_index(-1),
        ui::popup_nav::Surface::Overflow => win.set_palette_overflow_open(false),
    }
}

/// First selectable `PaletteChild` index of palette entry `spec`
/// (kind != 1 = not a separator), -1 when none — the highlight a
/// keyboard-opened `PalettePopup` starts on (the desktop UI selects the
/// first item on keyboard open; mouse opens start at -1).
fn first_palette_child(win: &ui::MainWindow, spec: i32) -> i32 {
    let Some(entry) = win.get_palette_entries().row_data(spec as usize) else {
        return -1;
    };
    (0..entry.children.row_count())
        .find(|&i| {
            entry
                .children
                .row_data(i)
                .map(|c| c.kind != 1)
                .unwrap_or(false)
        })
        .map(|i| i as i32)
        .unwrap_or(-1)
}

/// Push a caption theme snapshot into the main window (dark flag
/// + Windows high-contrast system palette when active).
fn apply_main_caption_theme(window: &ui::MainWindow, theme: ui::strips::ChromeTheme) {
    window.set_dark_chrome(theme.dark);
    window.set_caption_high_contrast(theme.high_contrast.is_some());
    if let Some(colors) = theme.high_contrast {
        let caption = colors.caption;
        window.set_caption_hc_bg(ui::strips::caption_slint_color(caption.bg));
        window.set_caption_hc_text(ui::strips::caption_slint_color(caption.text));
        window.set_caption_hc_edge(ui::strips::caption_slint_color(caption.edge));
        window.set_caption_hc_hover_bg(ui::strips::caption_slint_color(caption.hover_bg));
        window.set_caption_hc_hover_text(ui::strips::caption_slint_color(caption.hover_text));
        let client = colors.client;
        window.set_client_hc_face(ui::strips::caption_slint_color(client.face));
        window.set_client_hc_face_text(ui::strips::caption_slint_color(client.face_text));
        window.set_client_hc_window(ui::strips::caption_slint_color(client.window));
        window.set_client_hc_window_text(ui::strips::caption_slint_color(client.window_text));
        window.set_client_hc_highlight(ui::strips::caption_slint_color(client.highlight));
        window.set_client_hc_highlight_text(ui::strips::caption_slint_color(client.highlight_text));
        window.set_client_hc_gray_text(ui::strips::caption_slint_color(client.gray_text));
        window.set_client_hc_border(ui::strips::caption_slint_color(client.border));
    }
}

/// Push the high-contrast client palette into a playback/record
/// strip window (same `high-contrast`/`hc-*` properties the menu
/// and dialog components take).
macro_rules! apply_strip_hc {
    ($strip:expr, $theme:expr) => {{
        let strip = $strip;
        let theme = $theme;
        strip.set_high_contrast(theme.high_contrast.is_some());
        if let Some(colors) = theme.high_contrast {
            let client = colors.client;
            strip.set_hc_face(ui::strips::caption_slint_color(client.face));
            strip.set_hc_face_text(ui::strips::caption_slint_color(client.face_text));
            strip.set_hc_window(ui::strips::caption_slint_color(client.window));
            strip.set_hc_window_text(ui::strips::caption_slint_color(client.window_text));
            strip.set_hc_highlight(ui::strips::caption_slint_color(client.highlight));
            strip.set_hc_highlight_text(
                ui::strips::caption_slint_color(client.highlight_text),
            );
            strip.set_hc_gray_text(ui::strips::caption_slint_color(client.gray_text));
            strip.set_hc_border(ui::strips::caption_slint_color(client.border));
        }
    }};
}

fn main() -> ExitCode {
    // Linux clipboard-serve helper subprocess: own the X11
    // selection so SET CLIPBOARD survives this process exiting.
    // Must run before the single-instance lock / any GUI setup.
    if let Some(code) = eng::backends::run_clipboard_helper_if_requested() {
        return ExitCode::from(code as u8);
    }
    eng::backends::register_clipboard_helper();
    // Linux fallback-prompt helper subprocess (no zenity/portal for
    // rfd): show the prompt and exit before the single-instance lock
    // the parent process already holds. See `fallback_prompt`.
    if let Some(code) = ui::fallback_prompt::run_helper_if_requested() {
        return ExitCode::from(code as u8);
    }
    // `Program.Main` wraps ALL of Main in try/catch ->
    // `ExceptionForm.ShowDialog(ex.ToString())` then `return` — the
    // process exits 0. The panic hook and the
    // `catch_unwind` net therefore cover the WHOLE body, prologue
    // included: a panic in settings load, instance-lock acquisition or
    // font registration gets the same ExceptionForm treatment as one
    // inside the UI loop.
    ui::dialog_shell::install_panic_hook();
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(main_inner));
    match result {
        Ok(code) => code,
        Err(payload) => {
            let text = ui::dialog_shell::panic_text(&payload);
            // Last-resort surface: if even ExceptionForm can't be built
            // (or its own event loop panics), the text still reaches
            // stderr instead of a silent exit.
            openrecorder_engine::err_line!("{text}");
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                ui::dialog_shell::show_exception_dialog(&text);
            }));
            ExitCode::SUCCESS
        }
    }
}

/// Panic boundary for Slint callback/timer bodies: a panic unwinding
/// through the i-slint trampoline would abort the process, so every
/// `on_*`/tick body runs inside [`guard_ui_action`] /
/// [`guard_ui_callback`] and surfaces the payload via the ExceptionForm
/// (same contract as `dialog_shell::run_ui_action`). `None` lets
/// value-returning callbacks fall back to a caller-chosen default.
fn guard_ui_callback<T>(f: impl FnOnce() -> T) -> Option<T> {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)) {
        Ok(v) => Some(v),
        Err(e) => {
            // The ExceptionForm path is itself panic-capable (dialog
            // construction, nested run loop) — a second fault must not
            // unwind through the trampoline either.
            let text = dialog_shell::panic_text(&*e);
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                dialog_shell::show_exception_dialog_in_loop(&text);
            }));
            None
        }
    }
}

/// Unit-returning variant — keeps the `Option` out of callback tails.
fn guard_ui_action(f: impl FnOnce()) {
    let _ = guard_ui_callback(f);
}

/// macOS TCC prompts (platform addition — Windows/Linux need
/// none): the `request_*` helpers trigger the async system
/// prompts; the app works without them but RECORD/PLAY/screen
/// commands silently fail.
fn request_macos_permissions() {
    #[cfg(target_os = "macos")]
    {
        use eng::backends::macos::permissions;
        permissions::request_accessibility();
        permissions::request_input_monitoring();
        permissions::request_screen_recording();
    }
}

/// How a GUI launch resolved the single-instance check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GuiInstanceOutcome {
    /// This process holds the instance lock and will run the UI.
    First,
    /// A running instance already exists; this process forwarded its
    /// file/flags to it and exits without running the UI.
    Forwarded,
    /// A running instance already exists but the forward never
    /// reached it (its server failed to bind, a foreign service
    /// holds the loopback port, the request was oversized): the
    /// file/flags were NOT delivered, so this process exits
    /// without running the UI but reports failure — exiting 0
    /// would claim success for an open that never happened, and
    /// the stderr line is invisible from a GUI launch.
    ForwardFailed,
    /// The instance lock was unavailable and no running instance
    /// answered the forward, so this process runs the UI unguarded
    /// (degraded mode).
    Unguarded,
}

/// Whether a GUI launch should fire the macOS permission prompts.
/// Only a process that will actually run the UI needs the grants: a
/// forwarded second instance exits immediately, and prompting there
/// would burn the one-shot TCC prompts (Accessibility / Input
/// Monitoring / Screen Recording) for a process that never records,
/// plays, or captures. The launcher already prompts only inside its
/// run path, after the same check; the recorder mirrors that.
fn gui_instance_should_prompt(outcome: GuiInstanceOutcome) -> bool {
    matches!(
        outcome,
        GuiInstanceOutcome::First | GuiInstanceOutcome::Unguarded
    )
}

/// Immediate exit code for a GUI launch that will not run the UI,
/// or `None` for one that will. Only a delivered forward is a
/// success; a failed forward opened nothing (see
/// [`GuiInstanceOutcome::ForwardFailed`]).
fn gui_instance_exit_code(outcome: GuiInstanceOutcome) -> Option<ExitCode> {
    match outcome {
        GuiInstanceOutcome::Forwarded => Some(ExitCode::SUCCESS),
        GuiInstanceOutcome::ForwardFailed => Some(ExitCode::FAILURE),
        GuiInstanceOutcome::First | GuiInstanceOutcome::Unguarded => None,
    }
}

/// Run `.mcr` association registration for this exe, returning the
/// bounded one-line error to log, if any. A `current_exe()` failure
/// is an error like any registration failure: silently skipping
/// registration left double-click broken with no diagnostic at
/// all, while a failed registry/freedesktop write at least logged.
fn file_association_error(
    exe: std::io::Result<std::path::PathBuf>,
    register: impl FnOnce(&Path) -> std::io::Result<()>,
) -> Option<String> {
    match exe {
        Ok(exe) => register(&exe).err().map(|e| bounded_error_line(&e)),
        Err(e) => Some(format!(
            "cannot locate own executable: {}",
            bounded_error_line(&e)
        )),
    }
}

fn main_inner() -> ExitCode {
    // `Environment.GetCommandLineArgs` minus argv[0] — `CmdArgsList[1]`
    // is `raw[0]` here (see `app::cli` docs for the exact semantics).
    // Parsed FIRST, before any GUI/font setup: registering fonts goes
    // through Slint's shared collection, which initialises the
    // platform backend and panics when no display is available — so
    // a headless `--play` from cron/systemd (no DISPLAY) died in font
    // registration before ever reaching the playback branch, and the
    // panic net in `main` masked it as exit 0.
    // `args_os`, not the lossy variant: the `--play` file and the
    // GUI `.mcr` argument may be non-UTF-8 (legal on Unix) and
    // must open byte-for-byte.
    let cli = app::cli::parse_cli_args(std::env::args_os().skip(1));

    // `--help`/`--version` first arg: print and exit instead of
    // launching the GUI (headless that panicked and exited 0).
    match app::cli::info_flag(cli.raw.first().map(std::ffi::OsString::as_os_str)) {
        Some(app::cli::InfoFlag::Help) => {
            openrecorder_engine::out_line!(
                "usage: openrecorder [file.mcr] [/a] [/c] [/sched]\n       \
                 openrecorder --play <file.mcr|file.mcrpack|file.exe>\n       \
                 openrecorder --help | --version\n\n\
                 /a      autoplay the .mcr argument on start\n\
                 /c      close after autoplay finishes\n\
                 /sched  open the scheduler for the .mcr argument\n\
                 --play  play the macro headlessly (no GUI) and exit"
            );
            return ExitCode::SUCCESS;
        }
        Some(app::cli::InfoFlag::Version) => {
            openrecorder_engine::out_line!("{}", app::cli::version_line("openrecorder"));
            return ExitCode::SUCCESS;
        }
        None => {}
    }

    // A detached `=value` after `--play` (`--play =x.mcr`, a space
    // inside the `--play=<file>` spelling) is a usage error naming
    // the token, like the compile tool's value options — it used
    // to play a file literally called `=x.mcr`. Checked before
    // the missing-file branch below, which it also satisfies.
    if let Some(detached) = cli.headless_play_detached_equals_arg() {
        let rendered = ui::file_drop::path_notice_line(Path::new(detached));
        openrecorder_engine::err_line!(
            "openrecorder: `--play` value `{rendered}` looks like a detached \
             `=value` (a space inside the `--play=...` spelling); use \
             `--play=<file>` or `--play <file>` — or `--play -- {rendered}` \
             for a file literally named `{rendered}`"
        );
        openrecorder_engine::err_line!(
            "usage: openrecorder --play <file.mcr|file.mcrpack|file.exe>"
        );
        return ExitCode::FAILURE;
    }
    // Bare `--play` (no file) is a usage error, not a GUI launch: a
    // scheduled `--play` whose file argument expanded away must fail
    // loudly (exit 1) instead of opening the GUI / forwarding to the
    // running instance and exiting 0 with the macro never played.
    if cli.headless_play_missing_file() {
        openrecorder_engine::err_line!(
            "usage: openrecorder --play <file.mcr|file.mcrpack|file.exe>"
        );
        return ExitCode::FAILURE;
    }
    // Extra arguments after the `--play` file are rejected too:
    // silently playing the first file (dropping a second file or
    // a typo'd flag) exits 0 for a macro the user did not ask
    // for — the runner template rejects the same shapes. The
    // leftover is NAMED, like every other unknown-argument error,
    // so the user can see which argument to drop.
    if let Some(extra) = cli.headless_play_extra_arg() {
        if extra.is_empty() {
            openrecorder_engine::err_line!("openrecorder: empty argument after --play file");
        } else {
            let rendered = ui::file_drop::path_notice_line(Path::new(extra));
            openrecorder_engine::err_line!(
                "openrecorder: unexpected argument `{rendered}` after --play file"
            );
        }
        openrecorder_engine::err_line!(
            "usage: openrecorder --play <file.mcr|file.mcrpack|file.exe>"
        );
        return ExitCode::FAILURE;
    }

    // Unknown arguments are a usage error, not a GUI launch with the
    // argument silently dropped: a typo'd flag (`--ply x.mcr`, `/A`),
    // a non-.mcr file, or a second positional otherwise opens an
    // empty GUI — hanging a scheduled job or exiting 0 via the
    // second-instance forward with nothing loaded or played.
    if let Some(arg) = cli.unknown_arg() {
        if arg.is_empty() {
            openrecorder_engine::err_line!("openrecorder: empty argument");
        } else {
            // Diagnostic only, but still one bounded escaped line:
            // a crafted argument must not forge extra log lines or
            // smuggle terminal escapes/bidi controls into stderr.
            // An ordinary argument renders exactly as before.
            // A near-miss spelling (`--playy`, `/A`, `--sched`)
            // names the likely option, and a known flag handed an
            // `=value` it does not take (`--help=x`, `/a=1`) says
            // so instead of posing as an unknown argument — the
            // same hints the compile/runner usage errors give.
            // `--play` takes a value, so it is a suggestion
            // candidate only; the internal `/restart-admin` is
            // never suggested, only recognised when typed exactly
            // with a value. The hint carries a known name only,
            // never any part of the typed argument.
            let rendered = ui::file_drop::path_notice_line(Path::new(arg));
            let hint = arg.to_str().and_then(|text| {
                app::cli::unknown_arg_hint(
                    text,
                    &[
                        "/a",
                        "/c",
                        "/sched",
                        "--play",
                        "-h",
                        "--help",
                        "-V",
                        "--version",
                    ],
                    &[
                        "/a",
                        "/c",
                        "/sched",
                        "/restart-admin",
                        "-h",
                        "--help",
                        "-V",
                        "--version",
                    ],
                )
            });
            match hint {
                Some(app::cli::UnknownArgHint::DoesNotTakeValue(name)) => {
                    openrecorder_engine::err_line!("openrecorder: `{name}` does not take a value");
                }
                Some(app::cli::UnknownArgHint::DidYouMean(name)) => {
                    openrecorder_engine::err_line!(
                        "openrecorder: unknown argument `{rendered}` (did you mean `{name}`?)"
                    );
                }
                None => {
                    openrecorder_engine::err_line!("openrecorder: unknown argument `{rendered}`");
                }
            }
        }
        openrecorder_engine::err_line!(
            "usage: openrecorder [file.mcr] [/a] [/c] [/sched]\n       \
             openrecorder --play <file.mcr|file.mcrpack|file.exe>"
        );
        return ExitCode::FAILURE;
    }

    // Headless `--play file.mcr` runs BEFORE the single-instance check —
    // the reference design `Program.Main` order; scheduled tasks must work while
    // the UI instance is up. The macOS permission prompts ride the
    // `before_playback` hook so a missing/corrupt/empty file exits 1
    // BEFORE any one-shot prompt fires (the user would otherwise
    // grant Accessibility/Input Monitoring/Screen Recording only to
    // learn the macro cannot play); a valid macro still prompts,
    // after validation and before the platform host is created, so
    // scheduled/headless playback gets the prompts on a fresh
    // install exactly as before.
    if let Some(path) = &cli.headless_play {
        // `Environment.GetCommandLineArgs` strips ONE surrounding
        // quote pair per arg — mirror that, not `trim_matches` (which
        // would eat literal quote chars inside the name). Byte-wise
        // so a non-UTF-8 path stays verbatim.
        let bytes = path.as_encoded_bytes();
        let path: &std::ffi::OsStr =
            if bytes.len() >= 2 && bytes.first() == Some(&b'"') && bytes.last() == Some(&b'"') {
                // SAFETY: stripping ASCII bytes at both ends of a
                // validly encoded OsStr keeps it validly encoded.
                unsafe { std::ffi::OsStr::from_encoded_bytes_unchecked(&bytes[1..bytes.len() - 1]) }
            } else {
                path
            };
        return ExitCode::from(app::cli::play_file_headless_with_before_playback(
            Path::new(path),
            request_macos_permissions,
        ) as u8);
    }

    // GUI launch: the macOS permission prompts fire further down,
    // after the single-instance check — a second instance that only
    // forwards to the running one and exits must not burn the
    // one-shot TCC prompts (see `gui_instance_should_prompt`).

    // macOS bundled `.app`: Finder delivers double-clicked `.mcr`
    // files as a kAEOpenDocuments Apple Event, not argv, and Slint's
    // winit backend does not forward it — register our handler now,
    // before the GUI/event loop exists, so the launch-time event is
    // queued for the shell tick instead of dropped. Registering in a
    // process that turns out to be a forwarded second instance is
    // harmless (LaunchServices sends the event to the running
    // instance, not to a terminal-launched copy).
    ui::open_documents::install_open_documents_handler();

    // The rest of the GUI-only setup (chrome-theme probe, font
    // registration, settings load) deliberately runs AFTER the
    // single-instance check below: a second instance only forwards
    // its file/flags to the running one and exits, and none of that
    // setup is needed to forward. Running it here would make every
    // forwarded launch walk the system font trees and initialise
    // the Slint platform backend (panicking with no display, before
    // the forward could happen), spawn the Linux portal watcher
    // thread, sweep the config dir, and — on Windows, when the
    // settings store is missing or unusable — import the legacy
    // registry values and write the store back under the running
    // instance. The forward request is built from the CLI alone;
    // the instance lock itself only needs the config dir path.

    // `Program.Main`: named mutex -> SingleInstanceGuard. A second
    // instance forwards the file/flags (`LastOpenFile` + `WM_SHOWME`
    // broadcast equivalent) and exits 0 when delivered, failure when
    // the forward never reaches the running instance. The request is
    // built once here
    // so BOTH failure paths forward the same payload — the Io fallback
    // below must not drop the path/flags the user passed.
    // `LastOpenFile` = raw `CmdArgsList[1]` — NOT the quote-stripped
    // `file` (that strip is first-instance `LoadFile`-only); `ShowMe`
    // opens it verbatim. A relative spelling is absolutized against
    // this process's cwd first (`forwarded_file_arg`), or the running
    // instance would resolve it against its own cwd.
    let request = eng::ShowMeRequest {
        path: cli.forwarded_file_arg(),
        autoplay: cli.autoplay_flag,
        autoclose: cli.autoclose_flag,
        scheduler: cli.scheduler_flag,
    };
    // `/restart-admin` handoff: the original instance only exits
    // once the elevation helper reports success, which is AFTER this
    // elevated instance was created — without a retry this instance
    // would forward to the original (which is about to quit) and
    // exit, leaving neither running. Wait for the lock instead.
    let restart_deadline = cli
        .restart_admin_flag
        .then(|| std::time::Instant::now() + std::time::Duration::from_secs(10));
    let (guard, outcome) = loop {
        match eng::SingleInstanceGuard::try_acquire(eng::InstanceKind::Recorder) {
        Ok(g) => break (Some(g), GuiInstanceOutcome::First),
        Err(eng::AcquireError::AlreadyRunning)
            if restart_deadline.is_some_and(|d| std::time::Instant::now() < d) =>
        {
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        Err(eng::AcquireError::AlreadyRunning) => {
            match eng::forward_to_instance(eng::InstanceKind::Recorder, &request) {
                Ok(()) => break (None, GuiInstanceOutcome::Forwarded),
                Err(e) => {
                    openrecorder_engine::err_line!(
                        "openrecorder: cannot reach the running instance: {}",
                        bounded_error_line(&e)
                    );
                    break (None, GuiInstanceOutcome::ForwardFailed);
                }
            }
        }
        Err(eng::AcquireError::Io(e)) => {
            // The C# named mutex is kernel-global — an FS-level lock
            // failure must NOT silently produce a duplicate instance.
            // Try forwarding like a second instance; only when no
            // server answers do we run unguarded (degraded mode).
            openrecorder_engine::err_line!(
                "openrecorder: instance lock unavailable ({}); trying forward",
                bounded_error_line(&e)
            );
            if eng::forward_to_instance(eng::InstanceKind::Recorder, &request).is_ok() {
                break (None, GuiInstanceOutcome::Forwarded);
            }
            break (None, GuiInstanceOutcome::Unguarded);
        }
        }
    };
    if !gui_instance_should_prompt(outcome) {
        // Second instance: exit without firing the macOS permission
        // prompts this process will never use — success only when
        // the forward was actually delivered.
        return gui_instance_exit_code(outcome)
            .expect("a non-prompting outcome is a second-instance exit");
    }
    // First (or unguarded) instance, still before any window exists:
    // prompt up front — RECORD/PLAY/screen commands silently fail
    // without the grants.
    request_macos_permissions();
    // Held for the process lifetime — dropping releases the lock.
    let _guard = guard;

    // GUI-only setup for the instance that will run the UI, deferred
    // past the forward decision above (see the note there) but still
    // before any window exists.
    // Snapshot the OS dark-mode flag before `force_light_appearance`
    // pins the app to Aqua — the custom caption chrome follows the
    // system appearance (dark titlebar under macOS dark mode).
    ui::strips::init_chrome_dark();

    // "Segoe UI" is not a macOS face; register any copies found on disk
    // (Wine prefixes etc.) so the toolbar RECORD/PLAY labels match the
    // Windows build instead of falling back to an arbitrary font.
    // Dialogs + command list request "Microsoft Sans Serif"; present the
    // Wine/Tahoma substitute under that family so text tracks the reference.
    // Both batches share one registration byte budget.
    openrecorder_ui::fonts::register_startup_fonts();

    let settings = eng::load_settings();
    // Whole-window accessibility scale: must be exported before the
    // first window is created (see `ui_scale`); 100% is a no-op.
    ui::ui_scale::apply_ui_scale(&settings);
    let launch = app::cli::ui_launch(&cli, &settings);

    // the specification — `FileAssociate.CreateAssociation(".mcr", ...)` on
    // every first-instance start. Windows writes the HKCU keys, Linux
    // writes the freedesktop files; macOS is a documented no-op
    // (internal design notes E2).
    if let Some(e) = file_association_error(
        std::env::current_exe(),
        app::file_assoc::register_mcr_association,
    ) {
        openrecorder_engine::err_line!("openrecorder: .mcr association failed: {}", e);
    }

    // `InstanceServer` — the `WM_SHOWME` receiver. Callbacks fire on the
    // server thread; requests are queued and drained on the UI thread by
    // the shell timer (see `run_ui`).
    let pending = Arc::new(Mutex::new(Vec::<eng::ShowMeRequest>::new()));
    let pending_cb = Arc::clone(&pending);
    let _server = eng::InstanceServer::bind(eng::InstanceKind::Recorder, move |req| {
        pending_cb
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(req);
    })
    .map_err(|e| {
        openrecorder_engine::err_line!(
            "openrecorder: instance server unavailable: {}",
            bounded_error_line(&e)
        )
    })
    .ok();

    // Bare binaries get the generic executable icon in the Dock /
    // Cmd-Tab — the specified app shows `MainForm.ico` (`Icons.app_icon`).
    #[cfg(target_os = "macos")]
    set_dock_icon();

    run_ui(launch, pending)
}

/// `NSApplication.setApplicationIconImage` with the recorder icon —
/// the same image the drawn caption shows (`app_icon.png`, derived
/// from `assets/recorder/app.ico`).
#[cfg(target_os = "macos")]
fn set_dock_icon() {
    use objc2::{AnyThread, MainThreadMarker};
    use objc2_app_kit::{NSApplication, NSImage};
    use objc2_foundation::NSData;
    let Some(mtm) = MainThreadMarker::new() else {
        return;
    };
    let bytes = include_bytes!("../../../assets/recorder/Icons/app_icon.png");
    let data = NSData::with_bytes(bytes);
    let Some(img) = NSImage::initWithData(NSImage::alloc(), &data) else {
        return;
    };
    // SAFETY: main thread, NSApp exists by the time `main` runs.
    unsafe {
        NSApplication::sharedApplication(mtm).setApplicationIconImage(Some(&img));
    }
}

/// Interactive path: build the document state, load the `.mcr` argument,
/// start the autoplay once, then run the Slint shell.
fn run_ui(launch: app::cli::UiLaunch, pending: Arc<Mutex<Vec<eng::ShowMeRequest>>>) -> ExitCode {
    // the reference design `MainWindow` ctor: `ScheduledMacros.Load()` +
    // `ApplyAll()` — re-register every persisted schedule at startup.
    let _ = app::scheduler::ScheduledMacros::load_and_apply_all();

    let mut state = AppState::load();
    // `UpdateAdminMenu`/`IsAdmin` — drives "Restart as administrator"
    // visibility (`Visible = !IsAdmin()`).
    state.is_admin = dialog_shell::platform_is_admin();
    // `LicenseChecker.VerifySerialNumber()` — drives `is-licensed`
    // (Register menu visibility, compile-to-EXE 30-command cap,
    // startup trial gate) and the `title-suffix` text.
    let license = ui::licensing::LicenseState::load();
    state.is_licensed = license.is_licensed();
    state.license_title_suffix = license.title_suffix();
    // `Program.Main` shows `TrialForm` for every unlicensed launch;
    // its ctor's `GetTrialDaysLeft(40)` call is what creates the
    // trial marker, i.e. the 40-day clock starts at first launch,
    // not at first Register-dialog open (w8-update-license F4 / Z19).
    // The ctor only makes that call in the non-`Expired` branches
    // (`LicenseState::trial_view`), so this pre-call — which also
    // covers a gate form that fails to construct and fails open —
    // must apply the same rule: a stored serial that verifies
    // `Expired` gets Evaluate disabled and must not burn trial days
    // it cannot use. IO failure panics like the specified
    // `CreateDirectory`/`CreateText` throw -> `Program.Main` catch
    // -> ExceptionForm (the panic hook + catch_unwind net in `main`
    // already routes it there).
    if license.starts_trial_clock_on_launch() {
        let _ = eng::trial_days_left(ui::dialogs_misc::TRIAL_LENGTH_DAYS);
    }
    if let Some(file) = &launch.file {
        let path = Path::new(file);
        let outcome = state.open_file_startup(path);
        if let Some(notice) = startup_open_error_notice(path, &outcome) {
            // The named startup file could not be opened (missing,
            // a directory, unreadable, unparseable): name it on
            // stderr and in a dialog, then exit as a failure.
            // Opening an empty window instead hid a typo'd path,
            // and with autoplay+autoclose the empty window hung a
            // scheduled launch; exiting 0 claimed an open that
            // never happened. (Ordering note: the dialog precedes
            // the trial gate because the autoplay decision needs
            // the loaded collection.)
            openrecorder_engine::err_line!(
                "openrecorder: {}",
                bounded_display_line(&notice.replace('\n', ": "))
            );
            dialog_shell::show_exception_dialog(&notice);
            return ExitCode::FAILURE;
        }
    }
    // `Rc<RefCell>`: every consumer (menu callback, timers) runs on the
    // Slint UI thread, so no locking is needed.
    // Snapshot for `MainForm_Load` geometry — applied once the OS window
    // is realised (see the shell tick).
    let startup_settings = state.settings().clone();
    let state = Rc::new(RefCell::new(state));

    // Record/play orchestrator — owns settings, the command collection,
    // the platform host, the `PlaybackEngine` and the input `Recorder`.
    // Its collection mirrors the document so PLAY/RECORD hotkeys work.
    let recorder = RecorderApp::new();
    dialog_shell::sync_recorder_collection(&state, &recorder);
    // `PlaybackForm.StopPlayback`: `Settings.AutoCloseShellOpen &&
    // Environment.GetCommandLineArgs().Length > 1` — `Length > 1` counts
    // argv[0], so any user argument (`/sched`, `/c`, `/a`, a file) arms it.
    recorder.set_launched_with_args(std::env::args_os().count() > 1);
    // C# cut/copy/paste go through the OS clipboard (`Clipboard.Clear` /
    // `ClipboardHelper.SetClipboardValue` / `Clipboard.GetText`).
    state
        .borrow_mut()
        .set_clipboard_host(recorder.host().clone());

    // Record strip (RecordForm port): the borderless topmost strip shown
    // while `RecorderApp::record_strip_visible()` — pause/resume and
    // trim+stop buttons wired to the same paths the hotkeys use.
    let record_strip = match ui::RecordStrip::new() {
        Ok(strip) => {
            let (pause_tip, stop_tip) = ui::strips::record_button_tips(&recorder.settings());
            strip.set_pause_tip(pause_tip.into());
            strip.set_stop_tip(stop_tip.into());
            {
                let recorder = recorder.clone();
                strip.on_toggle_pause(move || {
                    guard_ui_action(|| recorder.record_strip_pause_toggle())
                });
            }
            {
                let recorder = recorder.clone();
                strip.on_stop(move || guard_ui_action(|| recorder.record_stop_from_strip()));
            }
            {
                // OS close (Alt+F4 / WM close once the strip holds
                // focus): the default hide would strand the live
                // session with no stop control and the main window
                // hidden — closing the strip stops recording instead.
                // Keep the strip up if a session is live or still
                // starting (close landed mid-start).
                let recorder = recorder.clone();
                strip.window().on_close_requested(move || {
                    match guard_ui_callback(|| recorder.record_strip_close_requested()) {
                        Some(true) => slint::CloseRequestResponse::HideWindow,
                        _ => slint::CloseRequestResponse::KeepWindowShown,
                    }
                });
            }
            // C# chrome: FormBorderStyle.None + TopMost + no taskbar.
            ui::strips::install_strip_chrome(&strip);
            apply_strip_hc!(&strip, ui::strips::chrome_theme());
            // `RecordForm.this.Handle` — registers the strip HWND so the
            // engine's foreground-window "special" check exempts exactly
            // this window (Windows only; no-op elsewhere).
            ui::strips::install_record_strip_hwnd(&strip);
            let _ = strip.hide();
            Some(strip)
        }
        Err(e) => {
            openrecorder_engine::err_line!(
                "openrecorder: cannot create record strip: {}",
                bounded_error_line(&e)
            );
            None
        }
    };
    // `record_strip` itself must outlive `window.run()` — the tick only
    // holds a `Weak`, so dropping the handle here would close the strip.
    let record_strip_weak = record_strip.as_ref().map(|s| s.as_weak());

    // Playback strip (PlaybackForm port): the borderless topmost strip
    // shown while `RecorderApp::playback_strip_visible()` — pause/resume,
    // stop and close wired to the same paths the playback hotkeys use.
    let playback_strip = match ui::PlaybackStrip::new() {
        Ok(strip) => {
            let (pause_tip, stop_tip) = ui::strips::playback_button_tips(&recorder.settings());
            strip.set_pause_tip(pause_tip.into());
            strip.set_stop_tip(stop_tip.into());
            {
                let recorder = recorder.clone();
                strip.on_pause_resume(move || guard_ui_action(|| recorder.play_pause_toggle()));
            }
            {
                let recorder = recorder.clone();
                strip.on_stop(move || guard_ui_action(|| recorder.play_stop()));
            }
            {
                let recorder = recorder.clone();
                strip.on_close_strip(move || guard_ui_action(|| recorder.playback_strip_close()));
            }
            {
                // OS close (Alt+F4 / WM close once the strip holds
                // focus): the default hide would strand the live
                // run — or a paused / WAIT FOR USER one — with no
                // stop control and the main window hidden, because
                // the tick's shown-latch never re-shows the strip.
                // Closing the strip stops playback instead; keep
                // it up while a start is still in flight.
                let recorder = recorder.clone();
                strip.window().on_close_requested(move || {
                    match guard_ui_callback(|| recorder.playback_strip_close_requested()) {
                        Some(true) => slint::CloseRequestResponse::HideWindow,
                        _ => slint::CloseRequestResponse::KeepWindowShown,
                    }
                });
            }
            // C# chrome: FormBorderStyle.None + TopMost + no taskbar.
            ui::strips::install_strip_chrome(&strip);
            apply_strip_hc!(&strip, ui::strips::chrome_theme());
            let _ = strip.hide();
            Some(strip)
        }
        Err(e) => {
            openrecorder_engine::err_line!(
                "openrecorder: cannot create playback strip: {}",
                bounded_error_line(&e)
            );
            None
        }
    };
    let playback_strip_weak = playback_strip.as_ref().map(|s| s.as_weak());

    // Permanent keepalive anchor — Slint quits the event loop when the
    // last shown window hides; spy-mode recording hides every window.
    // Must outlive `window.run()` like the strips.
    let _anchor = ui::strips::spawn_keepalive_anchor();

    let window = match ui::MainWindow::new() {
        Ok(w) => w,
        Err(e) => {
            openrecorder_engine::err_line!(
                "openrecorder: cannot create main window: {}",
                bounded_error_line(&e)
            );
            // WinExe has no console: a silent exit reads as "the app
            // does nothing". ExceptionForm (native-box fallback if
            // even that cannot be created) surfaces the failure.
            ui::dialog_shell::show_exception_dialog(&format!(
                "openrecorder: cannot create main window: {}",
                bounded_error_line(&e)
            ));
            return ExitCode::FAILURE;
        }
    };
    apply_main_caption_theme(&window, ui::strips::chrome_theme());

    // Context menu tree is static (BuildContextMenu — every item enabled
    // in the specified), so populate it once alongside the palette rail.
    {
        let (items, height, width) = ui::context_menu::slint_menu();
        window.set_context_menu_items(slint::ModelRc::new(slint::VecModel::from(items)));
        window.set_context_menu_height(height as f32);
        window.set_context_menu_width(width as f32);
    }

    // Palette rail (toolStrip2): the entry tree is static — it mirrors
    // `GetViewInsertSpec` and never changes at runtime, so populate it once
    // here instead of inside `refresh_window`.
    {
        let rows = ui::palette::palette_rows();
        window.set_palette_entries(slint::ModelRc::new(slint::VecModel::from(
            ui::palette::palette_slint_entries(),
        )));
        window.set_palette_entries_height(ui::palette::rail_content_height(&rows) as f32);
    }

    // `IsAutoPlayFileOnStart` -> `ReplayAll`, once — but NOT here: C#
    // `Program.Main` runs it from `MainForm_Shown`, strictly after the
    // trial gate resolves. Arm the flag on `ShellCtx`; the gate's
    // continuation (`dialog_shell::launch_pending_autoplay`) fires it.
    // `_bAutoPlayAlreadyLaunched` is a one-shot flag: forwarded opens
    // and later UI opens never re-autoplay (`ShowMe` only calls
    // `OpenFile`). An empty `.mcr` skips the launch — C#'s `Replay`
    // no-ops on an empty list but still hides the window, which would
    // strand the app; we keep the window.
    let autoplay_launched = launch.autoplay && !state.borrow().collection().is_empty();

    let refresh = Rc::new(Cell::new(true));
    let rows_sync = Rc::new(RefCell::new(RowsSync::default()));
    // Set by every mutation-capable action so `refresh_window` knows the
    // O(n) row rebuild is required (see `refresh_window` / zau).
    let rows_stale = Rc::new(Cell::new(true));

    // Dialog context shared by every shell closure — see
    // `dialog_shell.rs` for the full `MenuOutcome` dispatch.
    let ctx = ShellCtx::new(
        Rc::clone(&state),
        recorder.clone(),
        Rc::clone(&refresh),
        &window,
        launch.autoclose,
        Rc::clone(&rows_stale),
    );
    ctx.pending_autoplay.set(autoplay_launched);

    // `MainForm_FormClosing` — the OS close paths (red button,
    // Cmd+Q, Alt+F4, WM_CLOSE) all funnel through winit's
    // `CloseRequested`, which Slint surfaces as `on_close_requested`.
    // A dirty document gets the same Yes/No/Cancel save prompt as
    // `file.exit`; allowing the close also quits the event loop —
    // `window.run()` alone does not exit when the last window hides.
    {
        let ctx = ctx.clone();
        let weak_win = window.as_weak();
        // `_bAutoClose` gates the FormClosing geometry write.
        let autoclose = launch.autoclose;
        window.window().on_close_requested(move || {
            guard_ui_callback(|| {
                let Some(win) = weak_win.upgrade() else {
                    return slint::CloseRequestResponse::KeepWindowShown;
                };
                let win_window = win.window();
                if dialog_shell::close_app(&ctx, win_window, autoclose) {
                    slint::CloseRequestResponse::HideWindow
                } else {
                    slint::CloseRequestResponse::KeepWindowShown
                }
            })
            // A panic keeps the window up rather than losing the close.
            .unwrap_or(slint::CloseRequestResponse::KeepWindowShown)
        });
    }

    // Custom caption buttons (no-frame chrome): minimize/maximize/close
    // map to the same winit calls the OS caption buttons would make;
    // close funnels through the same `close_app` dirty-save gate as
    // `on_close_requested`.
    //
    // `saved_caption_rect` remembers the pre-maximize frame: winit's
    // unzoom restores `standardFrame`, which on borderless windows
    // clamps to the minimum size instead of the previous rect.
    let saved_caption_rect = Rc::new(std::cell::RefCell::new(
        None::<(slint::PhysicalPosition, slint::PhysicalSize)>,
    ));
    {
        let weak_cap = window.as_weak();
        window.on_caption_minimize(move || {
            guard_ui_action(|| {
                if let Some(w) = weak_cap.upgrade() {
                    w.window().set_minimized(true);
                }
            });
        });
    }
    {
        let weak_cap = window.as_weak();
        let saved = Rc::clone(&saved_caption_rect);
        window.on_caption_maximize_toggle(move || {
            guard_ui_action(|| {
                let Some(w) = weak_cap.upgrade() else { return };
                let win = w.window();
                // `is_maximized()` is unreliable on borderless NSWindows, so
                // the .slint property (fed by every toggle path) is the
                // primary source of truth; OR with the OS query for safety.
                let maximized = !(w.get_window_maximized() || win.is_maximized());
                if maximized {
                    *saved.borrow_mut() = Some((win.position(), win.size()));
                }
                win.set_maximized(maximized);
                w.set_window_maximized(maximized);
                if !maximized {
                    if let Some((pos, size)) = saved.borrow_mut().take() {
                        win.set_size(slint::WindowSize::Physical(size));
                        win.set_position(pos);
                    }
                }
            });
        });
    }
    {
        let weak_cap = window.as_weak();
        let saved = Rc::clone(&saved_caption_rect);
        window.on_caption_double_click(move || {
            guard_ui_action(|| {
                if let Some(w) = weak_cap.upgrade() {
                    let win = w.window();
                    let maximized = !(w.get_window_maximized() || win.is_maximized());
                    if maximized {
                        *saved.borrow_mut() = Some((win.position(), win.size()));
                    }
                    win.set_maximized(maximized);
                    w.set_window_maximized(maximized);
                    if !maximized {
                        if let Some((pos, size)) = saved.borrow_mut().take() {
                            win.set_size(slint::WindowSize::Physical(size));
                            win.set_position(pos);
                        }
                    }
                }
            });
        });
    }
    {
        let ctx = ctx.clone();
        let weak_cap = window.as_weak();
        let autoclose = launch.autoclose;
        window.on_caption_close(move || {
            guard_ui_action(|| {
                let Some(w) = weak_cap.upgrade() else { return };
                let win_window = w.window();
                if dialog_shell::close_app(&ctx, win_window, autoclose) {
                    let _ = win_window.hide();
                }
            });
        });
    }
    {
        let weak_cap = window.as_weak();
        window.on_caption_drag_begin(move || {
            guard_ui_action(|| {
                // Slint's WindowMoveArea threshold never fires under winit on
                // macOS, so the .slint side calls this on the first
                // move-while-pressed. Handoff to AppKit's own window drag —
                // the same call winit's `drag_window()` makes — using the
                // event currently being dispatched.
                #[cfg(target_os = "macos")]
                {
                    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
                    let Some(w) = weak_cap.upgrade() else { return };
                    let win = w.window();
                    let handle = win.window_handle();
                    let Ok(rwh) = handle.window_handle() else {
                        return;
                    };
                    let RawWindowHandle::AppKit(appkit) = rwh.as_raw() else {
                        return;
                    };
                    unsafe {
                        let view = &*(appkit.ns_view.as_ptr() as *const objc2_app_kit::NSView);
                        let Some(ns_window) = view.window() else {
                            return;
                        };
                        let Some(mtm) = objc2::MainThreadMarker::new() else {
                            return;
                        };
                        let app = objc2_app_kit::NSApplication::sharedApplication(mtm);
                        if let Some(ev) = app.currentEvent() {
                            ns_window.performWindowDragWithEvent(&ev);
                        }
                    }
                }
                #[cfg(not(target_os = "macos"))]
                let _ = &weak_cap;
            });
        });
    }
    // Borderless edge/corner resize + registered-dialog caption
    // drag/close/resize — shared with the launcher binary.
    #[cfg(target_os = "macos")]
    ui::chrome_monitor::install_caption_monitor(Some(window.window()));
    #[cfg(not(target_os = "macos"))]
    {
        let _ = &window;
    }

    // Startup gate — the reference specified's `Program.Main` shows the
    // TrialForm gate (restored in `maybe_show_startup_gate`; see
    // internal notes H22). The startup update probe stays dropped (dead
    // HTTP channel, A2).
    dialog_shell::maybe_show_startup_gate(&ctx);

    // `menu-action` — the shell's single dispatch point; every
    // `MenuOutcome` is handled by `dialog_shell`.
    {
        let state = Rc::clone(&state);
        let recorder = recorder.clone();
        let weak = window.as_weak();
        let ctx = ctx.clone();
        window.on_menu_action(move |id| {
            guard_ui_action(|| {
                let Some(_win) = weak.upgrade() else { return };
                let id = id.to_string();
                let outcome = state.borrow_mut().menu_action(&id);
                dialog_shell::sync_recorder_collection(&state, &recorder);
                dialog_shell::handle_menu_outcome(&ctx, outcome, &id);
            });
        });
    }

    // `ShortcutKeys` fallback — the configured app hotkeys keep
    // firing as menu shortcuts while the window is focused even when
    // global registration failed.
    {
        let state = Rc::clone(&state);
        window.on_chord_action(move |text, control, alt, shift, meta| {
            guard_ui_callback(|| {
                state
                    .borrow()
                    .chord_action(&text, control, alt, shift, meta)
                    .unwrap_or("")
                    .into()
            })
            .unwrap_or_default()
        });
    }

    // Toolbar buttons + caret dropdowns — same MenuOutcome dispatch as the
    // menus (`AppState::toolbar_action`/`toolbar_menu_action`).
    {
        let state = Rc::clone(&state);
        let recorder = recorder.clone();
        let weak = window.as_weak();
        let ctx = ctx.clone();
        window.on_toolbar_action(move |id| {
            guard_ui_action(|| {
                let Some(_win) = weak.upgrade() else { return };
                let id = id.to_string();
                let outcome = state.borrow_mut().toolbar_action(&id);
                dialog_shell::sync_recorder_collection(&state, &recorder);
                dialog_shell::handle_menu_outcome(&ctx, outcome, &id);
            });
        });
    }
    {
        let state = Rc::clone(&state);
        let recorder = recorder.clone();
        let weak = window.as_weak();
        let ctx = ctx.clone();
        window.on_toolbar_menu_action(move |id| {
            guard_ui_action(|| {
                let Some(_win) = weak.upgrade() else { return };
                let id = id.to_string();
                let outcome = state.borrow_mut().toolbar_menu_action(&id);
                dialog_shell::sync_recorder_collection(&state, &recorder);
                dialog_shell::handle_menu_outcome(&ctx, outcome, &id);
            });
        });
    }

    // Palette rail + Insert-menu commands (`insert-command` callback).
    {
        let state = Rc::clone(&state);
        let recorder = recorder.clone();
        let weak = window.as_weak();
        let ctx = ctx.clone();
        window.on_insert_command(move |id| {
            guard_ui_action(|| {
                let Some(_win) = weak.upgrade() else { return };
                let id = id.to_string();
                let outcome = state.borrow_mut().insert_command(&id);
                dialog_shell::sync_recorder_collection(&state, &recorder);
                dialog_shell::handle_menu_outcome(&ctx, outcome, &id);
            });
        });
    }

    // Type-ahead buffers: the desktop UI resets each dropdown's
    // incremental-search buffer when it closes. The close paths
    // that matter most (body click-away, popup close buttons,
    // title toggle) reset the `menu-*`/`context-*`/palette
    // open-state properties Slint-side, so the Slint `changed`
    // handlers report every open-state change through
    // `dropdown-open-state-changed` (on the event-loop pump,
    // before the next keystroke) and the matching buffer resets
    // — a close+reopen of the same dropdown
    // between two shell ticks restores the same identity tuple
    // and would otherwise extend the pre-close prefix. The tick
    // edge watch below stays as a backstop for closes that change
    // no open-state property (leaving menu mode via a list click).
    let menu_type_buf = Rc::new(RefCell::new(MenuTypeAhead::new()));
    let context_type_buf = Rc::new(RefCell::new(ContextTypeAhead::new()));
    let popup_type_buf = Rc::new(RefCell::new(PopupTypeAhead::new()));
    {
        let menu_type_buf = Rc::clone(&menu_type_buf);
        let context_type_buf = Rc::clone(&context_type_buf);
        let popup_type_buf = Rc::clone(&popup_type_buf);
        // Surface codes are part of the .slint/Rust contract:
        // 0 = menu strip, 1 = context menu, 2 = toolbar popups.
        window.on_dropdown_open_state_changed(move |surface| {
            guard_ui_action(|| match surface {
                0 => menu_type_buf.borrow_mut().reset(),
                1 => context_type_buf.borrow_mut().reset(),
                2 => popup_type_buf.borrow_mut().reset(),
                _ => {}
            });
        });
    }

    // MenuStrip keyboard navigation: Alt/F10
    // toggles menu mode, arrows move the highlight skipping
    // sep/invisible/disabled rows, Enter dispatches the selected item
    // through the same `menu-action`/`insert-command` callbacks a click
    // would, Esc closes innermost-first. The state machine is
    // `ui::menu_nav`; this block only gathers the `menu-items-*` models,
    // applies the resulting `menu-*` properties and fires activation.
    {
        let weak = window.as_weak();
        let type_buf = Rc::clone(&menu_type_buf);
        window.on_menu_nav_key(move |code| {
            guard_ui_action(|| {
                let Some(win) = weak.upgrade() else { return };
                let Some(key) = ui::menu_nav::NavKey::from_code(code) else {
                    return;
                };
                let (st, menus, mid, leaf) = gather_menu_nav_ctx(&win);
                let ctx = ui::menu_nav::NavCtx {
                    menus: &menus,
                    mid: &mid,
                    leaf: &leaf,
                };
                // Space during a live type-ahead search crosses
                // the blank inside a label ("Play from cursor")
                // instead of activating the highlighted row
                // mid-search; with no live search it falls
                // through to the activation below unchanged.
                if key == ui::menu_nav::NavKey::Space {
                    let identity = (st.open_index, st.sub1, st.sub2);
                    if let Some(needle) = type_buf
                        .borrow_mut()
                        .extend_with_space(identity, std::time::Instant::now())
                    {
                        let ns = ui::menu_nav::type_ahead(&st, &needle, &ctx);
                        push_menu_nav_state(&win, &ns);
                        bump_nav_reveal(&win);
                        return;
                    }
                }
                // Any navigation key (arrows/Home/End/Page keys,
                // Esc, Enter/Space, Alt/F10) ends the current
                // incremental search: the next typed letter starts
                // a fresh prefix from wherever the highlight now
                // sits, instead of extending the pre-move prefix
                // and jumping back. Synchronous — the open-state
                // reset never fires for Up/Down within one dropdown.
                type_buf.borrow_mut().reset();
                let res = ui::menu_nav::nav_key(&st, key, &ctx);
                push_menu_nav_state(&win, &res.state);
                bump_nav_reveal(&win);
                // Enter on a leaf fires the same callback a click would —
                // `invoke_*` runs the `on_menu_action`/`on_insert_command`
                // handlers registered above.
                if let Some((action, kind)) = res.activate {
                    if kind == 0 {
                        win.invoke_menu_action(action.into());
                    } else {
                        win.invoke_insert_command(action.into());
                    }
                }
            });
        });
    }
    {
        let weak = window.as_weak();
        // Incremental-search buffer: resets after a 1s pause, on
        // any nav key, and when the open dropdown/submenu changes;
        // a repeated final char restarts it so "sss" cycles
        // S-items like the desktop UI. Menu-close/reopen resets
        // via `dropdown-open-state-changed` (see `menu_type_buf`
        // above).
        let type_buf = Rc::clone(&menu_type_buf);
        window.on_menu_nav_char(move |text| {
            guard_ui_callback(|| {
                let Some(win) = weak.upgrade() else {
                    return false;
                };
                let (st, menus, mid, leaf) = gather_menu_nav_ctx(&win);
                let identity = (st.open_index, st.sub1, st.sub2);
                let Some(needle) =
                    type_buf
                        .borrow_mut()
                        .push(&text, identity, std::time::Instant::now())
                else {
                    return false;
                };
                let ctx = ui::menu_nav::NavCtx {
                    menus: &menus,
                    mid: &mid,
                    leaf: &leaf,
                };
                let ns = ui::menu_nav::type_ahead(&st, &needle, &ctx);
                push_menu_nav_state(&win, &ns);
                bump_nav_reveal(&win);
                true
            })
            .unwrap_or(false)
        });
    }

    // ContextMenuStrip keyboard navigation (the desktop UI `lstContextMenu`):
    // arrows move the highlight skipping separators/disabled rows,
    // Right/Enter opens submenus, Left/Esc close innermost-first then
    // dismiss, Enter on a leaf fires `context-menu-action` (the same
    // callback a click uses — `is_edit_action` routes edit.* vs insert
    // ids inside `on_context_menu_action`). The state machine is
    // `ui::context_nav`; this block only gathers the `context-menu-items`
    // model, applies the resulting `context-nav-*` properties and fires
    // activation/dismissal.
    {
        let weak = window.as_weak();
        let type_buf = Rc::clone(&context_type_buf);
        window.on_context_nav_key(move |code| {
            guard_ui_action(|| {
                let Some(win) = weak.upgrade() else { return };
                let Some(key) = ui::menu_nav::NavKey::from_code(code) else {
                    return;
                };
                let (st, top, sub, leaf) = gather_context_nav_ctx(&win);
                let ctx = ui::context_nav::ContextNavCtx {
                    top: &top,
                    sub: &sub,
                    leaf: &leaf,
                };
                // Space during a live type-ahead search crosses
                // the blank inside a label instead of activating
                // mid-search, like the main menu; with no live
                // search it activates below unchanged.
                if key == ui::menu_nav::NavKey::Space {
                    if let Some(needle) = type_buf
                        .borrow_mut()
                        .extend_with_space((st.sub1, st.sub2), std::time::Instant::now())
                    {
                        let ns = ui::context_nav::type_ahead(&st, &needle, &ctx);
                        push_context_nav_state(&win, &ns);
                        bump_nav_reveal(&win);
                        return;
                    }
                }
                // Any navigation key ends the current incremental
                // search, like the main menu: the next typed letter
                // starts a fresh prefix from wherever the highlight
                // now sits instead of extending the pre-move prefix.
                type_buf.borrow_mut().reset();
                let res = ui::context_nav::nav_key(&st, key, &ctx);
                push_context_nav_state(&win, &res.state);
                bump_nav_reveal(&win);
                if res.dismiss {
                    win.set_context_menu_visible(false);
                }
                // Enter on a leaf fires the same callback a click would —
                // `invoke_*` runs the `on_context_menu_action` handler
                // registered below.
                if let Some(action) = res.activate {
                    win.set_context_menu_visible(false);
                    win.invoke_context_menu_action(action.into());
                }
            });
        });
    }
    {
        let weak = window.as_weak();
        // Keyboard-opened ContextMenuStrip (Shift+F10 / Menu key):
        // the desktop UI highlights the first selectable item on open; the
        // mouse path leaves `sel_top` at -1. Seed it here — the slint
        // open handler already reset the rest of the nav state.
        window.on_context_menu_kb_opened(move || {
            guard_ui_action(|| {
                let Some(win) = weak.upgrade() else { return };
                let items = win.get_context_menu_items();
                let top = ui::context_nav::top_rows(&items);
                win.set_context_nav_sel_top(ui::context_nav::first_sel(&top));
            });
        });
    }
    {
        let weak = window.as_weak();
        // Incremental-search buffer, shared semantics with the main
        // menu (`TypeAheadBuffer`): printable Unicode text, resets
        // after a 1s pause, on any nav key, and when the open
        // submenu changes; a repeated final char restarts it so
        // "sss" cycles S-items like the desktop UI. Menu-close reset
        // also happens in the shell tick (see `context_type_buf`
        // above).
        let type_buf = Rc::clone(&context_type_buf);
        window.on_context_nav_char(move |text| {
            guard_ui_callback(|| {
                let Some(win) = weak.upgrade() else {
                    return false;
                };
                let (st, top, sub, leaf) = gather_context_nav_ctx(&win);
                let identity = (st.sub1, st.sub2);
                let Some(needle) =
                    type_buf
                        .borrow_mut()
                        .push(&text, identity, std::time::Instant::now())
                else {
                    return false;
                };
                let ctx = ui::context_nav::ContextNavCtx {
                    top: &top,
                    sub: &sub,
                    leaf: &leaf,
                };
                let ns = ui::context_nav::type_ahead(&st, &needle, &ctx);
                push_context_nav_state(&win, &ns);
                bump_nav_reveal(&win);
                true
            })
            .unwrap_or(false)
        });
    }

    // ToolStripDropDown keyboard navigation for the three popup
    // surfaces (the desktop UI dropdowns own the keyboard modally while open):
    // arrows move the highlight skipping disabled rows/separators,
    // Enter fires the same callback a click would
    // (`toolbar-menu-action` for caret items, `insert-command` for
    // palette/overflow items), Right opens overflow submenus, Left
    // returns an overflow-opened PalettePopup to its parent, Esc
    // closes. The state machine is `ui::popup_nav`; this block only
    // gathers the row models, applies the resulting `*-hl`/open-state
    // properties and fires activation.
    {
        let weak = window.as_weak();
        let type_buf = Rc::clone(&popup_type_buf);
        window.on_popup_nav_key(move |code| {
            guard_ui_action(|| {
                let Some(win) = weak.upgrade() else { return };
                let Some(key) = ui::menu_nav::NavKey::from_code(code) else {
                    return;
                };
                let Some((surface, rows, hl, from_overflow)) = gather_popup_nav(&win) else {
                    type_buf.borrow_mut().reset();
                    return;
                };
                // Space during a live type-ahead search crosses
                // the blank inside a label instead of activating
                // mid-search, like the main menu; with no live
                // search it activates below unchanged.
                if key == ui::menu_nav::NavKey::Space {
                    let identity = (
                        win.get_open_menu(),
                        win.get_palette_open_index(),
                        win.get_palette_overflow_open(),
                    );
                    if let Some(needle) = type_buf
                        .borrow_mut()
                        .extend_with_space(identity, std::time::Instant::now())
                    {
                        let nav = ui::popup_nav::PopupNav {
                            surface,
                            rows: &rows,
                            highlight: hl,
                            from_overflow,
                        };
                        let hl = ui::popup_nav::type_ahead(&nav, &needle);
                        push_popup_hl(&win, surface, hl);
                        return;
                    }
                }
                // Any navigation key ends the current incremental
                // search, like the main menu: the next typed letter
                // starts a fresh prefix from wherever the highlight
                // now sits instead of extending the pre-move prefix.
                type_buf.borrow_mut().reset();
                // The palette-open index is needed again for Left's
                // overflow-restore (find the row owning the submenu).
                let pal_idx = win.get_palette_open_index();
                let nav = ui::popup_nav::PopupNav {
                    surface,
                    rows: &rows,
                    highlight: hl,
                    from_overflow,
                };
                let res = ui::popup_nav::nav_key(&nav, key);
                push_popup_hl(&win, surface, res.highlight);
                if res.close {
                    close_popup(&win, surface);
                    // Closing resets the whole popup nav state — and,
                    // like the slint click-catchers, ends keyboard menu
                    // mode (`menu-kb`/`menu-sel-*`/`menu-sub*`).
                    win.set_caret_hl(-1);
                    win.set_palette_hl(-1);
                    win.set_overflow_hl(-1);
                    win.set_palette_popup_from_overflow(false);
                    if win.get_menu_kb() {
                        win.set_menu_kb(false);
                        win.set_menu_sel_top(-1);
                        win.set_menu_sel_drop(-1);
                        win.set_menu_sel_mid(-1);
                        win.set_menu_sel_leaf(-1);
                        win.set_menu_sub1(-1);
                        win.set_menu_sub2(-1);
                    }
                }
                if res.restore_overflow {
                    // Left inside an overflow-opened PalettePopup: reopen the
                    // "»" dropdown and highlight the row that owns the
                    // submenu (the desktop UI parent-dropdown rule).
                    let entries = win.get_palette_overflow_entries();
                    let mut idx = -1;
                    for i in 0..entries.row_count() {
                        if let Some(e) = entries.row_data(i) {
                            if e.spec_index == pal_idx {
                                idx = i as i32;
                                break;
                            }
                        }
                    }
                    win.set_palette_open_index(-1);
                    win.set_palette_hl(-1);
                    win.set_palette_popup_from_overflow(false);
                    win.set_palette_overflow_open(true);
                    win.set_overflow_hl(idx);
                }
                if let Some(spec) = res.open_submenu {
                    // Same transition as the slint `open-submenu` callback:
                    // PalettePopup anchored at the "»" button's y, overflow
                    // closed, Left able to return here. Unlike the mouse
                    // path (which starts at -1), a KEYBOARD-opened submenu
                    // highlights its first selectable child — the desktop UI
                    // selects the first item on keyboard open.
                    win.set_palette_open_index(spec);
                    win.set_palette_open_y(win.get_palette_overflow_y());
                    win.set_palette_overflow_open(false);
                    win.set_palette_hl(first_palette_child(&win, spec));
                    win.set_overflow_hl(-1);
                    win.set_palette_popup_from_overflow(true);
                }
                // Enter on a leaf fires the same callback a click would —
                // `invoke_*` runs the `on_toolbar_menu_action` /
                // `on_insert_command` handlers registered above.
                match res.activate {
                    Some(ui::popup_nav::Activate::Caret(action)) => {
                        win.set_open_menu(-1);
                        win.set_caret_hl(-1);
                        win.invoke_toolbar_menu_action(action.into());
                    }
                    Some(ui::popup_nav::Activate::Insert(action)) => {
                        win.invoke_insert_command(action.into());
                    }
                    None => {}
                }
            });
        });
    }
    {
        let weak = window.as_weak();
        // Incremental-search buffer, shared semantics with the main
        // menu (`TypeAheadBuffer`): printable Unicode text, resets
        // after a 1s pause, on any nav key, and when the open popup
        // changes; a repeated final char restarts it so "sss"
        // cycles S-items like the desktop UI. Popup-close/reopen
        // resets via `dropdown-open-state-changed` (see
        // `popup_type_buf` above).
        let type_buf = Rc::clone(&popup_type_buf);
        window.on_popup_nav_char(move |text| {
            guard_ui_callback(|| {
                let Some(win) = weak.upgrade() else {
                    return false;
                };
                // Gather first: with no popup open the key falls
                // through and must not pollute the buffer.
                let Some((surface, rows, hl, from_overflow)) = gather_popup_nav(&win) else {
                    return false;
                };
                let identity = (
                    win.get_open_menu(),
                    win.get_palette_open_index(),
                    win.get_palette_overflow_open(),
                );
                let Some(needle) =
                    type_buf
                        .borrow_mut()
                        .push(&text, identity, std::time::Instant::now())
                else {
                    return false;
                };
                let nav = ui::popup_nav::PopupNav {
                    surface,
                    rows: &rows,
                    highlight: hl,
                    from_overflow,
                };
                let hl = ui::popup_nav::type_ahead(&nav, &needle);
                push_popup_hl(&win, surface, hl);
                true
            })
            .unwrap_or(false)
        });
    }

    // Right-click context menu — `"edit.*"` ids reuse the Edit-menu
    // handlers; insert_spec ids go through `insert-command`.
    {
        let state = Rc::clone(&state);
        let recorder = recorder.clone();
        let weak = window.as_weak();
        let ctx = ctx.clone();
        window.on_context_menu_action(move |id| {
            guard_ui_action(|| {
                let Some(_win) = weak.upgrade() else { return };
                let id = id.to_string();
                let outcome = if ui::context_menu::is_edit_action(&id) {
                    state.borrow_mut().menu_action(&id)
                } else {
                    state.borrow_mut().insert_command(&id)
                };
                dialog_shell::sync_recorder_collection(&state, &recorder);
                dialog_shell::handle_menu_outcome(&ctx, outcome, &id);
            });
        });
    }

    // Command list: selection / activate / delete. Selection state lives
    // in AppState; `refresh_window` re-flags the rows from `state.selection()`.
    {
        let state = Rc::clone(&state);
        let refresh = Rc::clone(&refresh);
        let weak = window.as_weak();
        window.on_command_selection_changed(move |i, c, s| {
            guard_ui_action(|| {
                let Some(_win) = weak.upgrade() else { return };
                state.borrow_mut().on_selection_changed(i as usize, c, s);
                refresh.set(true);
            });
        });
    }
    {
        // Click on an already-selected row: FocusedItem moves without a
        // selection change — keeps insert-at-cursor / arrow nav / the
        // shift-anchor tracking the clicked row like C#.
        let state = Rc::clone(&state);
        let refresh = Rc::clone(&refresh);
        let weak = window.as_weak();
        window.on_command_focus_changed(move |i| {
            guard_ui_action(|| {
                let Some(_win) = weak.upgrade() else { return };
                state.borrow_mut().on_focus_changed(i as usize);
                refresh.set(true);
            });
        });
    }
    {
        // Marquee (selection rectangle) drag from the empty client
        // area: snapshot on mouse-down, live range updates, release
        // keeps, Escape restores — all in AppState.
        let (s1, s2, s3, s4) = (
            Rc::clone(&state),
            Rc::clone(&state),
            Rc::clone(&state),
            Rc::clone(&state),
        );
        let (r1, r2) = (Rc::clone(&refresh), Rc::clone(&refresh));
        window.on_command_marquee_started(move || {
            guard_ui_action(|| {
                s1.borrow_mut().on_marquee_started();
            });
        });
        let weak = window.as_weak();
        window.on_command_marquee_changed(move |f, l, a| {
            guard_ui_action(|| {
                let Some(_win) = weak.upgrade() else { return };
                s2.borrow_mut().on_marquee_changed(f, l, a);
                r1.set(true);
            });
        });
        window.on_command_marquee_finished(move || {
            guard_ui_action(|| {
                s3.borrow_mut().on_marquee_finished();
            });
        });
        let weak = window.as_weak();
        window.on_command_marquee_cancelled(move || {
            guard_ui_action(|| {
                let Some(_win) = weak.upgrade() else { return };
                s4.borrow_mut().on_marquee_cancelled();
                r2.set(true);
            });
        });
    }
    {
        let state = Rc::clone(&state);
        let recorder = recorder.clone();
        let weak = window.as_weak();
        let ctx = ctx.clone();
        window.on_command_activate(move |i| {
            guard_ui_action(|| {
                let Some(_win) = weak.upgrade() else { return };
                let id = "command.activate".to_string();
                let outcome = state.borrow_mut().activate_command(i as usize);
                dialog_shell::sync_recorder_collection(&state, &recorder);
                dialog_shell::handle_menu_outcome(&ctx, outcome, &id);
            });
        });
    }
    // `command-navigate-request` — native ListView arrow/Page/Home/End
    // navigation (the desktop UI moves focus+selection; Ctrl/Shift modify).
    {
        let state = Rc::clone(&state);
        let refresh = Rc::clone(&refresh);
        let weak = window.as_weak();
        window.on_command_navigate_request(move |key, mods, page, top| {
            guard_ui_action(|| {
                let Some(_win) = weak.upgrade() else { return };
                let mut s = state.borrow_mut();
                s.navigate_key(key, mods, page, top);
                // Native ListView keeps the focused row visible on arrow/Page/
                // Home/End navigation (implicit EnsureVisible).
                if let Some(i) = s.current_index() {
                    s.request_ensure_visible(i);
                }
                refresh.set(true);
            });
        });
    }
    // `command-space-request` — ListView VK_SPACE selection toggle on
    // the focused row (comctl32 LISTVIEW_KeySelection).
    {
        let state = Rc::clone(&state);
        let refresh = Rc::clone(&refresh);
        let weak = window.as_weak();
        window.on_command_space_request(move |mods| {
            guard_ui_action(|| {
                let Some(_win) = weak.upgrade() else { return };
                let mut s = state.borrow_mut();
                s.space_key(mods);
                // comctl32 calls EnsureVisible after the key selection.
                if let Some(i) = s.current_index() {
                    s.request_ensure_visible(i);
                }
                refresh.set(true);
            });
        });
    }
    // `command-type-ahead` — ListView incremental search on the command
    // list; returns whether the key text was printable (Slint accepts
    // the event only then, so named keys still reach KeyBindings).
    {
        let state = Rc::clone(&state);
        let refresh = Rc::clone(&refresh);
        let weak = window.as_weak();
        window.on_command_type_ahead(move |text| {
            guard_ui_callback(|| {
                let Some(_win) = weak.upgrade() else {
                    return false;
                };
                let mut s = state.borrow_mut();
                let consumed = s.type_ahead(&text);
                if consumed {
                    // Type-ahead jumps the focused item — keep it visible.
                    if let Some(i) = s.current_index() {
                        s.request_ensure_visible(i);
                    }
                    refresh.set(true);
                }
                consumed
            })
            .unwrap_or(false)
        });
    }
    {
        let state = Rc::clone(&state);
        let recorder = recorder.clone();
        let refresh = Rc::clone(&refresh);
        let rows_stale = Rc::clone(&rows_stale);
        let weak = window.as_weak();
        window.on_command_delete_request(move || {
            guard_ui_action(|| {
                let Some(_win) = weak.upgrade() else { return };
                state.borrow_mut().delete_selected(false);
                dialog_shell::sync_recorder_collection(&state, &recorder);
                rows_stale.set(true);
                refresh.set(true);
            });
        });
    }
    // `command-drag-drop` — `listCommands_DragDrop`: reorder the selected
    // rows. Does NOT set dirty (C# quirk) and bypasses the undo engine.
    {
        let state = Rc::clone(&state);
        let recorder = recorder.clone();
        let refresh = Rc::clone(&refresh);
        let rows_stale = Rc::clone(&rows_stale);
        let weak = window.as_weak();
        window.on_command_drag_drop(move |row, after| {
            guard_ui_action(|| {
                let Some(_win) = weak.upgrade() else { return };
                state.borrow_mut().reorder_drag(row, after);
                dialog_shell::sync_recorder_collection(&state, &recorder);
                rows_stale.set(true);
                refresh.set(true);
            });
        });
    }

    // `/sched` — `MainForm_Shown` runs `shedulerToolStripMenuItem_Click`
    // whenever the switch is present, with or without a `.mcr` arg. The
    // menu path applies the specified guards (unsaved/Untitled -> error message).
    // `sched_timer`/`tick` are bound in this scope so they outlive
    // `window.run()` — dropping a `Timer` cancels it.
    let sched_timer = launch.scheduler.then(|| {
        let state = Rc::clone(&state);
        let weak = window.as_weak();
        let ctx = ctx.clone();
        // `MainForm_Shown`: the modal `WelcomeForm.ShowDialog` returns
        // BEFORE `shedulerToolStripMenuItem_Click` runs — a repeated
        // timer waits for the (modeless) Welcome dialog to close, then
        // fires exactly once and DISARMS itself — the specified click handler
        // is a one-shot, not a perpetual poll. It must equally wait
        // out the startup Trial gate (a counted modal sheet that
        // precedes `MainForm`): firing while the gate is up would be
        // refused by the modal dispatch guard and, the timer having
        // disarmed, an unlicensed `/sched` launch would silently lose
        // the scheduler dialog (`AppState::sched_launch_deferred`).
        let slot = Rc::new(std::cell::RefCell::new(None::<slint::Timer>));
        {
            let slot_cb = Rc::clone(&slot);
            let timer = slint::Timer::default();
            timer.start(slint::TimerMode::Repeated, SHELL_TICK * 4, move || {
                guard_ui_action(|| {
                    if dialog_shell::blocking_dialog_open()
                        || state
                            .borrow_mut()
                            .sched_launch_deferred(dialog_shell::welcome_dialog_open())
                    {
                        return;
                    }
                    // Disarm before running the action so a re-entrant
                    // tick can't double-fire. `stop()` (not `take()`)
                    // keeps the `Timer` handle alive — dropping a timer
                    // from inside its own callback is not guaranteed
                    // safe by i-slint.
                    if let Some(t) = slot_cb.borrow().as_ref() {
                        t.stop();
                    }
                    let Some(_win) = weak.upgrade() else { return };
                    let outcome = state.borrow_mut().menu_action("tools.schedule");
                    dialog_shell::handle_menu_outcome(&ctx, outcome, "tools.schedule");
                });
            });
            *slot.borrow_mut() = Some(timer);
        }
        slot
    });

    // OS file drag-and-drop onto the main window (`file_drop`): the
    // platform delivery queues batches here; the shell tick arms it
    // (retrying until the native window exists) and drains.
    let drop_queue = ui::file_drop::new_drop_queue();

    // Shell tick: drain second-instance requests + playback UiRequests,
    // detect the playback-finished edge (autoclose exit / window re-show)
    // and apply pending window refreshes — all on the UI thread.
    let tick = {
        let state = Rc::clone(&state);
        let recorder = recorder.clone();
        let refresh = Rc::clone(&refresh);
        let rows_sync = Rc::clone(&rows_sync);
        let rows_stale = Rc::clone(&rows_stale);
        let weak = window.as_weak();
        let ctx = ctx.clone();
        let drop_queue = drop_queue.clone();
        let autoclose = launch.autoclose;
        // Type-ahead buffers for the open->closed edge reset (see the
        // `*_type_buf` declarations above the nav callbacks).
        let menu_type_buf = Rc::clone(&menu_type_buf);
        let context_type_buf = Rc::clone(&context_type_buf);
        let popup_type_buf = Rc::clone(&popup_type_buf);
        // Startup-maximize seeds the un-maximize restore rect (W3-M7) —
        // see the `start_maximized` branch in the geometry block below.
        let saved_caption_rect = Rc::clone(&saved_caption_rect);
        // `_bAutoPlayAlreadyLaunched` is one-shot: `frmPlay_PlaybackFinished`
        // resets it, so only the FIRST finished playback can autoclose.
        let autoplay_pending = Cell::new(autoplay_launched);
        // Reentrancy guard: `on_playback_finished` can run a modal
        // dialog (dirty-save prompt, autoclose WM_CLOSE) whose nested
        // event loop may fire this tick again while a SECOND playback
        // has already latched a new result. A nested pass defers — the
        // undrained queue stays put so the next tick retries.
        let finish_in_progress = Cell::new(false);
        let mut window_visible: Option<bool> = None;
        let mut hide_ticks = 0u32;
        let mut strip_hide_ticks = 0u32;
        let mut playback_hide_ticks = 0u32;
        let mut was_recording = false;
        // Previous-tick open states for the type-ahead close reset.
        let mut menu_open_was = false;
        let mut context_open_was = false;
        let mut popup_open_was = false;
        let mut strip_shown = false;
        let mut strip_paused: Option<bool> = None;
        let mut playback_strip_shown = false;
        let mut playback_state_pushed: Option<PlaybackStripPush> = None;
        // Strip origins persist while the strip is shown: `set_position`
        // on a not-yet-realised winit window is dropped (the OS centres
        // it instead), so re-apply every tick until the window exists.
        // The playback strip is non-movable (GripStyle=Hidden), so its
        // pin never fights a drag. The record strip's grip IS draggable
        // (UI-8, `WindowMoveArea` in record_strip.slint), so its pin is
        // released as soon as the realised window confirms the specified ctor
        // position — see the re-apply block below.
        let mut record_strip_pos: Option<(i32, i32)> = None;
        let mut playback_strip_pos: Option<(i32, i32)> = None;
        // The `PlayRecFormsOnTheRight` value each strip's pinned origin
        // was computed from. The origin is otherwise computed only on
        // the show edge, so toggling the setting in Settings while the
        // finished (non-autoclose) playback strip is still up left the
        // strip pinned to the old edge indefinitely — the same
        // stale-cache family as the strip hotkey tips. Keying the
        // re-pin on the setting VALUE (not on position) means an
        // unchanged setting never re-pins, so the record strip's grip
        // drag is never fought; a changed setting re-arms the pin,
        // which then releases again on position confirmation.
        let mut record_strip_on_right: Option<bool> = None;
        let mut playback_strip_on_right: Option<bool> = None;
        // `preferred-width/height` alone opens at min-width under winit —
        // geometry must wait for the realised window. `MainForm_Load`
        // applies StartMaximized or the saved
        // Top/Left/Width/Height; `window_handle()` only resolves once
        // winit has created the OS window, so poll it across ticks.
        let mut geometry_attempts = 0u8;
        let mut geometry_applied = false;
        // Insert-rail overflow split: the rail's `item-avail` cutoff moves
        // with window height, so rebuild the hidden-entry model + popup size
        // whenever it changes (VerticalStackWithOverflow compatibility).
        let mut last_overflow_cutoff: Option<i32> = None;
        // Last command-list rows-viewport height seen while
        // presented — the baseline a shrink is measured against
        // (see the tick's resize reveal below). `None` until the
        // first presented tick. Kept (not reset) while hidden/
        // minimised, and only compared on a presented tick, so a
        // restore at a smaller size (display change while away)
        // still reveals a row the shrink clipped instead of the
        // baseline being consumed by the hidden ticks.
        let mut last_list_viewport_h: Option<f32> = None;
        // `Screen.PrimaryScreen.Bounds` — primary display only;
        // `screen_width` is the all-monitor union edge (engine clamps).
        let last_caption_theme = std::cell::Cell::new(ui::strips::chrome_theme());
        let screen_w = recorder.host().primary_screen_width();
        let screen_h = recorder.host().primary_screen_height();
        let screen_physical = recorder.host().screen_coords_physical();
        let tick = slint::Timer::default();
        tick.start(slint::TimerMode::Repeated, SHELL_TICK, move || {
            guard_ui_action(|| {
                let Some(win) = weak.upgrade() else { return };
                // Caption chrome tracks the system theme live (throttled
                // inside) — flipping GNOME/KDE/macOS dark mode mid-session
                // recolours the caption without a restart.
                ui::strips::refresh_chrome_dark();
                let theme = ui::strips::chrome_theme();
                if last_caption_theme.get() != theme {
                    last_caption_theme.set(theme);
                    apply_main_caption_theme(&win, theme);
                    if let Some(strip) = record_strip_weak.as_ref().and_then(|w| w.upgrade()) {
                        apply_strip_hc!(&strip, theme);
                    }
                    if let Some(strip) = playback_strip_weak.as_ref().and_then(|w| w.upgrade()) {
                        apply_strip_hc!(&strip, theme);
                    }
                }
                // Backstop for the synchronous open-state reset
                // (`dropdown-open-state-changed` above): closes that
                // change no open-state property — leaving keyboard
                // menu mode via a command-list click clears only
                // `menu-kb` — still drop the buffer on the sampled
                // open->closed edge. The predicates mirror the
                // `key-pressed` gates in `main_window.slint` that
                // forward the `*-nav-char` keys.
                let menu_open = win.get_menu_open_index() >= 0 || win.get_menu_kb();
                if menu_open_was && !menu_open {
                    menu_type_buf.borrow_mut().reset();
                }
                menu_open_was = menu_open;
                let context_open = win.get_context_menu_visible();
                if context_open_was && !context_open {
                    context_type_buf.borrow_mut().reset();
                }
                context_open_was = context_open;
                let popup_open = win.get_open_menu() >= 0
                    || win.get_palette_open_index() >= 0
                    || win.get_palette_overflow_open();
                if popup_open_was && !popup_open {
                    popup_type_buf.borrow_mut().reset();
                }
                popup_open_was = popup_open;
                // Dropdown-identity resets (switching title/submenu/
                // popup while still open) happen synchronously in
                // `TypeAheadBuffer::push`, which keys the prefix to
                // the identity tuple, and on the open-state change
                // itself; a tick-side identity reset would only wipe
                // a prefix typed between the switch and the next tick.
                // `item-avail` is a float px length; the rail hides a row
                // when `bottom > item-avail`, so floor the cutoff — for
                // integer row bottoms `bottom > floor(x)` is exactly
                // `bottom > x`. round() could leave a row hidden in the
                // rail yet absent from the overflow popup.
                let cutoff_px = win.get_palette_overflow_cutoff().floor() as i32;
                if last_overflow_cutoff != Some(cutoff_px) {
                    last_overflow_cutoff = Some(cutoff_px);
                    let entries = ui::palette::palette_overflow_slint_entries(cutoff_px);
                    // The open overflow dropdown's row set just changed
                    // (window resize). The hidden set is a SUFFIX of the
                    // rail spec, so a cutoff change shifts every row
                    // index — a kept highlight would silently point at
                    // a DIFFERENT command. Reset like a fresh
                    // mouse-open dropdown (the desktop UI rebuilds the
                    // dropdown and drops the selection). The type-ahead
                    // buffer keys off the popup identity tuple, which
                    // does NOT change on a cutoff rebuild — clear it
                    // explicitly so a stale needle can't match the
                    // shifted rows.
                    if win.get_palette_overflow_open() {
                        win.set_overflow_hl(-1);
                        popup_type_buf.borrow_mut().reset();
                    }
                    win.set_palette_overflow_entries(slint::ModelRc::new(slint::VecModel::from(
                        entries,
                    )));
                    win.set_palette_overflow_height(
                        ui::palette::palette_overflow_height(cutoff_px) as f32,
                    );
                    win.set_palette_overflow_width(
                        ui::palette::palette_overflow_width(cutoff_px) as f32
                    );
                }
                if !geometry_applied {
                    geometry_attempts += 1;
                    let handle = win.window().window_handle();
                    if handle.window_handle().is_ok() {
                        apply_startup_geometry(
                            win.window(),
                            &startup_settings,
                            screen_w,
                            screen_h,
                            screen_physical,
                        );
                        if startup_settings.start_maximized {
                            // `WindowState = Maximized` in
                            // `MainForm_Load`
                            // leaves the desktop UI `RestoreBounds` = the
                            // designer-normal rect — `ClientSize
                            // 1476x1172`, i.e.
                            // `DESIGNER_WINDOW_LOGICAL` here — NOT the
                            // stored Top/Left/W/H (untouched while
                            // maximized, the specification).
                            // Size the window to that rect and seed
                            // `saved_caption_rect` BEFORE maximizing so
                            // the caption un-maximize path restores it
                            // instead of falling back to winit's
                            // min-clamped `standardFrame` (W3-M7). The
                            // position stays whatever the OS assigned at
                            // realize time — C#'s `WindowsDefaultLocation`
                            // is equally OS-chosen.
                            let sf = win.window().scale_factor();
                            let pos = win.window().position();
                            let size = slint::PhysicalSize::new(
                                (DESIGNER_WINDOW_LOGICAL.0 * sf) as u32,
                                (DESIGNER_WINDOW_LOGICAL.1 * sf) as u32,
                            );
                            win.window().set_size(slint::WindowSize::Physical(size));
                            *saved_caption_rect.borrow_mut() = Some((pos, size));
                            win.window().set_maximized(true);
                            win.set_window_maximized(true);
                        }
                        geometry_applied = true;
                    } else if geometry_attempts >= 40 {
                        // Never realised — fall back to the autoscaled
                        // designer ClientSize (~0.667x) so the window is
                        // still usable.
                        win.window()
                            .set_size(slint::WindowSize::Logical(slint::LogicalSize::new(
                                DESIGNER_WINDOW_LOGICAL.0,
                                DESIGNER_WINDOW_LOGICAL.1,
                            )));
                        geometry_applied = true;
                    }
                }

                // A blocking native dialog (dirty-exit/discard/
                // overwrite prompt, file picker) is awaiting an
                // answer: this tick is running inside its modal
                // loop. Defer every drain that could replace the
                // document or stack a second prompt until it
                // closes — the queues stay untouched and retry on
                // the next tick, so a forwarded open/drop/reload
                // is delayed, never dropped, and the pending
                // answer can only apply to the document it was
                // prompted about.
                let blocking_dialog = dialog_shell::blocking_dialog_open();

                // Second-instance requests (`ShowMe`). Deferred —
                // never dropped, the queue is left untouched — while
                // a blocking native dialog is awaiting an answer or
                // the Welcome dialog is up: opening behind Welcome
                // lets its Record/recent choices overwrite the file
                // the user just double-clicked, and a dirty-gate
                // prompt under its sheet could be unreachable. The
                // Finder open-documents drain below defers for the
                // same reason; a forwarded open is the same
                // OS-delivered open on the other platforms. Edit
                // dialogs and transport do NOT defer: a forwarded
                // load there is the established behaviour (see
                // `AppState::open_file`). A queued forwarded
                // `/sched` is the exception: its scheduler dispatch
                // is refused behind a counted modal dialog, so it
                // waits for the dialog to close instead of being
                // drained and dropped.
                let scheduler_blocked = pending
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .iter()
                    .any(|req| req.scheduler)
                    && state.borrow_mut().pending_dialog_blocks();
                let reqs: Vec<eng::ShowMeRequest> = if !should_drain_show_me(
                    blocking_dialog,
                    dialog_shell::welcome_dialog_open(),
                    scheduler_blocked,
                ) {
                    Vec::new()
                } else {
                    pending
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .drain(..)
                        .collect()
                };
                // `LastOpenFile` is last-writer-wins: N rapid second
                // instances each broadcast WM_SHOWME, and EVERY handler
                // reads the registry value at handle time — i.e. the
                // LAST forwarded path, N times. Our queued requests are
                // the broadcasts; resolve each against the newest one.
                if let Some(latest) = reqs.last() {
                    for _ in &reqs {
                        handle_show_me(latest.clone(), &ctx, &win);
                    }
                }

                // OS file drop onto the main window: arm delivery
                // (idempotent; retries until the native window exists)
                // and drain queued batches. A drop is user input to
                // this window, so unlike the programmatic `ShowMe`
                // open it is refused while a modal dialog disables
                // the owner or transport is live — with a notice, so
                // the gesture is never silently swallowed.
                ui::file_drop::try_install_file_drop(win.window(), &drop_queue);
                for drop in if blocking_dialog {
                    Vec::new()
                } else {
                    ui::file_drop::drain_drops(&drop_queue)
                } {
                    let extra = ui::file_drop::overflow_notice(drop.overflow)
                        .into_iter()
                        .collect();
                    handle_file_drop(drop.paths, extra, &ctx);
                }

                // macOS Finder open-documents (double-clicked `.mcr`
                // in the bundled `.app`): same open path as a file
                // drop, but DEFERRED while a modal dialog (startup
                // Trial gate, Welcome, an edit dialog) or transport
                // is live — a Finder open is not a gesture on this
                // window, so refusing it with a notice would lose
                // the file the user just double-clicked. The batch
                // stays queued and retries on later ticks.
                if !blocking_dialog
                    && ui::open_documents::has_pending_open_documents()
                    && ui::open_documents::should_drain_open_documents(
                        ctx.state.borrow_mut().pending_dialog_blocks(),
                        dialog_shell::welcome_dialog_open(),
                        ctx.recorder.is_playing() || ctx.recorder.is_recording(),
                    )
                {
                    for batch in ui::open_documents::drain_open_documents() {
                        handle_file_drop(batch.paths, batch.skipped, &ctx);
                    }
                }

                // `.mcr` file watcher (`InitFileSystemWatcher`): each queued
                // external change gets the specified "Reload?" Yes/No; Yes reloads
                // the *current* file — "Untitled" after New no-ops like the
                // `File.Exists("Untitled")` check. The prompt is DEFERRED
                // (the queue is left untouched) while a modal dialog, the
                // Welcome dialog, or playback/recording is live — a Yes
                // would reload the document under the open dialog or swap
                // the recorder collection under the running macro; it
                // fires on a later tick once the blocker clears.
                let file_watch_events = if !blocking_dialog
                    && ui::file_watch::should_prompt_file_watch(
                        ctx.state.borrow_mut().pending_dialog_blocks(),
                        dialog_shell::welcome_dialog_open(),
                        ctx.recorder.is_playing() || ctx.recorder.is_recording(),
                    ) {
                    ctx.state.borrow().take_file_watch_events()
                } else {
                    Vec::new()
                };
                for changed in file_watch_events {
                    // Snapshot the bytes being declined about, so a
                    // late duplicate event for this same change does
                    // not prompt again after a No (a newer overwrite
                    // during the prompt queues afresh regardless).
                    // Bounded like the macro loader: a watched path
                    // swapped for a FIFO/device or grown past the
                    // cap must not hang/OOM the tick just to snapshot
                    // bytes for the No answer.
                    let declined_bytes = ui::file_watch::read_macro_bytes_capped(&changed);
                    // FSW handler: `MessageBox.Show(text, "Reload",
                    // YesNo)` — no icon (w8-error-ux B1). Read the
                    // dirty state at prompt time (the prompt may have
                    // been deferred while edits landed): a Yes
                    // reloads over unsaved changes, so the wording
                    // must warn about that loss; No keeps them.
                    let (dirty, has_current_file) = {
                        let state = ctx.state.borrow();
                        (state.dirty(), state.file_path().is_some())
                    };
                    // Unsolicited prompt: when Yes would discard
                    // unsaved changes, Enter defaults to No so a
                    // keystroke meant for the editor cannot throw
                    // the edits away (see `reload_prompt_default_no`).
                    let reload = dialog_shell::native_message_box_with_default(
                        "Reload",
                        ui::file_watch::reload_prompt_message(dirty, has_current_file),
                        dialog_shell::NativeMessageIcon::None,
                        dialog_shell::NativeMessageButtons::YesNo,
                        if ui::file_watch::reload_prompt_default_no(dirty, has_current_file) {
                            dialog_shell::NativeMessageDefault::Second
                        } else {
                            dialog_shell::NativeMessageDefault::First
                        },
                    ) == dialog_shell::NativeMessageResult::Yes;
                    if !reload {
                        if let Some(bytes) = &declined_bytes {
                            ctx.state
                                .borrow_mut()
                                .note_file_watch_declined(&changed, bytes);
                        }
                    }
                    if reload {
                        let current = ctx.state.borrow().file_path().map(Path::to_path_buf);
                        if let Some(path) = current {
                            // `LoadFile` -> `ReadCommandsFromFile` throws
                            // out of the FSW handler into the unhandled-
                            // exception path; surface it like every other
                            // open path instead of dropping it silently.
                            match ctx.state.borrow_mut().open_file(&path) {
                                FileOutcome::Loaded { .. } => {
                                    dialog_shell::sync_recorder_collection_after_load(
                                        &ctx.state,
                                        &ctx.recorder,
                                    );
                                }
                                FileOutcome::ReadError(e) | FileOutcome::ParseError(e) => {
                                    openrecorder_engine::err_line!(
                                        "openrecorder: cannot reload {}: {}",
                                        ui::file_drop::path_notice_line(&path),
                                        bounded_display_line(&e)
                                    );
                                    dialog_shell::message_dialog()
                                        .set_level(rfd::MessageLevel::Error)
                                        .set_description(cannot_load_description(&path, &e))
                                        .show();
                                }
                                FileOutcome::NotFound => {}
                            }
                        }
                    }
                    // External reload swapped the collection — flag the
                    // rebuild even though the `Arc` fingerprint catches it.
                    rows_stale.set(true);
                    refresh.set(true);
                }

                // Backend warnings dialog only while the main
                // window is currently presented — visible, not
                // minimized, no modal sheet covering it (see
                // `take_ui_requests_presented`). A launch the
                // window manager starts minimized, a later
                // minimize, the transport hide during
                // recording/playback (`main_window_visible` flips
                // before this tick applies the actual hide below),
                // and an open Welcome/edit dialog all defer the
                // dialog to the restore/close tick instead of
                // floating it with no window context or stacking
                // it over the modal. Recomputed every tick, so a
                // minimize after the window was shown defers just
                // like start-minimized does.
                let main_window_presented = recorder.main_window_visible()
                    && win.window().is_visible()
                    && !win.window().is_minimized()
                    && !ui::strips::native_window_minimized(win.window())
                    && !dialog_shell::welcome_dialog_open()
                    && !ctx.state.borrow_mut().pending_dialog_blocks();

                // Playback-host UI requests — real dialogs via dialog_shell
                // (incl. the duplicate-LABEL `ShowMessage` from the playback
                // collection, `MessageBox.Show(text, "Warning", OK, 64)`).
                for req in if blocking_dialog {
                    Vec::new()
                } else {
                    recorder.take_ui_requests_presented(main_window_presented)
                } {
                    // A panic inside the request drain would unwind through
                    // the Slint tick trampoline and abort — surface it via
                    // the ExceptionForm like the top-level net does.
                    if let Err(e) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        dialog_shell::service_ui_request(&ctx, req)
                    })) {
                        // The ExceptionForm path is itself panic-capable —
                        // a second fault must not abort the remaining
                        // requests in this drain.
                        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            dialog_shell::show_exception_dialog_in_loop(&dialog_shell::panic_text(
                                &*e,
                            ));
                        }));
                    }
                }

                // Playback-finished edge: finishes latch into a queue
                // drained here in order — a fast restart (hotkey callback
                // can re-arm inside `finish_playback`, unlike C#'s
                // UI-thread `FormClosing`) must not erase an unhandled
                // result. Each result is handled exactly once.
                // Check the guard BEFORE draining — a nested tick while a
                // modal runs must leave the queue untouched for the outer
                // pass's next iteration.
                if !finish_in_progress.get() && !blocking_dialog {
                    let results = recorder.take_playback_results();
                    if !results.is_empty() {
                        finish_in_progress.set(true);
                        // Own panic guard: a panic inside `on_playback_finished`
                        // must not leave `finish_in_progress` latched — every
                        // later finish would then dedup away silently.
                        guard_ui_action(|| {
                            for (i, r) in results.into_iter().enumerate() {
                                // `_bAutoPlayAlreadyLaunched` is consumed
                                // by the FIRST `PlaybackFinished` in C# —
                                // the earliest queued finish owns it.
                                let autoplay = if i == 0 {
                                    autoplay_pending.replace(false)
                                } else {
                                    false
                                };
                                // Per-result guard: a panic mid-batch must
                                // not drop the remaining finishes' tails
                                // (selection restore, window show/hide).
                                if let Err(e) =
                                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                                        dialog_shell::on_playback_finished(
                                            &ctx,
                                            autoplay,
                                            autoclose,
                                            r.last_cmd_played,
                                            r.start_index,
                                            r.mode,
                                            &win,
                                        );
                                    }))
                                {
                                    // ExceptionForm is panic-capable —
                                    // a second fault must not drop the
                                    // remaining finishes in this batch.
                                    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(
                                        || {
                                            dialog_shell::show_exception_dialog_in_loop(
                                                &dialog_shell::panic_text(&*e),
                                            );
                                        },
                                    ));
                                }
                            }
                        });
                        finish_in_progress.set(false);
                        // Playback resolves command fields in place on
                        // the shared `Arc`s — the row fingerprint can't
                        // see those writes (zau fast path).
                        rows_stale.set(true);
                        refresh.set(true);
                    }
                }

                // Recording-finished edge: `RecorderApp` merged into its own
                // collection (`BulkAddCommands` inside `RecordForm`);
                // adopt each result into the document state — dirty flag and
                // the `AddCommands` undo entry, verbatim. Merges queue in
                // finish order (a fast restart can finish a second session
                // before this tick) and each carries its own post-merge
                // snapshot, so adopting in order applies every session's
                // undo entry exactly once.
                let merges = if blocking_dialog {
                    Vec::new()
                } else {
                    recorder.take_record_merges()
                };
                if !merges.is_empty() {
                    for info in merges {
                        state.borrow_mut().adopt_recording(
                            info.merged,
                            info.undo_index,
                            info.undo_payload,
                            info.mode,
                            info.recorded_count,
                        );
                    }
                    rows_stale.set(true);
                    refresh.set(true);
                }

                // Window visibility follows `main_window_visible` (the specified
                // `Hide()`/`Show()` around Replay) — but Slint's
                // `WindowInner::hide` calls `release_keepalive`, which posts
                // `quit_event_loop` when the LAST keepalive window hides.
                // Recording swaps main for RecordForm within one tick, so
                // every SHOW must run before every HIDE or the app exits
                // mid-transition (observed: RECORD click killed the process).
                let want_record_strip =
                    record_strip_weak.is_some() && recorder.record_strip_visible();
                let want_playback_strip =
                    playback_strip_weak.is_some() && recorder.playback_strip_visible();
                let visible = recorder.main_window_visible();

                // Show phase — strips first so their keepalive exists before
                // the main window can hide.
                if want_record_strip && !strip_shown {
                    strip_shown = true;
                    strip_paused = None;
                    if let Some(strip) = record_strip_weak.as_ref().and_then(|w| w.upgrade()) {
                        // RecordForm placement: `Top = WorkingArea.Top`,
                        // `Left = WorkingArea.Left`, and the right-edge
                        // basis is `Bounds.Width` (the specified behaviour quirk —
                        // full screen width, NOT the working-area width).
                        let s = recorder.settings();
                        // RecordForm uses `Screen.PrimaryScreen.Bounds.Width`
                        // — primary display, not the monitor union.
                        let w = recorder.host().primary_screen_width();
                        let (wa_left, wa_top, _) = ui::strips::working_area_origin_extent(w);
                        // Pre-show scale_factor can still be the 1.0
                        // default; the pin re-apply below recomputes
                        // the origin with the realised sf every tick.
                        let (x, y) = ui::strips::record_strip_origin(
                            wa_left,
                            wa_top,
                            w,
                            s.play_rec_forms_on_the_right,
                            strip.window().scale_factor(),
                            screen_physical,
                        );
                        // A press held when the strip last hid must not
                        // fire on release in this showing (no-activate
                        // strips may get no deactivation event on hide).
                        strip.invoke_cancel_presses();
                        let _ = strip.show();
                        // Position is re-applied every tick while shown —
                        // set_position before the winit window exists is
                        // dropped and the OS centres the strip instead.
                        record_strip_pos = Some((x, y));
                        record_strip_on_right = Some(s.play_rec_forms_on_the_right);
                        // The OS window only exists after show() — the
                        // creation-time install_strip_chrome retries all
                        // fired while hidden. Re-arm now that it's real.
                        ui::strips::install_strip_chrome(&strip);
                        // HWND only exists post-show — re-arm the record-
                        // strip identity registration too.
                        ui::strips::install_record_strip_hwnd(&strip);
                    }
                }
                if want_playback_strip && !playback_strip_shown {
                    playback_strip_shown = true;
                    playback_state_pushed = None;
                    if let Some(strip) = playback_strip_weak.as_ref().and_then(|w| w.upgrade()) {
                        // PlaybackForm placement: `Top = WorkingArea.Top`,
                        // `Left = WorkingArea.Left`, right-edge basis is
                        // `WorkingArea.Width` (unlike RecordForm's
                        // Bounds.Width quirk).
                        let s = recorder.settings();
                        let w = recorder.host().primary_screen_width();
                        let (wa_left, wa_top, wa_w) = ui::strips::working_area_origin_extent(w);
                        let (x, y) = ui::strips::playback_strip_origin(
                            wa_left,
                            wa_top,
                            wa_w,
                            s.play_rec_forms_on_the_right,
                            strip.window().scale_factor(),
                            screen_physical,
                        );
                        // A press held when the strip last hid must not
                        // fire on release in this showing (no-activate
                        // strips may get no deactivation event on hide).
                        strip.invoke_cancel_presses();
                        let _ = strip.show();
                        // Same deferred-position pattern as the record
                        // strip — see `record_strip_pos` above.
                        playback_strip_pos = Some((x, y));
                        playback_strip_on_right = Some(s.play_rec_forms_on_the_right);
                        // Same as the record strip: chrome must be
                        // (re)applied after the window is realised.
                        ui::strips::install_strip_chrome(&strip);
                    }
                }
                if visible && window_visible == Some(false) {
                    window_visible = Some(true);
                    let _ = win.show();
                }

                // Hide phase — runs after every show so the keepalive count
                // never reaches zero mid-swap. `hide()` before the winit
                // window exists is a no-op, so it is retried while unwanted
                // — but throttled: `hide()` on the transition plus every
                // 40 ticks. Calling it every 50 ms tick round-trips the
                // window server and starved the shell tick to ~1 Hz during
                // playback (the PlaybackForm strip never appeared).
                if !want_record_strip {
                    strip_hide_ticks += 1;
                    if strip_shown {
                        strip_shown = false;
                        strip_paused = None;
                        record_strip_pos = None;
                        record_strip_on_right = None;
                    }
                    if let Some(strip) = record_strip_weak.as_ref().and_then(|w| w.upgrade()) {
                        if strip_hide_ticks == 1 || strip_hide_ticks.is_multiple_of(40) {
                            let _ = strip.hide();
                        }
                    }
                } else {
                    strip_hide_ticks = 0;
                }
                if !want_playback_strip {
                    playback_hide_ticks += 1;
                    if playback_strip_shown {
                        playback_strip_shown = false;
                        playback_state_pushed = None;
                        playback_strip_pos = None;
                        playback_strip_on_right = None;
                    }
                    if let Some(strip) = playback_strip_weak.as_ref().and_then(|w| w.upgrade()) {
                        if playback_hide_ticks == 1 || playback_hide_ticks.is_multiple_of(40) {
                            let _ = strip.hide();
                        }
                    }
                } else {
                    playback_hide_ticks = 0;
                }
                // Re-apply strip origins while shown: `set_position` is a
                // no-op until the winit window is realised. The origin's
                // units are platform-dependent — `strip_position_pixels`
                // handles the Windows-physical vs macOS-points distinction.
                // First, re-pin if `PlayRecFormsOnTheRight` changed under
                // a visible strip (Settings is reachable while the
                // finished playback strip stays up): recompute the ctor
                // origin from the CURRENT setting instead of pinning the
                // show-edge edge forever. Unchanged setting = no re-pin,
                // so a record-strip grip drag is never snapped back.
                if want_record_strip || want_playback_strip {
                    let on_right = recorder.settings().play_rec_forms_on_the_right;
                    if want_record_strip
                        && strip_origin_repin_needed(record_strip_on_right, on_right)
                    {
                        let w = recorder.host().primary_screen_width();
                        let (wa_left, wa_top, _) = ui::strips::working_area_origin_extent(w);
                        let sf = record_strip_weak
                            .as_ref()
                            .and_then(|w| w.upgrade())
                            .map(|strip| strip.window().scale_factor())
                            .unwrap_or(1.0);
                        record_strip_pos = Some(ui::strips::record_strip_origin(
                            wa_left,
                            wa_top,
                            w,
                            on_right,
                            sf,
                            screen_physical,
                        ));
                        record_strip_on_right = Some(on_right);
                    }
                    if want_playback_strip
                        && strip_origin_repin_needed(playback_strip_on_right, on_right)
                    {
                        let w = recorder.host().primary_screen_width();
                        let (wa_left, wa_top, wa_w) = ui::strips::working_area_origin_extent(w);
                        let sf = playback_strip_weak
                            .as_ref()
                            .and_then(|w| w.upgrade())
                            .map(|strip| strip.window().scale_factor())
                            .unwrap_or(1.0);
                        playback_strip_pos = Some(ui::strips::playback_strip_origin(
                            wa_left,
                            wa_top,
                            wa_w,
                            on_right,
                            sf,
                            screen_physical,
                        ));
                        playback_strip_on_right = Some(on_right);
                    }
                }
                if let (Some(_), Some(strip)) = (
                    record_strip_pos,
                    record_strip_weak.as_ref().and_then(|w| w.upgrade()),
                ) {
                    // Recompute with the strip's CURRENT scale factor:
                    // the show-edge origin may have been computed with
                    // the pre-realisation 1.0 default, which misplaces
                    // the right-edge strip at HiDPI (designer width
                    // unscaled against a physical basis). The pin
                    // releases on position confirmation below, so this
                    // never fights a grip drag afterwards.
                    let w = recorder.host().primary_screen_width();
                    let (wa_left, wa_top, _) = ui::strips::working_area_origin_extent(w);
                    let (x, y) = ui::strips::record_strip_origin(
                        wa_left,
                        wa_top,
                        w,
                        recorder.settings().play_rec_forms_on_the_right,
                        strip.window().scale_factor(),
                        screen_physical,
                    );
                    record_strip_pos = Some((x, y));
                    let (px, py) =
                        ui::strips::strip_position_pixels(x, y, strip.window().scale_factor());
                    // UI-8: the record grip drags the strip, so pin only
                    // until the realised window sits at the ctor origin,
                    // then release — re-applying forever would snap a
                    // grip drag back every 50 ms tick. The raw-handle
                    // check guards the (0,0)-origin case: an unrealised
                    // window can report position (0,0) before the OS
                    // centres it, which must not count as confirmation.
                    // If the OS clamps/rounds the position so it never
                    // matches exactly, the pin simply stays (the old
                    // behaviour) rather than misplacing the strip.
                    let realised = strip.window().window_handle().window_handle().is_ok();
                    if realised && strip.window().position() == slint::PhysicalPosition::new(px, py)
                    {
                        record_strip_pos = None;
                    } else {
                        strip
                            .window()
                            .set_position(slint::PhysicalPosition::new(px, py));
                    }
                }
                if let (Some(_), Some(strip)) = (
                    playback_strip_pos,
                    playback_strip_weak.as_ref().and_then(|w| w.upgrade()),
                ) {
                    // Same current-sf recompute as the record strip;
                    // the playback strip is non-movable and re-pinned
                    // every tick, so this also tracks DPI changes.
                    let w = recorder.host().primary_screen_width();
                    let (wa_left, wa_top, wa_w) = ui::strips::working_area_origin_extent(w);
                    let (x, y) = ui::strips::playback_strip_origin(
                        wa_left,
                        wa_top,
                        wa_w,
                        recorder.settings().play_rec_forms_on_the_right,
                        strip.window().scale_factor(),
                        screen_physical,
                    );
                    playback_strip_pos = Some((x, y));
                    let (px, py) =
                        ui::strips::strip_position_pixels(x, y, strip.window().scale_factor());
                    strip
                        .window()
                        .set_position(slint::PhysicalPosition::new(px, py));
                }
                // Hide runs on the visible->hidden transition plus a slow
                // retry: the startup gate's `hide()` can land before the
                // winit window exists (a no-op), and a transition-only hide
                // would never recover. Calling `hide()` every 50 ms tick
                // round-trips the window server each time and starved the
                // tick to ~1 Hz during playback (PlaybackForm never
                // appeared) — once per 2 s is plenty for the race.
                if !visible {
                    hide_ticks += 1;
                    if window_visible != Some(false) || hide_ticks.is_multiple_of(40) {
                        window_visible = Some(false);
                        let _ = win.hide();
                    }
                } else {
                    hide_ticks = 0;
                }

                // `RecordForm_FormClosing`:
                // `_mainForm.Show() + Focus()` — foreground the window on
                // the recording-finished edge. Playback has its own
                // BringToFront path in `on_playback_finished`.
                let recording = recorder.is_recording();
                if was_recording && !recording && visible {
                    ui::strips::foreground_window(win.window());
                }
                was_recording = recording;
                // Key on window visibility, not just engine liveness: C#
                // hides MainForm for the whole transport (recording,
                // playback, and the deferred post-playback-finish window
                // where the strip stays up but the engine already
                // stopped), so undo/redo must stay unreachable until the
                // main window is shown again.
                state.borrow_mut().set_transport_live(
                    recorder.is_playing() || recording || !recorder.main_window_visible(),
                );

                // Record strip (RecordForm): the pause caption follows
                // `RecordStripState`. Tooltips are rebuilt every tick while
                // visible — C# constructs a fresh RecordForm per recording
                // and reads the CURRENT hotkey chords, so a mid-session
                // rebind (Tools -> Bind hotkeys) must refresh them.
                if want_record_strip {
                    let paused = recorder.record_state().paused;
                    if strip_paused != Some(paused) {
                        strip_paused = Some(paused);
                        if let Some(strip) = record_strip_weak.as_ref().and_then(|w| w.upgrade()) {
                            strip.set_is_paused(paused);
                            strip
                                .set_pause_text(recorder.record_state().pause_button_text().into());
                        }
                    }
                    let s = recorder.settings();
                    let (pause_tip, stop_tip) = ui::strips::record_button_tips(&s);
                    if let Some(strip) = record_strip_weak.as_ref().and_then(|w| w.upgrade()) {
                        strip.set_pause_tip(pause_tip.into());
                        strip.set_stop_tip(stop_tip.into());
                    }
                }

                // Playback strip (PlaybackForm): push the whole
                // `PlaybackStripState` only when it changed — engine events
                // arrive on the worker thread, so the 50 ms tick is the
                // marshalling point (same as the record strip). The
                // button tips are part of the push key: they derive from
                // the hotkey settings, not the state, so a hotkey change
                // in Settings while the finished strip is still up must
                // re-push even though the state itself is unchanged
                // (the record strip re-pushes its tips every tick).
                if want_playback_strip {
                    let state = recorder.playback_state();
                    let s = recorder.settings();
                    let pause_tip = ui::strips::playback_pause_tip(state.pause_text, &s);
                    let stop_tip = ui::strips::playback_button_tips(&s).1;
                    if playback_strip_push_needed(
                        playback_state_pushed.as_ref(),
                        &state,
                        &pause_tip,
                        &stop_tip,
                    ) {
                        playback_state_pushed =
                            Some((state.clone(), pause_tip.clone(), stop_tip.clone()));
                        if let Some(strip) = playback_strip_weak.as_ref().and_then(|w| w.upgrade())
                        {
                            strip.set_status_text(state.status_text.as_str().into());
                            // `StatusText` setter resizes the form to the
                            // AutoSize ToolStrip's content width — the strip
                            // grows with the status text, tail never clipped.
                            // Internal tail positions anchor to the Text
                            // element's real rendered width in Slint.
                            strip.set_progress_value(state.progress_value);
                            strip.set_play_count(state.play_count.as_str().into());
                            strip.set_paused(state.paused);
                            strip.set_finished(state.finished);
                            strip.set_pause_enabled(state.pause_enabled);
                            strip.set_abort_enabled(state.abort_enabled);
                            strip.set_exit_enabled(state.exit_enabled);
                            // AutoToolTip = button Text: the pause button's
                            // verb tracks Pause/Resume/Play, stop is static,
                            // close has no hotkey suffix.
                            strip.set_pause_tip(pause_tip.into());
                            strip.set_stop_tip(stop_tip.into());
                            strip.set_close_tip(ui::strips::PLAYBACK_CLOSE_TIP.into());
                        }
                    }
                }

                if refresh.replace(false) {
                    refresh_window(&win, &state.borrow(), &rows_sync, &rows_stale);
                }
                // Viewport shrink reveal: shrinking the window
                // keeps the scroll offset, so a selected/focused
                // row near the bottom is cut off and
                // Edit/Delete/Play-from-cursor would act on it
                // invisibly. There is no resize callback, so poll
                // the viewport height here and reveal with
                // minimum scroll — but only a row the shrink
                // itself hid (`resize_reveal_target`): a row the
                // user scrolled away from is left alone. Runs
                // even while a dialog is modal (the owner can
                // still be resized by the window manager on some
                // platforms; scrolling behind the dialog is
                // harmless), but not while hidden for
                // recording/playback or minimised, where the
                // height is stale. Before the `EnsureVisible`
                // forwarding below, so an explicit queued reveal
                // (nav / Find / playback) wins the same tick.
                // The baseline is only compared/updated on a
                // presented tick and kept across hidden/minimised
                // ticks, so restoring at a smaller size is still
                // measured against the pre-hide height.
                let list_visible = recorder.main_window_visible()
                    && win.window().is_visible()
                    && !win.window().is_minimized()
                    && !ui::strips::native_window_minimized(win.window());
                let viewport_h = win.get_command_list_viewport_h();
                let presented =
                    ui::command_list::reveal_tick_presented(list_visible, viewport_h);
                let mut scroll_reveal_queued = false;
                if presented {
                    match last_list_viewport_h {
                        None => last_list_viewport_h = Some(viewport_h),
                        Some(old_h) if viewport_h >= old_h => {
                            last_list_viewport_h = Some(viewport_h)
                        }
                        Some(old_h) if old_h - viewport_h > 0.5 => {
                            let st = state.borrow();
                            if let Some(idx) = ui::command_list::resize_reveal_target(
                                st.selection(),
                                st.current_index(),
                                old_h,
                                viewport_h,
                                win.get_command_list_scroll_y(),
                            ) {
                                win.set_command_scroll_request(idx as i32);
                                scroll_reveal_queued = true;
                            }
                            last_list_viewport_h = Some(viewport_h);
                        }
                        // Sub-pixel shrink: keep the baseline so a
                        // slow drag accumulates past the threshold
                        // instead of resetting it every tick.
                        Some(_) => {}
                    }
                }
                // Reorder reveal: move up/down and undo/redo of
                // a move/drag leave the moved rows selected at
                // indices that can land outside the viewport
                // with no reveal queued. The recorded pre-reorder
                // order lets the tick reveal only a row the
                // reorder itself hid, judged against the live
                // scroll offset so a row the user scrolled away
                // from is left alone. Consumed only on a presented
                // tick: minimising/hiding inside the tick window
                // (or the transport hiding the window) must not
                // discard the candidates, or the restore would
                // leave the selection outside the viewport with
                // no reveal left. While deferred they stay
                // identity-based (a rebuilt list drops them), and
                // the reveal is still judged against the live
                // scroll offset on the first presented tick, so
                // it cannot fight a manual scroll. The explicit
                // `EnsureVisible` forwarding below still wins.
                let reorder_candidates = if presented {
                    state.borrow_mut().take_pending_reorder_candidates()
                } else {
                    None
                };
                // Removal reveal + stranded clamp: a removal-only
                // undo/redo shifts a surviving selection up under
                // a fixed scroll offset and can slide it above
                // the viewport with no reveal queued (direct
                // delete/cut queue the neighbour's); reveal it
                // only when the removal itself hid it, judged
                // against the live scroll offset so a row the
                // user scrolled away from is left alone. Failing
                // that, clamp a viewport stranded past shrunken
                // content (shorter macro loaded, New, delete
                // through the end) back to the content bottom —
                // manual scrolling cannot pass that maximum, so
                // the clamp never fights the user, and running it
                // every visible tick also catches a load that
                // landed while the window was hidden. Recorded
                // positions are likewise consumed only on a
                // presented tick (deferred across minimise/hide,
                // dropped by a rebuilt list), judged against the
                // live scroll offset when they finally run; the
                // explicit `EnsureVisible` forwarding below still
                // wins.
                let removal_positions = if presented {
                    state.borrow_mut().take_pending_removal_positions()
                } else {
                    None
                };
                if presented {
                    let st = state.borrow();
                    let scroll_y = win.get_command_list_scroll_y();
                    // A reorder recorded since the last tick
                    // judges the final selection against the
                    // pre-reorder order, so it wins over a
                    // removal recorded in the same window (whose
                    // positions index an intermediate document
                    // the reorder then rearranged). Either wins
                    // over a resize reveal queued above: the
                    // reorder/removal is the user's latest action,
                    // and consuming the recorded positions while
                    // suppressing their reveal would lose it. The
                    // stranded clamp alone does not override a
                    // resize reveal — scrolling to the resize row
                    // un-strands the viewport too, and the clamp
                    // is recomputed next tick if still needed.
                    let clamp = ui::command_list::stranded_clamp_target(
                        st.collection().len(),
                        viewport_h,
                        scroll_y,
                    );
                    let target = reorder_candidates
                        .as_ref()
                        .and_then(|(candidates, priority)| {
                            ui::command_list::reorder_reveal_target(
                                candidates,
                                *priority,
                                st.collection().len(),
                                scroll_y,
                                viewport_h,
                            )
                        })
                        .or_else(|| {
                            removal_positions
                                .as_deref()
                                .and_then(|removed| {
                                    ui::command_list::removal_reveal_target(
                                        st.selection(),
                                        st.current_index(),
                                        removed,
                                        st.collection().len(),
                                        scroll_y,
                                        viewport_h,
                                    )
                                })
                                // `removal_reveal_target` falls back
                                // to the stranded clamp; that alone
                                // must not override a resize reveal.
                                .filter(|&idx| !(scroll_reveal_queued && Some(idx) == clamp))
                        })
                        .or_else(|| if scroll_reveal_queued { None } else { clamp });
                    if let Some(idx) = target {
                        win.set_command_scroll_request(idx as i32);
                    }
                }
                // the desktop UI `EnsureVisible`: navigation / Find / post-playback /
                // bulk-insert queue a row index on the state; scroll it into
                // view now that `refresh_window` has republished the rows.
                // Deferred like the candidates above while hidden/
                // minimised: forwarding it then would let the list
                // consume the request against stale/unlaid-out
                // geometry, and the restore would show the row
                // clipped with nothing queued. A rebuilt list
                // drops a stale queued index instead.
                if presented {
                    if let Some(idx) = state.borrow_mut().take_ensure_visible() {
                        win.set_command_scroll_request(idx as i32);
                    }
                }
            });
        });
        tick
    };
    let _timers = (sched_timer, tick);

    // `CloneDropDownItems` copies the toolbar
    // dropdown items once at Load, freezing their shortcut text — only
    // the three real menu items track later rebinds.
    {
        let ms = state.borrow().menu_state();
        window.set_menu_hk_step_frozen(ms.hk_step.as_str().into());
    }

    // macOS dark mode would otherwise give every window a dark
    // titlebar/traffic lights — the specified behaviour is a light-theme app.
    // Fires once the run loop (and NSApplication) exists.
    slint::Timer::single_shot(Duration::ZERO, move || {
        guard_ui_action(ui::strips::force_light_appearance)
    });

    let code = match window.run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            openrecorder_engine::err_line!("openrecorder: {}", bounded_error_line(&e));
            ExitCode::FAILURE
        }
    };
    // `MainForm_FormClosing` equivalent — release engine resources on
    // EVERY quit path (red button, Cmd+Q, Alt+F4, autoclose WM_CLOSE):
    // stop playback, tear down a live input tap, unregister all hotkeys.
    recorder.shutdown();
    // Kill any RUN CSHARP child / release held input now rather
    // than racing the worker's stop poll against process exit.
    eng::interrupt::run_cleanups();
    code
}

// ---------------------------------------------------------------------------
// Window refresh (the `main_window.slint` in-property bundle)
// ---------------------------------------------------------------------------

/// Persistent command-row model. Selection-only refreshes mutate rows in
/// place via `VecModel::set_row_data` (`Model::row_changed`) instead of
/// swapping the `ModelRc`: a swap recreates every row delegate, which
/// would destroy the pressed `TouchArea` and kill an in-flight
/// press-drag — and selection now applies on mouse-down like the desktop UI.
#[derive(Default)]
struct RowsSync {
    model: Option<slint::ModelRc<ui::CommandRow>>,
    rows: Vec<ui::CommandRow>,
    /// Last published recent-files list — a change rebuilds the specified
    /// `RecentFiles.LoadMenu` dropdown items, so an open recent submenu
    /// must drop its highlight (the items it pointed at are gone).
    recent: Vec<std::path::PathBuf>,
    /// `Arc` identities of the commands the published rows were built
    /// from — the cheap structural fingerprint for the selection-only
    /// fast path (W8-perf `open-recorder-rs-zau`). Keeping the clones
    /// alive makes `Arc::ptr_eq` ABA-safe: a removed command's
    /// allocation can't be recycled by a new command while we hold it.
    /// In-place field mutations keep the same `Arc`, so this alone
    /// can't see dialog/bulk/playback edits — those are covered by
    /// [`RowsSync::dialog_was_pending`] + the `rows_stale` flag.
    command_idents: Vec<openrecorder_engine::command::SharedCommand>,
    /// `pending_dialog` was observed open on the previous refresh —
    /// its close may have applied an in-place edit (batch-1/4 dialogs
    /// mutate the `SharedCommand` through the trait object, so the
    /// fingerprint can't see it).
    dialog_was_pending: bool,
}

/// Push [`AppState::menu_state`] + the command rows into the Slint shell.
/// Palette rail rows are plain Rust data until the ui-shell bead maps them
/// onto the generated `PaletteEntry` types — left at defaults here.
/// `rows_stale` is set by every mutation-capable shell action (menu /
/// insert / activate / delete / drag / transport finishes / dialog-shell
/// bulk edits). Selection-only refreshes (click / arrows / type-ahead)
/// leave it clear, which lets [`refresh_window`] skip the O(n)
/// `describe()` row rebuild — the W8-perf `open-recorder-rs-zau` fix.
fn refresh_window(
    window: &ui::MainWindow,
    state: &AppState,
    rows_sync: &RefCell<RowsSync>,
    rows_stale: &Cell<bool>,
) {
    let ms = state.menu_state();
    window.set_undo_enabled(ms.undo_enabled);
    window.set_redo_enabled(ms.redo_enabled);
    window.set_has_commands(ms.has_commands);
    window.set_standard_toolbar_visible(ms.standard_toolbar_visible);
    window.set_insert_toolbar_visible(ms.insert_toolbar_visible);
    window.set_is_admin(ms.is_admin);
    window.set_is_licensed(ms.is_licensed);
    window.set_file_path(ms.file_path.as_str().into());
    window.set_title_set(ms.title_set);
    window.set_title_license_suffix(ms.title_license_suffix);
    window.set_title_suffix(ms.title_suffix.as_str().into());
    // `MainForm` ctor: menu ShortcutKeys come from the configured
    // Hotkey objects, so the labels track Tools > Bind hotkeys.
    window.set_menu_hk_record(ms.hk_record.as_str().into());
    window.set_menu_hk_play(ms.hk_play.as_str().into());
    window.set_menu_hk_step(ms.hk_step.as_str().into());
    let mut sync = rows_sync.borrow_mut();
    if sync.recent != ms.recent_files {
        sync.recent = ms.recent_files.clone();
        // Display spellings only: entries are verbatim paths
        // (a non-UTF-8 name cannot ride the string model), and
        // picking emits the row index, resolved against the
        // state's list at dispatch.
        window.set_recent_files(slint::ModelRc::new(slint::VecModel::from(
            ms.recent_files
                .iter()
                .map(|s| s.to_string_lossy().as_ref().into())
                .collect::<Vec<slint::SharedString>>(),
        )));
        // Display labels are one bounded escaped line per path, so
        // a stored recent path with a newline/bidi/zero-width char
        // or extreme length cannot forge, reorder or overflow its
        // menu row. The popup width is estimated from the labels
        // it shows.
        let recent_labels: Vec<String> = ms
            .recent_files
            .iter()
            .map(|s| ui::bounded_title_path_line(&s.to_string_lossy()))
            .collect();
        window.set_recent_popup_width(ui::strips::recent_popup_width(&recent_labels));
        window.set_recent_file_labels(slint::ModelRc::new(slint::VecModel::from(
            recent_labels
                .iter()
                .map(|s| s.as_str().into())
                .collect::<Vec<slint::SharedString>>(),
        )));
        // `RecentFiles.LoadMenu` removes + re-inserts the RECENTFILE
        // `ToolStripMenuItem`s — when the recent submenu is open its
        // highlight dies with the old items. Mirror by clearing the
        // mid-level selection (the recent node has no leaf level).
        let sub1 = window.get_menu_sub1();
        if sub1 >= 0 {
            let open_index = window.get_menu_open_index();
            let sel_top = window.get_menu_sel_top();
            let drop_idx = (if open_index >= 0 { open_index } else { sel_top })
                .max(0)
                .clamp(0, ui::menu_nav::TITLES as i32 - 1) as usize;
            let models = [
                window.get_menu_items_file(),
                window.get_menu_items_edit(),
                window.get_menu_items_view(),
                window.get_menu_items_insert(),
                window.get_menu_items_actions(),
                window.get_menu_items_tools(),
                window.get_menu_items_help(),
            ];
            if matches!(
                models[drop_idx].row_data(sub1 as usize),
                Some(node) if node.recent
            ) {
                window.set_menu_sel_mid(-1);
                window.set_menu_sel_leaf(-1);
            }
        }
    }

    // ---- row-model decision (zau) -------------------------------------
    // Rebuild the O(n) `describe()` rows ONLY when the collection's
    // command identities changed (add/remove/replace/reorder), an
    // edit/insert dialog closed since the last refresh (its OK path
    // mutates the `SharedCommand` in place — same `Arc`, new text), or
    // a mutation path flagged `rows_stale` (bulk delay/coord edits,
    // playback-time field writes). Everything else — selection clicks,
    // arrow/Page nav, Space, type-ahead, focus moves — reuses the
    // published rows and patches just the `selected` flags.
    let cmds = state.collection().commands();
    let pending_now = state.pending_dialog_id().is_some();
    let rebuild = rows_rebuild_needed(
        sync.model.is_some(),
        &sync.command_idents,
        cmds,
        sync.dialog_was_pending,
        pending_now,
        rows_stale.replace(false),
    );
    sync.dialog_was_pending = pending_now;
    if rebuild {
        let mut rows = ui::command_list::rows_from_collection(state.collection());
        ui::command_list::apply_selection(&mut rows, state.selection());
        match &sync.model {
            Some(model) if model.row_count() == rows.len() => {
                for (i, row) in rows.iter().enumerate() {
                    if sync.rows.get(i) != Some(row) {
                        model.set_row_data(i, row.clone());
                    }
                }
            }
            _ => {
                let model = slint::ModelRc::new(slint::VecModel::from(rows.clone()));
                window.set_command_rows(model.clone());
                sync.model = Some(model);
            }
        }
        sync.rows = rows;
        sync.command_idents = cmds.to_vec();
    } else {
        // Selection-only fast path: flip `selected` on the rows that
        // actually changed — O(n) bool scan + O(changed) `set_row_data`,
        // no `describe()`/String allocs. `sync.rows` stays the source
        // of truth for what the model displays.
        let model = sync.model.clone();
        patch_row_selection(&mut sync.rows, state.selection(), |i, row| {
            if let Some(model) = &model {
                model.set_row_data(i, row.clone());
            }
        });
    }
    window.set_command_current_index(state.current_index().map(|i| i as i32).unwrap_or(-1));
    window.set_command_has_selection(!state.selection().is_empty());
}

/// What the shell tick last pushed to the playback strip: the state
/// plus the settings-derived button tips. The tips are NOT part of
/// [`ui::strips::PlaybackStripState`] (they read the hotkey settings),
/// so keying the push cache on the state alone left stale hotkey
/// suffixes on the strip after a Settings hotkey change made while
/// the finished strip was still visible.
type PlaybackStripPush = (ui::strips::PlaybackStripState, String, String);

/// The playback-strip push decision: re-push when nothing was pushed
/// yet (strip just shown), the state changed, or either button tip
/// changed (hotkey settings edited under a visible strip).
fn playback_strip_push_needed(
    pushed: Option<&PlaybackStripPush>,
    state: &ui::strips::PlaybackStripState,
    pause_tip: &str,
    stop_tip: &str,
) -> bool {
    match pushed {
        None => true,
        Some((pushed_state, pushed_pause_tip, pushed_stop_tip)) => {
            pushed_state != state || pushed_pause_tip != pause_tip || pushed_stop_tip != stop_tip
        }
    }
}

/// The strip-origin re-pin decision: re-pin when no origin was
/// applied yet for this showing, or `PlayRecFormsOnTheRight` changed
/// since the pinned origin was computed (Settings edited under a
/// visible strip). An unchanged setting never re-pins — that is what
/// keeps the record strip's grip drag from being snapped back to the
/// ctor origin on the next tick.
fn strip_origin_repin_needed(applied_on_right: Option<bool>, on_right: bool) -> bool {
    applied_on_right != Some(on_right)
}

/// The `refresh_window` row-rebuild decision (zau): `true` means the
/// O(n) `rows_from_collection` pass must run; `false` means the
/// published rows are still accurate and only `selected` flags need
/// patching. See the decision comment inside [`refresh_window`].
fn rows_rebuild_needed(
    model_present: bool,
    command_idents: &[openrecorder_engine::command::SharedCommand],
    cmds: &[openrecorder_engine::command::SharedCommand],
    dialog_was_pending: bool,
    pending_now: bool,
    rows_stale: bool,
) -> bool {
    if !model_present || rows_stale {
        return true;
    }
    // An edit/insert dialog observed open last refresh may have applied
    // an in-place command mutation on close (same `Arc`, new `describe`).
    if dialog_was_pending && !pending_now {
        return true;
    }
    // Structural fingerprint: length or any `Arc` identity differs.
    command_idents.len() != cmds.len()
        || !command_idents
            .iter()
            .zip(cmds.iter())
            .all(|(a, b)| Arc::ptr_eq(a, b))
}

/// Selection-only row patch for the [`refresh_window`] fast path:
/// rewrite each row's `selected` flag from `selection` (sorted merge,
/// O(n + s)) and report every changed row to `publish` so the caller
/// can push it through `Model::set_row_data` — no `describe()` pass.
fn patch_row_selection(
    rows: &mut [ui::CommandRow],
    selection: &[usize],
    mut publish: impl FnMut(usize, &ui::CommandRow),
) {
    let mut sel = selection.to_vec();
    sel.sort_unstable();
    sel.dedup();
    sel.retain(|&i| i < rows.len());
    let mut si = 0usize;
    for (i, row) in rows.iter_mut().enumerate() {
        while si < sel.len() && sel[si] < i {
            si += 1;
        }
        let want = si < sel.len() && sel[si] == i;
        if row.selected != want {
            row.selected = want;
            publish(i, row);
        }
    }
}

// ---------------------------------------------------------------------------
// Menu / ShowMe / playback-finished dispatch
// ---------------------------------------------------------------------------

/// The `Cannot load <path>:` dialog body shared by the reload,
/// `ShowMe` and file-drop open paths. The path is untrusted (a
/// forwarded second-instance argument, the currently open file, a
/// dropped name) and may legally contain a newline, other controls
/// or bidi overrides, or be extreme-length: verbatim, it could
/// forge extra dialog lines or visually reorder its own message.
/// The error string needs the same treatment — a read error embeds
/// the path verbatim and a parse error can embed file content, so
/// bounding only the named path would still let the error half
/// forge lines. Render both as the same single bounded escaped
/// line the drop notices use; an ordinary path/error renders
/// exactly as before, and opening still uses the verbatim
/// `PathBuf`.
fn cannot_load_description(path: &Path, error: &str) -> String {
    format!(
        "Cannot load {}:\n{}",
        ui::file_drop::path_notice_line(path),
        bounded_display_line(error)
    )
}

/// Whether the shell tick may drain queued second-instance
/// (`ShowMe`) requests now. A forwarded open is deferred — never
/// refused — while a blocking native dialog is awaiting an answer
/// (its modal loop is running this tick; the pending answer must
/// apply to the document it was prompted about) or while the
/// Welcome dialog is up (its flag is set before its counted modal
/// slot lands): opening behind Welcome would let
/// its Record/recent choices overwrite the file the user just
/// double-clicked. Mirrors the Finder open-documents deferral
/// (`open_documents::should_drain_open_documents`) for the
/// Welcome case; counted edit dialogs and transport deliberately
/// do not defer a forwarded load. The one exception is a queued
/// forwarded `/sched` (`scheduler_blocked`): dispatching
/// `tools.schedule` behind a counted modal dialog is refused as
/// `Unhandled`, so draining then would drop the flag the second
/// instance already exited 0 for — defer until the dialog closes,
/// like the first-instance `/sched` timer does.
fn should_drain_show_me(
    blocking_dialog: bool,
    welcome_open: bool,
    scheduler_blocked: bool,
) -> bool {
    !blocking_dialog && !welcome_open && !scheduler_blocked
}

/// Whether a forwarded `/sched` dispatches the scheduler action:
/// always for a bare `/sched` (against the current document, whose
/// dirty/Untitled guards answer as they do for a first-instance
/// launch), and with a forwarded path only once that path actually
/// loaded — after a declined discard prompt or a load error the
/// scheduler must not open for the previous document the user
/// never asked to schedule.
fn forwarded_schedule_dispatch(scheduler: bool, has_path: bool, loaded: bool) -> bool {
    scheduler && (!has_path || loaded)
}

/// Not-found notice for a forwarded second-instance open, if the
/// named path cannot be a macro file at all (missing, a directory,
/// or unstatable — the same probe `load_file` maps to
/// `FileOutcome::NotFound`). Checked BEFORE the dirty-document
/// prompt: a typo'd CLI path forwarded to the running instance
/// used to ask the user to discard unsaved changes and then
/// silently do nothing (the second instance had already exited
/// 0), where the drop/recent/picker opens all name the missing
/// file. An existing file returns `None` even if unreadable or
/// unparseable — those keep the load-error surface below.
fn forwarded_open_not_found_notice(path: &Path) -> Option<String> {
    match std::fs::metadata(path) {
        Ok(md) if !md.is_dir() => None,
        _ => Some(not_found_notice(path)),
    }
}

/// The shared not-found notice wording for every open path that
/// names a missing macro (forwarded, startup, recent, drop).
fn not_found_notice(path: &Path) -> String {
    format!(
        "Cannot load {}:\nFile not found. It may have been moved or deleted.",
        ui::file_drop::path_notice_line(path)
    )
}

/// Named error for a first-instance startup open that did not
/// load, or `None` when it loaded. The outcome is already known
/// here, so unlike the forwarded-open probe this never re-stats
/// the path: a `NotFound` outcome (missing file, `*.mcr`
/// directory, unstatable path) gets the same not-found wording,
/// and a read/parse failure names the file alongside its error
/// instead of showing the bare error text.
fn startup_open_error_notice(path: &Path, outcome: &FileOutcome) -> Option<String> {
    match outcome {
        FileOutcome::Loaded { .. } => None,
        FileOutcome::NotFound => Some(not_found_notice(path)),
        FileOutcome::ReadError(e) | FileOutcome::ParseError(e) => {
            Some(cannot_load_description(path, e))
        }
    }
}

/// Second-instance `ShowMe`:
/// restore a minimised window (`WindowState = Normal`), pulse
/// TopMost/foreground, then `OpenFile(LastOpenFile)`. It does NOT call
/// `Show()` — a window hidden by playback/recording stays hidden.
/// A forwarded `/sched` then opens the scheduler (see
/// [`forwarded_schedule_dispatch`]) instead of being silently
/// dropped after the second instance exited 0; forwarded `/a`/`/c`
/// still never autoplay or autoclose the running instance.
///
/// The "pulse" is the non-activating `pulse_topmost` TopMost flicker,
/// not `foreground_window`: the reference `ShowMe` only sets
/// `WindowState = Normal` and toggles `TopMost` — no
/// `SetForegroundWindow`/`Activate` — the same weaker pulse the
/// launcher's `ShowMe` already uses.
fn handle_show_me(req: eng::ShowMeRequest, ctx: &ShellCtx, window: &ui::MainWindow) {
    let w = window.window();
    // winit doesn't report miniaturize on macOS — combine with the
    // NSWindow `isMiniaturized` probe the launcher already uses.
    if w.is_minimized() || ui::strips::native_window_minimized(w) {
        w.set_minimized(false);
    }
    // `ShowMe` has no `Show()` — a window hidden by playback/
    // recording stays hidden. On macOS `pulse_topmost_appkit`'s
    // `deminiaturize:`/`setLevel:` would order an ordered-out NSWindow
    // back to front, so skip the whole pulse while hidden (the TopMost
    // flicker is invisible on a hidden window anyway).
    if ctx.recorder.main_window_visible() {
        ui::strips::pulse_topmost(w);
    }
    let scheduler = req.scheduler;
    let has_path = req.path.is_some();
    let mut loaded = false;
    if let Some(path) = req.path {
        // A forwarded path that is not there is named before the
        // dirty gate (see `forwarded_open_not_found_notice`): the
        // user must not be asked to discard unsaved changes for a
        // file that cannot open, nor left with a silent no-op.
        if let Some(notice) = forwarded_open_not_found_notice(&path) {
            openrecorder_engine::err_line!(
                "openrecorder: cannot load {}: not found",
                ui::file_drop::path_notice_line(&path)
            );
            dialog_shell::message_dialog()
                .set_level(rfd::MessageLevel::Error)
                .set_description(notice)
                .show();
            return;
        }
        // `OpenFile(filepath)`: the same dirty "Changes are not saved!"
        // Yes/No gate as the File>Open menu path.
        let proceed = !ctx.state.borrow().dirty() || dialog_shell::confirm_discard_open();
        if proceed {
            let outcome = ctx.state.borrow_mut().open_file(&path);
            match outcome {
                FileOutcome::Loaded { .. } => {
                    loaded = true;
                    dialog_shell::sync_recorder_collection_after_load(&ctx.state, &ctx.recorder);
                    ctx.refresh.set(true);
                }
                // `ShowMe`->`OpenFile`->`LoadFile` throws out of
                // `ReadCommandsFromFile` into the unhandled-exception
                // path; surface it like every other open path instead of
                // dropping it silently.
                FileOutcome::ReadError(e) | FileOutcome::ParseError(e) => {
                    openrecorder_engine::err_line!(
                        "openrecorder: cannot load {}: {}",
                        ui::file_drop::path_notice_line(&path),
                        bounded_display_line(&e)
                    );
                    dialog_shell::message_dialog()
                        .set_level(rfd::MessageLevel::Error)
                        .set_description(cannot_load_description(&path, &e))
                        .show();
                }
                // Deleted between the probe above and the load —
                // name it like every other open path instead of
                // the silent no-op.
                FileOutcome::NotFound => {
                    openrecorder_engine::err_line!(
                        "openrecorder: cannot load {}: not found",
                        ui::file_drop::path_notice_line(&path)
                    );
                    dialog_shell::message_dialog()
                        .set_level(rfd::MessageLevel::Error)
                        .set_description(
                            forwarded_open_not_found_notice(&path)
                                .unwrap_or_else(|| not_found_notice(&path)),
                        )
                        .show();
                }
            }
        }
    }
    // Forwarded `/sched`: the same menu action (and dirty/Untitled
    // guards) the first-instance `/sched` timer fires, once the
    // forwarded file is the loaded document — or against the
    // current document for a bare `/sched`.
    if forwarded_schedule_dispatch(scheduler, has_path, loaded) {
        let outcome = ctx.state.borrow_mut().menu_action("tools.schedule");
        dialog_shell::handle_menu_outcome(ctx, outcome, "tools.schedule");
    }
}

/// OS file drop onto the main window (and macOS Finder
/// open-documents, which arrives through the same path with
/// `extra_notices` for entries that never resolved to a path): open
/// the first dropped `.mcr` through the same dirty gate and error
/// surfacing as `ShowMe`/File > Open; every path not opened is
/// named in a notice (see `file_drop::plan_main_drop`) on EVERY
/// outcome — loaded, declined at the dirty gate, or load error. A
/// drop with no openable `.mcr` never prompts about unsaved
/// changes and never touches the document.
fn handle_file_drop(
    paths: Vec<std::path::PathBuf>,
    extra_notices: Vec<String>,
    ctx: &ShellCtx,
) {
    let notice = |text: String| {
        dialog_shell::message_dialog()
            .set_title("OpenMacroRecorder")
            .set_level(rfd::MessageLevel::Warning)
            .set_description(text)
            .show();
    };
    // Refused (with a notice, never silently swallowed) while a
    // counted modal dialog, the Welcome dialog (its flag covers
    // the pre-count window — an X11 drop still reaches
    // the exposed owner behind it), or transport is live. The
    // Finder open-documents caller never reaches the Welcome arm:
    // its drain defers while Welcome is up, so a Finder open is
    // delayed rather than refused.
    if let Some(refusal) = ui::file_drop::main_drop_refusal(
        ctx.state.borrow_mut().pending_dialog_blocks(),
        dialog_shell::welcome_dialog_open(),
        ctx.recorder.is_playing() || ctx.recorder.is_recording(),
    ) {
        notice(refusal.to_string());
        return;
    }
    let mut plan = ui::file_drop::plan_main_drop(&paths);
    plan.notices.extend(extra_notices);
    let Some(path) = plan.open else {
        if !plan.notices.is_empty() {
            notice(ui::file_drop::notices_text(&plan.notices));
        }
        return;
    };
    // A non-UTF-8 name opens verbatim (`open_file` takes `&Path`);
    // only this error/notice rendering of it is lossy, bounded and
    // escaped so a crafted name cannot forge notice/log lines.
    let path_display = ui::file_drop::path_notice_line(&path);
    let proceed = !ctx.state.borrow().dirty() || dialog_shell::confirm_discard_open();
    if !proceed {
        // The user kept their unsaved document; the other paths in
        // the batch were still not opened and must be named.
        if !plan.notices.is_empty() {
            notice(ui::file_drop::notices_text(&plan.notices));
        }
        return;
    }
    match ctx.state.borrow_mut().open_file(&path) {
        FileOutcome::Loaded { .. } => {
            dialog_shell::sync_recorder_collection_after_load(&ctx.state, &ctx.recorder);
            ctx.refresh.set(true);
            if !plan.notices.is_empty() {
                notice(ui::file_drop::notices_text(&plan.notices));
            }
        }
        FileOutcome::ReadError(e) | FileOutcome::ParseError(e) => {
            openrecorder_engine::err_line!(
                "openrecorder: cannot load {path_display}: {}",
                bounded_display_line(&e)
            );
            let mut text = cannot_load_description(&path, &e);
            if !plan.notices.is_empty() {
                text.push('\n');
                text.push_str(&ui::file_drop::notices_text(&plan.notices));
            }
            dialog_shell::message_dialog()
                .set_level(rfd::MessageLevel::Error)
                .set_description(text)
                .show();
        }
        // Deleted between the drop and the tick drain — say so
        // instead of the silent `LoadFile` no-op.
        FileOutcome::NotFound => {
            let mut text = format!("{path_display} could not be found and was not opened.");
            if !plan.notices.is_empty() {
                text.push('\n');
                text.push_str(&ui::file_drop::notices_text(&plan.notices));
            }
            notice(text);
        }
    }
}

/// `MainForm_Load` geometry: `StartMaximized`
/// maximizes; otherwise `Top`/`Left`/`Width`/`Height` come from
/// settings. Unset (-1) maps to the specified `GetValue` defaults — 900x700
/// centred on the primary screen — and the `WindowTop`/`WindowLeft`
/// getters clamp out-of-range values to 0.
fn apply_startup_geometry(
    window: &slint::Window,
    settings: &eng::Settings,
    screen_w: i32,
    screen_h: i32,
    screen_physical: bool,
) {
    if settings.start_maximized {
        return;
    }
    // Stored geometry is LOGICAL units (`save_window_geometry` divides
    // by `scale_factor`). On physical-px hosts (Windows PMv1
    // `GetSystemMetrics` / `SPI_GETWORKAREA`, Linux X11 root /
    // `_NET_WORKAREA`) the screen metrics must be normalized to
    // logical BEFORE the specified math or the unset default lands
    // ~sf× too far right/down at HiDPI. On logical hosts (macOS
    // points, Wayland portal) the metrics already are Slint logical
    // units. Keyed off the host, not `cfg!(windows)` — Linux X11
    // was mis-centred at >100% DPI before.
    let sf = window.scale_factor();
    let to_logical = |px: i32| {
        if screen_physical {
            (px as f32 / sf) as i32
        } else {
            px
        }
    };
    let screen_w = to_logical(screen_w);
    let screen_h = to_logical(screen_h);
    // C# asymmetry: the unset default centres on `Screen.Bounds`, but the
    // validity clamp uses `Screen.WorkingArea`.
    let wa = openrecorder_ui::strips::primary_working_area()
        .map(|(_, _, w, h)| (to_logical(w), to_logical(h)))
        .unwrap_or((screen_w, screen_h));
    let top = csharp_window_origin(settings.window_top, screen_h, wa.1, 700);
    let left = csharp_window_origin(settings.window_left, screen_w, wa.0, 900);
    // `-1` is this implementation's unset sentinel (`GetValue` defaults are
    // 900/700); any other stored value passes through raw like the
    // specified `Width`/`Height` setters. Unusable sizes (0/other
    // negatives, absurd huge) never reach here — the settings load
    // sanitizes them back to the unset sentinel.
    let w = if settings.window_width == -1 {
        900
    } else {
        settings.window_width
    };
    let h = if settings.window_height == -1 {
        700
    } else {
        settings.window_height
    };
    // `Width`/`Height` are OUTER dims including the Windows
    // non-client frame (~4px side borders each, ~31px caption + ~3px
    // bottom). Our borderless window's client IS its outer, so the
    // saved outer dims are reduced by that emulated frame for the
    // CONTENT area to match — measured reference delta: stored 900x700
    // renders 892x698 under Wine, i.e. (-8,-2). `native_frame_extra`
    // still applies on top for any real NSWindow frame.
    let (ex, ey) = openrecorder_ui::strips::native_frame_extra(window);
    let client_w = (w as f32 - openrecorder_ui::strips::WIN_FRAME_EMU.0 - ex / sf).max(1.0);
    let client_h = (h as f32 - openrecorder_ui::strips::WIN_FRAME_EMU.1 - ey / sf).max(1.0);
    window.set_size(slint::WindowSize::Logical(slint::LogicalSize::new(
        client_w, client_h,
    )));
    window.set_position(slint::PhysicalPosition::new(
        (left as f32 * sf) as i32,
        (top as f32 * sf) as i32,
    ));
}

/// `Settings.WindowTop`/`WindowLeft` getter: the stored value wins when
/// it lies inside `[0, working_area - 50]`; the registry `GetValue`
/// default `(screen_bounds - default_size) / 2` applies when unset (-1);
/// anything else clamps to 0. `bounds` is `Screen.Bounds` (default
/// centre), `working` is `Screen.WorkingArea` (clamp) — the specified uses
/// different rectangles for each.
/// NOTE: `-1` here means ONLY "never stored" — `settings_store` rewrites
/// an explicitly stored `-1` to `0` at load (audit F1), matching the
/// C# getter which clamps any stored `<0` to 0.
fn csharp_window_origin(stored: i32, bounds: i32, working: i32, default_size: i32) -> i32 {
    // JSON `-1` is the unset sentinel standing in for the registry
    // `GetValue` default `(bounds - default_size) / 2` — reachable only
    // when the key was never written (a stored `-1` was normalized to
    // `0` on load). Every other stored value — including negatives —
    // goes through the specified getter verbatim: in-range wins, else 0
    //.
    let raw = if stored == -1 {
        (bounds - default_size) / 2
    } else {
        stored
    };
    if raw >= 0 && raw <= working - 50 {
        raw
    } else {
        0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use openrecorder_engine::command::SharedCommand;
    use openrecorder_engine::commands::input::DelayCommand;

    fn delay(ms: i32) -> SharedCommand {
        Arc::new(Mutex::new(DelayCommand {
            pause_in_milliseconds: ms,
            randomize: false,
            randomize_milliseconds: 0,
        }))
    }

    fn row(selected: bool) -> ui::CommandRow {
        ui::CommandRow {
            name: "x".into(),
            col2: "".into(),
            col3: "".into(),
            col4: "".into(),
            icon: slint::Image::default(),
            color: slint::Color::default(),
            detail_color: slint::Color::default(),
            indent: 0,
            selected,
        }
    }

    /// A forwarded second-instance open must not drain behind the
    /// Welcome dialog: its Record/recent choices would overwrite
    /// the file the user just double-clicked (the Finder
    /// open-documents drain already defers for this). A blocking
    /// native dialog defers too, so its pending answer applies to
    /// the document it was prompted about. The queue is left
    /// untouched either way and retries on a later tick.
    #[test]
    fn show_me_drain_defers_behind_welcome_or_blocking_dialog() {
        assert!(should_drain_show_me(false, false, false));
        assert!(!should_drain_show_me(true, false, false));
        assert!(!should_drain_show_me(false, true, false));
        assert!(!should_drain_show_me(true, true, false));
        // A queued forwarded `/sched` behind a counted modal
        // dialog defers too: dispatching then would be refused
        // and the flag dropped.
        assert!(!should_drain_show_me(false, false, true));
    }

    /// A forwarded `/sched` must open the scheduler in the running
    /// instance, like a first-instance `/sched` launch does: the
    /// flag is already carried on the wire, so dropping it at
    /// dispatch left `openrecorder file.mcr /sched` (or a bare
    /// `/sched`) silently doing nothing beyond bringing the window
    /// forward while the second instance exited 0. With a path the
    /// scheduler opens only for the file that actually loaded —
    /// never for the previous document after a declined discard
    /// prompt or a load error — and without a path it dispatches
    /// against the current document, whose dirty/Untitled guards
    /// answer exactly as they do for a first-instance launch.
    #[test]
    fn forwarded_sched_opens_scheduler_instead_of_being_dropped() {
        // Decision table: (scheduler flag, forwarded path present,
        // that path loaded) -> dispatch `tools.schedule`.
        assert!(forwarded_schedule_dispatch(true, true, true));
        assert!(forwarded_schedule_dispatch(true, false, false));
        assert!(!forwarded_schedule_dispatch(true, true, false));
        assert!(!forwarded_schedule_dispatch(false, true, true));
        assert!(!forwarded_schedule_dispatch(false, false, false));

        // Wiring: the handler consults the forwarded flag and
        // dispatches the same menu action the first-instance
        // `/sched` timer fires.
        let src = include_str!("main.rs");
        let handler = src
            .split("fn handle_show_me(")
            .nth(1)
            .expect("handle_show_me body")
            .split("\nfn handle_file_drop(")
            .next()
            .expect("handle_show_me body end");
        assert!(
            handler.contains("forwarded_schedule_dispatch("),
            "handle_show_me must act on the forwarded /sched flag"
        );
        assert!(
            handler.contains("menu_action(\"tools.schedule\")"),
            "forwarded /sched must dispatch the scheduler action"
        );
    }

    /// A forwarded open naming a file that is not there (a typo'd
    /// CLI path while the recorder is already running, a file
    /// deleted between double-click and drain, a directory named
    /// `*.mcr`) must surface the same not-found error as the
    /// drop/recent/picker opens instead of silently doing nothing
    /// after the second instance exited 0 — and it must be known
    /// before the dirty-document prompt, so the user is never asked
    /// to discard unsaved changes for a file that cannot open.
    #[test]
    fn forwarded_open_of_missing_file_is_named_before_dirty_prompt() {
        let dir = std::env::temp_dir().join(format!(
            "omr-show-me-missing-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let missing = dir.join("gone.mcr");
        let notice = forwarded_open_not_found_notice(&missing)
            .expect("missing forwarded file must be named");
        assert!(notice.contains("gone.mcr"), "{notice}");
        assert!(notice.contains("File not found"), "{notice}");
        // A directory named *.mcr is not openable either.
        let folder = dir.join("folder.mcr");
        std::fs::create_dir_all(&folder).unwrap();
        assert!(forwarded_open_not_found_notice(&folder).is_some());
        // A real file (even an unreadable/parse-broken one — those
        // keep their existing load-error surface) passes the probe.
        let real = dir.join("real.mcr");
        std::fs::write(&real, "COMMENT : x\n").unwrap();
        assert_eq!(forwarded_open_not_found_notice(&real), None);
        let _ = std::fs::remove_dir_all(&dir);

        // Wiring: the probe runs before the discard prompt, and a
        // file deleted between probe and load still surfaces
        // instead of the old silent `NotFound => {}`.
        let src = include_str!("main.rs");
        let handler = src
            .split("fn handle_show_me(")
            .nth(1)
            .expect("handle_show_me body")
            .split("\nfn handle_file_drop(")
            .next()
            .expect("handle_show_me body end");
        let probe_at = handler
            .find("forwarded_open_not_found_notice(&path)")
            .expect("handle_show_me must probe the forwarded path");
        let prompt_at = handler
            .find("confirm_discard_open()")
            .expect("handle_show_me dirty prompt");
        assert!(
            probe_at < prompt_at,
            "missing-file probe must precede the dirty prompt"
        );
        assert!(
            !handler.contains("FileOutcome::NotFound => {}"),
            "forwarded NotFound must not be silent"
        );
    }

    /// First-instance startup open (the `.mcr` command-line
    /// argument): a missing file or a `*.mcr` directory used to
    /// open an empty window silently — and with `/a` + `/c` the
    /// empty window then hung a scheduled launch forever — while
    /// an unreadable/unparseable file showed an error that never
    /// named the file and still exited 0. Every non-loaded
    /// startup outcome must name the file with the same wording
    /// the forwarded open uses, log it, and exit as a failure;
    /// a loaded file (and no file at all, which never reaches
    /// this) starts normally.
    #[test]
    fn startup_open_failure_is_named_and_exits_as_failure() {
        let missing = Path::new("gone-startup.mcr");
        let notice = startup_open_error_notice(missing, &FileOutcome::NotFound)
            .expect("missing startup file must be named");
        assert!(notice.contains("gone-startup.mcr"), "{notice}");
        assert!(notice.contains("File not found"), "{notice}");
        // A directory named *.mcr reaches startup as NotFound too
        // (the loader probe maps it there), so it gets the same
        // named notice rather than an empty window.
        let folder = Path::new("folder.mcr");
        assert!(startup_open_error_notice(folder, &FileOutcome::NotFound)
            .is_some_and(|n| n.contains("folder.mcr")));
        // Unreadable / unparseable: the file is named alongside
        // the underlying error.
        for outcome in [
            FileOutcome::ReadError("Permission denied (os error 13)".to_string()),
            FileOutcome::ParseError("line 1: bad".to_string()),
        ] {
            let notice = startup_open_error_notice(missing, &outcome)
                .expect("unloadable startup file must be named");
            assert!(notice.contains("gone-startup.mcr"), "{notice}");
        }
        // A loaded file starts normally: no notice.
        assert_eq!(
            startup_open_error_notice(missing, &FileOutcome::Loaded { count: 1 }),
            None
        );

        // Wiring: run_ui routes every startup outcome through the
        // notice, logs it, and exits as a failure instead of the
        // old silent-empty / exit-0 arms.
        let src = include_str!("main.rs");
        let run_ui = src
            .split("fn run_ui(")
            .nth(1)
            .expect("run_ui body")
            .split("\nfn refresh_window(")
            .next()
            .expect("run_ui body end");
        let startup = run_ui
            .split("open_file_startup")
            .nth(1)
            .expect("startup open call")
            .split("let startup_settings")
            .next()
            .expect("startup open block end");
        assert!(
            startup.contains("startup_open_error_notice"),
            "startup open must surface the named notice"
        );
        assert!(
            startup.contains("ExitCode::FAILURE"),
            "unloadable startup file must exit as a failure"
        );
        assert!(
            !startup.contains("FileOutcome::NotFound => {}")
                && !startup.contains("Loaded { .. } | FileOutcome::NotFound"),
            "startup NotFound must not be silent"
        );
    }

    // ---- zau: refresh_window rebuild decision ---------------------------

    #[test]
    fn rebuild_first_build_has_no_model() {
        let cmds = vec![delay(1)];
        assert!(rows_rebuild_needed(false, &[], &cmds, false, false, false));
    }

    #[test]
    fn rebuild_skipped_when_idents_match() {
        let a = delay(1);
        let b = delay(2);
        let cmds = vec![a.clone(), b.clone()];
        let idents = vec![a, b];
        assert!(!rows_rebuild_needed(
            true, &idents, &cmds, false, false, false
        ));
    }

    #[test]
    fn rebuild_on_insert_middle_same_len() {
        // Same length, one Arc swapped -> structural change detected.
        let a = delay(1);
        let b = delay(2);
        let c = delay(3);
        let idents = vec![a.clone(), b.clone(), c.clone()];
        let cmds = vec![a.clone(), c.clone(), b.clone()]; // reorder
        assert!(rows_rebuild_needed(
            true, &idents, &cmds, false, false, false
        ));
        let cmds2 = vec![a.clone(), delay(9), c.clone()]; // replace
        assert!(rows_rebuild_needed(
            true, &idents, &cmds2, false, false, false
        ));
    }

    #[test]
    fn rebuild_on_length_change() {
        let a = delay(1);
        let idents = vec![a.clone()];
        assert!(rows_rebuild_needed(true, &idents, &[], false, false, false));
    }

    #[test]
    fn rebuild_on_dialog_close_edge() {
        let a = delay(1);
        let cmds = vec![a.clone()];
        let idents = vec![a];
        // Dialog was pending last refresh, closed since -> rebuild even
        // though Arcs are unchanged (in-place describe() mutation).
        assert!(rows_rebuild_needed(
            true, &idents, &cmds, true, false, false
        ));
        // Dialog still open -> no rebuild.
        assert!(!rows_rebuild_needed(
            true, &idents, &cmds, true, true, false
        ));
        // Dialog was not pending -> no rebuild.
        assert!(!rows_rebuild_needed(
            true, &idents, &cmds, false, false, false
        ));
    }

    #[test]
    fn rebuild_on_rows_stale_flag() {
        let a = delay(1);
        let cmds = vec![a.clone()];
        let idents = vec![a];
        assert!(rows_rebuild_needed(
            true, &idents, &cmds, false, false, true
        ));
    }

    // ---- zau: selection-only patch --------------------------------------

    #[test]
    fn patch_selection_flips_only_changed_rows() {
        let mut rows = vec![row(false), row(true), row(false), row(false)];
        let mut published: Vec<usize> = Vec::new();
        patch_row_selection(&mut rows, &[1, 3], |i, _| published.push(i));
        // row1 stays selected (already true) -> no publish; row3 flips.
        assert_eq!(published, vec![3]);
        assert_eq!(
            rows.iter().map(|r| r.selected).collect::<Vec<_>>(),
            vec![false, true, false, true]
        );
    }

    #[test]
    fn patch_selection_clears_previous_selection() {
        let mut rows = vec![row(true), row(true), row(false)];
        let mut published: Vec<usize> = Vec::new();
        patch_row_selection(&mut rows, &[2], |i, _| published.push(i));
        assert_eq!(published, vec![0, 1, 2]);
        assert_eq!(
            rows.iter().map(|r| r.selected).collect::<Vec<_>>(),
            vec![false, false, true]
        );
    }

    #[test]
    fn patch_selection_empty_clears_all() {
        let mut rows = vec![row(true), row(true)];
        let mut published: Vec<usize> = Vec::new();
        patch_row_selection(&mut rows, &[], |i, _| published.push(i));
        assert_eq!(published, vec![0, 1]);
        assert!(rows.iter().all(|r| !r.selected));
    }

    #[test]
    fn patch_selection_dedups_and_clamps() {
        // Duplicate/out-of-range selection indices must not panic and
        // must behave like the sorted-merge the specified RefreshGrid implies.
        let mut rows = vec![row(false), row(false), row(false)];
        let mut published: Vec<usize> = Vec::new();
        patch_row_selection(&mut rows, &[2, 2, 99, 0], |i, _| published.push(i));
        assert_eq!(published, vec![0, 2]);
        assert_eq!(
            rows.iter().map(|r| r.selected).collect::<Vec<_>>(),
            vec![true, false, true]
        );
    }

    // ---- playback strip push decision -----------------------------------

    fn strip_state() -> ui::strips::PlaybackStripState {
        ui::strips::PlaybackStripState {
            status_text: "Stopped.".into(),
            progress_value: 50,
            play_count: "1/1".into(),
            paused: false,
            finished: true,
            pause_text: ui::strips::PauseButtonText::Play,
            pause_enabled: true,
            abort_enabled: false,
            exit_enabled: true,
            visible: true,
        }
    }

    #[test]
    fn strip_push_first_push_and_unchanged() {
        let state = strip_state();
        assert!(playback_strip_push_needed(
            None,
            &state,
            "Play(Ctrl+P)",
            "Stop(Ctrl+Q)"
        ));
        let pushed = (state.clone(), "Play(Ctrl+P)".into(), "Stop(Ctrl+Q)".into());
        assert!(!playback_strip_push_needed(
            Some(&pushed),
            &state,
            "Play(Ctrl+P)",
            "Stop(Ctrl+Q)"
        ));
    }

    #[test]
    fn strip_push_on_hotkey_tip_change_with_same_state() {
        // Finished strip still up, user edits the pause/abort hotkeys
        // in Settings: the state is unchanged, but the tips must
        // re-push or the strip keeps advertising the old chords.
        let state = strip_state();
        let pushed = (state.clone(), "Play(Ctrl+P)".into(), "Stop(Ctrl+Q)".into());
        assert!(playback_strip_push_needed(
            Some(&pushed),
            &state,
            "Play(Ctrl+F9)",
            "Stop(Ctrl+Q)"
        ));
        assert!(playback_strip_push_needed(
            Some(&pushed),
            &state,
            "Play(Ctrl+P)",
            "Stop(Ctrl+F10)"
        ));
    }

    #[test]
    fn strip_push_on_state_change_with_same_tips() {
        let pushed = (strip_state(), "Play(Ctrl+P)".into(), "Stop(Ctrl+Q)".into());
        let mut state = strip_state();
        state.status_text = "Playing...".into();
        state.finished = false;
        assert!(playback_strip_push_needed(
            Some(&pushed),
            &state,
            "Play(Ctrl+P)",
            "Stop(Ctrl+Q)"
        ));
    }

    // ---- strip origin re-pin decision ------------------------------------

    #[test]
    fn strip_origin_repin_on_first_apply_and_setting_flip() {
        // Nothing applied yet for this showing.
        assert!(strip_origin_repin_needed(None, false));
        assert!(strip_origin_repin_needed(None, true));
        // Finished strip still up, user toggles PlayRecFormsOnTheRight
        // in Settings: the origin must be recomputed for the new edge,
        // in both directions.
        assert!(strip_origin_repin_needed(Some(false), true));
        assert!(strip_origin_repin_needed(Some(true), false));
    }

    #[test]
    fn strip_origin_no_repin_when_setting_unchanged() {
        // Same value as the pinned origin was computed from: never
        // re-pin. This is what keeps a record-strip grip drag (and a
        // Settings OK that did not touch the toggle) from snapping
        // the strip back to the ctor origin.
        assert!(!strip_origin_repin_needed(Some(false), false));
        assert!(!strip_origin_repin_needed(Some(true), true));
    }

    // ---- second-instance macOS permission prompt ordering ---------------

    #[test]
    fn gui_permission_prompt_runs_after_single_instance_forward() {
        // A second GUI instance only forwards its file/flags to the
        // running instance and exits; it must not burn the one-shot
        // macOS TCC prompts (Accessibility / Input Monitoring / Screen
        // Recording) on the way. The GUI prompt call therefore has to
        // sit after the single-instance acquire/forward decision, but
        // still before the UI runs so a first instance prompts up
        // front. (The headless `--play` prompt rides its own
        // before-playback hook and is not this call site.)
        let src = include_str!("main.rs");
        let acquire = src
            .find("SingleInstanceGuard::try_acquire(")
            .expect("single-instance acquire call site");
        let prompt = src
            .find("request_macos_permissions();")
            .expect("GUI permission prompt call site");
        let run = src
            .find("run_ui(launch, pending)")
            .expect("run_ui call site");
        assert!(
            prompt > acquire,
            "GUI permission prompt must run after the single-instance \
             forward decision, not before it"
        );
        assert!(
            prompt < run,
            "first instance must still prompt before the UI runs"
        );
    }

    #[test]
    fn gui_setup_loads_run_after_single_instance_forward() {
        // A second GUI instance only forwards its file/flags to the
        // running instance and exits, so nothing it does not need for
        // the forward may run before the acquire/forward decision:
        // font registration walks the system font trees and
        // initialises the Slint platform backend (which panics with
        // no display, so a headless second launch would die before
        // forwarding), the chrome-theme probe spawns a portal
        // watcher thread on Linux, and loading settings sweeps the
        // config dir and — on Windows, when the JSON store is
        // missing or unusable — imports the legacy registry values
        // and writes the store back, which can clobber a save the
        // running instance just made. All of it is only needed by a
        // process that will run the UI, and still has to land before
        // the UI runs (fonts/scale before the first window).
        let src = include_str!("main.rs");
        let acquire = src
            .find("SingleInstanceGuard::try_acquire(")
            .expect("single-instance acquire call site");
        let run = src
            .find("run_ui(launch, pending)")
            .expect("run_ui call site");
        for (what, needle) in [
            ("chrome-theme probe", "init_chrome_dark();"),
            ("startup font registration", "register_startup_fonts();"),
            ("settings load", "eng::load_settings()"),
            ("UI scale export", "apply_ui_scale(&settings)"),
        ] {
            let at = src
                .find(needle)
                .unwrap_or_else(|| panic!("{what} call site"));
            assert!(
                at > acquire,
                "{what} must run after the single-instance forward \
                 decision, not before it"
            );
            assert!(at < run, "{what} must still run before the UI runs");
        }
    }

    #[test]
    fn strip_windows_register_os_close_handlers() {
        // The record/playback strips have no OS close button, but
        // Alt+F4 / WM close still reaches them once they hold
        // focus, and Slint's default response hides the window —
        // stranding a live recording/playback with the main window
        // hidden and no stop control reachable. The stop-first
        // behaviour lives in `RecorderApp::*_strip_close_requested`
        // (unit-tested there); this pins the wiring that routes the
        // OS close into it, since a dropped registration would
        // silently restore the stranding and no headless test can
        // create the Slint windows to observe it. Needles are
        // assembled so this test's own source does not match.
        let src = include_str!("main.rs");
        let registration = concat!("strip.window().", "on_close_requested");
        assert_eq!(
            src.matches(registration).count(),
            2,
            "both strips must register an OS-close handler"
        );
        for handler in [
            "record_strip_close_requested",
            "playback_strip_close_requested",
        ] {
            let call = format!("guard_ui_callback(|| recorder.{handler}())");
            assert!(src.contains(&call), "{handler} must be wired, guarded");
        }
        // Only an explicit `true` (session/run stopped, nothing
        // starting) may hide; a refusal or a panicking callback
        // keeps the strip — and its stop control — shown.
        let hide = concat!("Some(true) => slint::CloseRequestResponse::", "HideWindow");
        let keep = concat!("_ => slint::CloseRequestResponse::", "KeepWindowShown");
        assert_eq!(src.matches(hide).count(), 2, "strip hide mapping");
        assert_eq!(src.matches(keep).count(), 2, "strip keep-shown mapping");
    }

    #[test]
    fn gui_permission_prompt_only_for_instance_that_runs_ui() {
        // First instance: prompts, as before.
        assert!(gui_instance_should_prompt(GuiInstanceOutcome::First));
        // Degraded unguarded run still runs the UI: prompts.
        assert!(gui_instance_should_prompt(GuiInstanceOutcome::Unguarded));
        // Forwarded second instance exits without running the UI:
        // no one-shot TCC prompt may fire.
        assert!(!gui_instance_should_prompt(GuiInstanceOutcome::Forwarded));
        assert!(!gui_instance_should_prompt(
            GuiInstanceOutcome::ForwardFailed
        ));
    }

    #[test]
    fn gui_forward_failure_exits_failure_not_success() {
        // A second instance whose forward never reached the running
        // one (its server failed to bind, the loopback port is held
        // by a foreign service, the request was oversized) did NOT
        // open the file the user double-clicked or passed: exiting
        // 0 reports success for an open that never happened, and the
        // stderr line is invisible from a GUI launch. Only a
        // delivered forward exits 0; an instance that will run the
        // UI has no immediate exit code.
        assert_eq!(
            gui_instance_exit_code(GuiInstanceOutcome::Forwarded),
            Some(ExitCode::SUCCESS)
        );
        assert_eq!(
            gui_instance_exit_code(GuiInstanceOutcome::ForwardFailed),
            Some(ExitCode::FAILURE)
        );
        assert_eq!(gui_instance_exit_code(GuiInstanceOutcome::First), None);
        assert_eq!(gui_instance_exit_code(GuiInstanceOutcome::Unguarded), None);
    }

    /// Type-ahead must survive its own shell round-trip: each typed
    /// char moves the selection in `AppState`, the shell tick then
    /// republishes rows/current/scroll-request into the Slint shell
    /// (`refresh_window` + EnsureVisible forwarding), and none of
    /// that may echo back through `command-selection-changed` /
    /// `command-focus-changed` — those handlers (like the
    /// programmatic selection handles) reset the incremental-search
    /// buffer, so an echo would kill the prefix and the second char
    /// would restart the search instead of extending it. Pins the
    /// audit residual: today the publish path is one-way (property
    /// and model writes only, no `changed` handler in the list
    /// reports selection/focus), so a multi-char prefix keeps
    /// narrowing. A real intervening click still resets — pinned in
    /// edit_flow's intervention tests.
    #[test]
    fn type_ahead_survives_shell_publish_without_selection_echo() {
        ui::ui_test_harness::run_on_ui_thread(
            type_ahead_survives_shell_publish_without_selection_echo_body,
        );
    }

    fn type_ahead_survives_shell_publish_without_selection_echo_body() {
        fn pump() {
            for _ in 0..5 {
                slint::platform::update_timers_and_animations();
                std::thread::sleep(Duration::from_millis(20));
            }
            slint::platform::update_timers_and_animations();
        }
        // 0 DELAY, 1 COMMENT, 2 DELAY — "del" must settle on one
        // DELAY row; if the buffer died after "d", "e" would search
        // fresh, match nothing, and leave the row standing with an
        // "e" buffer the assertions below catch via "l" landing.
        let state = Rc::new(RefCell::new(AppState::new()));
        for line in ["DELAY : 1", "COMMENT : x", "DELAY : 2"] {
            for cmd in eng::mcr::parse_multiline(line).unwrap() {
                state.borrow_mut().collection_mut().add(cmd);
            }
        }
        let window = ui::MainWindow::new().unwrap();
        // Selection/focus callbacks wired exactly as the shell wires
        // them, plus a counter: any publish echo lands here and
        // resets the buffer through `on_selection_changed` /
        // `on_focus_changed`.
        let echoes = Rc::new(Cell::new(0));
        {
            let state = Rc::clone(&state);
            let echoes = Rc::clone(&echoes);
            window.on_command_selection_changed(move |i, c, s| {
                echoes.set(echoes.get() + 1);
                state.borrow_mut().on_selection_changed(i as usize, c, s);
            });
        }
        {
            let state = Rc::clone(&state);
            let echoes = Rc::clone(&echoes);
            window.on_command_focus_changed(move |i| {
                echoes.set(echoes.get() + 1);
                state.borrow_mut().on_focus_changed(i as usize);
            });
        }
        {
            let state = Rc::clone(&state);
            window.on_command_type_ahead(move |text| {
                let mut s = state.borrow_mut();
                let consumed = s.type_ahead(&text);
                if consumed {
                    if let Some(i) = s.current_index() {
                        s.request_ensure_visible(i);
                    }
                }
                consumed
            });
        }
        let rows_sync = RefCell::new(RowsSync {
            model: None,
            rows: Vec::new(),
            recent: Vec::new(),
            command_idents: Vec::new(),
            dialog_was_pending: false,
        });
        let rows_stale = Cell::new(false);
        // One shell tick: republish, then forward EnsureVisible as
        // the tick does once the rows are published.
        let tick = |window: &ui::MainWindow| {
            refresh_window(window, &state.borrow(), &rows_sync, &rows_stale);
            if let Some(idx) = state.borrow_mut().take_ensure_visible() {
                window.set_command_scroll_request(idx as i32);
            }
            pump();
        };
        window.show().unwrap();
        tick(&window);
        let mut landed = None;
        for text in ["d", "e", "l"] {
            assert!(window.invoke_command_type_ahead(text.into()), "{text:?}");
            tick(&window);
            assert_eq!(
                echoes.get(),
                0,
                "publishing the type-ahead selection must not echo \
                 through the selection/focus callbacks"
            );
            let current = state.borrow().current_index();
            assert!(current == Some(0) || current == Some(2), "{text:?}");
            match landed {
                None => landed = current,
                Some(row) => assert_eq!(
                    current,
                    Some(row),
                    "extending the prefix must stay on the matched row"
                ),
            }
            assert_eq!(state.borrow().selection(), &[current.unwrap()]);
            assert_eq!(window.get_command_current_index(), current.unwrap() as i32);
        }
        window.hide().unwrap();
    }

    /// The type-ahead reset on dropdown close/reopen is only as
    /// good as the Slint `changed` handlers reporting it: pin that
    /// every open-state property reports on the event-loop pump,
    /// including
    /// a close+reopen of the same dropdown (same identity tuple)
    /// and the context menu's close+reopen-in-one-handler replay,
    /// which a 50ms tick sampling the open state would miss.
    #[test]
    fn dropdown_open_state_changed_reports_close_and_reopen() {
        ui::ui_test_harness::run_on_ui_thread(
            dropdown_open_state_changed_reports_close_and_reopen_body,
        );
    }

    fn dropdown_open_state_changed_reports_close_and_reopen_body() {
        let window = ui::MainWindow::new().unwrap();
        let events = Rc::new(RefCell::new(Vec::new()));
        {
            let events = Rc::clone(&events);
            window.on_dropdown_open_state_changed(move |surface| {
                events.borrow_mut().push(surface);
            });
        }
        window.show().unwrap();
        // `changed` handlers are deferred: they run when the event
        // loop pumps, between input events — not synchronously on
        // the property write.
        let pump = || {
            for _ in 0..5 {
                slint::platform::update_timers_and_animations();
                std::thread::sleep(Duration::from_millis(20));
            }
            slint::platform::update_timers_and_animations();
        };
        pump();
        // Menu strip: open, close, reopen the same dropdown, then
        // a submenu opens and closes.
        window.set_menu_open_index(0);
        pump();
        window.set_menu_open_index(-1);
        pump();
        window.set_menu_open_index(0);
        pump();
        window.set_menu_sub1(2);
        pump();
        window.set_menu_sub1(-1);
        pump();
        // Context menu: open, then the right-press replay shape
        // (close and reopen back to back).
        window.set_context_menu_visible(true);
        pump();
        window.set_context_menu_visible(false);
        pump();
        window.set_context_menu_visible(true);
        pump();
        window.set_context_menu_visible(false);
        pump();
        // Toolbar popups: caret (which also closes the menu strip
        // dropdown above), palette entry, overflow.
        window.set_open_menu(0);
        pump();
        window.set_open_menu(-1);
        pump();
        window.set_palette_open_index(3);
        pump();
        window.set_palette_open_index(-1);
        pump();
        window.set_palette_overflow_open(true);
        pump();
        window.set_palette_overflow_open(false);
        pump();
        assert_eq!(
            *events.borrow(),
            vec![0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 0, 2, 2, 2, 2, 2],
            "every open-state change must report its surface at once"
        );
        // Close+reopen with no event-loop pump in between (the
        // context-menu right-press replay shape) is coalesced by
        // the deferred `changed` handler into no report at all —
        // which is why `open-context-menu` reports directly. Pin
        // the coalescing so that direct report is not removed as
        // redundant.
        events.borrow_mut().clear();
        window.set_context_menu_visible(true);
        pump();
        events.borrow_mut().clear();
        window.set_context_menu_visible(false);
        window.set_context_menu_visible(true);
        pump();
        assert!(
            events.borrow().is_empty(),
            "deferred changed handler coalesces same-handler close+reopen"
        );
        window.hide().unwrap();
    }

    // ---- main-menu type-ahead buffer ----------------------------------

    #[test]
    fn menu_type_ahead_accepts_unicode_and_cycles_case_insensitively() {
        let t0 = std::time::Instant::now();
        let id = (0, -1, -1);
        let mut b = MenuTypeAhead::new();
        // Precomposed Vietnamese / accented letters are type-ahead
        // text, not fall-through keys; the needle keeps the typed
        // case (matching lowercases downstream).
        assert_eq!(b.push("Đ", id, t0).as_deref(), Some("Đ"));
        assert_eq!(
            b.push("ấ", id, t0 + Duration::from_millis(100)).as_deref(),
            Some("Đấ")
        );
        // A whole IME-committed syllable in one event accumulates.
        let mut b = MenuTypeAhead::new();
        assert_eq!(b.push("tiếng", id, t0).as_deref(), Some("tiếng"));
        // Repeating the same letter in the other case restarts the
        // buffer so it cycles, instead of extending to a dead
        // two-char prefix.
        let mut b = MenuTypeAhead::new();
        assert_eq!(b.push("é", id, t0).as_deref(), Some("é"));
        assert_eq!(
            b.push("É", id, t0 + Duration::from_millis(100)).as_deref(),
            Some("É")
        );
        // A single char whose lowercase expands (İ) stays one char
        // in the needle, so downstream it still counts as a fresh
        // single-char search and cycles on repeat.
        let mut b = MenuTypeAhead::new();
        assert_eq!(b.push("İ", id, t0).as_deref(), Some("İ"));
        assert_eq!(
            b.push("İ", id, t0 + Duration::from_millis(100)).as_deref(),
            Some("İ")
        );
        // ASCII case behaviour is unchanged.
        let mut b = MenuTypeAhead::new();
        assert_eq!(b.push("S", id, t0).as_deref(), Some("S"));
        assert_eq!(
            b.push("s", id, t0 + Duration::from_millis(100)).as_deref(),
            Some("s")
        );
        assert_eq!(
            b.push("a", id, t0 + Duration::from_millis(200)).as_deref(),
            Some("sa")
        );
    }

    #[test]
    fn menu_type_ahead_rejects_named_keys_and_space() {
        let t0 = std::time::Instant::now();
        let id = (0, -1, -1);
        let mut b = MenuTypeAhead::new();
        // Named keys arrive as PUA/control text; Space is the
        // activation key. None of them feed or refresh the buffer.
        for text in [
            "\u{f700}", "\u{f729}", "\u{1b}", "\u{8}", "\t", " ", "\u{a0}",
        ] {
            assert_eq!(b.push(text, id, t0), None, "{text:?}");
        }
        assert_eq!(b.push("s", id, t0).as_deref(), Some("s"));
        // A rejected key inside the window does not extend it: the
        // next letter after the original deadline starts fresh.
        assert_eq!(
            b.push("\u{f701}", id, t0 + Duration::from_millis(900)),
            None
        );
        assert_eq!(
            b.push("a", id, t0 + Duration::from_millis(1001)).as_deref(),
            Some("a")
        );
        // Mixed text keeps only the type-ahead chars.
        let mut b = MenuTypeAhead::new();
        assert_eq!(b.push("s\u{f700}a", id, t0).as_deref(), Some("sa"));
    }

    #[test]
    fn menu_type_ahead_timeout_and_identity_reset() {
        let t0 = std::time::Instant::now();
        let file = (0, -1, -1);
        let edit = (1, -1, -1);
        let mut b = MenuTypeAhead::new();
        assert_eq!(b.push("s", file, t0).as_deref(), Some("s"));
        // Exactly at the deadline the prefix still extends; past it
        // the buffer restarts.
        assert_eq!(
            b.push("a", file, t0 + Duration::from_millis(1000))
                .as_deref(),
            Some("sa")
        );
        assert_eq!(
            b.push("v", file, t0 + Duration::from_millis(2001))
                .as_deref(),
            Some("v")
        );
        // Switching dropdown (or entering a submenu) starts a fresh
        // search immediately, without waiting for a tick edge.
        assert_eq!(
            b.push("e", edit, t0 + Duration::from_millis(2100))
                .as_deref(),
            Some("e")
        );
        assert_eq!(
            b.push("x", (1, 2, -1), t0 + Duration::from_millis(2200))
                .as_deref(),
            Some("x")
        );
        // Explicit reset (nav keys / close) drops the prefix even
        // inside the same dropdown and window.
        b.reset();
        assert_eq!(
            b.push("y", (1, 2, -1), t0 + Duration::from_millis(2300))
                .as_deref(),
            Some("y")
        );
    }

    #[test]
    fn menu_type_ahead_buffer_is_bounded() {
        let t0 = std::time::Instant::now();
        let id = (0, -1, -1);
        let mut b = MenuTypeAhead::new();
        let long: String = (0..600)
            .map(|i| char::from(b'a' + (i % 26) as u8))
            .collect();
        let needle = b.push(&long, id, t0).unwrap();
        assert_eq!(needle.chars().count(), 256);
        assert!(long.starts_with(&needle));
    }

    // ---- context-menu / popup type-ahead buffers ---------------------
    // Same shared buffer as the main menu; these pin the per-surface
    // identity tuples the handlers pass in.

    #[test]
    fn context_type_ahead_unicode_identity_and_nav_reset() {
        let t0 = std::time::Instant::now();
        let top = (-1, -1);
        let mut b = ContextTypeAhead::new();
        // Non-ASCII letters feed the buffer (they used to be
        // filtered out, so the key fell through and nothing
        // jumped); the needle keeps the typed case.
        assert_eq!(b.push("Đ", top, t0).as_deref(), Some("Đ"));
        assert_eq!(
            b.push("i", top, t0 + Duration::from_millis(100)).as_deref(),
            Some("Đi")
        );
        // Entering a submenu starts a fresh search at once.
        assert_eq!(
            b.push("x", (2, -1), t0 + Duration::from_millis(200))
                .as_deref(),
            Some("x")
        );
        // Nav-key reset drops the prefix inside the same submenu,
        // and repeating a letter in the other case cycles.
        b.reset();
        assert_eq!(
            b.push("é", (2, -1), t0 + Duration::from_millis(300))
                .as_deref(),
            Some("é")
        );
        assert_eq!(
            b.push("É", (2, -1), t0 + Duration::from_millis(400))
                .as_deref(),
            Some("É")
        );
        // Space extends a live search through a label blank
        // (the extend-with-space rule); named keys fall through.
        assert_eq!(
            b.push(" ", (2, -1), t0 + Duration::from_millis(500))
                .as_deref(),
            Some("É ")
        );
        assert_eq!(
            b.push("\u{f700}", (2, -1), t0 + Duration::from_millis(500)),
            None
        );
        // With no live search a standalone Space falls through
        // to activation instead of starting a blank prefix.
        b.reset();
        assert_eq!(b.push(" ", (2, -1), t0 + Duration::from_millis(600)), None);
    }

    #[test]
    fn popup_type_ahead_unicode_identity_and_bound() {
        let t0 = std::time::Instant::now();
        let caret = (0, -1, false);
        let mut b = PopupTypeAhead::new();
        assert_eq!(b.push("ấ", caret, t0).as_deref(), Some("ấ"));
        // Switching surface (caret -> palette entry, palette ->
        // overflow) starts a fresh search at once.
        assert_eq!(
            b.push("b", (-1, 3, false), t0 + Duration::from_millis(100))
                .as_deref(),
            Some("b")
        );
        assert_eq!(
            b.push("c", (-1, -1, true), t0 + Duration::from_millis(200))
                .as_deref(),
            Some("c")
        );
        // The prefix is bounded like the main menu's.
        let long: String = (0..600)
            .map(|i| char::from(b'a' + (i % 26) as u8))
            .collect();
        let needle = b
            .push(&long, (-1, -1, true), t0 + Duration::from_millis(300))
            .unwrap();
        assert_eq!(needle.chars().count(), 256);
    }

    #[test]
    fn cannot_load_description_escapes_and_bounds_the_path() {
        // Ordinary paths keep the exact historical wording.
        assert_eq!(
            cannot_load_description(Path::new("/tmp/demo.mcr"), "bad line"),
            "Cannot load /tmp/demo.mcr:\nbad line"
        );
        // A crafted name cannot forge a second dialog line, reorder
        // its own line with a bidi override, or smuggle a terminal
        // escape: the only raw newline is the wording's separator.
        let evil = Path::new("/tmp/a\nForged\u{202e}b\u{1b}[31m.mcr");
        let text = cannot_load_description(evil, "bad line");
        assert_eq!(text.matches('\n').count(), 1, "{text:?}");
        assert!(!text.contains('\u{202e}'), "{text:?}");
        assert!(!text.contains('\u{1b}'), "{text:?}");
        assert!(text.contains("a\\nForged"), "{text:?}");
        // An extreme-length path is elided to the notice bound,
        // keeping the file-name tail.
        let long = std::path::PathBuf::from(format!("/tmp/{}.mcr", "a".repeat(5000)));
        let text = cannot_load_description(&long, "bad line");
        let first = text.lines().next().unwrap();
        assert!(
            first.chars().count() <= 384 + "Cannot load :".len(),
            "{first}"
        );
        assert!(first.ends_with(".mcr:"), "{first}");
        // The error half is bounded too: a read error embeds the
        // path and a parse error can embed file content, so a
        // crafted error must not forge extra dialog lines either.
        let text = cannot_load_description(
            Path::new("/tmp/demo.mcr"),
            "not a regular file: /tmp/a\nForged\u{202e}b\u{1b}[31m.mcr",
        );
        assert_eq!(text.matches('\n').count(), 1, "{text:?}");
        assert!(!text.contains('\u{202e}'), "{text:?}");
        assert!(!text.contains('\u{1b}'), "{text:?}");
        assert!(text.contains("a\\nForged"), "{text:?}");
        // An extreme-length error is elided, keeping its tail.
        let long_err = format!("{}tail", "x".repeat(5000));
        let text = cannot_load_description(Path::new("/tmp/demo.mcr"), &long_err);
        let second = text.lines().nth(1).unwrap();
        assert!(second.chars().count() <= 384, "{}", second.len());
        assert!(second.ends_with("tail"), "{second}");
    }

    #[test]
    fn bounded_error_line_escapes_and_bounds() {
        // Ordinary errors render exactly as before.
        let err = std::io::Error::new(std::io::ErrorKind::PermissionDenied, "denied");
        assert_eq!(bounded_error_line(&err), "denied");
        // Controls/bidi in an embedded path are escaped onto one
        // line, and an extreme-length error is elided with its
        // tail kept.
        let evil = std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "/tmp/a\nopenrecorder: fake\u{202e}b.mcr",
        );
        let line = bounded_error_line(&evil);
        assert!(!line.contains('\n'), "{line:?}");
        assert!(line.contains("\\n"), "{line:?}");
        assert!(!line.contains('\u{202e}'), "{line:?}");
        let long = std::io::Error::new(
            std::io::ErrorKind::Other,
            format!("/tmp/{}tail", "a".repeat(2000)),
        );
        let line = bounded_error_line(&long);
        assert!(line.chars().count() <= 384, "{}", line.len());
        assert!(line.ends_with("tail"), "{line}");
    }

    #[test]
    fn file_association_current_exe_failure_is_surfaced() {
        // `current_exe()` failing used to skip registration
        // silently (`if let Ok(exe)`), so double-click stayed
        // broken with no log line. It must surface like a
        // registration failure, bounded/escaped, and registration
        // must not run without an exe path.
        let err =
            std::io::Error::new(std::io::ErrorKind::NotFound, "gone\nopenrecorder: forged");
        let line = file_association_error(Err(err), |_| {
            panic!("registration must not run without an exe path")
        })
        .expect("current_exe failure must surface");
        assert!(line.starts_with("cannot locate own executable: "), "{line}");
        assert!(!line.contains('\n'), "{line:?}");
        assert!(line.contains("\\n"), "{line:?}");
        // Registration failure and success keep their behaviour.
        let line = file_association_error(
            Ok(std::path::PathBuf::from("/opt/openrecorder")),
            |_| {
                Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "denied",
                ))
            },
        );
        assert_eq!(line.as_deref(), Some("denied"));
        assert_eq!(
            file_association_error(
                Ok(std::path::PathBuf::from("/opt/openrecorder")),
                |_| Ok(())
            ),
            None
        );
    }

    #[test]
    fn main_path_sinks_render_bounded_lines() {
        // Every path/name this file splices into a dialog, notice
        // or log line goes through the bounded escaped-line helper:
        // the reload/ShowMe/drop load errors (via
        // `cannot_load_description` and the matching log lines) and
        // the unknown-argument diagnostic. No verbatim path
        // rendering may creep back in. Needles are assembled so
        // this test's own source does not match.
        let src = include_str!("main.rs");
        let verbatim = concat!("path.", "display()");
        assert_eq!(src.matches(verbatim).count(), 0);
        let unknown_arg = concat!("path_notice_line(Path::new(", "arg))");
        assert_eq!(src.matches(unknown_arg).count(), 1);
        // The unknown-argument diagnostic keeps its near-miss /
        // does-not-take-a-value hint (shared helper, known names
        // only — the typed argument still renders bounded above).
        let hint = concat!("unknown_arg_hint", "(");
        assert_eq!(src.matches(hint).count(), 1);
        let description = concat!("cannot_load_description(&path, ", "&e)");
        assert_eq!(src.matches(description).count(), 3);
    }

    #[test]
    fn main_error_sinks_render_bounded_lines() {
        // Every error/argument this file splices into a dialog or
        // log line goes through the bounded escaped-line helpers:
        // the single-instance forward/lock, association, instance
        // server, startup load, record/playback strip and main
        // window creation, reload/ShowMe/drop load, and event-loop
        // errors. No verbatim error interpolation may creep back
        // in; the panic text stays verbatim by design (it is the
        // multi-line diagnostic surface, not an error splice).
        // Needles are assembled so this test's own source does not
        // match.
        let src = include_str!("main.rs");
        for verbatim in [
            concat!(": {", "e}"),
            concat!("({", "e})"),
            concat!("\\n{", "error}"),
            concat!("`{", "arg}`"),
        ] {
            assert_eq!(src.matches(verbatim).count(), 0, "{verbatim}");
        }
        assert!(
            src.matches("bounded_error_line(").count() >= 10,
            "error sinks must render via bounded_error_line"
        );
        assert!(
            src.matches("bounded_display_line(").count() >= 6,
            "load/argument sinks must render via bounded_display_line"
        );
    }
}
