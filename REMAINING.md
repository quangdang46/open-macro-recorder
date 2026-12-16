# Remaining work

Paused 2026-12-14, resumed 2026-12-15 (Asia/Saigon) at the maintainer's request. Work from this file;
nothing here is claimed done until it is verified on the target platform.

## Snapshot at pause (2026-12-14)

- Branch `main`, latest feature commit at pause: `73e3331`
  (hold-to-repeat for spinner and list scrollbars).
- Most recent verified counts: ui lib 566/0, app lib 153/0,
  scheduler 66/0, engine lib 865/0 (one known flaky C# stub test passes
  when run separately).
- Last overall VM verification (2026-12-13): 1698 passed / 0 failed /
  9 ignored across engine, app and ui, real binaries built, Xvfb GUI
  smoke, `windows-gnu` and `aarch64-apple-darwin` cross-checks passed.
  That is VM evidence only — not a claim that every platform is 100%.

## Decisions needed from the maintainer

1. **Bundle Liberation Sans?** Bundle the font (OFL, roughly 825 KB for
   two faces or 1.65 MB for four, plus the license notice) so Linux
   machines without Liberation/Arimo/Tahoma do not fall back to a wider
   font that can clip labels — or keep system-font fallback only.
2. **Culture/locale:** keep the current en-US pin for number/date
   parsing and formatting, or follow the system locale. Needs a
   decision plus reference behaviour to pin the details.

## Real-machine verification still outstanding

None of the following can be proven on the current VM; each item needs
evidence from the named platform before it is marked done.

### Windows (real machine)

- Trial gate, all edit/misc dialogs owner-modal behaviour, low-level
  hook recording/playback, global hotkeys, `block_input`, playback
  strip, scheduled tasks actually firing, compile-to-EXE end to end,
  native message-box icons, `RUN CSHARP` with a real .NET SDK,
  `.mcr` file association and single-instance behaviour,
  restart-as-admin, tray icon, file-watch event multiplicity,
  console handler / stuck BlockInput state, alternate data streams
  and ACL preservation on save.

### macOS (real machine)

- Owner-modal overlay, event tap including sleep/wake re-enable, TCC
  permission prompts, playback strip keys, launchd scheduling,
  `.app` association, VPN detection, `OPEN FILE --args`, VK_CLEAR and
  browser/launch virtual keys, tray, CGEventPost held-state,
  injection for OEM_102/Insert/Apps/NumLock/media keys, xattr/Finder
  tags, multiline `IF CLIPBOARD`.

### Linux desktop (real GNOME/KDE)

- Wayland portal consent flows for injection, capture, clipboard,
  global shortcuts and input capture; restore token must not
  re-prompt; `clipboard_enabled` on session restore; KDE MemFd vs
  DmaBuf capture; wlroots degradation; portal permission revoke;
  multi-monitor offsets; X11 desktop operations; `WAIT FOR CURSOR`
  theme names; machines with poor font fallback; AltGr/RMENU keysym;
  pkexec admin path; clipboard-manager interaction; 100k-row GUI
  scrolling; real screen reader pass; live theme flip on a real
  desktop; daemon behaviour across DST and suspend.

## Known residuals that are fixable without new hardware

- Theme: portal `SettingChanged` instant flip implemented 2026-12-15
  (fake-portal verified; real GNOME/KDE flip still needs desktop
  verification). Windows high-contrast captions follow system colors
  since 2026-12-16 (cross-checked, not yet verified on real
  Windows). Main client surfaces (main window, command list,
  launcher, dialog background) follow the system palette since
  2026-12-16; menus, palette rail, strips and per-form widget/label
  colours follow the palette since 2026-12-16, image-overlay
  included. macOS Increase Contrast and Linux GTK/KDE
  high-contrast themes are detected since 2026-12-16 with a
  max-contrast neutral palette approximation (no system palette is
  exposed there); real toggle/theme verification still pending.
  Text-only font scaling is unsafe with the fixed-pixel layouts
  (audited 2026-12-16); whole-window scaling shipped instead via
  the `UiScalePercent` setting (50-300, applies next launch,
  Settings > General control since 2026-12-16, Xvfb/real-desktop
  scale verification pending).
- Text-field context menu: Delete row, Undo/Paste greying by
  undo-stack/clipboard state, and right-click caret placement are
  blocked on the toolkit exposing delete-selection / can-undo /
  can-paste / byte-offset-for-position (audited 2026-12-15 against
  Slint 1.18.1; enablement matrix pinned by test). Faking Delete via
  cut would clobber the clipboard, and assigning text externally
  would wipe the undo stack.
- Shift+marquee is additive union like Ctrl (pinned 2026-12-16 as a
  deliberate approximation, not reference-verified; modifier sampled
  at mouse-down only). Launcher marquee shares the same intersect
  bounds since 2026-12-16.
- Linux tray backend implemented 2026-12-15 (StatusNotifierItem via
  ksni, watcher-missing fallback preserved); real GNOME/KDE display,
  click/menu, Passive hiding and shell-restart behaviour still need
  desktop verification (see Linux checklist above).
- Mouse-offsets anchor through pause pinned 2026-12-15 (anchor
  retained, paused movement does not move it); `Recorder::clear()`
  resets the anchor and remains without a UI caller by design.
- Atomic writes since 2026-12-16: orphan temp files in the config
  directory are swept at startup (stale foreign tmp only),
  rename-denied saves fall back to in-place writes, and hard-linked
  compile output is rejected (Unix inode + Windows volume/file-index
  identity since 2026-12-16, real NTFS run pending). Remaining:
  orphan tmp in arbitrary user directories is not swept, hard-linked
  compile output still breaks the link (hard-linked JSON stores write
  in place since 2026-12-16; atomic writers refuse non-regular
  destinations instead of destroying the node),
  and the read-only-directory COPY fallback can still truncate in
  place on ENOSPC (documented tradeoff).
- Launcher typed relative macro paths are stored absolute since
  2026-12-16 (validated against the current cwd, then absolutized
  lexically; pre-existing relative entries that resolve under the
  current cwd are migrated on load since 2026-12-16, unresolvable
  ones keep their spelling). Dash-leading open targets are
  absolutized/rejected since 2026-12-16 so xdg-open/`open` never
  see them as options (real macOS `open` behaviour unverified). Linux IME mode keys map to
  Hangul/Henkan keysyms since 2026-12-16 (VK_PROCESSKEY stays
  unmapped, synthetic).
- launchd/cron recurring start date honoured since 2026-12-15
  (guard at-or-after FirstRun; launchd hourly phase anchored when
  the interval divides a day). Real launchd/schtasks firing still
  needs macOS/Windows verification.
- Windows kill-on-close Job Object covers the dotnet child since
  2026-12-16 (cross-checked only); OPEN FILE/URL children detach by
  design (documented 2026-12-16). macOS Insert/NumLock/OEM_102/media keys inject
  since 2026-12-16 (Apps/Menu and MediaStop have no macOS
  equivalent); real-machine verification still pending.
- JSON store salvage limits: files over 4 MiB or nesting deeper
  than 512 fall back to defaults plus a `.bak` copy. JSONC comments
  and concatenated documents (first complete one wins) salvage since
  2026-12-16.
- UTF-32 without BOM `.mcr` rescued by sniffing since 2026-12-16;
  cp1258/SJIS/GBK remain out of scope. FIFO/device macro paths fail
  fast in the engine text reader; the app CLI still reads bytes
  directly so `--play /dev/stdin` keeps working (a FIFO there can
  block by design).
- Import picker during Replace recording fixed 2026-12-15 (only
  imported rows join the merge base).
- Ownership/xattr/ACL preservation verified on Linux tmpfs
  2026-12-16 (incl. setuid/setgid re-apply after write); macOS ACL
  copy via acl_get_file/acl_set_file is compile-checked only, real
  Finder tags/quarantine/ACL entries still need a Mac.

- Release profile audited 2026-12-16: strip-only kept (thin LTO
  shrank the compile tool 15% but grew the runner template, which
  is what compiled macros ship); GUI release size unmeasured on
  this VM. Runner trimmed 30.46 MB -> 27.58 MB on 2026-12-16 by
  dropping Slint's software renderer + system-tray from the app
  crate (no-GL machines now degrade to headless playback); further
  cuts need splitting the runner from the app lib or a rendering
  change, both maintainer decisions.

## Hard platform limits (documented, not bugs)

- Wayland: window operations, `block_input`, any-input and
  window-list are not available; the app warns instead.
- Metafile rendering: real glyph text fails cleanly (needs a font
  rasteriser and reference renders); exact GDI halftone is
  approximated; custom line caps beyond the filled-arrow/Default-fill
  subset, caps under an anisotropic tip, and image effects beyond
  ColorLookupTable are not implemented.

## How to resume

1. `git pull`, confirm a clean tree on `main`, and check for open PRs.
2. Clean `target/` if it has grown again (it was cleaned at pause);
   never clean while cargo is running, and run only one cargo
   process at a time.
3. Pick the highest-priority open item above: maintainer decision,
   then real-machine verification, then VM-fixable residuals.
4. Verify with the relevant crate tests plus a real binary/Xvfb smoke
   for UI changes; commit small, push frequently.
5. Update this file as items close; delete it when nothing remains.
