fn main() {
    println!("cargo:rerun-if-changed=src/hotkey_control.slint");
    println!("cargo:rerun-if-changed=ui/main_window.slint");
    println!("cargo:rerun-if-changed=ui/menu_strip.slint");
    println!("cargo:rerun-if-changed=ui/dialogs/misc_widgets.slint");
    println!("cargo:rerun-if-changed=ui/dialogs/win_datetime_picker.slint");
    println!("cargo:rerun-if-changed=ui/caption_button.slint");
    println!("cargo:rerun-if-changed=ui/menus.slint");
    println!("cargo:rerun-if-changed=ui/palette_rail.slint");
    println!("cargo:rerun-if-changed=ui/command_list.slint");
    println!("cargo:rerun-if-changed=ui/context_menu.slint");
    println!("cargo:rerun-if-changed=ui/playback_strip.slint");
    println!("cargo:rerun-if-changed=ui/record_strip.slint");
    slint_build::compile("src/hotkey_control.slint").unwrap();
    slint_build::compile("ui/menus.slint").unwrap();
    slint_build::compile("ui/palette_rail.slint").unwrap();
    // CommandList is also imported by main_window.slint (its CommandRow
    // struct lands in main_window.rs's public API); lib.rs wraps this
    // generated file in `command_list_widget` to avoid the collision.
    slint_build::compile("ui/command_list.slint").unwrap();
    // ContextMenu/ContextMenuPanel are also imported by main_window.slint
    // (its ContextMenuItem struct lands in main_window.rs's public API);
    // lib.rs wraps this generated file in `context_menu_widget`.
    slint_build::compile("ui/context_menu.slint").unwrap();
    slint_build::compile("ui/caption_button.slint").unwrap();
    slint_build::compile("ui/main_window.slint").unwrap();

    // PlaybackForm/RecordForm borderless strips (bead ui-strips-zpa).
    // Each is a top-level Window; PlaybackStrip/RecordStrip names are unique.
    slint_build::compile("ui/playback_strip.slint").unwrap();
    slint_build::compile("ui/record_strip.slint").unwrap();

    // Edit*Form dialogs: generated code lives in the
    // openrecorder-ui-edit-widgets crate (BUILD-1 split, step 1); the
    // rerun-if-changed lines below stay because the misc/launcher dialogs
    // compiled here import edit_dialog_base.slint and friends.
    println!("cargo:rerun-if-changed=ui/edit_dialog_base.slint");
    println!("cargo:rerun-if-changed=ui/dialog_window.slint");
    println!("cargo:rerun-if-changed=ui/dialog_caption.slint");
    println!("cargo:rerun-if-changed=ui/dialogs");

    // Misc dialogs (bead misc-k3x). misc_widgets.slint is an import-only
    // helper (WinSpinInt/WinRadioML/WinCheckBox/WinLink) and needs no entry.
    slint_build::compile("ui/dialogs/misc_welcome.slint").unwrap();
    slint_build::compile("ui/dialogs/misc_settings.slint").unwrap();
    slint_build::compile("ui/dialogs/misc_schedule.slint").unwrap();
    slint_build::compile("ui/dialogs/misc_bulk_timeouts.slint").unwrap();
    slint_build::compile("ui/dialogs/misc_prompt.slint").unwrap();
    slint_build::compile("ui/dialogs/misc_about.slint").unwrap();
    slint_build::compile("ui/dialogs/misc_trial.slint").unwrap();
    slint_build::compile("ui/dialogs/misc_update_progress.slint").unwrap();
    slint_build::compile("ui/dialogs/misc_update_fail.slint").unwrap();
    slint_build::compile("ui/dialogs/misc_exception.slint").unwrap();
    slint_build::compile("ui/dialogs/misc_color_picker.slint").unwrap();
    slint_build::compile("ui/dialogs/misc_image_overlay.slint").unwrap();
    slint_build::compile("ui/dialogs/misc_hotkey_bind.slint").unwrap();

    // Hotkey Macro Launcher window (bead launcher-window). Exports
    // LauncherWindow/LauncherRow — unique names, no module wrapper needed.
    println!("cargo:rerun-if-changed=ui/launcher_window.slint");
    slint_build::compile("ui/launcher_window.slint").unwrap();

    // Launcher dialogs (bead launcher-dialogs-kbd): EditHotkeyForm +
    // SettingsForm ports. Unique component names — no module wrapper.
    println!("cargo:rerun-if-changed=ui/dialogs/launcher_edit_hotkey.slint");
    println!("cargo:rerun-if-changed=ui/dialogs/launcher_settings.slint");
    slint_build::compile("ui/dialogs/launcher_edit_hotkey.slint").unwrap();
    slint_build::compile("ui/dialogs/launcher_settings.slint").unwrap();

    // Windows exe icon (internal design notes E2 residual / I22(d)): the specified behaviour
    // MacroRecorder.exe embeds MainForm.ico as application icon resource
    // id 1 so .mcr files show the macro icon in Explorer. The `openrecorder`
    // bin is the one registered by `file_assoc` (HKCU `<exe>,0`); the
    // `compile_for` scopes the resource to `openrecorder` only.
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        println!("cargo:rerun-if-changed=../../assets/recorder/app.ico");
        println!("cargo:rerun-if-changed=app.manifest");
        let mut res = winresource::WindowsResource::new();
        res.set_icon(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../assets/recorder/app.ico"
        ));
        // VS_VERSIONINFO mirroring the the desktop UI the specification —
        // both MacroRecorder.exe and MacroLauncher.exe ship
        // FileVersion/ProductVersion 0.1.0.0 with identical strings
        // (byte-extracted from the reference RT_VERSION blobs — see
        // audit/w10-platform-packaging-verify.md): InternalName/
        // OriginalFilename use the EXE names, dwFileOS is 0x00000004
        // (no VOS_NT high word), and .NET emits the fixed-fileinfo
        // fields plus the StringFileInfo FileVersion/ProductVersion
        // and an "Assembly Version" string.
        let version_5_9_0_0: u64 = (5u64 << 48) | (9u64 << 32) | (0u64 << 16) | 0u64;
        res.set("Comments", "Macro Recorder")
            .set("CompanyName", "OpenMacroRecorder")
            .set("FileDescription", "MacroRecorder")
            .set("InternalName", "MacroRecorder.exe")
            .set("LegalCopyright", "Copyright © OpenMacroRecorder contributors")
            // Reference StringFileInfo has "LegalTrademarks" with an EMPTY
            // value — winresource skips empty strings, so it cannot be
            // emitted (documented residual, docs/internal design notes BJ5).
            .set("OriginalFilename", "MacroRecorder.exe")
            .set("ProductName", "MacroRecorder")
            .set_version_info(winresource::VersionInfo::FILEVERSION, version_5_9_0_0)
            .set_version_info(winresource::VersionInfo::PRODUCTVERSION, version_5_9_0_0)
            .set_version_info(winresource::VersionInfo::FILEFLAGSMASK, 0x3F)
            .set_version_info(winresource::VersionInfo::FILEOS, 0x00000004)
            .set_version_info(winresource::VersionInfo::FILETYPE, 1)
            .set_version_info(winresource::VersionInfo::FILESUBTYPE, 0)
            .set("FileVersion", "0.1.0.0")
            .set("ProductVersion", "0.1.0.0")
            .set("Assembly Version", "0.1.0.0");
        // MacroRecorder.exe / MacroLauncher.exe embed a 2583-byte
        // RT_MANIFEST (asInvoker + dpiAware/dpiAwareness) — byte-
        // identical to the reference's app.manifest; the vendored copy at
        // crates/ui/app.manifest is byte-verbatim. winresource only
        // emits the manifest block when FILETYPE is set (it doubles as
        // the manifest resource id).
        res.set_manifest_file(concat!(env!("CARGO_MANIFEST_DIR"), "/app.manifest"));
        // Native Windows uses rc.exe from the MSVC toolkit; cross-compiling
        // needs llvm-rc (LLVM) on PATH or RC_PATH. Don't fail the build over
        // the icon when cross-compiling without an rc toolchain — warn so
        // the exe is still produced, just without the resource.
        let result = res.compile_for("openrecorder");
        if let Err(e) = result {
            if cfg!(windows) {
                panic!("winresource failed to embed the .mcr icon: {e}");
            }
            println!(
                "cargo:warning=winresource could not embed the .mcr icon \
                 (need llvm-rc or RC_PATH): {e}"
            );
        }

        // MacroLauncher.exe embeds its own app.ico (the launcher icon,
        // not the recorder's) — embed it for `openrecorder-launcher` too.
        println!("cargo:rerun-if-changed=../../assets/launcher/app.ico");
        let mut res = winresource::WindowsResource::new();
        res.set_icon(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../assets/launcher/app.ico"
        ));
        // Same reference-extracted VS_VERSIONINFO as the recorder — the
        // only differing strings are InternalName/OriginalFilename
        // (MacroLauncher.exe).
        res.set("Comments", "Macro Recorder")
            .set("CompanyName", "OpenMacroRecorder")
            .set("FileDescription", "MacroRecorder")
            .set("InternalName", "MacroLauncher.exe")
            .set("LegalCopyright", "Copyright © OpenMacroRecorder contributors")
            // Reference StringFileInfo has "LegalTrademarks" with an EMPTY
            // value — winresource skips empty strings, so it cannot be
            // emitted (documented residual, docs/internal design notes BJ5).
            .set("OriginalFilename", "MacroLauncher.exe")
            .set("ProductName", "MacroRecorder")
            .set_version_info(winresource::VersionInfo::FILEVERSION, version_5_9_0_0)
            .set_version_info(winresource::VersionInfo::PRODUCTVERSION, version_5_9_0_0)
            .set_version_info(winresource::VersionInfo::FILEFLAGSMASK, 0x3F)
            .set_version_info(winresource::VersionInfo::FILEOS, 0x00000004)
            .set_version_info(winresource::VersionInfo::FILETYPE, 1)
            .set_version_info(winresource::VersionInfo::FILESUBTYPE, 0)
            .set("FileVersion", "0.1.0.0")
            .set("ProductVersion", "0.1.0.0")
            .set("Assembly Version", "0.1.0.0");
        // Same 2583-byte app.manifest as the recorder (byte-identical
        // in the reference binaries).
        res.set_manifest_file(concat!(env!("CARGO_MANIFEST_DIR"), "/app.manifest"));
        let result = res.compile_for("openrecorder-launcher");
        if let Err(e) = result {
            if cfg!(windows) {
                panic!("winresource failed to embed the launcher icon: {e}");
            }
            println!(
                "cargo:warning=winresource could not embed the launcher icon \
                 (need llvm-rc or RC_PATH): {e}"
            );
        }
    }
}
