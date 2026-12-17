<p align="center">
  <img src="assets/readme/banner.svg" alt="OpenMacroRecorder — free, open-source macro recorder and desktop automation in Rust" width="100%">
</p>

<p align="center">
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-Apache--2.0-blue.svg" alt="Apache-2.0 License"></a>
  <img src="https://img.shields.io/badge/Rust-stable-orange.svg" alt="Rust">
  <img src="https://img.shields.io/badge/UI-Slint-2379f4.svg" alt="Slint UI">
  <img src="https://img.shields.io/badge/platforms-Windows%20%7C%20macOS%20%7C%20Linux-lightgrey.svg" alt="Windows, macOS, Linux">
  <a href="https://github.com/quangdang46/open-macro-recorder/stargazers"><img src="https://img.shields.io/github/stars/quangdang46/open-macro-recorder?style=social" alt="GitHub stars"></a>
</p>

# OpenMacroRecorder

**Free, open-source macro recorder and desktop automation tool, written in Rust.**

OpenMacroRecorder records your mouse and keyboard, lets you edit the recorded
steps in a visual command list, and plays them back reliably — the classic
macro-recorder workflow, built as a fast, cross-platform native app with
[Rust](https://www.rust-lang.org/) and [Slint](https://slint.dev/).

Macros are stored in the plain-text `.mcr` format with 48 commands covering
input, logic, screen search, windows, files, and system actions — on Windows,
macOS, and Linux.

> **Status: active development.** The engine, playback, recording, and most
> features work today (2,100+ automated tests). The UI is feature-complete in
> code; final real-desktop verification on Windows/macOS is still in
> progress. See [Project status](#project-status) for an honest breakdown.

<p align="center">
  <img src="assets/readme/workflow.svg" alt="How it works: record mouse and keyboard, edit 48 commands, then play anywhere — hotkeys, scheduler, or a standalone compiled EXE" width="100%">
</p>

## Features

- **Record & play back** mouse moves, clicks, keystrokes, and delays with
  global hotkeys (record / play / pause / stop)
- **48 macro commands**, including:
  - Mouse & keyboard input, clipboard, and text typing
  - Loops, conditions (`IF` window / pixel / image / message), `GOTO`,
    subroutines, and variables
  - **Find image / find pixel** on screen (with a built-in WMF/EMF/EMF+
    metafile renderer for image matching)
  - Window management: activate, close, move, wait for window
  - File, process, network (VPN), and system actions
  - `RUN CSHARP` scripts executed through an installed .NET SDK
    (a runtime-only install cannot build them)
  - .NET-flavoured regular expressions (lookaround, backreferences,
    balancing groups, conditionals, …)
- **Desktop integration** — system tray (including Linux
  StatusNotifierItem), dark / high-contrast themes that follow the OS,
  and a whole-window UI scale setting (50–300%)
- **Visual editor** — command list with drag-and-drop, per-command edit
  dialogs, indent guides, and a macro launcher with per-macro hotkeys
- **Compile macros to a standalone executable** you can share — the
  output embeds the runner for the platform it was compiled on, so
  compile on (or supply a runner template for) the target platform
- **Scheduler** — run macros on a schedule (Windows Task Scheduler,
  macOS launchd, and Linux crontab backends)
- **`.mcr` macro files** — open, edit, and save macros in the plain-text
  `.mcr` format, including `.mcr` file association on Windows and Linux
  (double-click opens the macro in the editor; on macOS the bundled
  `.app` declares the `.mcr` document type — see
  `scripts/package-macos.sh` — pending verification on a real Mac)
- **Cross-platform backends** — Windows (Win32 low-level hooks), macOS
  (event taps), and Linux/X11 (XInput2 recording, EWMH window control,
  screen capture); on Wayland-native sessions input injection goes
  through the xdg-desktop-portal RemoteDesktop interface (one consent
  dialog, then a saved restore token), global hotkeys through the
  GlobalShortcuts portal, and recording through the InputCapture
  portal + libei (consent dialog; capture is barrier-triggered —
  push the pointer against a screen edge to start, and input is
  diverted from the desktop while capture is active, so it is not
  equivalent to X11 recording), screen capture reads PipeWire
  frames from the granted monitor stream (same consent as input
  injection, no second dialog), and text clipboard goes through
  the Clipboard portal on that same session (the selection lives
  while the session does; a clipboard-only macro therefore pays
  the same one-time consent dialog). Wayland-native sessions still
  cannot do window management, block physical input, or list
  windows — those commands warn instead of pretending to work

## Screenshots

Captured on Linux (X11). The same UI runs on Windows and macOS; final
real-desktop verification there is still in progress (see
[Project status](#project-status)).

![Main window with a macro in the command list](assets/readme/screenshots/main-window.png)

| Insert menu — all 48 commands | Per-command edit dialog |
|---|---|
| ![Insert menu listing the macro commands](assets/readme/screenshots/insert-menu.png) | ![Edit dialog for the Message box command](assets/readme/screenshots/edit-dialog.png) |

| Settings | Hotkey macro launcher |
|---|---|
| ![Settings dialog](assets/readme/screenshots/settings.png) | ![Hotkey Macro Launcher utility](assets/readme/screenshots/launcher.png) |

## Why OpenMacroRecorder?

Most macro recorders are Windows-only, closed-source, or abandoned.
OpenMacroRecorder aims to be the open alternative:

| | OpenMacroRecorder |
|---|---|
| Price | Free, Apache-2.0 licensed |
| Platforms | Windows, macOS, Linux |
| Macro format | Plain-text `.mcr` |
| Compile to EXE | Yes |
| Image/pixel search | Yes |
| Source | 100% Rust, no Electron |

## Build from source

Requirements: a recent stable [Rust toolchain](https://rustup.rs/). The
generated Slint code is split across several widget crates, so the GUI
builds within about 6 GB of RAM; on memory-tight machines add `-j1`.

```bash
git clone https://github.com/quangdang46/open-macro-recorder.git
cd open-macro-recorder

# Engine + CLI tools (lightweight)
cargo build --release -p openrecorder-engine -p openrecorder-app

# Full app including the GUI (default members; the internal spike
# crates are excluded)
cargo build --release
```

On Linux you also need the usual X11/Wayland development libraries
(`libxkbcommon-dev`, `libfontconfig-dev`, XCB/X11 dev packages) from your
distribution's package manager. Wayland screen capture additionally uses
the system `libpipewire-0.3` at runtime (loaded dynamically, so no
PipeWire development headers are needed to build).

Run the tests:

```bash
cargo test -p openrecorder-engine -p openrecorder-app
```

On macOS, assemble the `.app` bundle (recorder + launcher, icon, and
the `.mcr` document type) from the release binaries:

```bash
cargo build --release -p openrecorder-ui
scripts/package-macos.sh   # writes target/OpenMacroRecorder.app
```

On Linux, assemble an install tree + tarball (recorder + launcher,
`.desktop` entry, hicolor icons, and the `.mcr` MIME package) from
the release binaries:

```bash
cargo build --release -p openrecorder-ui
scripts/package-linux.sh   # writes target/open-macro-recorder-<version>-linux{,.tar.gz}
sudo tar -xzf target/open-macro-recorder-*-linux.tar.gz -C /
```

On Windows, assemble a portable folder + zip (all four executables,
which must stay together; the `.mcr` association registers itself
under HKCU on first launch), or add `--installer` for an NSIS
installer (per-user, no administrator rights; Start Menu shortcut,
`.mcr` association, uninstaller; needs `makensis` on PATH):

```bash
cargo build --release
scripts/package-windows.sh # writes target/open-macro-recorder-<version>-windows{,.zip}
scripts/package-windows.sh --installer # also writes ...-windows-setup.exe
```

## Project layout

```
crates/
  engine/   Core: command model, .mcr parse/serialize, playback, recording,
            settings, platform backends, image/metafile matching
  ui/       Slint frontend: recorder, editor dialogs, launcher, play strip
  ui-*-widgets/  Generated Slint code, split out to bound build memory
  app/      CLI, .mcr association, scheduler, compile-to-EXE + runner
packaging/  macOS .app bundle template (Info.plist, icon builder),
            Linux desktop/MIME files, Windows NSIS installer +
            assembly test
scripts/    Packaging helpers (package-macos.sh, package-linux.sh,
            package-windows.sh)
```

The engine is UI-independent and fully testable headlessly; the Slint UI is a
thin shell over it.

## Command line

Building the workspace produces four executables (in `target/release/`):

```bash
openrecorder [file.mcr] [/a] [/c] [/sched]   # GUI; /a autoplay, /c close
                                             # after autoplay, /sched scheduler
openrecorder --play <file.mcr|.mcrpack|.exe> # play headlessly, no GUI
openrecorder-launcher [nominimize]           # hotkey macro launcher
openrecorder-compile <in.mcr> -o <out.exe>   # compile a macro to a
                                             # standalone executable
                                             # (see --help for abort/pause
                                             # keys, --hideplaybox,
                                             # --blockinput, --force)
openrecorder-run [file.mcr|.mcrpack|.exe]    # play a macro / compiled exe
```

Every executable accepts `--help` and `--version` as its first argument.
Unknown arguments are a usage error (exit 1) rather than being ignored.

## Project status

Working today: recording/playback on Windows, macOS, and Linux/X11; all 48
commands; `.mcr` round-trip; compile-to-EXE; scheduler backends; launcher;
image/pixel search including WMF/EMF/EMF+ metafile rendering; .NET regex
compatibility; `RUN CSHARP` via an installed .NET SDK.

Still in progress: final pixel-level UI verification (screenshots above are
from Linux/X11), real-desktop smoke tests on Windows/macOS (including
verifying the Wayland portal paths — RemoteDesktop injection,
GlobalShortcuts hotkeys, InputCapture recording, PipeWire screen
capture, Clipboard selection — against real GNOME/KDE consent
dialogs), and some metafile rendering corners: glyph text fails
cleanly instead of rendering, exact GDI halftone is approximated, and
a few line-cap and image-effect variants are not implemented.

## Contributing

Issues and pull requests are welcome. Please keep changes focused and add
tests for engine behaviour. See [AGENTS.md](AGENTS.md) for build and test
conventions.

## License

[Apache-2.0](LICENSE) © OpenMacroRecorder contributors.

