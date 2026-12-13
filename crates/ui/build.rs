fn main() {
    // No slint_build::compile() calls here any more (BUILD-1 split,
    // step 2): all generated Slint code lives in the generated-only
    // crates openrecorder-ui-main-widgets / -edit-widgets /
    // -misc-widgets, whose build.rs files own the compile() calls and
    // rerun-if-changed lines for the .slint sources in ui/ and src/.
    // This build script only embeds the Windows exe resources below.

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
