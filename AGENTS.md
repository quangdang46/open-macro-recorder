# AGENTS.md

Guidance for contributors and coding agents working on OpenMacroRecorder.

## Project layout

- `crates/engine` — core: command model, `.mcr` parse/serialize, playback,
  recording, settings, platform backends, image/metafile matching.
- `crates/ui` — Slint frontend: recorder, editor dialogs, launcher, play strip.
- `crates/ui-edit-widgets`, `crates/ui-edit34-widgets`,
  `crates/ui-main-widgets`,
  `crates/ui-misc-widgets` — generated-only Slint code (Edit*Form dialogs;
  main window/menus/strips; misc dialogs + launcher), split out of
  `crates/ui` so each rustc invocation stays within memory limits (the
  `.slint` sources remain in `crates/ui/ui/`; `crates/ui` re-exports all
  three, so `crate::<Component>` paths are unchanged).
- `crates/app` — CLI, `.mcr` file association, scheduler, compile-to-EXE and
  the compiled-macro runner.
- `assets/` — icons and README artwork.
- `tests/` — macro fixtures used by the engine test suites.

## Build and test

```bash
# Engine + CLI tools (lightweight)
cargo build -p openrecorder-engine -p openrecorder-app

# Tests
cargo test -p openrecorder-engine -p openrecorder-app

# Full app including the GUI. The generated Slint code is split across
# the ui-*-widgets crates, so this builds within ~6 GB of RAM; on
# memory-tight machines use `-j1` — parallel rustc invocations on the
# widget crates thrash.
cargo build
```

On Linux, the usual X11/Wayland development libraries are required
(`libxkbcommon-dev`, `libfontconfig-dev`, XCB/X11 dev packages; PipeWire is loaded dynamically at
runtime, no dev headers needed).

## Working conventions

- Run one `cargo` process at a time; concurrent builds contend on the target
  directory lock and memory.
- Clean the `target/` directory regularly instead of letting it grow to tens
  of gigabytes; never clean while a cargo process is running.
- Keep changes small and focused, with tests for engine behaviour. Behaviour
  quirks that are pinned by fixture tests are deliberate — check the fixture
  and its comments before "fixing" them.
- Commit frequently with clear messages; the commit identity is configured
  repo-locally.
- The engine is UI-independent and fully testable headlessly; keep it that
  way. Platform-specific code lives behind the backend modules.
- Do not claim Windows/macOS GUI behaviour is verified without evidence from
  the relevant platform; note verification limits in commit messages.

## License

Apache-2.0. See `LICENSE` and `NOTICE`.
