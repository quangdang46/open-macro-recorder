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
        // Fixed-fileinfo version derived from the workspace package
        // version (same source as `--version`/About) with a trailing
        // `.0` build field — a hard-coded tuple here previously kept
        // shipping a stale fixed version that disagreed with the
        // StringFileInfo strings below after a version bump.
        let pkg_version = std::env::var("CARGO_PKG_VERSION").unwrap_or_default();
        // Numeric core only: a prerelease/build-metadata suffix
        // (`0.2.0-beta.1`) must not leak into the four-field text
        // (`0.2.0-beta.1.0`) or zero the patch field, and each WORD
        // component clamps at 65535 so it cannot bleed into its
        // neighbour. Mirrors `dialogs_misc::version_text_for`.
        let core = pkg_version.split(['-', '+']).next().unwrap_or_default();
        let mut parts = core
            .split('.')
            .map(|n| n.parse::<u64>().unwrap_or(0).min(0xFFFF));
        let (major, minor, patch) = (
            parts.next().unwrap_or(0),
            parts.next().unwrap_or(0),
            parts.next().unwrap_or(0),
        );
        let version_fixed: u64 = (major << 48) | (minor << 32) | (patch << 16);
        let version_text = format!("{major}.{minor}.{patch}.0");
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
            .set_version_info(winresource::VersionInfo::FILEVERSION, version_fixed)
            .set_version_info(winresource::VersionInfo::PRODUCTVERSION, version_fixed)
            .set_version_info(winresource::VersionInfo::FILEFLAGSMASK, 0x3F)
            .set_version_info(winresource::VersionInfo::FILEOS, 0x00000004)
            .set_version_info(winresource::VersionInfo::FILETYPE, 1)
            .set_version_info(winresource::VersionInfo::FILESUBTYPE, 0)
            .set("FileVersion", &version_text)
            .set("ProductVersion", &version_text)
            .set("Assembly Version", &version_text);
        // RT_MANIFEST from crates/ui/app.manifest (asInvoker +
        // PerMonitorV2 dpiAwareness with a True/PM dpiAware fallback,
        // longPathAware, supportedOS up to Windows 10/11). It started
        // as the reference manifest and was deliberately extended
        // beyond it for modern Windows; the manifest wins over the
        // engine's runtime SetProcessDpiAwarenessContext call.
        // winresource only emits the manifest block when FILETYPE is
        // set (it doubles as the manifest resource id).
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
            .set_version_info(winresource::VersionInfo::FILEVERSION, version_fixed)
            .set_version_info(winresource::VersionInfo::PRODUCTVERSION, version_fixed)
            .set_version_info(winresource::VersionInfo::FILEFLAGSMASK, 0x3F)
            .set_version_info(winresource::VersionInfo::FILEOS, 0x00000004)
            .set_version_info(winresource::VersionInfo::FILETYPE, 1)
            .set_version_info(winresource::VersionInfo::FILESUBTYPE, 0)
            .set("FileVersion", &version_text)
            .set("ProductVersion", &version_text)
            .set("Assembly Version", &version_text);
        // Same app.manifest as the recorder.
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
