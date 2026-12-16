//! Slint-generated code for the misc dialogs and the launcher window
//! (BUILD-1 split, step 2). Generated-only: no handwritten logic lives
//! here. `openrecorder-ui` re-exports everything below, keeping
//! `crate::WelcomeForm`, `crate::LauncherWindow` and friends working
//! unchanged in the dialog/launcher glue.
//!
//! Each generated file is included at the crate root, exactly as it
//! was in `openrecorder-ui`: the 16 entry points (13 misc dialogs +
//! launcher window + 2 launcher dialogs) have unique component names,
//! so no module wrappers are needed.

include!(concat!(env!("OUT_DIR"), "/misc_about.rs"));
include!(concat!(env!("OUT_DIR"), "/misc_bulk_timeouts.rs"));
include!(concat!(env!("OUT_DIR"), "/misc_color_picker.rs"));
include!(concat!(env!("OUT_DIR"), "/misc_exception.rs"));
include!(concat!(env!("OUT_DIR"), "/misc_fallback_prompt.rs"));
include!(concat!(env!("OUT_DIR"), "/misc_hotkey_bind.rs"));
include!(concat!(env!("OUT_DIR"), "/misc_image_overlay.rs"));
include!(concat!(env!("OUT_DIR"), "/misc_prompt.rs"));
include!(concat!(env!("OUT_DIR"), "/misc_schedule.rs"));
include!(concat!(env!("OUT_DIR"), "/misc_settings.rs"));
include!(concat!(env!("OUT_DIR"), "/misc_trial.rs"));
include!(concat!(env!("OUT_DIR"), "/misc_update_fail.rs"));
include!(concat!(env!("OUT_DIR"), "/misc_update_progress.rs"));
include!(concat!(env!("OUT_DIR"), "/misc_welcome.rs"));
include!(concat!(env!("OUT_DIR"), "/launcher_window.rs"));
include!(concat!(env!("OUT_DIR"), "/launcher_edit_hotkey.rs"));
include!(concat!(env!("OUT_DIR"), "/launcher_settings.rs"));

#[cfg(test)]
mod tests {
    use super::SettingsForm;

    /// WinForms `grpMouse.Enabled = false` disables every child
    /// effectively, even though the radio pair's own `Enabled` flag is
    /// frozen at its Load-time value (`mouse-radios-enabled`, seeded
    /// once by the shell). Unchecking "Record mouse" after loading
    /// with it checked must therefore disable the clicks-only /
    /// movement radios too — the Slint `GroupBoxPanel` only grays
    /// its caption, so the radios bind the effective flag. Loading
    /// with mouse recording off keeps the radios disabled even
    /// after checking the box: the frozen-flag quirk.
    #[test]
    fn mouse_radios_disabled_when_record_mouse_unchecked() {
        let form = SettingsForm::new().expect("settings form");
        // Loaded with "Record mouse" checked: radios enabled.
        form.set_mouse_radios_enabled(true);
        form.set_enable_mouse_rec(true);
        assert!(form.get_mouse_radios_effective_enabled());
        // Uncheck "Record mouse": grpMouse disables, radios follow.
        form.set_enable_mouse_rec(false);
        assert!(
            !form.get_mouse_radios_effective_enabled(),
            "radios stay enabled while Record mouse is unchecked"
        );
        // Loaded unchecked, then checked: frozen flag keeps them off.
        form.set_mouse_radios_enabled(false);
        form.set_enable_mouse_rec(true);
        assert!(!form.get_mouse_radios_effective_enabled());
    }
}

#[cfg(test)]
mod stdio_panic_guard {
    /// `println!`/`eprintln!`/`print!`/`eprint!` panic when the write
    /// fails — broken pipe, full disk, closed log pipe under cron.
    /// This is a generated-only crate: no handwritten diagnostic
    /// belongs here at all (informational lines live in
    /// `openrecorder-ui` behind the lossy engine
    /// `out_line!`/`err_line!`); this guard keeps a future edit from
    /// sneaking one in, mirroring the ui/engine/app guards.
    /// `build.rs` is exempt by construction: only `src/` is scanned,
    /// and cargo directives need `println!`. The Slint-generated
    /// code included from `OUT_DIR` is not scanned.
    #[test]
    fn no_panicking_stdio_macros_in_ui_misc_widgets_sources() {
        // Tokens built with concat! so this guard does not flag itself.
        let macros = [
            concat!("print", "ln!("),
            concat!("eprint", "ln!("),
            concat!("print", "!("),
            concat!("eprint", "!("),
        ];
        let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut dirs = vec![src];
        let mut offenders = Vec::new();
        while let Some(dir) = dirs.pop() {
            for entry in std::fs::read_dir(&dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    dirs.push(path);
                    continue;
                }
                if path.extension().is_some_and(|e| e == "rs") {
                    let text = std::fs::read_to_string(&path).unwrap();
                    for (i, line) in text.lines().enumerate() {
                        let trimmed = line.trim_start();
                        if trimmed.starts_with("//") {
                            continue;
                        }
                        for m in macros {
                            let mut from = 0;
                            while let Some(at) = line[from..].find(m) {
                                let at = from + at;
                                // Word boundary: `my_println!(` or a
                                // path-qualified lookalike is not the
                                // std macro.
                                let before_ok = at == 0
                                    || !matches!(
                                        line.as_bytes()[at - 1],
                                        b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'_' | b':'
                                    );
                                if before_ok {
                                    offenders.push(format!("{}:{}", path.display(), i + 1));
                                }
                                from = at + m.len();
                            }
                        }
                    }
                }
            }
        }
        assert!(
            offenders.is_empty(),
            "panicking stdio macros in generated-only crate (diagnostics belong in openrecorder-ui via out_line!/err_line!): {offenders:?}"
        );
    }
}
