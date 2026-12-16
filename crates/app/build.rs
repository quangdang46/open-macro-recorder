fn main() {
    // PlaybackForm strip (W2-M1): the SAME component crates/ui compiles —
    // crates/app cannot depend on crates/ui, so the .slint is compiled
    // here too (image assets resolve relative to the .slint file, which
    // lives under crates/ui/ui and points at the shared assets/ tree).
    println!("cargo:rerun-if-changed=../ui/ui/playback_strip.slint");
    slint_build::compile("../ui/ui/playback_strip.slint").unwrap();

    // Compiled-runner prompt dialogs (MESSAGE BOX / IF MESSAGE / REPEAT /
    // SET CLIPBOARD prompts — extp_etl PromptForm + TopMostMessageBox
    // port). Lives in this crate because crates/ui cannot be a
    // dependency of crates/app.
    println!("cargo:rerun-if-changed=ui/runner_prompt.slint");
    slint_build::compile("ui/runner_prompt.slint").unwrap();

    // Windows icon for compiled macro exes: `openrecorder-run` IS
    // the extp.etl template (compile embeds its bytes into outputs),
    // and the specified behaviour embeds `app.ico` as its
    // ApplicationIcon. Scoped to `openrecorder-run` only;
    // `openrecorder-compile` is a build tool, not the shipped runner.
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        println!("cargo:rerun-if-changed=../../assets/recorder/app.ico");
        println!("cargo:rerun-if-changed=extp.manifest");
        let mut res = winresource::WindowsResource::new();
        res.set_icon(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../assets/recorder/app.ico"
        ));
        // VS_VERSIONINFO mirroring extp.etl's VERSIONINFO resource
        // (byte-extracted from the reference binary — all three reference
        // binaries carry identical strings, only InternalName/
        // OriginalFilename differ): FileVersion/AssemblyVersion
        // 0.1.0.0, Company "OpenMacroRecorder", Product/Title
        // "MacroRecorder", Copyright "Copyright © OpenMacroRecorder contributors".
        // extp_etl compiles as assembly "ExeTemplate" and the reference's
        // InternalName/OriginalFilename are the EXE names
        // ("ExeTemplate.exe"), NOT managed ".dll" names — verified
        // against the extracted RT_VERSION blob.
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
            .set("InternalName", "ExeTemplate.exe")
            .set("LegalCopyright", "Copyright © OpenMacroRecorder contributors")
            // Reference StringFileInfo has "LegalTrademarks" with an EMPTY
            // value — winresource skips empty strings, so it cannot be
            // emitted (documented residual, docs/internal design notes BJ5).
            .set("OriginalFilename", "ExeTemplate.exe")
            .set("ProductName", "MacroRecorder")
            .set_version_info(winresource::VersionInfo::FILEVERSION, version_fixed)
            .set_version_info(winresource::VersionInfo::PRODUCTVERSION, version_fixed)
            .set_version_info(winresource::VersionInfo::FILEFLAGSMASK, 0x3F)
            // Reference dwFileOS = 0x00000004 (VOS__WINDOWS32 only — the
            // .NET apphost does NOT set the VOS_NT high word).
            .set_version_info(winresource::VersionInfo::FILEOS, 0x00000004)
            .set_version_info(winresource::VersionInfo::FILETYPE, 1)
            .set_version_info(winresource::VersionInfo::FILESUBTYPE, 0)
            // .NET emits both the fixed-fileinfo fields AND the
            // StringFileInfo "FileVersion"/"ProductVersion" strings,
            // plus an "Assembly Version" string from AssemblyInfo.
            .set("FileVersion", &version_text)
            .set("ProductVersion", &version_text)
            .set("Assembly Version", &version_text);
        // extp.etl ships the 490-byte .NET SDK DEFAULT apphost manifest
        // (asInvoker, uiAccess=false, no dpiAware) as RT_MANIFEST id 1 —
        // embed the byte-verbatim extraction so compiled exes match.
        // winresource only emits the manifest block when FILETYPE is
        // set (it doubles as the manifest resource id).
        res.set_manifest_file(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/extp.manifest"
        ));
        // Same cross-compile caveat as crates/ui/build.rs — warn, don't
        // fail, when no rc toolchain is available off-Windows.
        let result = res.compile_for("openrecorder-run");
        if let Err(e) = result {
            if cfg!(windows) {
                panic!("winresource failed to embed the runner icon: {e}");
            }
            println!(
                "cargo:warning=winresource could not embed the runner icon \
                 (need llvm-rc or RC_PATH): {e}"
            );
        }
    }
}
