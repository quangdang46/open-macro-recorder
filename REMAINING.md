# Remaining work

Paused 2026-12-14, resumed 2026-12-15 (Asia/Saigon) at the maintainer's
request. Work from this file; nothing here is claimed done until it is
verified on the target platform.

## Snapshot (2026-12-17)

- Two more audit slices merged 2027-01-02 (merged head
  d5f3e964, targeted green `-j1` flock on merged head:
  engine sole_pixel_colour 1/0, ui
  toolbar_and_menu_strip_press 1/0 Xvfb; both
  fail-first): sole-colour pixel rows (`FIND PIXEL :
  0xFF0000`, `IF PIXEL FOUND : 00FF0000`) no longer abort
  the whole macro load — every dialog hex spelling the
  canonical position accepts now loads there too, while
  all-digit non-6-digit stays an error (decimal
  ambiguity) and `#`/sign/past-cap stay rejected.
  Toolbar buttons (RECORD/PLAY/Settings/carets) and
  menu-strip titles no longer fire on a stale release
  after Alt+Tab mid-press; deactivation cancels the
  press latch like caption/palette. Residuals:
  HotkeyControl modifier-only transient, modal caption
  funnel, strip no-activate stale-release, stale
  integration pins, DOC-20; maintainer decisions,
  glyph/halftone oracle.
- Two more audit slices merged 2027-01-02 (merged head
  2234c77a, targeted green `-j1` flock on merged head:
  app bare_noun_and_per_frequency 1/0, ui
  checkbox_press_does_not_survive 1/0 Xvfb; both
  fail-first): scheduler Frequency bare nouns and
  per/each spellings (`week`/`per week`/`each month`,
  collapsed inner spacing) load as picked and heal
  canonical instead of falling back to Daily and firing
  a weekly/monthly/hourly macro every day; plurals and
  `biweekly` keep the unknown-frequency Daily fallback.
  Checkbox/radio/link press latch now clears on
  deactivation, so a stale release after Alt+Tab cannot
  toggle/select/fire without a fresh press. Residuals:
  HotkeyControl modifier-only transient, stale-release
  caption/strip/palette buttons, DOC-20; maintainer
  decisions, glyph/halftone oracle.
- Two more audit slices merged 2027-01-02 (merged head
  d906d482, targeted green `-j1` flock on merged head:
  app weekday_variant_ordinal 1/0, ui
  button_press_does_not_survive 1/0 Xvfb; both
  fail-first): scheduler hand-edited spellings load as
  written — `Tues`/`Thur`/`Thurs`/`Mon.` weekday
  variants, ordinal `DayOfMonth` (`15th`/`1st`, wrong
  suffix still unparsed), Frequency synonyms
  (`once`/`every week|month|hour`); ambiguous `T`/`Th`
  still unparsed. Shared dialog/Welcome/launcher
  buttons no longer keep pressed paint or fire on a
  stale release after window deactivation mid-press;
  a fresh press is required. Residuals: HotkeyControl
  modifier-only transient state, stale-release on
  caption/checkbox/radio/link, Frequency bare nouns,
  DOC-20; maintainer decisions, glyph/halftone oracle.
- Two more audit slices merged 2027-01-02 (merged head
  e6bca503, targeted green `-j1` flock on merged head:
  app weekday_name_day_of_week 1/0, ui
  f2_latch_does_not_survive 1/0 Xvfb; both fail-first):
  scheduler `DayOfWeek` hand-edited as a weekday name
  (`"Monday"`/`"MON"`, the spelling the dialog and
  schtasks/cron lines show) failed the whole entry into
  unparsed so the weekly schedule never ran; full and
  3-letter English names now load as picked and heal to
  the canonical integer, garbage/ambiguous still
  unparsed. The F2 pick/confirm latch in the pixel and
  colour-picker dialogs fired on any F2 release, so a
  release missed during Alt+Tab left it armed and a
  later modified F2 chord fired the pick; release must
  now be bare too. Residuals: `Tues`/`Thurs`/`Mon.`
  weekday variants, `DayOfMonth:"15th"`, Frequency
  synonyms, HotkeyControl modifier-only transient
  state, button pressed paint after deactivation;
  maintainer decisions, glyph/halftone oracle.
- Two more audit slices merged 2027-01-02 (merged head
  541b7878, targeted green `-j1` flock on merged head:
  engine word_bool 2/0, app bool_flag 9/0, ui
  thumb_drag_stops_on 2/0 + word_bool 1/0 Xvfb;
  fail-first): word-bool spellings
  (yes/no/on/off/enabled/disabled) now load in launcher
  stores (Enabled/StartLauncherMinimized/AutoStart —
  `"no"` previously fell back to true and armed a
  disabled hotkey) and compile CLI bool flags
  (`--hideplaybox=1/yes`); garbage/`2`/`y`/`n` still
  rejected. Scrollbar thumb drag latch
  (command-list/launcher/Welcome) now clears on window
  deactivation instead of continuing to drag on hover
  after Alt+Tab back. Residuals: scheduler DayOfWeek
  weekday names, launcher Key/Modifier lossy predicate,
  Windows reg_bool word forms DOC-20; maintainer
  decisions, glyph/halftone oracle.
- Two more audit slices merged 2027-01-02 (merged head
  319c254d, targeted green `-j1` flock on merged head:
  app numeric_string_fields 1/0, engine word_bool 1/0 +
  vk_by_key_name_accepts_spaced 1/0, ui
  trackbar_drag_stops 1/0 Xvfb; fail-first): hand-edited
  spellings load as written — scheduler Time/FirstRun/
  Frequency as JSON numbers no longer kill the whole
  entry into unparsed, settings bool words
  (yes/no/on/off/enabled/disabled) and spaced key
  aliases (Page Up, Print Screen, Caps Lock) load as
  denoted, ambiguous spellings unchanged. A TrackBar
  drag latch survived its tab page hiding mid-drag, so
  a plain move after re-show jumped the value; any
  focus loss (and enabled flips for TrackBar/spinner)
  now clears it. Residuals: launcher store bool words,
  dialog-close deactivation DOC-20; maintainer
  decisions, glyph/halftone oracle.
- Two more audit slices merged 2027-01-02 (merged head
  468851ea, targeted green `-j1` flock on merged head:
  engine wait_for_user_canonical 1/0, ui
  scrollbar_hold_latches 1/0 Xvfb; both fail-first):
  canonical `WAIT FOR USER` lines naming the resume
  chord (`Q : Ctrl`) aborted the whole macro load while
  every other surface takes key/modifier names; name
  spellings now load via the shared settings grammar,
  numerics keep exact readings, unknown names still
  error. Multiline-editor and Welcome recent-list
  scrollbar hold latches survived content shrinking to
  fit mid-hold (press area disabled/destroyed, no
  pointer-up), so drag/repeat resumed on regrow with
  no button held; content-fit now clears the latches
  and clamps scroll position. Residuals: full chord in
  WAIT FOR USER key field beside modifiers field
  (deliberate error), scheduler string fields as JSON
  numbers, spaced key aliases, TrackBar/spinner
  enabled-flip mid-hold unproven, DOC-20;
  decisions/glyph-halftone.
- Two more audit slices merged 2027-01-02 (merged head
  cfd3454a, targeted green `-j1` flock on merged head:
  app modifier_name_spellings 1/0, ui caption_drag_latch
  1/0 Xvfb; both fail-first): compile CLI
  `--abortkeymod`/`--pausekeymod` only accepted the raw
  0-15 bitmask while every other surface takes modifier
  names; name spellings (`Ctrl+Alt`, `control`, `win`,
  `none`, padded) now load via the shared settings
  grammar, numerics unchanged, unknown/contradictory
  names still error. Main-window caption drag latch
  survived Alt+Tab deactivation, so the first hover move
  after returning began a window drag with no button
  held; deactivation now clears it (spinner
  re-enable-while-held seed verified stale, pinned).
  Residuals: COPY/OPEN first-column separator inherent,
  multiline scrollbar shrink-mid-hold unproven, real
  Alt+Tab DOC-20; decisions/glyph-halftone.
- Two more audit slices merged 2027-01-02 (merged head
  9c429620, targeted green `-j1` flock on merged head:
  engine describe 12/0, ui hold_to_repeat 4/0 Xvfb;
  both fail-first): COPY FILE with a blank destination
  copied as `COPY FILE : from.txt`, bare COPY/OPEN FILE
  rows, and WAIT FOR USER chords with an unnamed key
  (displayed as bare modifiers or blank) aborted the
  whole macro load; they now load empty destination /
  empty defaults / key 0 keeping modifiers, mode and
  timeout, re-save canonical, malformed neighbours
  still error. Calendar nav hold-repeat latched when
  the held direction reached the MinDate/MaxDate bound
  and its TouchArea disabled itself, swallowing the
  release; nav-step now clears the latch once the held
  direction is exhausted. Residuals: unnamed VK code
  unrecoverable from display (inherent), separator in
  COPY/OPEN first column still ambiguous, spinner
  re-enable-while-held not demonstrated, real mouse/
  MonthCalendar DOC-20; decisions/glyph-halftone.
- Two more audit slices merged 2027-01-02 (merged head
  2d35d22b, targeted green `-j1` flock on merged head:
  engine bare_name 7/0, ui hold_to_repeat 3/0 Xvfb;
  both fail-first): single-text-detail commands whose
  detail column is legitimately blank (empty COMMENT/
  TYPE TEXT/LABEL/GOTO/IF WINDOW EXISTS etc., prompt-mode
  SET CLIPBOARD) copied as the bare keyword aborted the
  whole macro load; bare names now load empty defaults
  and re-save canonical, never-blank details and
  `GOTO :`-style truncated lines still error. Calendar
  popup nav arrows were click-only (native MonthCalendar
  repeats at 350ms) and TrackBar/image-overlay drags had
  no pointer-cancel branch; nav now hold-repeats and
  drags clear on cancel. Residuals: COPY FILE/OPEN FILE
  blank-second-column forms, WAIT FOR USER unnamed-VK
  copy, nav button disabling mid-hold, real mouse/
  MonthCalendar DOC-20; decisions/glyph-halftone.
- Two more audit slices merged 2027-01-02 (merged head
  5138757e, targeted green `-j1` flock on merged head:
  engine describe_detail 3/0, ui deactivation 4/0 Xvfb;
  both fail-first): a MOUSE command with an undefined
  event code displays it decimal (e.g. 523), and copying
  those detail columns into a `.mcr` aborted the whole
  load; the numeric event field is now accepted in
  describe-column position, canonical positional reading
  unchanged, malformed columns still error. Pointer
  latches in launcher and dialogs (scrollbar/marquee,
  spinner repeat, multiline/Welcome scrollbars, trackbar
  and image-overlay drags) kept acting while the window
  was inactive after Alt+Tab; window deactivation now
  cancels them. Residuals: ambiguous positional describe
  cases pinned, WAIT FOR USER unnamed-VK display copy
  still aborts, real Alt+Tab DOC-20; maintainer
  decisions, glyph/halftone oracle.
- Two more audit slices merged 2027-01-02 (merged head
  41e0fdb0, targeted green `-j1` flock on merged head:
  engine bare_name_describe_copy_of_image_and_csharp_commands_loads
  1/0, ui scrollbar_hold_repeat_stops_on_window_deactivation
  1/0 Xvfb; both fail-first): FIND IMAGE / IF IMAGE /
  RUN CSHARP show no detail columns, so copying the displayed
  bare-name row into a .mcr aborted the whole macro load;
  bare names now load with empty payload/code and re-save
  canonical, malformed payloads still error. Holding the
  command-list scrollbar arrow and switching away left the
  hold-to-repeat latched scrolling an inactive window;
  deactivation now cancels command-list pointer latches
  (scrollbar repeat, row drag, marquee). Residuals: launcher
  and edit-dialog hold-repeat latches in separate windows,
  scrollbar thumb-drag resume, positional describe-copy
  ambiguities; real DOC-20; maintainer decisions,
  glyph/halftone oracle.
- Two more audit slices merged 2027-01-02 (merged head
  f8871264, targeted green `-j1` flock on merged head:
  engine open_file_describe_copy_with_separator_in_arguments_loads
  1/0, ui menu_mode_state_clears 2/0 Xvfb; both
  fail-first): OPEN FILE arguments containing a flag-like
  `0`/`1` separator segment (e.g. `--count : 1 : --verbose`)
  reloaded truncated with run-as-administrator flipped;
  a flag anchoring the last field now wins past canonical
  length, pinned extra-field readings unchanged. Menu-mode
  state survived deactivation with no focus holder (Slint
  delivers WindowActiveChanged only to the focus item, bare
  Alt dead); kb scope now takes initial focus, shell still
  moves focus to the command list at startup. Residuals:
  describe copies with no anchored flag stay positional
  (`a : 1`, `a : yes` fixture-pinned), deactivation
  mid-drag pointer latch, separator in OPEN FILE filename /
  COPY FILE source (dialog-refused by design); real DOC-20;
  maintainer decisions, glyph/halftone oracle.
- Two more audit slices merged 2027-01-02 (merged head
  5bee237f, targeted green `-j1` flock on merged head:
  engine open_file_describe_copy_with_separator_in_arguments_loads
  1/0, ui menu_mode_state_clears_on_window_deactivation
  1/0 Xvfb; both fail-first): OPEN FILE arguments
  containing `" : "` copied from the displayed columns
  (admin flag not shown) truncated at the separator,
  an arguments segment read as the flag; with no
  flag-like tail the whole tail now re-joins as
  arguments, canonical lines unchanged. Menu-mode key
  state survived window deactivation (stale Alt pending
  toggled on Alt+Tab return, missed F10 release latched,
  dropdowns stayed armed); deactivation now dismisses
  popup chrome and clears the latches. Residuals:
  flag-like/flag-attempt arguments segments, separator
  in OPEN FILE filename / COPY FILE source (dialog-
  refused by design), deactivation with no focus holder,
  kb-scope path unpinned; real DOC-20; maintainer
  decisions, glyph/halftone oracle.
- Two more audit slices merged 2027-01-02 (merged head
  3d7993bd, targeted green `-j1` flock on merged head:
  engine caption_describe_copy_with_separator_in_name_loads
  1/0, ui alt_menu_mode_toggles_on_release_not_chord_or_repeat
  1/0 Xvfb; both fail-first): IF WINDOW EXISTS/IN FOCUS,
  IF PROCESS EXISTS, CLOSE/SWITCH WINDOW describe copies
  truncated captions containing `" : "` at the separator
  (flag segment read positionally), silently targeting
  the wrong window/process; with no flag-like tail the
  whole tail now re-joins as caption, canonical lines
  unchanged. Alt+wheel over an open MenuStrip dropdown
  still toggled menu mode on Alt release (Flickable ate
  the wheel before the cancelling catcher); dropdown
  panels/catcher now report the wheel, clearing pending.
  Residuals: Alt release mid-press on clicked-only
  surfaces, focus-loss menu-mode survival, COPY/OPEN FILE
  first-field separator ambiguity, stale integration
  pins; real AT/Wayland/Windows/macOS DOC-20; maintainer
  decisions, glyph/halftone oracle.
- Two more audit slices merged 2027-01-02 (merged head
  6aea7860, targeted green `-j1` flock on merged head:
  engine preexisting_broken_lock_file_is_healed 1/0, ui
  alt_menu_mode_toggles_on_release_not_chord_or_repeat
  1/0 Xvfb; both fail-first): a pre-existing lock file
  stripped of owner-read (0000 under extreme umask or
  later chmod) made every launch unguarded/duplicate;
  it is now healed by restoring only 0400 for a real
  regular file owned by euid (symlink/other-owner
  untouched). Bare Alt toggled menu mode on key-down,
  so Alt+Tab/hotkey chords left it stuck on and Alt
  auto-repeat re-toggled; Alt now toggles on release
  only when no chord intervened, and held F10 latches.
  Residuals: mouse click while Alt held then release
  still toggles, Alt+letter mnemonics absent per spec;
  real AT/Wayland/Windows/macOS DOC-20; maintainer
  decisions, glyph/halftone oracle.
- Two more audit slices merged 2027-01-02 (merged head
  74a87f05, targeted green `-j1` flock on merged head:
  engine wait_describe_copy_with_separator_in_name_loads
  1/0, ui shutdown_combo_nav_key_resets_type_ahead 1/0
  Xvfb; both fail-first): WAIT FOR PROCESS/WINDOW
  describe-copy with `" : "` in the name/caption silently
  flipped to wait-disappear or truncated on load; the
  name is now re-joined with a default tail only when the
  positional tail is non-canonical, so no loadable
  canonical line is reinterpreted. Read-only combo
  type-ahead survived arrows/wheel/Home/End, so typing
  after navigating jumped back to the stale buffer match;
  navigation now resets it. Residuals: strip pressed
  visual, HotkeyBind grid type-ahead reset, sibling
  describe-copy truncation (IF PROCESS/WINDOW, CLOSE/
  SWITCH WINDOW), stale integration pins; real
  AT/Wayland/Windows/macOS DOC-20; maintainer
  decisions, glyph/halftone oracle.
- Two more audit slices merged 2027-01-02 (merged head
  032e11c5, targeted green `-j1` flock on merged head:
  app decimal_string_numeric_spellings_load 1/0, ui
  newline 4/0 Xvfb; both fail-first): scheduled.json
  numeric fields written as decimal strings (`"15.0"`,
  `"+2.00"`, past-i64 digit strings) were silently
  unparsed so the schedule never fired; they now load
  through the shared decimal-string grammar settings
  and launcher already use. Ctrl+Enter did nothing in
  the AcceptsReturn=false multiline fields (IF CLIPBOARD
  compared value, PromptForm), the only keyboard way to
  insert a newline there, while Alt/Win+Enter wrongly
  inserted one; Ctrl+Enter now inserts at the caret and
  Alt/Win+Enter is swallowed. Residuals: real
  AT/Wayland/Windows/macOS DOC-20; maintainer
  decisions, glyph/halftone oracle.
- Two more audit slices merged 2027-01-02 (merged head
  6a7e2df9, targeted green `-j1` flock on merged head:
  engine describe_detail_columns_of_pixel_move_and_wait_process_load
  1/0, ui launcher_focus_rect_tracks_focused_row 1/0 Xvfb;
  both fail-first): a MOVE WINDOW caption containing
  `" : "` made its displayed caption+rect columns abort
  the whole macro load when copied into a `.mcr`; an
  integer rect tail now rescues the re-joined caption,
  only when the canonical parse itself fails, so no
  loadable canonical line is reinterpreted. Neither
  list painted the comctl32 dotted focus rect, so
  Ctrl+arrow focus-only moves (and right-click anchor
  moves) were invisible while Space/Shift+arrow acted
  on that row; launcher and command list now draw it
  on the focused row while the list holds keyboard
  focus (white on selection, HC honoured). Residuals:
  WAIT FOR PROCESS name containing `" : "` silently
  flips to wait-disappear, colours wider than 6 hex
  digits, strip pressed visual, pre-existing context
  type-ahead space failure in main bin suite; real
  AT/Wayland/Windows/macOS DOC-20; maintainer
  decisions, glyph/halftone oracle.
- Two more audit slices merged 2027-01-02 (merged head
  3c933727, targeted green `-j1` flock on merged head:
  engine describe_detail 3/0, ui
  launcher_row_click_uses_press_time_modifiers 1/0 Xvfb;
  both fail-first): the last describe() detail forms —
  FIND/IF PIXEL hex-only colour, MOVE WINDOW caption+rect,
  WAIT FOR PROCESS name-only — aborted the whole macro
  load when copied into a `.mcr`; they now load with
  defaults for unshown fields and re-save canonical,
  canonical lines and garbage handling unchanged.
  Launcher row selection sampled Ctrl/Shift at mouse-up,
  so releasing Ctrl a hair before the button collapsed a
  multi-selection; modifiers are now captured at press
  like comctl32 and the command list. Residuals: colours
  wider than 6 hex digits, caption/name containing
  `" : "` in describe copies, launcher anchor focus rect,
  strip pressed visual; real AT/Wayland/Windows/macOS
  DOC-20; maintainer decisions, glyph/halftone oracle.
- Two more audit slices merged 2027-01-02 (merged head
  01413fc7, targeted green `-j1` flock on merged head:
  engine describe_detail_columns_of_wait_for_user 1/0,
  ui hold_to_repeat 2/0 Xvfb serial; both fail-first):
  WAIT FOR USER displayed columns (`Ctrl+Alt+X`/`any`
  plus timeout) copied into a `.mcr` aborted the whole
  macro load; displayed chord/`any` forms now load and
  re-save canonical, numeric first field never
  intercepted, garbage still errors. Welcome recent-list
  scrollbar was the last hand-rolled bar with click-only
  arrows/track; it now has sibling hold-to-repeat
  (200ms/50ms, zone pause, page-stop, pointer-cancel
  clear) — coherence fix, repeat clamps at today's
  5-recents cap. Residuals: FIND/IF PIXEL hex-only,
  MOVE WINDOW rect, WAIT FOR PROCESS name-only describe
  forms; real AT/Wayland/Windows/macOS DOC-20;
  maintainer decisions, glyph/halftone oracle.
- Two more audit slices merged 2027-01-01 (merged head
  dde9674a, targeted green `-j1` flock on merged head:
  engine trailing_colon 5/0 + no_panicking_stdio 1/0,
  ui modified_chords 2/0 Xvfb serial; both fail-first):
  the 3 pre-existing engine failures are triaged — a
  lone-colon `MESSAGE BOX : :` / `IF MESSAGE : :` line
  now loads as the `:` text it always spelled (rescue
  recovering older writers' macros) instead of vanishing,
  stale assertions updated; the stdio-guard failure was
  a raw `println!` in a csharp_runner child test, now
  `out_line!`. Welcome recent-list and text-field
  context-menu bare keys (arrows/Home/End/Page/Return/
  Space/Escape/Tab) no longer fire on Ctrl/Alt/Shift/
  Win chords — Alt+Down no longer opens a recent macro;
  DlgEdit/combo classic edit shortcuts gained the
  missing Meta guard. Residuals: real AT/Wayland/
  Windows/macOS DOC-20; maintainer decisions,
  glyph/halftone oracle.
- Two more audit slices merged 2027-01-01 (merged head
  78d5eac6, targeted green `-j1` flock on merged head:
  engine enum_name_spellings 1/0, ui modified_bare_key
  1/0 Xvfb; both fail-first): SHUTDOWN / MOVE WINDOW
  state / IF CLIPBOARD compare type now load their
  displayed enum names (`Reboot`, `Maximize`,
  `Contains`, `Log Off`) instead of aborting the macro
  load or silently flipping the IF branch; numeric
  spelling and canonical re-save unchanged. Bare-key
  dialog actions (spin/trackbar arrows, EditMouse
  F2/F3, FindPixel/IF-pixel/colour-picker F2) no
  longer fire on Ctrl/Alt/Shift/Win chords. Residuals:
  Welcome recent-list and text context-menu keys still
  unguarded, 3 pre-existing engine test failures at
  base a19c05c4 (message-box/if-message trailing-colon,
  no-panicking-stdio) need triage, real AT/Wayland/
  Windows/macOS DOC-20; maintainer decisions,
  glyph/halftone oracle.
- Two more audit slices merged 2027-01-01 (merged head
  eb41e9e2, targeted green `-j1` flock on merged head:
  engine color_fields 1/0, ui settings_tab 2/0 Xvfb
  serial; both fail-first): pixel-colour fields store
  decimal in `.mcr` but every surface shows hex, so a
  hand editor copying the displayed spelling
  (`FIND PIXEL : FF0000 : 0`) aborted the whole macro
  load; unambiguous hex (`0x` prefix or a hex letter,
  bounded `0xRRGGBB`) now loads at all three colour
  sites, decimal/all-digit meaning unchanged, re-save
  canonical decimal. Settings tab strip swallowed
  every modified arrow (Ctrl/Alt/Shift/Win+arrow) as
  tab switching; only bare arrows switch tabs now,
  modified chords fall through like every other
  surface. Residuals: all-digit hex stays decimal
  (ambiguous), similar bare-key handlers without
  modifier guards (EditMouse F2/F3, FindPixel F2,
  spin/TrackBar arrows), real AT/Wayland/Windows/
  macOS DOC-20; maintainer decisions, glyph/halftone
  oracle.
- Two more audit slices merged 2027-01-01 (merged head
  37581754, targeted green `-j1` flock on merged head:
  engine guard_rejects_fifo 1/0, app compile_parent_dir_sync
  1/0, ui schedule_calendar 4/0 Xvfb serial; both
  fail-first): remaining lock/directory opens
  (single_instance heal/flock/lock-file fallbacks, compile
  parent-dir sync + CompileLanding, scheduler/mimeapps
  parent flock, config-dir heal/tighten) were plain
  blocking opens a FIFO swap could park forever (compile
  sync after the rename landed); all now open
  `O_NONBLOCK` (directories also `O_DIRECTORY`) and fail
  fast into existing best-effort handling. Schedule
  dialog's first-run date picker toggled its calendar on
  F4/Alt+Down with any modifiers, swallowing Alt+F4
  instead of letting it close the dialog; exact chords
  only now (bare F4 / Alt+Down), mirroring the combo.
  Residuals: app O_NONBLOCK constants lack mips/sparc
  Linux exceptions (consistent with neighbouring code),
  real Alt+F4 close + AT/Wayland/Windows/macOS DOC-20;
  maintainer decisions, glyph/halftone oracle.
- Two more audit slices merged 2027-01-01 (merged head
  5b8010c2, targeted green `-j1` flock on merged head:
  engine fifo 11/0, ui exception_copy_details 2/0
  Xvfb; both fail-first): directory opens on the
  settings/recent/license save and trial paths were
  plain blocking `File::open` after a metadata
  judgement, so a FIFO swapped in for the config/
  parent/trial directory parked save/startup forever
  (for parent-dir sync, after the rename had landed);
  all five sites now open `O_NONBLOCK|O_DIRECTORY`
  via a shared helper and fail fast into the existing
  best-effort handling. Exception dialog Copy disabled
  itself unconditionally after a fire-and-forget
  clipboard write, claiming success when another
  process held the clipboard; it now uses the
  fallible write and stays enabled for retry on
  failure. Residuals: `single_instance.rs`
  heal_preexisting_lock_dir_mode has the same
  directory-open shape, real clipboard contention and
  AT/Wayland/Windows/macOS DOC-20; maintainer
  decisions, glyph/halftone oracle.
- Two more audit slices merged 2027-01-01 (merged head
  aa42bf45, targeted green `-j1` flock on merged head:
  engine key_name 1/0, ui key_name + clamped_nav 2/0
  Xvfb; both fail-first): stored hotkey keys are raw VK
  integers but every surface names the key, so a
  hand-edited `RecordKey: "F9"` armed the default R,
  `AbortRecKey: "None"` armed Q, and launcher
  `Key: "F9"` silently unbound the entry; key-name
  spellings now load as named in settings and launcher
  via the shared name table, unknown names keep the
  per-field fallback, numeric strings stay numeric.
  Combo/menu clamped-edge navigation keys (Up on first
  row, Home/type-ahead landing on the highlighted row)
  changed nothing after wheel scroll, leaving the
  highlight invisible; every nav key now reveals the
  highlighted row (no-op when visible). Residuals:
  real AT/Wayland/Windows/macOS DOC-20; maintainer
  decisions, glyph/halftone oracle.
- Two more audit slices merged 2027-01-01 (merged head
  12eedb47, targeted green `-j1` flock on merged head:
  engine modifier_name 1/0, ui space_toggle +
  modifier_name 2/0 Xvfb; both fail-first): stored
  hotkey modifiers are raw flag integers but every
  surface names them, so a hand editor writing
  `StepByStepPlayKeyMod: "Ctrl"` armed Ctrl+Alt (the
  default), `RecordKeyMod: "Shift"` armed Ctrl, and
  launcher `Modifier: "Ctrl"` armed the bare key;
  name spellings (Alt/Ctrl/Control/Shift/Win/Windows/
  None, `+,-| ` separators, any case) now load as
  named in settings and launcher, unknown tokens keep
  the per-field fallback, never a partial chord.
  Launcher Space toggled the focused row's checkbox
  with no reveal, so after wheel-scrolling away it
  flipped an invisible checkbox; Space now reveals
  the focused row first (no-op when visible).
  Residuals: hotkey key-name strings (`"F9"`) still
  fall back fail-safe, combo/menu clamped-edge keys
  leave an unchanged highlight unrevealed after wheel
  scroll, real AT/Wayland/Windows/macOS DOC-20;
  maintainer decisions, glyph/halftone oracle.
- Two more audit slices merged 2027-01-01 (merged head
  8b8b3cb3, targeted green `-j1` flock on merged head:
  app frequency 3/0, ui hotkey_bind 6/0 Xvfb; both
  fail-first): the schedule dialog's radio labels are
  "One time"/"Every" but stored `Frequency` only
  accepted `OneTime`/`Hourly`, so a hand editor copying
  the label into `scheduled.json` silently got Daily —
  a one-off or interval macro firing every day;
  dialog-label spellings (`One time`/`One-time`/
  `One_time`, `Every`, any case) now load as picked,
  garbage still defaults to Daily, `.bak` preservation
  unchanged. Wheel scrolling the HotkeyBind grid left
  its current row far outside the viewport and the next
  list key only nudged scroll, leaving the highlighted
  row invisible for many presses; Down/Up/Page keys now
  reveal the current row (no-op when already synced).
  Residuals: synonyms not shown in the UI (`"Once"`,
  `"Everyday"`) still default, weekday-name
  `DayOfWeek` still fails closed by prior decision,
  type-ahead matches only the macro-file column, real
  launchd/schtasks/AT/Wayland/Windows/macOS DOC-20;
  maintainer decisions, glyph/halftone oracle.
- Two more audit slices merged 2027-01-01 (merged head
  e594c0b8, targeted green `-j1` flock on merged head:
  app parse_time 4/0, ui hotkey_bind 5/0 Xvfb; both
  fail-first): a hand-edited compact scheduled `Time`
  (`"2130"`) read as a bare hour and clamped to 23:00,
  and `"9:30m"` fired at 09:00; compact 3-4 digit and
  unit-suffixed (`h`/`m`/`min`) spellings now parse to
  the stated time, AM/PM composing, bare `"30m"` and
  garbage still default. The HotkeyBind grid scrolled
  blind with no current row; it now has a current row
  (highlight while focused, click/keyboard carried,
  selectable AT state) and type-ahead by macro file
  (~1s buffer, same-char cycling, path-component
  matching). Residuals: 5/6-digit `Time` runs keep the
  legacy bare-hour clamp, type-ahead matches only the
  macro-file column, current row can sit outside the
  viewport after wheel scroll, real
  launchd/schtasks/AT/Wayland/Windows/macOS DOC-20;
  maintainer decisions, glyph/halftone oracle.
- Two more audit slices merged 2027-01-01 (merged head
  377937c9, targeted green `-j1` flock on merged head:
  app parse_time 3/0, ui hotkey_bind 3/0 Xvfb; both
  fail-first): a hand-edited scheduled `Time` with an
  h/dot separator (`"21h30"`, `"9.30"`, `"9h30m"`)
  silently fired at 09:00 on every backend; such
  spellings (strict whole-string, AM/PM composing,
  garbage still defaults) now parse to the stated time.
  The HotkeyBind dialog grid had no tab stop, so rows
  below the fold were unreachable by keyboard; the grid
  is now focusable on open and scrolls with
  Up/Down/PageUp/PageDown/Home/End/Left/Right.
  Residuals: compact `"2130"` and `"9:30m"` spellings,
  grid has no cell-selection/type-ahead, real
  launchd/schtasks/AT/Wayland/Windows/macOS DOC-20;
  maintainer decisions, glyph/halftone oracle.
- Two more audit slices merged 2027-01-01 (merged head
  45f61062, targeted green `-j1` flock on merged head:
  app parse_time 2/0, ui text_field_context_menu 4/0
  Xvfb; both fail-first): a hand-edited scheduled
  `Time: "9:30 PM"` silently fired at 09:00 on every
  backend (minute part `"30 PM"` failed to parse and
  defaulted to 0, hour never converted 12h->24h);
  an AM/PM marker (plain/dotted, glued/spaced, any
  case) is now honoured, other spellings keep the old
  clamp/default. The text-field context menu
  (Undo/Cut/Copy/Paste/Select All in every dialog)
  answered only Up/Down, unlike every other menu
  surface; Home/End/PageUp/PageDown now jump to
  first/last enabled row like the main menus.
  Residuals: other hand-edited time spellings
  (`"21h30"`, `"9.30"`) still default, real
  launchd/schtasks/AT/Wayland/Windows/macOS DOC-20;
  maintainer decisions, glyph/halftone oracle.
- Two more audit slices merged 2027-01-01 (merged head
  1f2a7d88, targeted green `-j1` flock on merged head:
  engine hand_authored_separator_spellings 1/0, ui
  welcome_recent_list_type_ahead_picks 1/0 Xvfb; drained
  from the timed-out 11:35 batch, engine slice finished
  this run): a hand-authored `.mcr` line whose field
  separator differed from canonical ` : ` (`GOTO:top`,
  tab/NBSP around the colon, delay prefix `100:GOTO:top`)
  matched no keyword and was silently dropped on load,
  then a save baked the loss in; tab separators between
  later fields aborted the whole file. Such lines now
  load via a rescue re-split that only runs when the
  canonical split drops or fails to build the line, so
  payload colons (`12:30`, URLs, labels) stay verbatim
  and malformed fields still error. Lowercase
  `keycode<n>` escapes degraded to key 0; the escape
  word is now ASCII-case-insensitive everywhere key
  names are. Welcome recent-files list now answers
  native ListBox type-ahead (1s prefix buffer, same-char
  cycling, path-component matching) instead of typed
  letters falling through dead. Residuals: pre-existing
  fuzz_fixtures 3 fails and playback_fixtures 4 fails
  verified at base, real AT/Wayland/Windows/macOS
  DOC-20; maintainer decisions, glyph/halftone oracle.
- Two more audit slices merged 2027-01-01 (merged head
  de659ae0, targeted green `-j1` flock on merged head:
  engine mcr_parse 54/0, ui welcome_recent_list 1/0
  Xvfb; both fail-first): a hand-authored `.mcr` line
  whose command keyword differed in case or padding
  (`goto : top`, `MOUSE : ...`, `ENDIF ` trailing space,
  indented `\tKeyboard`) matched no parser and the whole
  command was silently dropped on load, then a save baked
  the loss in; keywords now match ASCII case-insensitively
  with padding trimmed, payloads verbatim, unknown names
  still skip. Welcome dialog recent-files list now answers
  Home/End/PageUp/PageDown like a native ListBox instead
  of only Up/Down. Residuals: separator spellings
  (`GOTO:top`, tab/NBSP separators), `KeyCode<n>` escape
  case-sensitivity, list type-ahead, pre-existing stale
  fuzz fixture pins, real AT/Wayland/Windows/macOS
  DOC-20; maintainer decisions, glyph/halftone oracle.
- Two more audit slices merged 2027-01-01 (merged head
  3a49e685, targeted green `-j1` flock on merged head:
  engine padded_flag_fields 1/0, ui parse_wait_tail 1/0
  Xvfb; both fail-first): every `.mcr` 0/1 flag field was
  compared exactly to `"1"`, so hand-authored padding
  (`:  1`, trailing space) silently loaded the flag false
  and re-saved `0` (regex, not-equals, prompt, admin,
  foreground-only, IF CLIPBOARD compare-type `:  2` ->
  Equals); flags now trim padding via shared helpers,
  `01`/`true` stay false. UI parse_wait_tail mirror now
  matches engine WAIT mode case/padding tolerance, so
  caption representability agrees with the loader.
  Residuals: pre-existing engine lib failures
  (stdio_panic_guard, csharp timeout-kill) and stale
  fixture expectations (fuzz_fixtures, wait_for_window
  modes, mcr_field_assertions) verified pre-existing at
  base, real AT/Wayland/Windows/macOS DOC-20; maintainer
  decisions, glyph/halftone oracle.
- Two more audit slices merged 2027-01-01 (merged head
  91b24975, targeted green `-j1` flock on merged head:
  engine command_parsers 21/0, ui launcher_row_ 2/0 Xvfb;
  both fail-first): WAIT FOR / WAIT FOR PROCESS mode word
  matched exactly, so hand-authored `Appear`/`APPEAR`/padded
  ` appear ` silently became a disappear wait and re-saved
  that way; mode now matches ASCII-case-insensitively with
  padding trimmed (incl. colon-merged spelling), unknown
  modes keep the disappear fallback. Launcher row
  enable-checkbox announced only "Enable <hotkey>", so
  unbound/duplicate-chord rows were indistinguishable
  ("Enable None" xN); label now carries the macro path.
  Residuals: ui dialogs_edit1 parse_wait_tail mirror still
  exact-match, real AT and Windows/macOS/desktop DOC-20;
  maintainer decisions, glyph/halftone oracle.
- Two more audit slices merged 2027-01-01 (merged head
  1eff57f9, targeted green `-j1` flock on merged head:
  engine degenerate/find_pixel/cursor_park 30/0, ui
  fresh_if_clipboard/if_clip/fresh-insert 8/0 Xvfb; both
  fail-first): degenerate FIND/IF PIXEL and FIND/IF IMAGE
  search rects (inverted, zero-size, overflow-inverted,
  missing/inverted foreground window) no longer establish
  the lazy capture backend / Wayland portal (a consent
  denial was cached and poisoned later searches), park
  the cursor, or connect X11 before geometric rejection;
  verdicts unchanged, well-formed fully-off-screen image
  regions keep pinned park+capture parity. Fresh
  IF CLIPBOARD inserts prefill EMPTY mode instead of
  blank Equals, which untouched OK silently stored via
  the stored-empty exemption though typed blank is
  rejected; stored legacy empty Equals/Contains still
  survives, and a full fresh-insert-default audit found
  no other silent-store trap. Residuals: fresh
  IF CLIPBOARD EMPTY radio visible (typed text ignored
  until mode switch), real Wayland portal/AT and
  Windows/macOS/desktop DOC-20; maintainer decisions,
  glyph/halftone oracle.
- Two more audit slices merged 2027-01-01 (merged head
  40516292, targeted green `-j1` flock on merged head:
  engine dotnet_regex 38/0, ui move_wnd/fresh_move_window
  14/0 Xvfb; both fail-first): .NET regex `$` now also
  matches before a single final newline on Ready/Fancy
  routes (Multiline+`$` routes to the evaluator), `[\b]`
  is backspace, `a{,2}` braces are literal, `[^]` pinned
  as already-correct; fresh MOVE WINDOW inserts prefill
  800x600 instead of a rejected 0x0 that untouched OK
  silently kept (playback clamped to 1x1), stored
  non-positive sizes still survive. Residuals: `$`
  translation consumes the final newline (`foo$\n` still
  diverges, documented), FIND PIXEL/IF PIXEL empty
  search-rect edges, real AT and Windows/macOS/desktop
  DOC-20; maintainer decisions, glyph/halftone oracle.
- Two more audit slices merged 2027-01-01 (merged head
  5dc657f2, targeted green `-j1` flock on merged head:
  engine dotnet_regex 35/0, ui fresh-insert prefill 1/0
  Xvfb; both fail-first): a regex mixing a named group
  with a numbered backreference/conditional was Invalid
  or tested the wrong group, because .NET numbers
  unnamed groups before named ones while fancy-regex
  numbers by opening paren; such patterns now route
  whole to the .NET evaluator. Fresh REPEAT and
  INCREMENT CLIPBOARD inserts prefilled 0, which an
  untouched OK silently kept via stored-zero
  preservation (zero-iteration loop / no-op increment)
  even though a typed 0 is rejected; fresh inserts now
  prefill 1, stored zeros still survive. Residuals:
  other .NET regex divergences ($ before final newline
  on Ready/Fancy routes, [\b], [^], a{,2}), MOVE WINDOW
  fresh-insert 0 size, real AT and Windows/macOS/
  desktop DOC-20; maintainer decisions, glyph/halftone
  oracle.
- Two more audit slices merged 2027-01-01 (merged head
  3ecc6a11, targeted green `-j1` flock on merged head:
  engine readability_probe 1/0, ui live_region 2/0
  Xvfb; engine fail-first with a real FIFO hang):
  settings save readability probe judged the existing
  store regular from metadata then did a plain blocking
  open, so a FIFO swapped in between parked the save
  (usually on the UI thread) forever; the probe now
  opens O_NONBLOCK and judges the opened fd regular
  before reading, refusing with the existing error and
  leaving the FIFO in place. Launcher playback start
  via global hotkey flipped the row name to
  "<hotkey>, playing" with nothing announced (and rows
  are rebuilt wholesale, so a live region on the row
  would be missed); one persistent polite live region
  now announces "<hotkey>, playing" on start, silent
  on finish, main caption/update/trial audited and
  pinned non-live. Residuals: launcher hidden to tray
  cannot announce (strip remains), real AT and
  Windows/macOS/desktop DOC-20; maintainer decisions,
  glyph/halftone oracle.
- Two more audit slices merged 2027-01-01 (merged head
  7f0e0015, targeted green `-j1` flock on merged head:
  app capped_ 3/0, ui accessible 29/0 Xvfb; UI
  fail-first, app test authored pre-fix but its red run
  died on a tmpfs linker bus error before reaching the
  crate): the app CLI capped byte readers (macro +
  runner template, `--play`/compiled payload) probed
  the path kind then did a plain blocking open with no
  post-open judge, so a regular file swapped for a FIFO
  after the probe parked `--play`/compile forever and a
  swapped-in device parked the read on terminal input;
  probed-regular/unprobeable paths now open
  `O_NONBLOCK` and must still be regular once opened,
  only a probed FIFO keeps blocking wait-for-writer and
  must still be a FIFO once opened (Windows unchanged).
  All seven file-path "browse..." buttons were
  identically named for assistive tech (COPY FILE had
  two indistinguishable ones, source vs destination);
  each now carries a descriptive accessible name,
  visible text unchanged. Residuals: probed-FIFO
  swapped for a device whose open itself parks,
  Windows/macOS runs of the app change unverified,
  real AT and Windows/macOS/desktop DOC-20; maintainer
  decisions, glyph/halftone oracle.
- Two more audit slices merged 2027-01-01 (merged head
  468300f2, targeted green `-j1` flock on merged head:
  engine csharp 99/0, ui accessible 28/0 Xvfb; UI
  fail-first, engine tests authored pre-fix but red run
  timed out compiling): RUN CSHARP temp-tree cleanup
  ran synchronous unbounded remove_dir_all on the
  playback thread (and inline under the interrupt
  watchdog grace), so a script leaving a huge/deep
  tree blocked playback finish/stop; cleanup is now
  budget-probed (4096 entries/depth 64), within-budget
  removal is an iterative bounded sweep that never
  follows symlinks or opens FIFOs/devices and unlinks
  a root symlink itself, over-budget trees go straight
  to the detached cleanup thread (interrupt: one
  bounded pass, remainder left), and read-only
  clearing is entry-budgeted/streaming. Schedule
  dialog intro line was plain Text a screen reader
  never heard; it now carries accessible text, and
  ColorPicker/overlay/Welcome/Exception instruction
  text was audited as already announced via owning
  controls (pinned against double-announce).
  Residuals: over-budget detached cleanup still dies
  on process exit, Windows junction/locked-file
  cleanup unverified, real AT and
  Windows/macOS/desktop DOC-20; maintainer decisions,
  glyph/halftone oracle.
- Two more audit slices merged 2027-01-01 (merged head
  c009c081, targeted green `-j1` flock on merged head:
  engine process 44/0, ui accessible 27/0; both
  fail-first): WAIT FOR PROCESS polls only gated the
  warning on the stop flag while enumeration/matching
  ran to completion (Linux GUI scanned all of /proc,
  Windows/macOS GUI and headless on all OSes used the
  unchecked form), so stop looked dead mid-poll on
  large process lists; the shared matcher now polls
  stop per candidate in all three passes and every
  backend/headless leg uses the stoppable enumeration,
  abandoning with no verdict, panic or warning
  (Windows/macOS cross-check green, not run on real
  machines). Seven remaining plain notes in edit
  dialogs (Mouse F2/F3 capture hint, timeout
  0=infinite in WaitForUser/WaitForWindow/WaitProcess,
  Find/IF Image large-image performance warning, RUN
  CSHARP Program-class IMPORTANT) were plain Text a
  screen reader never heard; they now carry accessible
  text role + label, visual unchanged. Residuals:
  plain instruction Text in misc dialogs (Schedule,
  ColorPicker, image overlay, Welcome, Exception —
  check for double-announce first), RUN CSHARP
  temp-tree cleanup O(tree), real AT and
  Windows/macOS/desktop DOC-20; maintainer decisions,
  glyph/halftone oracle.
- Two more audit slices merged 2027-01-01 (merged head
  cceb24f7, targeted green `-j1` flock on merged head:
  engine process_match/checked_playback_stoppable/
  commands_if 66/0, ui accessible 26/0 Xvfb; both
  fail-first): IF PROCESS EXISTS enumerated/matched the
  whole process list without polling the playback stop
  flag, so stop appeared dead on huge lists; Linux
  /proc, Windows snapshot and macOS sysctl walks plus
  the shared matcher now poll per entry/candidate and
  abandon with no verdict, error, warning or branch
  jump (dialog Test unchanged; Windows/macOS
  cross-check green, not run on real machines). The
  wildcard-pattern NOTE in 9 match dialogs was plain
  Text a screen reader never heard; it now carries
  accessible text role + label in all 9. Residuals:
  WAIT FOR PROCESS enumeration still entry-gated only,
  RUN CSHARP temp-tree cleanup O(tree), plain notes in
  other dialogs (Mouse F2/F3 hint, timeout 0=infinite,
  Find/If Image notes, C# IMPORTANT, Schedule,
  ColorPicker, overlay, Welcome, Exception), real AT
  and Windows/macOS/desktop DOC-20; maintainer
  decisions, glyph/halftone oracle.
- Two more audit slices merged 2027-01-01 (merged head
  b9bb1642, targeted green `-j1` flock on merged head:
  engine macro_path 8/0 + copy_file 12/0, ui
  mouse_help/type_text + dialog_fields labels 2/0 Xvfb;
  ui fail-first): COPY FILE destination resolution on
  Unix scanned every separator prefix with quadratic
  work, so a megabyte destination (one macro line) hung
  playback ~85s past its stop check even for a no-op
  copy; the literal-backslash-parent scan is now a
  single pass bounded at PATH_MAX with identical
  verdicts (fuzz-checked equivalence). The TYPE TEXT
  editor was the sole unnamed dialog field and both
  Mouse "?" help links announced bare "Help"; the
  editor now carries a field label and the links
  distinct names, with the label test's exemption
  removed. Residuals: RUN CSHARP temp-tree cleanup
  O(tree), IF PROCESS EXISTS enumeration not polling
  stop mid-pass, Windows compile of the scan helper,
  plain notes in individual dialogs, real AT and
  Windows/macOS/desktop DOC-20; maintainer decisions,
  glyph/halftone oracle.
- Two more audit slices merged 2027-01-01 (merged head
  b5d7f839, targeted green `-j1` flock on merged head:
  engine file_exists 16/0, ui edit_dialog_instruction_line
  1/0 Xvfb; ui fail-first, engine new-API fail-first):
  IF FILE EXISTS wildcard scan enumerated/stat'ed a whole
  directory without polling the playback stop flag, so
  stop appeared dead on huge/slow dirs; the scan now
  abandons on stop with no verdict/error/branch jump,
  dialog Test unchanged. Every edit dialog's instruction
  line (title-text, 38 dialogs) was plain Text a screen
  reader never heard; the shared base now carries
  accessible text role + label. Residuals: TYPE TEXT
  editor unnamed, Mouse "?" help buttons both "Help",
  plain informational notes in individual dialogs,
  single stat/read_dir on hung FS, real AT and
  Windows/macOS/desktop DOC-20; maintainer decisions,
  glyph/halftone oracle.
- Two more audit slices merged 2026-12-31 (merged head
  a7f8d127, targeted green `-j1` flock on merged head:
  ui wait_user 6/0 Xvfb, app prompt_label 2/0; ui slice
  fail-first): the WAIT FOR USER dialog only rejected an
  empty resume chord when switching into hotkey mode, so
  a stored Win-key (91/92) or past-byte-range VK shown as
  "None" could be saved armed yet playback skips the
  wait entirely; enabling hotkey mode now requires an
  armable VK, while a stored hotkey-mode command with
  such a chord stays saveable for unrelated edits. The
  engine/app slice found no user-facing bug in its
  audited surfaces (dead candidates recorded in the run
  log) and pinned the compiled-runner prompt-label
  elision head/tail budgeting exactly (CRLF preserved,
  no head/tail overlap). Residuals: modifier-only VKs
  stay armable by design, compile-CLI quoted-whitespace
  filename ambiguity left alone, real AT and
  Windows/macOS/desktop DOC-20; maintainer decisions,
  glyph/halftone oracle.
- Two more audit slices merged 2026-12-31 (merged head
  647479f7, targeted green `-j1` flock on merged head:
  engine save_lock 7/0, ui settings-notes/launcher-footer
  accessible 1/0 Xvfb; both fail-first): a leftover
  settings save-lock with a future mtime (clock stepped
  back, restored backup, touched) never read as stale,
  so every save spun the full 10s deadline, proceeded
  unlocked, and left the file to repeat; continuous
  observation of the same lock identity for the 5s stale
  window now breaks it (identity re-verified before
  removal, live holder still waited on, replacement lock
  restarts the window). The Settings informational notes
  (next-launch %, infinite-playback 0, system-wide
  hotkeys) and launcher footer how-to were plain Text a
  screen reader never heard; they now carry accessible
  text role with their own text (field captions stay
  plain to avoid double-announcing control field-labels).
  Residuals: identity-collision in principle (inode reuse
  + identical timestamps + unreadable token in one stale
  window, no weaker than prior mtime check), tiny
  re-verify/remove race (pre-existing, narrowed),
  Windows/macOS compile of identity code, real AT and
  Windows/macOS/desktop DOC-20; maintainer decisions,
  glyph/halftone oracle.
- Two more audit slices merged 2026-12-31 (merged head
  470996c3, targeted green `-j1` flock on merged head:
  engine save_lock 3/0, ui failure_log/accessible 25/0
  Xvfb; both fail-first): the settings save-lock token
  was created with no requested mode, so extreme umask
  (0777/0277) minted it 0000/0400, the drop's token
  read-back failed, the lock was never removed and
  every later save spun to the 5s stale threshold; the
  fallback-prompt log requested 0600 but umask masked
  it the same way, so the first record landed and
  every later append silently failed. Fresh creation
  of both now heals to exactly 0600 through the open
  fd (existing/symlink/hardlink/non-regular entries
  untouched, log group/other tightening preserved).
  The HotkeyBind grid headers and row cells were plain
  Text with no accessible properties, so a screen
  reader heard only the title and Close; headers now
  carry accessible text and rows announce as list
  items named by macro file with "Hotkey: ...;
  Modifiers: ..." descriptions (empty cells skipped,
  visuals unchanged). Residuals: pre-existing
  0000/0400 lock/log files not healed (stale-break /
  manual removal), real AT and Windows/macOS/desktop
  DOC-20; maintainer decisions, glyph/halftone oracle.
- Two more audit slices merged 2026-12-31 (merged head
  04125346, targeted green `-j1` flock on merged head:
  engine single_instance 51/0, ui accessible 19/0 Xvfb;
  both fail-first): the single-instance/playback lock
  file itself was created 0600 masked by extreme umask
  to 0000/0400, so later launches could never reopen it
  and fell back to forward-first/unguarded (duplicate
  GUI, overlapping --play) until manual removal; fresh
  creation is now exclusive and healed to exactly 0600
  through its own fd, existing/symlink/dir/FIFO entries
  untouched. The update-failure headline/footer and
  bulk-timeouts headline were plain Text a screen
  reader never heard; they now carry accessible text
  role with their own text (record-strip residual was
  stale: only its two already-labelled buttons exist,
  pinned by test). Residuals: fallback-prompt.log and
  settings save-lock token fresh creation under extreme
  umask, pre-existing 0000 lock file not healed, real
  AT and Windows/macOS/desktop DOC-20; maintainer
  decisions, glyph/halftone oracle.
- Two more audit slices merged 2026-12-31 (merged head
  47a7d827, targeted green `-j1` flock on merged head:
  ui linux_autostart/playback_strip 29/0 Xvfb, app
  ensure_shared_dir 1/0; both fail-first): the ui
  crate's autostart dirs (macOS LaunchAgents, Linux
  icon-theme chain, XDG autostart) used plain
  create_dir_all, so under extreme umask (0777/0277)
  they minted 0000/0500 and later launches kept
  failing; they now reuse the app crate's
  ensure_shared_dir (heals only self-created dirs,
  existing/symlink/race-won untouched). The playback
  strip status and play-count labels were plain Text
  with no accessible role/label, so a screen-reader
  user heard the buttons but not playback status or
  count; both now carry accessible-role text with
  their own text. Residuals: update-failure
  headline/footer and record-strip plain Text, macOS
  LaunchAgents site not compile-checked on Linux,
  real AT and Windows/macOS/desktop DOC-20;
  maintainer decisions, glyph/halftone oracle.
- Two more audit slices merged 2026-12-31 (merged head
  5c6ca4b5, targeted green `-j1` flock on merged head:
  app extreme_umask/ensure_shared_dir/file_assoc/launchd
  57/0, ui about_dialog_text/accessible 17/0 Xvfb; both
  fail-first): shared dirs the app crate creates for file
  association (`mime/packages`, icon theme chain,
  `applications`, config dir for mimeapps.list) and the
  launchd `~/Library/LaunchAgents` dir used plain
  create_dir_all, so under extreme umask (0777/0277) they
  minted 0000/0500 and every later launch kept failing on
  the existing unwritable dirs; a new ensure_shared_dir
  heals only self-created dirs (owner rwx restored,
  group/other as the umask left them, existing/symlink/
  race-won dirs untouched). The About dialog carried
  version and registration state in five plain Text
  labels with no accessible role/label, so a
  screen-reader user heard only the title and OK; labels
  now carry accessible-role text with their own text.
  Residuals: ui-crate autostart plain create_dir_all
  (launcher_dialogs LaunchAgents/icon/autostart),
  playback-strip status/count and update-fail headline
  plain Text, real AT and Windows/macOS/desktop DOC-20;
  maintainer decisions, glyph/halftone oracle.
- Two more audit slices merged 2026-12-31 (merged head
  8bd50fb2, targeted green `-j1` flock on merged head:
  engine write_file_atomic 14/0, ui accessible 16/0,
  ui guarded_write 7/0; both fail-first): a first macro
  save staged its tmp at `0666 & umask` with no heal in
  both the engine atomic writer and the UI guarded
  writer, so under extreme umask (0777/0277) the landed
  .mcr was 0000/0400 and the owner could not reopen or
  re-save it although save reported success; the
  fresh-destination branch now restores owner 0600 bits
  through the open tmp handle (group/other as the umask
  allowed, existing-file and fresh-copy modes unchanged,
  no symlink chmod). The Trial dialog headline was the
  only carrier of trial state (days remaining, expired,
  serial invalid for this version) but all three variants
  were plain Text with no accessible role/label, so a
  screen-reader user heard only a disabled Evaluate with
  no reason; headlines now carry accessible-role text
  with their own text as label. Residuals: plain
  create_dir_all for shared XDG/LaunchAgents/autostart
  dirs under extreme umask, other plain-Text headlines
  (About, exception, playback status), real AT/dotnet
  and Windows/macOS/desktop DOC-20; maintainer
  decisions, glyph/halftone oracle.
- Two more audit slices merged 2026-12-31 (merged head
  a7abe586, targeted green `-j1` flock on merged head:
  engine csharp_runner 73/0, ui playback_strip/main_surfaces
  2/0; both fail-first): RUN CSHARP project files were
  written 0000 under extreme umask and the dotnet child
  inherited the mask, so its obj/bin outputs were unusable
  and the build failed; project files now create_new at
  exactly 0600 healed via the open handle, and the child
  clears only owner bits of its umask (group/other
  restrictions kept). The playback strip play button
  announced bare "Play" for both paused (resume) and
  finished (restart); it now announces "Play, paused" /
  "Play, finished". Residuals: real dotnet/AT and Windows/
  macOS/desktop DOC-20; maintainer decisions,
  glyph/halftone oracle.
- Two more audit slices merged 2026-12-31 (merged head
  9db74c41, targeted green `-j1` flock on merged head:
  engine lock_dir 5/0, ui
  menu_palette_popup_row_accessible_name_carries_highlight
  1/0; both fail-first): every menu/palette popup row
  (menu strip, context menus, toolbar caret menu, palette
  and overflow popups, text-field context menu) conveyed
  keyboard highlight by fill colour only, so a
  screen-reader user could not tell which row Enter would
  activate; highlighted rows now append ", highlighted"
  to their accessible name (submenu owners lit only by an
  open popup keep relying on accessible-expanded).
  A pre-existing single-instance lock dir left mode
  0000/0100/0600 by an extreme umask before the
  fresh-creation heal was never repaired, degrading dir
  flock to file-flock-only on every launch; an owned,
  non-symlink lock dir missing owner read/execute now
  heals to exactly 0700 (healthy and read-only 0500 dirs
  and other users' dirs untouched). Residuals:
  dotnet-created files in the RUN CSHARP temp dir still
  umask-masked, broken ancestor/other-owner lock dirs
  still degrade by design, real AT and Windows/macOS/
  desktop DOC-20; maintainer decisions, glyph/halftone
  oracle.
- Two more audit slices merged 2026-12-31 (merged head
  2b27240b, targeted green `-j1` flock on merged head:
  engine lock_dir 4/0, ui calendar_day_accessible_name
  1/0 Xvfb; both fail-first): the single-instance lock
  dir was created mode 0700 with no heal, so under
  extreme umask (0777/0277) it landed 0000/0500 and the
  dir flock silently degraded to file-flock-only on
  every launch; freshly created lock dirs (and missing
  ancestors) now heal via the shared settings-store
  helper (leaf exactly 0700, created shared ancestor
  regains only owner rwx, symlink/existing dirs
  untouched). The calendar keyboard-focus day was
  solid-blue only while its accessible name carried
  just selected/today, so a screen-reader user could
  not tell which day Enter would commit; the name now
  appends ", focused". Residuals: menu (menu_strip/
  context_menu/menus) and palette popup highlight
  still color-only, pre-existing 0000 lock dir not
  healed (degrades until removed), dotnet-created
  files umask-masked, real AT and Windows/macOS/
  desktop DOC-20; maintainer decisions, glyph/
  halftone oracle.
- Two more audit slices merged 2026-12-31 (merged head
  d7508e38, targeted green `-j1` flock on merged head:
  ui config_dir 7/0 Xvfb, engine extreme_umask 4/0;
  both fail-first): the ui crate config-dir mirror
  lacked both heals the engine/app surfaces got — fresh
  creation under extreme umask (0777/0277) stayed masked
  to 0000/0500 and an existing leaf that lost owner
  execute stayed untraversable; it now heals freshly
  created dirs (leaf exactly 0700, created shared
  ancestor regains only owner rwx, symlink targets
  untouched, existing/read-only dirs unchanged) and
  restores owner execute on tightening while preserving
  owner read/write and stripping group/other. The RUN
  CSHARP throwaway temp dir had the same mkdir-mode
  pattern, so under extreme umask every RUN CSHARP
  failed writing its project before dotnet started; it
  now heals the freshly created dir to exactly 0700 via
  the shared settings-store helper. Residuals:
  single-instance lock dir mkdir-mode (graceful
  degradation to file flock), dotnet-created files
  inside the temp dir still umask-masked, ui/app created
  ancestors keep group/other write under loose umask
  (pre-existing mirror divergence), menu/palette/
  calendar focus highlight color-only, real AT and
  Windows/macOS/desktop DOC-20; maintainer decisions,
  glyph/halftone oracle.
- Two more audit slices merged 2026-12-31 (merged head
  42c32489, targeted green `-j1` flock on merged head:
  ui combo_dropdown 4/0 Xvfb, engine config-dir 2/0,
  app scheduler config-dir 2/0; both fail-first): combo
  dropdown keyboard highlight was blue-fill only while
  accessible-item-selected reported the committed value,
  so a screen-reader user could not tell which row
  Enter/Tab would commit; both dropdown row names now
  append ", highlighted" to the highlighted row, visuals
  unchanged. Fresh config-dir creation under an extreme
  umask (0777/0277) masked the requested 0700 down to
  0000/0500, leaving first saves failing on non-root
  accounts; engine settings store and app scheduler now
  heal directories they just created (leaf/owned ancestor
  exactly 0700, shared ancestor regains only owner rwx,
  symlink targets untouched, existing dirs unchanged).
  Residuals: ui crate config_dir.rs has the same
  fresh-creation bug plus no owner-execute heal,
  single-instance lock dir and csharp_runner temp dir
  share the mkdir-mode pattern, menu/palette/calendar
  focus highlight still color-only, real AT and
  Windows/macOS/desktop DOC-20; maintainer decisions,
  glyph/halftone oracle.
- Two more audit slices merged 2026-12-31 (merged head
  b6085df7, targeted green `-j1` flock on merged head:
  ui accessible 12/0 Xvfb, app config_dir 2/0; both
  fail-first): the color picker's sampled colour was
  conveyed by swatch background alone and its accessible
  value carried only cursor X/Y, so a screen-reader user
  confirming with F2 could not hear which RGB would land
  in the macro; the accessible value now prepends
  "RGB <hex>" in the exact spelling the RGB field
  receives, visuals unchanged. The scheduler's config-dir
  ensure only stripped group/other access, so a config
  dir that lost its owner execute bit stayed
  untraversable and every scheduler-first write failed
  although the engine surface healed the same bit; the
  app mirror now restores owner execute (read/write
  preserved, group/other stripped, symlink targets
  untouched). Residuals: real AT announcement, read-only
  config dir still refuses saves by design, fresh-dir
  extreme-umask creation, POSIX ACLs, real
  Windows/macOS/desktop DOC-20; maintainer decisions,
  glyph/halftone oracle.
- Two more audit slices merged 2026-12-31 (merged head
  537dc15b, targeted green `-j1` flock on merged head:
  ui launcher_sort/main_surfaces 2/0 Xvfb, engine
  dotnet_regex/balancing_regex 46/0; both fail-first):
  launcher sort state never reached Slint and headers
  had static "Sort by ..." accessible labels, so a
  screen-reader user got no feedback which column
  orders the list or its direction; sort column/
  direction now flow to the window and the sorted
  header announces ", sorted ascending/descending",
  unsorted and visuals unchanged. Regex patterns with
  an unescaped `[` or `&&` inside a character class
  were read by the regex engines as nested-class/POSIX/
  intersection set operations although .NET treats
  them as literal members, silently matching a
  different language (`[a&&b]` matched nothing); such
  patterns now route to the balancing evaluator's
  .NET class semantics, escaped lookalikes unchanged.
  Residuals: real AT announcement of the label change,
  Rust-only regex spellings accepted as extensions,
  Unicode-version skew, real Windows/macOS/desktop
  DOC-20; maintainer decisions, glyph/halftone oracle.
- Two more audit slices merged 2026-12-31 (merged head
  4f2c9c7b, targeted green `-j1` flock Xvfb on merged
  head: ui url_/accessible/launcher_row 26/0; both
  fail-first): OPEN WEBSITE saved host labels with
  unassigned (Cn) codepoints and bidi-invalid labels
  (EN+AN mixing, AN/RTL not label-initial, RTL label
  ending in neutral) although WHATWG URL parsing
  rejects them at playback; the shared host gate now
  rejects them judged on the decoded host via
  icu_properties, valid IDN/emoji/IPv6/userinfo and
  valid RTL+digit labels unchanged. Launcher rows
  marked the playing macro by green tint alone with
  a bare-hotkey accessible name; the name now appends
  ", playing", idle rows and visuals unchanged
  (palette overflow already exposed accessible-
  expanded). Residuals: launcher sort-header
  announcement (needs Rust-to-Slint sort-state
  property), Unicode-version skew vs newer browsers,
  real AT and Windows/macOS/desktop DOC-20;
  maintainer decisions, glyph/halftone oracle.
- Two more audit slices merged 2026-12-31 (merged head
  7c6ca1f9, targeted green `-j1` flock Xvfb on merged
  head: ui url_/accessible 25/0; both fail-first): OPEN
  WEBSITE saved host labels starting with a combining
  mark (Mn/Mc/Me, incl. percent-encoded and after IDNA
  label separators) although WHATWG URL parsing rejects
  them at playback; the shared host gate now rejects
  label-initial combining marks judged on the decoded
  host, marks after a base char and valid IDN/emoji/
  IPv6/userinfo unchanged. The Schedule dialog's
  calendar day cells marked selected/today by colour
  alone with bare ISO-date accessible names; day-cell
  names now append ", selected" / ", today", visual
  rendering unchanged. Residuals: unassigned codepoints
  and bidi digit rules in host validation, palette
  overflow expanded state, launcher sort-header and
  playing-state announcement, real AT and Windows/
  macOS/desktop DOC-20; maintainer decisions,
  glyph/halftone oracle.
- Two more audit slices merged 2026-12-31 (merged head
  2807dfe9, targeted green `-j1` flock on merged head:
  ui url_ 15/0 Xvfb, engine rearm 34/0, ui
  editor_clipboard 1/0; both fail-first): OPEN WEBSITE
  saved casefold-mapped host chars NFKC leaves stable
  (Greek ypogegrammeni, U+0345, Cyrillic small letters)
  verbatim although UTS46/IDNA rewrites them to other
  letters, so the saved spelling differed from the
  opened host; hosts are now judged by their UTS46
  mapping and such chars reject, valid IDN/Cherokee/
  uppercase/IPv6/userinfo unchanged. The UI editor's
  two OS-clipboard reads (paste and copy read-back)
  never re-armed the playback read-failed/too-large/
  not-integer warnings, so a proven-readable clipboard
  left the next playback failure silent; landed editor
  reads now re-arm via the shared engine API with
  anti-spam preserved (own copy and non-integer reads
  re-arm no not-integer warning). Residuals: leading
  combining marks, unassigned codepoints, bidi digit
  rules in host validation, real Windows/macOS/desktop
  DOC-20; maintainer decisions, glyph/halftone oracle.
- Two more audit slices merged 2026-12-31 (merged head
  c12cab01, targeted green `-j1` flock on merged head:
  ui url_ 15/0 Xvfb, engine rearm 34/0; both
  fail-first): OPEN WEBSITE saved compatibility-mapped
  host chars verbatim (circled, superscript, roman
  numerals, ligatures, Kelvin, long s, halfwidth
  katakana, incl. percent-encoded) although IDNA
  rewrites them, so the saved spelling differed from
  the opened host; any non-ASCII host char NFKC
  rewrites now rejects, valid IDN/separators/IPv6/
  userinfo unchanged. Clipboard internal reads
  (clipboard_text, TYPE TEXT snapshot/degraded,
  pre-clear and changed-under-dance re-checks) did
  not re-arm read-failed/too-large/not-integer
  warnings; landed reads now re-arm consistently,
  anti-spam preserved (non-integer reads and the
  dance's own typed integer re-arm nothing).
  Residuals: casefold-only IDNA mappings NFKC leaves
  stable (Greek ypogegrammeni, Cyrillic small
  letters, U+0345), leading combining marks,
  unassigned codepoints, bidi digit rules, UI-crate
  clipboard reads in edit_flow.rs not re-arming,
  real Windows/macOS/desktop DOC-20; maintainer
  decisions, glyph/halftone oracle.
- Two more audit slices merged 2026-12-31 (merged head
  4944794f, targeted green `-j1` flock on merged head:
  ui url 5/0 Xvfb, engine rearm 32/0; both fail-first):
  OPEN WEBSITE saved fullwidth host chars verbatim
  although UTS46 maps them to ASCII, so the saved
  spelling differed from the opened host; fullwidth
  forms (incl. percent-encoded) now reject, the
  fullwidth dot separator and valid IDN unchanged.
  Clipboard not-integer warnings re-armed only on
  their own parse; a landed IF CLIPBOARD read or
  TYPE TEXT snapshot baseline that saw an integer
  now re-arms them, non-integer reads re-arm nothing
  (anti-spam preserved). Residuals: other
  compatibility-mapped host forms (circled,
  superscript, roman numerals, ligatures, Kelvin,
  long s, halfwidth katakana), leading combining
  marks, unassigned codepoints, bidi digit rules,
  clipboard_text()/dance-internal re-check re-arm,
  real Windows/macOS/desktop DOC-20; maintainer
  decisions, glyph/halftone oracle.
- Two more audit slices merged 2026-12-31 (merged head
  485dfdd2, targeted green `-j1` flock on merged head:
  ui url_ 15/0 Xvfb, engine clipboard re-arm 1/0;
  both fail-first): OPEN WEBSITE now rejects
  IDNA-disallowed host chars (bidi controls, PUA,
  U+FFFD, tag/specials, noncharacters) and chars
  browsers silently strip (soft hyphen, ZWSP, BOM,
  joiners/fillers/variation selectors), incl.
  percent-encoded spellings, plus ZWNJ/ZWJ out of
  valid context; valid Arabic/Syriac ZWNJ and
  virama/chillu ZWJ still save. Clipboard read
  warnings now cross re-arm: a landed sibling read
  (IF/INCREMENT/REPEAT) re-arms read-failed and
  too-large warnings, an oversize outcome re-arms
  read-failed only, and a landed TYPE TEXT restore
  re-arms write/clear failure warnings; SET/CLEAR
  still do not re-arm loss warnings (anti-spam
  asymmetry, test-pinned). Residuals: full IDNA
  (unassigned, emoji/symbols, leading combining
  marks, bidi digit rules, compatibility-mapped
  forms like fullwidth letters), not-integer
  warning re-arm via IF reads, snapshot/baseline
  read re-arm, real Windows/macOS/desktop DOC-20;
  maintainer decisions, glyph/halftone oracle.
- Two more audit slices merged 2026-12-31 (merged head
  df7cf7eb, targeted green `-j1` flock on merged head:
  ui url_/raw_fields 17/0 Xvfb, engine clipboard
  re-arm 1/0; both fail-first): the interior " : "
  dialog residual was already stale (fixed in
  382f34c7); adjacent OPEN WEBSITE bug fixed instead
  -- literal whitespace in userinfo (incl. password
  "p : ss") was rejected although browsers
  percent-encode it and the encoded spelling was
  accepted; whitespace refusal is now scoped to
  host/port, blank-username and control-char gates
  unchanged. Clipboard failure warnings did not
  re-arm across write/clear: a landed SET now
  re-arms the clear-failed warning and a landed
  CLEAR (incl. TYPE TEXT dance) re-arms write
  warnings, so a later failure is not silent.
  Residuals: clipboard read-warning cross re-arm,
  TYPE TEXT restore re-arm, IDNA-mapped host forms
  (bidi/ZWJ/PUA/FFFD in host), real
  Windows/macOS/desktop DOC-20; maintainer
  decisions, glyph/halftone oracle.
- Two more audit slices merged 2026-12-31 (merged head
  ae601516, targeted green `-j1` flock on merged head:
  ui ras 1/0 Xvfb, engine vpn 1/0,
  mcr_roundtrip_losses 15/0; both fail-first): the
  RASCONNECT dialog gated blank names with trim only,
  so a name of zero-width/bidi/blank-placeholder chars
  saved as an apparently empty field and playback
  handed it to the dial helpers; dialog and playback
  now reject blank-looking names via the shared blank
  gate, real names incl. internal spaces/non-ASCII
  unchanged. Dormant-field round-trip audit found no
  new unpinned loss (REPEAT resolved count and SET
  CLIPBOARD prompt text remain pinned spec-faithful);
  two stale round-trip pins that still asserted raw
  last-field truncation (failing at HEAD since the
  parser rejoin) now pin the rejoin behaviour.
  Residuals: UI dialogs still refuse interior " : "
  in the four raw fields the parser now re-joins,
  REPEAT resolved-count preservation maintainer call,
  other IDNA-mapped host forms, real
  Windows/macOS/desktop DOC-20; maintainer decisions,
  glyph/halftone oracle.
- Two more audit slices merged 2026-12-31 (merged head
  faa8bd00, targeted green `-j1` flock on merged head:
  ui mouse_ 19/0 Xvfb, engine wait_for_user 29/0;
  both fail-first): the mouse dialog saved Wheel/
  HorizontalWheel with delta 0 (typed 0, sub-1 fraction
  truncating to 0, or switching to Wheel with the
  default 0), a command that silently injects nothing;
  a resolved zero delta now rejects at save, a stored
  zero left untouched stays saveable. WAIT FOR USER in
  any-input mode wrote its dormant resume chord to the
  .mcr line but the parser reset it to the X+Alt+Ctrl
  default on reload, so switching back to hotkey mode
  resumed on the wrong chord; a numeric dormant
  key/modifier pair is now kept as written, garbage
  fields keep both defaults. Residuals: DELAY dormant
  randomize amount round-trip loss is pinned
  spec-faithful (maintainer/parity call), RASCONNECT
  blank-looking name, other IDNA-mapped host forms,
  real Windows/macOS/desktop DOC-20; maintainer
  decisions, glyph/halftone oracle.
- Two more audit slices merged 2026-12-31 (merged head
  41fb712f, targeted green `-j1` flock Xvfb on merged head:
  ui url_ 15/0, app playback_strip 14/0, app
  runner_prompt 16/0; both fail-first): OPEN WEBSITE
  bracketed hosts were only blank/punctuation-checked, so
  `[example.com]`, `[127.0.0.1]`, `[::ffff:999.1.1.1]`,
  IPvFuture and percent-encoded forms saved then failed
  at playback; bracketed hosts must now parse as IPv6
  literals (WHATWG: no percent-decoding, no zone ids,
  no IPvFuture), valid IPv6 incl. IPv4-tail unchanged.
  The compiled-runner strip/prompts ignored the Linux
  working area (only Windows/macOS arms), pinning under
  panels/docks and never centring prompts; Linux now
  delegates to the engine X11 `_NET_WORKAREA` like the
  recorder strip, Wayland-native/headless fallback
  unchanged. Residuals: other IDNA-mapped host forms,
  real-desktop panel placement and Windows/macOS/desktop
  DOC-20; maintainer decisions, glyph/halftone oracle.
- Two more audit slices merged 2026-12-31 (merged head
  d0733f8d, targeted green `-j1` flock on merged head:
  ui url_ 15/0, ui accessible_name 2/0; both
  fail-first): OPEN WEBSITE judged the host as
  written, so percent-encoded blank hosts
  (`%E2%80%8B.example`, `%20`/`%09`/`%FF` hosts) and
  blank-looking user names saved, then failed or hid
  credentials at playback; host and user name are now
  judged after strict percent-decoding via the shared
  blank gate, encoded real host chars/IDN/userinfo,
  blank password under a real user, IPv6 unchanged.
  The command-list placeholder row (command mutex
  held during playback/edit) had an empty accessible
  name, so screen readers announced nothing (or only
  the nesting suffix); it now announces "Command
  (details unavailable)" plus nesting level, visual
  rendering unchanged. Residuals: percent-encoded
  forbidden host punctuation and literal `< > ^ |`
  in host still save, empty userinfo accepted,
  Test-launch does no host validation by design,
  accessible-description column boundaries ambiguous,
  real Windows/macOS/desktop DOC-20 (incl. real AT
  announcement); maintainer decisions,
  glyph/halftone oracle.
- Two more audit slices merged 2026-12-31 (merged head
  3cec0c74, targeted green `-j1` flock on merged head:
  engine goto_missing_label_warns 1/0, ui
  url_requires_http 1/0; both fail-first): OPEN
  WEBSITE accepted a host (or one DNS label, incl.
  bracketed and IDNA-dot forms) made only of
  blank-looking chars, rendering as an empty host
  and naming nothing a browser can open; save now
  rejects it via the shared blank gate, real IDN
  labels/trailing dot/userinfo/port/IPv6 unchanged.
  GOTO to a missing/renamed label silently fell
  through and ran the wrong rows; it now warns once
  per distinct missing label (re-armed by a landing
  jump), flow semantics unchanged. Residuals:
  stored invisible-host URL preserved on untouched
  OK, percent-encoded blank host, blank-looking
  userinfo, real Windows/macOS/desktop DOC-20;
  maintainer decisions, glyph/halftone oracle.
- Two more audit slices merged 2026-12-31 (merged head
  e91780ea, targeted green `-j1` flock on merged head:
  engine blank 15/0, ui row_accessible 1/0; both
  fail-first): blank-looking window captions outside
  the collation-ignorable set (braille blank U+2800,
  Hangul fillers, U+2065, control-only) rendered as an
  empty dialog field, saved, then silently matched no
  title — CLOSE/SWITCH/MOVE no-opped, WAIT FOR WINDOW
  waited out its timeout; the shared blank gate now
  covers the invisible/blank-placeholder union and
  non-NUL controls, so dialogs, playback, matchers
  and WAIT/IF agree, real captions and `*`/`.*`
  unchanged. Command-row nesting indent was
  visible-only, so screen readers announced IF/REPEAT
  body rows identically to top-level rows; the
  accessible name now carries ", nesting level N"
  for nested rows (Slint has no item-level property).
  Residuals: accessible description column boundaries
  ambiguous, playback placeholder row has empty
  accessible name, Linux window list can include
  empty-title windows, real Windows/macOS/desktop
  DOC-20 (incl. real AT announcement); maintainer
  decisions, glyph/halftone oracle.
- Two more audit slices merged 2026-12-31 (merged head
  c83ab5ca, targeted green `-j1` flock on merged head:
  app play_detached_equals 1/0, ui if_dialogs blank
  1/0; both fail-first): IF PROCESS EXISTS edit dialog
  only trim-checked the name, so ".exe"/ignorable-only
  names saved even though playback matches nothing for
  them; save now rejects them via the shared blank
  guard like WAIT FOR PROCESS, in both regex modes.
  `--play =x.mcr` (space inside the documented
  `--play=<file>` spelling) was taken as a file
  literally named "=x.mcr"; detached `=value` after
  `--play` is now a usage error naming the token,
  `=`-leading files still play via `--play==x.mcr` or
  `--play -- =x.mcr`. (The older detached-`=value`
  compile-options residual was already fixed in
  b7d0ae22.) Residuals: accessible-name row rendering
  unaudited, real Windows/macOS/desktop DOC-20;
  maintainer decisions, glyph/halftone oracle.
- Two more audit slices merged 2026-12-30 (merged head
  dd04ebc7, targeted green `-j1` flock on merged head:
  engine if_process 2/0, ui detail_columns bidi 1/0;
  both fail-first): IF PROCESS EXISTS with a blank
  process name ("", spaces, ".exe", ignorable-only)
  stripped to the empty pattern and matched every
  running process, so the gated body ran
  unconditionally; blank now matches nothing via the
  shared wait_process_name_is_blank guard, explicit
  match-any (`*`, `.*`) unchanged. Command-list
  detail columns passed bidi-override/invisible chars
  through verbatim, so a shared macro could visually
  read as a different name than it carries; detail
  text now escapes them like every other display
  surface, joining ZWJ/ZWNJ and RTL letters unchanged.
  Residuals: IF PROCESS edit dialog still accepts
  ".exe"/ignorable-only names at save time (engine
  makes them match nothing), accessible-name row
  rendering unaudited, real Windows/macOS/desktop
  DOC-20; maintainer decisions, glyph/halftone oracle.
- Two more audit slices merged 2026-12-30 (merged head
  2a373fcc, targeted green `-j1` flock on merged head:
  engine subdir-alias 1/0, app plist FIFO-swap 1/0;
  both fail-first): symlinked subdirectories inside
  applications/ were recursed per alias, re-charging
  the shared 16384-entry desktop scan budget until
  scan-only entries in later distinct dirs fell back
  to xdg-open losing macro arguments; a per-lookup
  (dev,inode) listing cache now re-walks aliases
  under their own derived-ID prefix without
  re-charging the scan budget (separate repeat
  allowance bounds alias floods/cycles). LaunchAgent
  plist and probe-rotation sidecar reads statted
  then blocking-opened by name, so a FIFO swapped in
  after the check hung startup/dialog and a swapped
  device read as oversized; both now open
  O_NONBLOCK on Unix and judge the opened fd.
  Residuals: late-alias-only matches can drop once
  the repeat allowance is spent, per-ID association
  re-scan by design, macOS/Windows compile of new
  scheduler cfg arms unverified, real
  Windows/macOS/desktop DOC-20; maintainer
  decisions, glyph/halftone oracle.
- Two more audit slices merged 2026-12-30 (merged head
  7ed0ccf4, targeted green `-j1` flock on merged head:
  engine xdg-alias 2/0, ui fonts 16/0; both fail-first,
  windows-gnu ui check green in slice): XDG dirs deduped
  by path string only, so symlink/bind-mount aliases of
  one data/config dir re-scanned the same applications/
  root per alias, charging the shared scan budget and
  honoured-dir cap repeatedly until scan-only entries
  fell back to xdg-open losing macro arguments; dirs,
  mimeapps probe roots and scan roots now dedupe by
  (dev,inode) at first occurrence, precedence preserved.
  Windows font registration deduped hard links by path
  only; it now keys by volume serial + file index
  (regular files only, full-share attribute handle),
  falling back to canonical path on any failure or zero
  index, scope/family keying unchanged. Residuals:
  symlinked subdirs inside applications/ still recursed
  per alias (derived IDs differ, budget-bounded),
  cross-phase association reads once per phase by
  design, real Windows/macOS/desktop DOC-20 (incl.
  NTFS hard-link fonts); maintainer decisions,
  glyph/halftone oracle.
- Two more audit slices merged 2026-12-30 (merged head
  0eea5ed5, targeted green `-j1` flock on merged head:
  engine linux_association 2/0, ui fonts + bin pins
  17/0 under Xvfb; both slices fail-first): association
  dedupe was lexical-path only, so symlink/hard-link
  aliases of a mimeapps.list or candidate entry were
  re-read and re-charged against the shared 4 MB
  budget, dropping later real candidates; opened-file
  identity (dev,inode) is now recorded per phase and
  aliases decline unread with no budget charge,
  first-match order and verdicts unchanged. Font
  registration deduped by canonical path only and the
  Segoe / MS-Sans batches each had a fresh 64 MiB cap,
  so hard-link aliases re-registered (~160 duplicates
  under the cap) and worst case was 2x64 MiB; dedupe
  is now (dev,inode) on Unix keyed with scope/family
  (probe and dual-presentation winners preserved) and
  both batches share one budget via
  register_startup_fonts. Residuals: cross-phase
  association alias read twice (different parses),
  symlinked XDG dirs multiply scan probes, Windows
  font hard links dedupe by path only (cap-bounded),
  real Windows/macOS/desktop DOC-20; maintainer
  decisions, glyph/halftone oracle.
- Two more audit slices merged 2026-12-30 (merged head
  0d5fb957, targeted green `-j1` flock on merged head:
  engine share_one 4/0, ui fonts 13/0 under Xvfb; both
  slices fail-first): OPEN FILE association resolution
  charged mimeapps.list reads and candidate .desktop
  entry reads against separate 4 MB budgets (~8 MB
  aggregate per resolution); both phases now share one
  4 MB total budget in precedence order, over-budget
  files skipped whole, later smaller files still
  considered, direct-entry/xdg-mime paths unchanged.
  Font registration had a bounded walk but no aggregate
  bound: 128 matches x 32 MiB could read/parse ~4 GiB
  synchronously before the first window, and the same
  file under alias names registered per alias; a 64 MiB
  aggregate cap plus canonical-path dedupe now applies
  per batch (shared across probe + substitute tiers),
  over-budget faces skipped unread, smaller later faces
  still register. Residuals: symlink aliases in
  association lookup re-read (budget-bounded), hard-link
  font aliases consume budget (cap-bounded), Segoe and
  MS-Sans batches separate (2x64 MiB worst), real
  Windows/macOS/desktop DOC-20; maintainer decisions,
  glyph/halftone oracle.
- Two more audit slices merged 2026-12-30 (merged head
  80286f88, targeted green `-j1` flock on merged head:
  engine desktop-entry budget 2/0, ui file_watch 9/0
  under Xvfb; both slices fail-first): OPEN FILE
  association candidates (up to 16) each read a
  .desktop entry bounded only per-file at 1 MB, so
  declining near-cap entries read ~16 MB aggregate and
  the same path via two IDs was re-read; candidate
  reads now share a 4 MB total budget in order with
  path dedupe, over-budget entries skipped whole,
  later smaller candidates still launch, direct
  single entry unchanged. UI file_watch on unix probed
  metadata then blocking-opened, so a watched macro
  swapped for a writer-less FIFO/device parked the
  notify/UI thread; reads, delegated-write verify and
  in-place write now open O_NONBLOCK and judge the
  opened file (regular + cap) before any byte moves.
  Residuals: mimeapps and desktop-entry budgets are
  separate (~8 MB total per resolution), symlink
  aliases not deduped (budget-bounded), file_watch
  snapshot identity/mode from pre-open metadata
  (fails safe on regular-file swap), macOS/Windows
  compile of new ui code unverified here, real
  Windows/macOS/desktop DOC-20; maintainer decisions,
  glyph/halftone oracle.
- Two more audit slices merged 2026-12-30 (merged head
  eb70ce7c, targeted green `-j1` flock on merged head:
  engine mimeapps budget 1/0, ui file_watch windows
  file-type 2/0 under Xvfb; both slices fail-first,
  windows-gnu ui check green): OPEN FILE desktop
  association lookup probed up to ~2210 mimeapps.list
  files each bounded only individually at 1 MB with no
  shared total or dedupe (~2.2 GB worst case before
  xdg-open fallback); reads now share a 4 MB total
  budget in precedence order, over-budget lists are
  skipped whole, later fitting lists still contribute,
  duplicate paths read once. UI file_watch snapshot
  reads trusted Windows metadata is_file() (true for
  named pipes/devices), so a watched path swapped for
  a pipe/device parked the notify/UI thread; opened
  handles are now judged by GetFileType (disk only,
  network shares included) in snapshot, delegated-write
  verify and in-place write paths. Residuals: mimeapps
  probe count bounded only by dir/prefix caps, .desktop
  entry reads not under shared budget, unix
  metadata-to-open swap in file_watch, real
  Windows/macOS/desktop DOC-20; maintainer decisions,
  glyph/halftone oracle.
- Two more audit slices merged 2026-12-30 (merged head
  95a6aa1d, targeted green `-j1` flock on merged head:
  engine desktop-budget + windows-file-type 2/0, app
  windows-file-type/capped-reads 3/0; desktop slice
  fail-first, windows slice classification unit-tested +
  windows-gnu cross-check green): OPEN FILE desktop
  association lookup granted each of up to 16 candidate
  IDs a fresh 16384-entry scan budget (262144 entries
  per open, re-enumerating the same applications dirs);
  one budget is now shared across candidate IDs in
  listed order, direct-ID entries still resolve past an
  exhausted budget, and only scan-only entries behind
  enough stale IDs fall back to xdg-open. Macro loading
  on Windows trusted std is_file(), which is true for
  named pipes and character devices, so a pipe/device
  macro path parked the GUI loader (and devices the CLI
  readers) with no cancel; the opened handle's
  GetFileType is now judged before reading -- GUI
  accepts disk only (network-share macros included),
  CLI readers accept disk or pipe (the unix FIFO
  allowance twin) and reject devices. Residuals:
  mimeapps.list reads not under a shared budget,
  ui file_watch snapshot read metadata-only on Windows,
  real Windows/macOS/desktop DOC-20; maintainer
  decisions, glyph/halftone oracle.
- Two more audit slices merged 2026-12-30 (merged head
  9aee775b, targeted green `-j1` flock on merged head:
  engine macos_resolve_bare_name 3/0, ui fallback_prompt
  28/0; both slices fail-first): macOS bare-name OPEN
  FILE resolution scanned PATH unbounded, duplicates
  included; it now probes at most 256 unique dirs /
  4096 entries scanned, duplicates dropped, order and
  empty/relative entries preserved, past-cap reads as
  not-found via PATH with the fixed standard-location
  fallback intact (darwin target check green, not yet
  exercised on a real Mac). The fallback prompt helper
  read its stdin request unbounded, so a huge or
  never-ending stream was retained whole or parked the
  helper; the read now stops just past a cap sized to
  every legitimate parent request (1 MiB answer cap +
  64 KiB) and rejects over-cap input whole rather than
  truncating it. Residuals: desktop budget not shared
  across candidate IDs, non-unix named-pipe macro open,
  real Windows/macOS/desktop DOC-20; maintainer
  decisions, glyph/halftone oracle.
- Two more audit slices merged 2026-12-30 (merged head
  445ce294, targeted green `-j1` flock on merged head:
  engine dotnet PATH-bound, ui autostart TryExec
  PATH-bound; both slices fail-first): RUN CSHARP
  dotnet lookup scanned PATH unbounded with no dedup,
  stat'ing every entry per resolution; it now probes
  at most 256 unique dirs / 4096 entries scanned,
  duplicates dropped, order and empty/relative
  entries preserved, past-cap reads as not-found with
  the standard-location fallback intact. Launcher
  autostart TryExec candidates materialised the whole
  PATH before the size check and duplicates consumed
  the budget, so a duplicate-flooded PATH made a
  resolvable guard undecidable; collection is now a
  lazy bounded scan with the same caps, past-cap
  still undecidable (None) rather than truncated.
  Residuals: macOS program search PATH scan
  (backends/mod.rs), fallback_prompt helper-side
  stdin read, desktop budget not shared across
  candidate IDs, non-unix named-pipe macro open,
  real Windows/macOS/desktop DOC-20; maintainer
  decisions, glyph/halftone oracle.
- Two more audit slices merged 2026-12-30 (merged head
  dcc785f3, targeted green `-j1` flock on merged head:
  engine PATH-bound 1/0, app file_assoc 37/0; both
  slices fail-first): OPEN FILE program resolution
  scanned PATH unbounded at three sites (bare program,
  associated Exec= program incl. behind env, TryExec
  guard), stat'ing every duplicate up to ~4 scans per
  OPEN, so a flooded PATH stalled playback; all three
  now share a bounded search (256 unique dirs probed,
  4096 entries scanned, duplicates dropped, order and
  empty/relative entries preserved, past-cap degrades
  exactly like not-found). The Linux association
  write_if_changed judged regular/size from path
  metadata then read blocking and unbounded, so a
  mime/desktop/icon/mimeapps file swapped for a FIFO
  hung startup registration and a device/grown swap
  streamed unbounded; it now opens non-blocking,
  judges the opened fd, and bounds the comparison
  read at expected+1, unchanged files still not
  rewritten. Residuals: unbounded PATH scans in
  csharp_runner dotnet lookup, macOS program search
  (backends/mod.rs) and launcher autostart PATH
  collection, fallback_prompt helper-side stdin read,
  desktop budget not shared across candidate IDs,
  non-unix named-pipe macro open, real
  Windows/macOS/desktop DOC-20; maintainer decisions,
  glyph/halftone oracle.
- Two more audit slices merged 2026-12-30 (merged head
  34fe5126, targeted green `-j1` flock on merged head:
  engine 9/0; both slices fail-first): the desktop
  association text read judged regular-file/size from
  path metadata then opened blocking, so a .desktop or
  mimeapps.list swapped for a FIFO/device hung OPEN
  FILE playback, and the XDG_DATA_DIRS/XDG_CONFIG_DIRS
  lists and XDG_CURRENT_DESKTOP prefixes feeding the
  lookup were uncapped; the read now opens
  non-blocking and judges the opened fd, honoured dirs
  cap at 64 unique (4096 scanned, per-user dir always
  kept), prefixes at 16. The macro text load probed the
  path then opened blocking, so a macro path swapped
  for a FIFO/device hung GUI/launcher/collection loads;
  it now opens non-blocking on unix and judges the
  opened file (existing 256 MiB cap and decode
  semantics preserved; a directory now errors
  InvalidInput). Residuals: uncapped PATH scans in
  association/open resolution (headless open_file_plan,
  resolve_associated_program, try_exec_found),
  write_if_changed metadata-to-open swap,
  fallback_prompt helper-side stdin read, desktop scan
  budget not shared across candidate IDs, non-unix
  named-pipe macro open, real Windows/macOS/desktop
  DOC-20; maintainer decisions, glyph/halftone oracle.
- Two more audit slices merged 2026-12-30 (merged head
  d06131a7, targeted green `-j1` flock on merged head:
  engine 8/0; both slices fail-first): the settings
  store read judged regular-file/size from path
  metadata then opened blocking, so a store swapped
  for a FIFO between check and open hung every load
  and preserve-before-save path; it now opens
  non-blocking and judges the opened fd, error
  semantics preserved. Headless terminal prompts
  retained the whole stdin line before parsing, so a
  huge pasted/pty line OOMed instead of answering;
  retention is capped at 1 MiB and the remainder of
  an oversized line is drained so the next prompt
  reads the next line. Residuals: answers over the
  cap truncated by design, never-ending line still
  blocks at bounded memory, XDG_DATA_DIRS list
  uncapped, metadata-to-open swap residuals
  (read_desktop_association_text, read_text_csharp_path,
  write_if_changed), fallback_prompt helper-side stdin
  read, real macOS/desktop DOC-20; maintainer
  decisions, glyph/halftone oracle.
- Two more audit slices merged 2026-12-30 (merged head
  e0273aad, targeted green `-j1` flock on merged head:
  engine probe 2/0 + desktop scan 1/0; both slices
  fail-first): the macOS copy of the OPEN FILE
  shell-interpreter probe still opened the program
  blocking with no file-type check, so a program
  swapped for a FIFO/device between the failed spawn
  and the ENOEXEC-retry probe hung playback forever;
  it now opens non-blocking and requires a regular
  file on the opened fd, like the Linux copy. The
  desktop-file association scan capped recursion depth
  but not breadth, collecting and sorting every entry
  of every applications dir per candidate ID, so a
  huge/hostile applications/ stalled OPEN unboundedly;
  the whole lookup now shares a 16384-entry budget,
  oversized directories are skipped whole (verdict
  independent of read_dir order), and the direct-ID
  stat is never budgeted away. Residuals: nested
  lookup lost above the cap (falls back to xdg-open),
  XDG_DATA_DIRS list length uncapped, budget not
  shared across candidate IDs, real macOS/desktop
  DOC-20; maintainer decisions, glyph/halftone oracle.
- Two more audit slices merged 2026-12-30 (merged head
  8c9b21fb, targeted green `-j1` flock on merged head:
  engine shell-interpreter probe 1/0, ui handoff_verdict
  2/0 under Xvfb; engine slice fail-first runtime hang,
  ui slice fail-first compile): the OPEN FILE
  shell-interpreter probe opened the program blocking
  with no file-type check, so a program swapped for a
  FIFO/device between the regular-file check and the
  probe hung playback forever (elevated path: before
  pkexec, so no admin prompt either); the probe now
  opens non-blocking and requires a regular file on
  the opened fd. The elevated-relaunch handoff relay
  (powershell/osascript/pkexec) waited unbounded on
  the helper with inherited stdio, so a wedged helper
  left HANDOFF_IN_FLIGHT set forever and every later
  Restart-as-administrator/Bind-hotkeys click was
  silently ignored; the relay now polls with a
  generous 300s bound (covers the auth prompt), then
  kills with bounded reap and reports failure, and
  the helper spawns null-stdio. Residuals: macOS
  copy of the probe bug (backends/mod.rs
  needs_shell_interpreter), find_desktop_file_in
  unbounded breadth, real UAC/osascript/pkexec and
  Windows/macOS/desktop DOC-20; maintainer
  decisions, glyph/halftone oracle.
- Two more audit slices merged 2026-12-30 (merged head
  76cce229, targeted green `-j1` flock on merged head:
  engine in_place_backup 2/0, ui launchctl 1/0 under
  Xvfb; both slices fail-first): the in-place rollback
  snapshot opened the destination with a plain blocking
  open and unbounded read_to_end trusting an earlier
  stat, so a destination swapped for a FIFO/device (or
  grown) between stat and snapshot hung or OOMed a
  settings/macro/COPY FILE save, and the streamed
  fallback re-opened the same path blocking too; both
  now open non-blocking, require a regular file, and
  the in-memory read is bounded at old_len+1. macOS
  launchctl autostart probe/enable ran unbounded
  .output()/.status() with inherited stdin on the UI
  thread, so a wedged launchd hung launcher Settings
  open/commit and print-disabled output was retained
  whole; all three calls now run null-stdio with a
  3s bound, bounded reap, and 1 MiB retained-output
  cap (over-cap probe reads unknown, not truncated).
  Residuals: Windows in-place snapshot fd check
  unverified on real Windows, real launchctl
  unverified on macOS, fallback_prompt helper-side
  stdin read and dialog_shell handoff wait noted
  lower-impact, real Windows/macOS/desktop DOC-20;
  maintainer decisions, glyph/halftone oracle.
- Two more audit slices merged 2026-12-30 (merged head
  c446bfb2, targeted green `-j1` flock on merged head:
  engine settings_save_lock_drop 1/0, app
  database_refresh_helper 1/0; engine slice fail-first):
  the settings save-lock release verified ownership with
  an unbounded read, so a lock file swapped for a FIFO
  mid-save hung the save after the store was written;
  release now opens non-blocking, requires a regular
  file, and reads at most token+1 bytes. Linux .mcr
  association registration waited unbounded (inherited
  stdin) on update-mime-database/update-desktop-database
  at startup before the first window; both helpers now
  run with null stdio and a 5s bound plus bounded reap,
  still best-effort. Residuals: read_in_place_backup
  unbounded read_to_end after stat cap check, wedged
  helpers can still delay startup ~10s, real
  Windows/macOS/desktop DOC-20; maintainer decisions,
  glyph/halftone oracle.
- Two more audit slices merged 2026-12-30 (merged head
  0b31afdb, targeted green `-j1` flock on merged head:
  app capture_argv 6/0, engine restore_token 2/0;
  both slices fail-first): a scheduler probe whose
  child exited but left a silent grandchild holding
  stdout leaked the abandoned reader thread and pipe
  fd until the grandchild wrote or died, accumulating
  across apply_all probes in a long-lived process;
  the unix reader now polls with a 100ms timeout, sees
  the abandoned flag, and drops the pipe (writer gets
  EPIPE), verdict semantics unchanged. Wayland portal
  restore-token files were read unbounded in two
  places, so a FIFO/device/huge file at the token
  path could hang or OOM first playback injection or
  recording capture; loads now refuse non-regular or
  >64 KiB files and read as "no token" (portal
  re-prompts, fresh token overwrites), both clients
  sharing one loader. Residuals: Windows abandoned
  reader still blocks to EOF/next write (verdict
  bounded), macOS poll unverified on real hardware,
  given-up reap may leave a zombie, real
  Windows/macOS/desktop DOC-20; maintainer decisions,
  glyph/halftone oracle.
- Two more audit slices merged 2026-12-30 (merged head
  ca07b324, targeted green `-j1` flock on merged head:
  app capture_argv/stdin_is_null/reap_bounded, ui
  fallback_prompt 26/0 under Xvfb; app slice
  fail-first): every scheduler ProcessRunner spawn
  inherited the app's stdin, so a probe/tool reading
  stdin could steal terminal input or block to the
  kill bound, and post-kill `wait()` was unbounded;
  all five spawns now null stdin (no caller feeds it)
  and kill reaps are bounded (2s grace, then unknown
  verdict, never success). The fallback-prompt helper
  retained stdout/stderr unbounded via
  `wait_with_output` while waiting on the user; both
  pipes now drain concurrently with capped retention
  (stdout 1 MiB, stderr 64 KiB head), over-cap stdout
  is a helper failure, prompt still waits for the
  user with no timeout. Residuals: silent grandchild
  holding scheduler stdout (reader thread), given-up
  reap may leave a zombie, helper-side request read
  unbounded by design (parent already holds text),
  real Windows/macOS/desktop DOC-20; maintainer
  decisions, glyph/halftone oracle.
- Two more audit slices merged 2026-12-30 (merged head
  56767262, targeted green `-j1` flock on merged head:
  ui fonts:: 11/0 under Xvfb, app capture_argv 4/0;
  both slices fail-first): the startup font-dir scan
  bounded depth and symlink cycles but not breadth, so
  a huge/pathological font dir (or /Applications) could
  hang or OOM startup before the first window; the scan
  now has a shared budget (65,536 entries, 4,096 dirs,
  128 matches, /Applications capped at 2,048 entries)
  and stops gracefully past it, normal installs
  unchanged. The launchctl print-disabled probe already
  inherited capture bounds, but over-bound scheduler
  probes still drained until the full 10s kill bound
  per entry and abandoned drains consumed a spewing
  grandchild forever; over-bound probes now stop early
  (verdict stays unknown) and abandoned readers exit,
  dropping the pipe. Residuals: silent grandchild
  holding stdout, post-kill wait, capture stdin
  inheritance, fallback helper wait, real
  Windows/macOS/desktop DOC-20; maintainer decisions,
  glyph/halftone oracle.
- Two more audit slices merged 2026-12-30 (merged head
  58facdde, targeted green `-j1` flock on merged head:
  engine ps_scan 3/0, ui ras_ 20/0 under Xvfb; both
  slices fail-first): the macOS `ps` scan on the RUN
  CSHARP stop/timeout kill path had bounded retained
  output but no wall-clock bound, so a hung/trickling
  `ps` could block playback stop indefinitely; the
  whole scan (drain + wait) now has a 5s deadline,
  expiry kills/reaps bounded and degrades to the
  existing failed-scan empty result (cross-checked
  aarch64-apple-darwin). The EditRasForm phonebook
  read loaded `rasphone.pbk` whole synchronously on
  dialog open, so a huge file loaded whole, a
  FIFO/device at the path could block the dialog, and
  section dedup was quadratic; reads are now bounded
  regular-file (4 MiB prefix, partial final line
  dropped, verdicts preserved) with HashSet dedup.
  Residuals: fonts.rs breadth-unbounded font walk and
  /Applications scan, launchctl print-disabled
  unbounded output/timeout, fallback helper wait,
  real desktop/macOS DOC-20, maintainer decisions,
  glyph/halftone oracle.
- Two more audit slices merged 2026-12-30 (merged head
  e6aa7320, targeted green `-j1` flock on merged head:
  ui fallback_prompt 23/0 under Xvfb, engine
  sweep_orphan 6/0; both slices fail-first): the zenity
  PATH probe on the first prompt stat'ed every PATH
  entry (twice) with no bound on count or duplicates,
  so a huge/duplicate-flooded PATH could stall that
  prompt; at most 256 unique dirs / 4096 entries are
  now probed, one metadata call each, past-cap reads
  as zenity-absent with the fallback prompt answering.
  The orphan-tmp sweep collected every directory entry
  before examining any candidate (plus an unbounded
  symlink-target Vec scanned per candidate), so a
  stuffed config/user directory could stall startup,
  save, COPY FILE or compile; past 4096 entries the
  sweep is now skipped whole (nothing deleted on a
  partial view), at/under the cap deletion semantics
  are unchanged and symlink targets are a HashSet.
  Residuals: single stat on a dead mount can still
  block, orphans in >4096-entry dirs wait until the
  dir shrinks, ps scan has no wall-clock timeout,
  real desktop/macOS DOC-20, maintainer decisions,
  glyph/halftone oracle.
- Two more audit slices merged 2026-12-30 (merged head
  c30a7de4, targeted green `-j1` flock on merged head:
  ui portal_ 11/0, engine ps_pairs 2/0; both slices
  fail-first): the portal probe honoured every absolute
  XDG_DATA_DIRS entry, probing each synchronously on
  the first file prompt, so a huge list could stall
  that prompt; at most 64 unique dirs are now honoured
  (duplicates dropped free, per-user dir always kept,
  past-cap falls through to the fallback prompt). The
  macOS ps scan on the RUN CSHARP stop/timeout kill
  path retained all stdout/stderr unbounded; it now
  stream-parses with capped pair/line retention while
  draining to EOF, over-long lines dropped whole,
  failure verdicts preserved (cross-checked for
  aarch64-apple-darwin). Residuals: zenity PATH scan,
  orphan-tmp sweep entry collection, ps scan has no
  wall-clock timeout, real desktop/macOS DOC-20,
  maintainer decisions, glyph/halftone oracle.
- Two more audit slices merged 2026-12-30 (merged head
  76136f09, targeted green `-j1` flock on merged head:
  ui portal_backend_scan 3/0 under Xvfb, engine
  system_command 5/0; both slices fail-first): the
  portal backend scan bounded each .portal file but
  enumerated/read an unbounded number of directory
  entries synchronously on the first file prompt, so
  a stuffed per-user portals dir could stall that
  prompt; directories past 128 entries are now
  skipped whole (verdict independent of read_dir
  order, later dirs still checked). The Linux
  system-tool helper (SHUTDOWN/LOCK/VPN via
  systemctl/loginctl/nmcli) retained the entire
  first stderr line unbounded and a non-UTF-8 line
  killed the drain thread; retention is now capped
  at 8 KiB of the first non-empty line while
  draining continues, lossy-decoded, verdicts
  preserved. RUN CSHARP child output was re-checked
  and already bounded in every phase. Residuals:
  XDG_DATA_DIRS directory count, orphan-tmp sweep
  entry collection, macOS ps output in csharp_runner,
  real desktop DOC-20, maintainer decisions,
  glyph/halftone oracle.
- Two more audit slices merged 2026-12-30 (merged head
  8b7da372, targeted green `-j1` flock on merged head:
  ui portal_ 9/0 under Xvfb, app launchd 14/0;
  both slices fail-first): the xdg-desktop-portal
  backend scan on the first file prompt read every
  .portal file whole with no regular-file check, so a
  huge/corrupt backend file loaded whole and a
  FIFO/device in the per-user portals dir could block
  that prompt indefinitely; reads are now bounded
  regular-file (256 KiB, rejected whole, entry skipped
  with fallback semantics unchanged). The scheduler
  store itself was already bounded, but the macOS
  LaunchAgent plist was still read whole at startup
  heal, the legacy OneTime probe and before rewrite
  (the 4 MiB probe cap was checked only after the
  full read), so a huge plist loaded whole and a
  FIFO/device at the agent path could block startup
  or the Schedule dialog; reads are now bounded
  regular-file at the existing 4 MiB cap, rejected
  whole, with missing/oversized/non-regular verdicts
  preserved. Residuals: metadata-to-open swap race
  (shared with the other bounded readers), portal
  directory entry count unbounded, real
  desktop/macOS DOC-20, maintainer decisions,
  glyph/halftone oracle.
- Two more audit slices merged 2026-12-30 (merged head
  1a1cfb93, targeted green `-j1` flock on merged head:
  engine nmcli_ 4/0, ui autostart 34/0 under Xvfb;
  both slices fail-first): the autostart entry (Linux
  .desktop / macOS LaunchAgent plist) was read whole
  synchronously at launcher startup (stale-entry heal)
  and Settings probe, so a huge/corrupt entry loaded
  whole and a FIFO/device at the entry path could
  block startup; reads are now bounded regular-file
  (256 KiB, rejected whole — duplicate Hidden/Exec
  keys are last-wins) with verdicts preserved. The
  Linux RASCONNECT already-active probe drained nmcli
  stdout concurrently but retained every byte, so a
  spewing wrapper could OOM mid-playback inside the
  10s timeout; retention is now capped at 256 KiB
  while draining continues, truncated final line
  dropped. Residuals: >256 KiB autostart entry probes
  on and never heals, connection listed past the cap
  missed (original error reported), .portal backend
  files still read unbounded, scheduler store read,
  real desktop/NetworkManager DOC-20, maintainer
  decisions, glyph/halftone oracle.
- Two more audit slices merged 2026-12-30 (merged head
  1a706b50, targeted green `-j1` flock on merged head:
  engine linux_desktop 7/0, ui csharp 19/0 under Xvfb;
  both slices fail-first): the RUN CSHARP dialog's
  Program check was an unmasked substring and its Main
  scan accepted non-entry-point definitions (instance
  Main, delegate, wrong return/params, Program only in
  a comment/string or as Program2/MyProgram), so such
  macros saved and only failed at runner compile during
  playback; Program must now be a bounded identifier in
  code and Main a suitable static entry point. Linux
  OPEN FILE association lookup read .desktop entries
  unbounded and mimeapps.list bounded only by metadata
  length (FIFO reports 0), so an oversized entry loaded
  whole and a FIFO/device symlink could block playback
  past stop checks; both now go through a bounded
  regular-file reader (1 MB, cap re-checked on bytes
  read) with xdg-open fallback. Residuals: lexical
  scan cannot resolve aliases/#if-false/local-function
  Main, >1 MB .desktop entries lose extra args via
  fallback, real dotnet/desktop DOC-20, maintainer
  decisions, glyph/halftone oracle.
- Two more audit slices merged 2026-12-30 (merged head
  2dc99228, targeted green `-j1` flock on merged head:
  engine macro_path:: 29/0, ui csharp 19/0 under Xvfb;
  both slices fail-first): the RUN CSHARP dialog's
  lexical Main scan accepted a Main existing only in a
  comment/string literal or as a bare/member call, so
  the macro saved and only failed at runner compile
  during playback; comments/literals are now masked
  (incl. verbatim/raw/interpolated) and a return-type
  token before Main is required. OPEN FILE env
  expansion still allocated per occurrence (probe key +
  value clone) and distinct undefined %VAR% spellings
  each scanned the whole environment; repeats now
  allocate nothing and undefined lookup is a hash probe
  over a folded-name index, semantics unchanged. COPY
  source " : " re-proven format-unrepresentable (any
  escape changes existing files); dialog rejection
  stays the guard. Residuals: non-entry-point Main
  definitions still pass lexically, Program substring
  check unmasked, real dotnet/desktop DOC-20,
  maintainer decisions, glyph/halftone oracle.
- Two more audit slices merged 2026-12-30 (merged head
  0a4a51fc, targeted green `-j1` flock on merged head:
  ui raw_fields_reject_field_separator 2/0 under Xvfb,
  engine macro_path:: 27/0; both slices fail-first):
  the DELETE FILE / OPEN WEBSITE / RASCONNECT / COPY
  FILE destination dialogs still refused " : " even
  though the loader now re-joins that tail, so such
  macros could not be created or edited in the UI
  (and an untouched stored OPEN WEBSITE target with
  " : " was trapped on OK); the dialogs now accept
  it, middle fields still refuse. OPEN FILE env
  spelling expansion re-ran the lookup per occurrence
  and re-collected/case-folded the whole environment
  per distinct undefined %VAR%, so a hand-edited
  macro with many spellings stalled playback past
  the stop checks; resolutions are now memoized per
  expansion with one lazily taken pre-folded env
  snapshot, semantics unchanged. Residuals: COPY
  source separator unrepresentable, per-occurrence
  allocation, real-desktop/DOC-20, maintainer
  decisions, glyph/halftone oracle.
- Two more audit slices merged 2026-12-30 (merged head
  eab7c549, targeted green `-j1` flock on merged head:
  engine separator_text_not_truncated 5/0 +
  raw_text_fields 1/0, ui csharp_load_apply 1/0 under
  Xvfb; both slices fail-first): DELETE FILE, OPEN
  WEBSITE and RASCONNECT read only the first split
  field and COPY FILE only the first destination
  field, so a raw last-field value containing " : "
  (e.g. a Unix path) silently truncated on load —
  DELETE could remove the truncated namesake; the
  tail is now re-joined like GOTO/MESSAGE BOX. The
  RUN CSHARP dialog rejected valid C# with a comment
  between Main and its paren; comment trivia is now
  skipped (paren inside a comment still does not
  count). Residuals: UI dialogs still refuse " : "
  in those fields, COPY source filename separator
  unrepresentable, lexical Main scan false-accepts,
  real dotnet/DOC-20, maintainer decisions,
  glyph/halftone oracle.
- Two more audit slices merged 2026-12-30 (merged head
  dba2580c, targeted green `-j1` flock on merged head:
  ui ui_font_load 1/0 under Xvfb, app capture_argv_ 2/0;
  both slices fail-first): ui_font() read the strip
  measuring face from fixed system paths unbounded, so
  a huge/corrupt file loaded whole and a FIFO/device
  could block; it now goes through the bounded regular-
  file reader (32 MiB), oversized/non-regular as absent
  with fallthrough. Scheduler capture (crontab/schtasks
  drift probe at startup) joined its stdout drain thread
  unbounded after child exit, so a grandchild holding
  stdout froze startup past the 10s bound; post-exit
  wait is now a 500ms grace, no EOF reads as unknown.
  Residuals: face >32 MiB skipped, drain thread may
  linger on spewing grandchild, real Windows/DOC-20,
  maintainer decisions, glyph/halftone oracle.
- Two more audit slices merged 2026-12-30 (merged head
  a74229e2, targeted green `-j1` flock on merged head:
  ui theme_file/ras_capture_tool/gtk/kde 6/0 under Xvfb;
  both slices fail-first): GTK/KDE theme config files
  (gtk settings.ini, kdeglobals) were read unbounded on
  startup and every theme-refresh tick, so a huge/corrupt
  file loaded whole and a FIFO/device at the config path
  could block or stream forever; reads are now capped at
  256 KiB, non-regular files read as absent, truncated
  final line dropped, non-UTF-8 decoded lossily. The RAS
  connection-list tool capture drained stdout concurrently
  but retained every byte, so a spewing wrapper could OOM
  the app; retention is now capped at 256 KiB while
  draining/discarding continues past the cap. Residuals:
  theme key beyond 256 KiB missed, drain thread may churn
  on a spewing grandchild, ui_font system font read
  unbounded (fixed paths), real Windows/DOC-20,
  maintainer decisions, glyph/halftone oracle.
- Two more audit slices merged 2026-12-30 (merged head
  ad00c02c + b9628fee, targeted green `-j1` flock on
  merged head: engine macro_path 25/0, ui gsettings_
  2/0 under Xvfb; both slices fail-first): the Linux
  theme probe bounded only gsettings' exit, then read
  stdout to EOF, so a wrapper whose grandchild held
  stdout froze startup/theme-refresh far past the
  bound; stdout is now drained concurrently (4 KiB
  retained) with bounded post-exit grace. Windows
  namespace alias prefixes (`??\`, `GLOBALROOT\`, …)
  were walked recursively, so a hand-edited macro
  repeating an alias tens of thousands of times
  overflowed the playback stack and aborted the
  process; the walk is now iterative with identical
  verdicts. Residuals: GTK/KDE theme files read
  unbounded, capture_tool retains drained output
  unbounded, real Windows/DOC-20, maintainer
  decisions, glyph/halftone oracle.
- Two more audit slices merged 2026-12-30 (merged head
  851f63f9, targeted green `-j1` flock on merged head:
  engine linux_xdg_mime_query 1/0, ui url_test_launch
  3/0 under Xvfb; both slices fail-first): OPEN URL
  Test launch bypassed the OK line-break rejection and
  launched the mangled address (LF to space, lone CR
  stripped); it now resolves like OK without applying,
  refusing a newly entered break and judging an
  untouched stored target verbatim. The Linux xdg-mime
  association query read stdout only after exit, so a
  helper whose grandchild held stdout hung playback
  past its deadline unabortably; stdout is now drained
  concurrently (8 KiB retained) with a bounded
  post-exit grace. Residuals: drain thread may linger
  until the grandchild exits, real-desktop xdg-mime
  behaviour DOC-20, maintainer decisions,
  glyph/halftone oracle.
- Two more audit slices merged 2026-12-30 (merged head
  f8b77169, targeted green `-j1` flock on merged head:
  engine file_exists 15/0, ui line_break 7/0 under
  Xvfb; both slices fail-first): the remaining
  single-line dialog fields (OPEN parameters, clipboard
  prompt, TYPE DATE format, LABEL/GOTO, RAS name,
  REPEAT prompt, URL) silently dropped a lone CR /
  turned LF into a space, storing a different value
  than entered (wrong launch arguments, a GOTO to a
  nonexistent label, a different host); they now reject
  line breaks like captions/paths, stored values
  verbatim on untouched OK. IF FILE EXISTS wildcard
  matching allocated a quadratic DP table per directory
  entry, so a very long pattern hung playback
  unabortably / risked OOM; it is now a rolling bitset
  row, linear in pattern length. Residuals: URL Test
  launch still launches the mangled form, COMMENT
  lone-CR conversion is deliberate, DOC-20, maintainer
  decisions, glyph/halftone oracle.
- Two more audit slices merged 2026-12-30 (merged head
  aa691448, targeted green `-j1` flock on merged head:
  app file_assoc 33/0, ui line_break 5/0 under Xvfb;
  both slices fail-first): a readable desktop entry
  over a preservation-merge cap (keys/comments/groups/
  value length/carried bytes) fell back to canonical
  text, wiping menu-editor customisation; it is now
  left byte-for-byte with the error reported, rest of
  registration still completing, like the unreadable/
  oversize case. Path fields (OPEN/COPY/DELETE FILE,
  IF FILE EXISTS, PLAY MACRO) silently mangled a
  picked Unix path carrying CR/LF (LF to space, lone
  CR stripped) — for DELETE FILE deleting the mangled
  namesake; they now reject line breaks like captions,
  stored paths verbatim on untouched OK. Residuals:
  other single-line fields (OPEN parameters, clipboard
  prompt, TYPE DATE format, labels, RAS name, REPEAT
  prompt, URL) still drop lone CR, DOC-20, maintainer
  decisions, glyph/halftone oracle.
- Two more audit slices merged 2026-12-30 (merged head
  3e75702a, targeted green `-j1` flock on merged head:
  app file_assoc 32/0, ui line_break 3/0 under Xvfb;
  both slices fail-first): Linux file-association
  registration rewrote an existing desktop entry it
  could not read back (oversize/unreadable), silently
  wiping menu-editor customisation; such an entry is
  now left byte-for-byte, the rest of registration
  still completes, and the error is reported. WAIT FOR
  WINDOW, WAIT FOR PROCESS and IF PROCESS EXISTS
  silently rewrote picked titles/process names carrying
  a line break (LF to space, lone CR stripped), storing
  a different pattern than picked; they now reject
  line breaks like the caption drafts, while stored
  values on untouched OK and the pasted-CRLF artefact
  keep prior behaviour. Residuals: other single-line
  fields still drop lone CR, readable desktop entries
  over preservation-merge caps still canonical-rewrite,
  DOC-20, maintainer decisions, glyph/halftone oracle.
- Two more audit slices merged 2026-12-30 (merged head
  dfb2fd7b, targeted green `-j1` flock on merged head:
  engine license:: 48/0, ui dialogs_edit2:: 71/0 under
  Xvfb; both slices fail-first): trial ancestors
  `Microsoft.Windows/Installer` were created 0755 and
  legacy chains only lost group/other write, so another
  local user could traverse and stat the trial leaf
  (its timestamps are the trial state); the exact
  app-owned chain is now created/tightened 0700,
  symlinked/unrelated ancestors never chmod-ed. TYPE
  ENVIRONMENT dialog rejected LF in a variable name
  but silently stripped a lone CR, storing a different
  probably-undefined name; it now rejects lone-CR like
  the caption drafts (pasted-CRLF artefact still
  collapses). Residuals: data-local parent timestamps
  stat-able, POSIX ACLs not stripped, other single-line
  fields still drop lone CR, DOC-20, maintainer
  decisions, glyph/halftone oracle.
- Two more audit slices merged 2026-12-30 (merged head
  84a0ef9e, targeted green `-j1` flock on merged head:
  engine csharp_runner 64/0, ui fonts 9/0; both slices
  fail-first): RUN CSHARP on a machine with a newer SDK
  beside only an older WindowsDesktop runtime targeted
  the older framework but the throwaway project's
  nuget.config cleared every package source, so restore
  could not fetch the missing targeting packs and every
  script died with NU1101; the generated config now
  re-adds only the stock nuget.org feed, source-mapped
  to the framework/host ref packs. A broken/empty file
  merely named like the real MS Sans Serif face blocked
  registration of the metric-compatible substitute
  entirely, leaving wide system fallback that clips
  fixed-layout dialog captions; real-face candidates
  are now validated and a broken one falls through to
  the substitute tiers (plain-stem LiberationSans/Arimo
  files also recognised). Residuals: real Windows
  SDK/runtime mix and macOS/Windows font behaviour
  DOC-20, offline targeting-pack fetch still fails,
  maintainer decisions, glyph/halftone oracle.
- Two more audit slices merged 2026-12-29 (merged head
  e72c6249, targeted green `-j1` flock on merged head:
  engine mcr_roundtrip_losses 15/0, ui config_dir
  6/0; both slices fail-first): long (>512) caption/
  clipboard values with both an interior blocked
  separator and a trailing overlapping separator
  reloaded as a different window/text because the
  long writer tried only literal/right-greedy
  encodings; it now also tries mixed DP encodings,
  each used only when parse-back reloads exact
  (bare literal " :: " confirmed format-inherent).
  UI-first writes (launcher store/settings, fallback
  log, form-size file) minted the app config dir
  0755; they now ensure it owner-only 0700 like the
  engine (symlink targets/unrelated dirs never
  chmod-ed). Residuals: app scheduler store still
  create_dir_all config parent, trial data-local
  dir traversable, culture strip not simulated,
  DOC-20, maintainer decisions, glyph/halftone
  oracle.
- Two more audit slices merged 2026-12-29 (merged head
  61417933, targeted `-j1` flock on merged head: engine
  mcr_roundtrip_losses 14/0, ui keyboard 11/0 Xvfb;
  broader ui dialogs_edit 251 passed / 3 failed, all 3
  the known VM libxkbcommon-x11 load failure; both
  slices fail-first): caption/process/clipboard values
  over 512 chars ending in overlapping separator
  "... : :" corrupted on save because the writer
  encoding search was skipped past 512; long values now
  try literal and right-greedy encodings, each used only
  when parse-back reloads exact. Keyboard edit dialog
  rejected event-name case variants (`keyup`, `KEYDOWN`,
  `systemkeydown`) the engine loads exact; validator now
  matches case-insensitively, unknown names still reject.
  Residuals: bare literal " :: " and long shapes needing
  other encodings keep standard encoding, culture strip
  not simulated, DOC-20, maintainer decisions,
  glyph/halftone oracle.
- Two more audit slices merged 2026-12-29 (merged head
  0011a508, targeted green `-j1` flock on merged head:
  engine mcr_roundtrip_losses 13/0, ui dialogs_edit
  253/0 under Xvfb; both slices fail-first): window/
  process titles ending in overlapping separator
  "a : :" with a non-default tail corrupted on save
  (writer escape merged last colon into flag field, so
  e.g. CLOSE WINDOW reloaded a different title); title
  writer now searches parse-back-verified encodings for
  all 8 caption commands, sacrificial forms only when
  exact (also fixing OPEN FILE/REPEAT/clipboard
  sacrificial hazards). UI dialogs still rejected fresh
  trailing-" :" REPEAT prompts and SET/IF CLIPBOARD
  "a : : b"/"foo :" the engine stores exact; validators
  now round-trip the real command with the stored tail.
  Residuals: titles >512 chars or bare literal " :: "
  keep standard encoding, culture-sensitive trailing
  strip not simulated, DOC-20, maintainer decisions,
  glyph/halftone oracle.
- Two more audit slices merged 2026-12-29 (merged head
  2c1acb58, targeted green `-j1` flock on merged head:
  engine mcr_roundtrip_losses 12/0, ui dialogs_edit
  253/0 under Xvfb; both slices fail-first): UI edit
  dialogs still rejected separator spellings the engine
  reloads exact (" : : " captions, trailing-" :" captions
  at any tail, OPEN FILE arguments containing " : ");
  validators now simulate the writer/loader round-trip
  per command family and accept exactly the engine-exact
  forms (flag-mimics and filename separator still
  refused). REPEAT prompt ending " :" with random tail
  lost its colon and flipped random off on reload (with
  an interior separator it aborted the whole load);
  parser now anchors the random flag. Residuals: UI
  still rejects fresh trailing-" :" REPEAT prompt and
  SET/IF CLIPBOARD "a : : b"/"foo :" spellings the
  engine stores exact, culture-sensitive trailing strip
  not simulated, DOC-20, maintainer decisions,
  glyph/halftone oracle.
- Two more audit slices merged 2026-12-29 (merged head
  4165d5cd, targeted green `-j1` flock on merged head:
  engine mcr_roundtrip_losses 11/0, app compile-bin
  41/0; both slices fail-first): OPEN FILE arguments
  containing " : " truncated on reload and flipped the
  run-as-administrator flag; parser now anchors the flag
  to the last field and re-joins the arguments. Compile
  CLI stray-boolean guard judged the raw token, so a
  quoted space-form value (`--hideplaybox "false"`)
  bypassed it and became the input with the flag set;
  guard now judges the quote-stripped spelling.
  Residuals: UI edit dialogs still reject " : " in OPEN
  FILE filename/arguments and " : : " captions, filename
  separator ambiguity stays positional, GUI positional
  quoted path keeps C# parity, quoted non-path values not
  stripped, DOC-20, maintainer decisions, glyph/halftone
  oracle.
- Two more audit slices merged 2026-12-29 (merged head
  95dc3be7, targeted green `-j1` flock on merged head:
  engine mcr_roundtrip_losses 10/0, app compile-bin
  40/0; both slices fail-first): a window caption/process
  name containing the overlapping separator " : : "
  corrupted on save/reload (caption truncated, regex
  flipped off, WAIT appear flipped to disappear, MOVE
  WINDOW state/rect shifted) across 8 window/process
  commands; parser now anchors the canonical tail and
  re-joins the caption. `openrecorder-compile` took path
  arguments verbatim while `--play`/runner strip one
  surrounding quote pair, so a quoted input failed to
  read and a quoted `-o` silently wrote an exe literally
  named with quotes; compile now strips one pair from
  input/`-o`/`--output`/`--runner` (space and `=` forms).
  Residuals: UI edit dialogs still reject " : : " in
  captions (engine load/save now exact), GUI positional
  quoted path keeps C# parity, quoted non-path values not
  stripped, DOC-20, maintainer decisions, glyph/halftone
  oracle.
- Two more audit slices merged 2026-12-29 (merged head
  163d582b, targeted green `-j1` flock on merged head:
  engine mcr_roundtrip_losses 9/0, app lib runner_prompt
  16/0; both slices fail-first): a window caption/process
  name ending in " :" only survived save/load at the
  default tail; with regex on, a WAIT timeout/mode, or
  MOVE WINDOW state/rect the reload corrupted the command
  (regex flipped off, WAIT appear flipped to disappear);
  parser now anchors the flag/mode field and returns the
  colon to the caption for CLOSE/SWITCH/MOVE WINDOW, IF
  WINDOW EXISTS/IN FOCUS, IF PROCESS EXISTS, WAIT FOR /
  WAIT FOR PROCESS. A compiled-runner prompt dialog that
  failed to create/show delivered the fallback answer
  while playback was live (MESSAGE BOX swallowed, IF
  MESSAGE forced No, REPEAT/SET CLIPBOARD defaulted) even
  with a terminal available; it now drops the reply so
  the worker falls back headless, fallback kept only for
  teardown. Residuals: OPEN FILE/raw-last-field " :"
  format losses (documented, dialogs reject), real
  dialog show-failure DOC-20, maintainer decisions,
  glyph/halftone oracle.
- Two more audit slices merged 2026-12-29 (merged head
  bc2a141f, targeted green `-j1` flock on merged head:
  engine lib config_dir_is_owner_only 1/0, app lib
  sched_probe_rotation 10/0; both slices fail-first):
  the config directory was created traversable (0755)
  while stores/locks inside are owner-only, so another
  local user could enumerate entries and reach wider
  legacy files; app-created config dir is now 0700 and
  an existing app-owned real `OpenMacroRecorder` dir is
  tightened best-effort via fd with identity re-check
  (symlinked config dirs keep target mode). The
  probe-rotation sidecar empty-rotation delete ignored
  a failed corrupt-preserve and removed the only copy;
  it now leaves the sidecar in place and retries on a
  later save, and stat/serialize failures are logged.
  Residuals: UI-only config-dir creation path can still
  mint 0755 until next engine ensure, trial data-local
  dir traversable (timestamps only), POSIX ACL entries
  not stripped by chmod, real Windows/macOS/desktop
  DOC-20; maintainer decisions, glyph/halftone oracle.
- Two more audit slices merged 2026-12-29 (merged head
  1710c35f, targeted green `-j1` flock on merged head:
  engine lib single_instance:: 45/0, app lib file_assoc
  31/0; both slices fail-first): single-instance lock
  file/dir/held marker were created group/other-readable,
  so another local user could flock the read-only fd and
  block every launch as AlreadyRunning; entries are now
  owner-only (0600/0700) with best-effort tightening of
  legacy wide-open entries through the locked fd after
  identity re-check (symlink targets never chmod-ed).
  Linux desktop entry re-registration rewrote
  OpenMacroRecorder.desktop wholesale on every launch,
  wiping menu-editor customisation; it now merges over
  the existing entry (Type/Exec/MimeType heal, user
  keys/groups/comments and extra MIME types preserved,
  Hidden/DBusActivatable/TryExec dropped, idempotent).
  Residuals: config dir still traversable, other-owned
  pre-planted lock entry, unreadable/oversized desktop
  entry falls back to canonical rewrite, concurrent
  menu-editor edit race, real Windows/macOS/desktop
  DOC-20; maintainer decisions, glyph/halftone oracle.
- Two more audit slices merged 2026-12-29 (merged head
  18f10391, targeted green `-j1` flock on merged head:
  app lib compile_ 48/0, engine lib settings_store::
  178/0; both slices fail-first): the JSON store writer
  (settings/recent/license) had the same mid-save
  retarget window as macro save, plus `.bak`-slot
  replacement and a symlinked over-cap store whose
  rename-aside backup was then overwritten through the
  old target; destination, `.bak` slot and preserve
  steps are now identity-pinned and re-verified at every
  commit point, refusing with a save-again error.
  Compile landing fallback: Windows pinned no parent
  identity, spelling tmp cleanup could delete a
  same-named file in a replacement parent directory,
  and a write+execute-only Linux parent dropped to
  spelling behaviour; Windows now reads parent
  (volume, file index) identity, spelling cleanup is
  identity-gated, and Linux falls back to an O_PATH
  parent fd. Residuals: final-instant TOCTOU, same-inode
  content rewrite during preserve, off-unix identity
  limits, spelling-platform final-window swap now errors
  instead of succeeding, macOS write+execute-only parent
  spelling-based, real Windows/macOS/desktop DOC-20;
  maintainer decisions, glyph/halftone oracle.
- Two more audit slices merged 2026-12-29 (merged head
  c93bc319, targeted green `-j1` flock on merged head:
  app lib compile_ 46/0, engine lib settings_store::
  175/0; both slices fail-first): a compile output whose
  parent directory was renamed away and replaced at the
  same spelling silently landed in the replacement (or
  orphaned its tmp); the parent (dev, inode) is now
  pinned at capture and compile start, and on Linux/macOS
  the tmp is created/renamed/removed fd-relative to the
  held parent dir, with identity re-checked before sweep,
  before rename, and after rename (final-window swap
  lands only in the original dir and reports error).
  Macro save resolved a symlinked destination once and
  renamed over it unconditionally, so a mid-save
  retarget/replacement/hard-link-added/parent-link
  retarget clobbered the old target while reporting
  success; the shared atomic writer now pins resolved
  target, landing path and existing-file identity and
  re-verifies before every commit point, refusing with
  a save-again error and no orphan tmp. Residuals:
  unreadable parent / non-Linux-macOS unix / Windows
  compile landing stays spelling-based, JSON store
  writer has the analogous retarget window, off-unix
  macro-save identity is spelling/presence only, real
  Windows/macOS/desktop DOC-20; maintainer decisions,
  glyph/halftone oracle.
- Two more audit slices merged 2026-12-29 (merged head
  9a5ed0ac, targeted green `-j1` flock on merged head:
  app lib compile_ 44/0, engine lib settings_store::
  174/0; both slices fail-first): a compile output whose
  parent-directory link was retargeted after the overwrite
  decision silently landed in the new directory (or
  orphaned its tmp mid-write); the landing path now
  resolves parent links too and every form refuses a
  retarget, `--force` pre-authorization pinned as
  deliberate, previous-output mode/ACL captured after the
  tmp write instead of before it. Store alias slots could
  still destroy live content: an identical `.bak` aliasing
  another file counted as preserved, a `.bak` slot that is
  a sibling store's landing path was overwritten, a store
  symlinked onto its own `.lock` slot was stale-removed,
  the orphan-tmp sweep deleted tmp-shaped symlink targets,
  and the rename-denied fallback rewrote hard-linked
  destinations; all now guarded/skipped/refused.
  Residuals: parent dir renamed/replaced mid-write needs
  fd-relative rename, final-syscall retarget window,
  hard-link checks unix-only, unknown sibling store names,
  real Windows/macOS/desktop DOC-20; maintainer
  decisions, glyph/halftone oracle.
- Two more audit slices merged 2026-12-29 (merged head
  6f04c0fe, targeted green `-j1` flock on merged head:
  app lib compile_ 42/0, engine lib settings_store::
  169/0; both slices fail-first): a compile output link
  retargeted during the tmp write was re-verified clean
  for the unpinned/`Unknown` expectation forms and the
  rename clobbered the old target while success was
  reported for the new one; the pre-rename verified
  target is now compared against the compile-start
  resolved target for every form. A corrupt JSON store
  whose `.bak` slot aliased the store itself (symlink or
  hard link) counted as already preserved, so the first
  save destroyed the only recoverable copy; alias slots
  no longer count and preserve skips the store's own
  landing slot. Residuals: parent-dir symlink retarget
  mid-write can orphan the tmp (target untouched, error
  reported), `--force` mode captured at compile start,
  rename-aside alias check unix-only, real Windows/
  macOS/desktop DOC-20; maintainer decisions,
  glyph/halftone oracle.
- Two more audit slices merged 2026-12-29 (merged head
  222288a7, targeted green `-j1` flock on merged head:
  app lib compile_ 40/0, engine lib settings_store::
  168/0; both slices fail-first): a panic between
  compile tmp creation and rename orphaned the tmp
  (possibly already widened, macro payload inside) and
  a killed long-name compile's short-base orphan was
  never swept by later short-name compiles; an RAII
  guard now removes the tmp on panic/error and the
  short-base sweep runs on every compile in the dir.
  JSON stores (settings/recent/license, owner-only)
  landed 0640 when the previous file carried a POSIX
  ACL grant, because the attribute copy set group bits
  to the ACL mask; intended mode is now re-applied
  after the copy. Macro save over 0666 deliberately
  preserves mode (pinned). Residuals: hard-kill compile
  tmp until sweep terms met, macOS ACL grant not
  revoked by chmod (DOC-20), masked ACL entries revive
  on manual chmod, real Windows/macOS/desktop DOC-20;
  maintainer decisions, glyph/halftone oracle.
- Two more audit slices merged 2026-12-29 (merged head
  124f89d8, targeted green `-j1` flock on merged head:
  app lib compile_output 10/0, engine lib warning
  66/0 +1 ignored; both slices fail-first): the Linux
  pending-warning drain took re-arms and warnings under
  separate locks, so a recovery+recurrence between the
  two takes claimed as Duplicate (dialog lost) and a
  late recovery still dialoged stale; stash+forgets now
  share one lock and drain linearizes warn/forget.
  Recompiling over a world-writable output preserved
  other-write, emitting a 0777 exe anyone could patch;
  compile output now drops other-write (0666->0775),
  other classes preserved. Residuals: panic-orphaned
  compile tmp until next compile sweeps it, Windows
  compile ACL inheritance, group-write preserved by
  design, real Windows/macOS/desktop DOC-20;
  maintainer decisions, glyph/halftone oracle.
- Two more audit slices merged 2026-12-29 (merged head
  cbe1511a, targeted green `-j1` flock on merged head:
  app cron_ 35/0, engine warning 60/0 +1 ignored; both
  slices fail-first): remaining cron-consumed names
  (MAILFROM/CONTENT_TYPE/CONTENT_TRANSFER_ENCODING/
  MLS_LEVEL/XDG_SESSION_CLASS/HOME) before the job line
  inside the managed crontab block read as current and
  survived heals; proven drift now heals, after-job,
  outside-block, commented and genuine-extra spellings
  preserved. The Linux pending-warning stash grew
  unboundedly with distinct subjects when never drained
  (headless/--play); it is now capped per kind and in
  total with message truncation, past-cap warnings stay
  log-only like the warning gate. Residuals:
  systemd-cron-specific names unowned (model is cronie
  + Vixie-derived), stash key length, real Windows/
  macOS/desktop DOC-20; maintainer decisions,
  glyph/halftone oracle.
- Two more audit slices merged 2026-12-29 (merged head
  dd9f208a, targeted green `-j1` flock on merged head:
  app lib cron_ 35/0, engine lib warning_gate 18/0;
  both slices fail-first): cron-consumed directives
  (CRON_TZ/RANDOM_DELAY/SHELL/PATH/MAILTO) planted
  before the job line inside the managed crontab block
  read as current and survived heals, firing in the
  wrong zone/delayed/under the wrong interpreter;
  proven drift now heals, inert spellings, after-job
  lines and all outside-block content preserved.
  WarningGate occurrence counts grew unboundedly across
  re-arms (512 cap never engaged) and could overflow-
  panic in the warning tail; counts are now capped with
  forgotten-identity eviction and saturating increments.
  Residuals: other cron-consumed names (MAILFROM etc.)
  unowned, Linux pending-warning stash uncapped if
  never drained, real Windows/macOS/desktop DOC-20;
  maintainer decisions, glyph/halftone oracle.
- Two more audit slices merged 2026-12-29 (merged head
  16977224, targeted green `-j1` flock on merged head:
  app lib launchd 12/0, engine lib type_text 48/0; both
  slices fail-first): remaining documented launchd keys
  (EnableGlobbing/EnableTransactions/EnablePressuredExit/
  AbandonProcessGroup/SessionCreate/LegacyTimers,
  POSIXSpawnType, BundleProgram, inetdCompatibility,
  ExitTimeOut, MaterializeDatalessFiles, SpawnConstraint)
  read as current and survived heals; proven drift now
  heals, inert spellings preserved. A backend fault
  during TYPE TEXT's clipboard restore write propagated
  as a command error / silently lost the snapshot; it is
  now contained as a failed restore with the existing
  loss warning, original fault preserved. Residuals:
  ServiceIPC + undocumented launchd keys unowned,
  warning-queue tail panic, real Windows/macOS/desktop
  DOC-20; maintainer decisions, glyph/halftone oracle.
- Two more audit slices merged 2026-12-29 (merged head
  91992284, targeted green `-j1` flock on merged head:
  app lib launchd 12/0, engine mcr_parse 54/0; launchd
  slice fail-first): externally added launchd UID/GID,
  InitGroups=false and LowPriorityIO/
  LowPriorityBackgroundIO=true read as current and
  survived heals, changing identity/groups or I/O
  priority; proven drift now heals, inert spellings
  (InitGroups=true, LowPriority*=false) preserved.
  Companion comment/blank-line .mcr round-trip audit
  clean, pinned (payloads verbatim, endings/BOM
  normalize once, documented drops only). Residuals:
  real Windows/macOS/desktop DOC-20; maintainer
  decisions, glyph/halftone oracle.
- Two more audit slices merged 2026-12-29 (merged head
  065f5f2e, targeted green `-j1` flock on merged head:
  app lib launchd 12/0, engine lib goto_ 17/0 +
  label_goto_dialog_fields 1/0; launchd slice
  fail-first): externally added launchd Nice (non-zero),
  StandardIn/Out/ErrorPath, Umask, UserName/GroupName
  and RootDirectory read as current and survived heals,
  changing priority, stdio, permissions, identity or
  root; proven drift now heals, Nice=0 preserved,
  WorkingDirectory/EnvironmentVariables stay user keys.
  GOTO/label audit clean (duplicate/missing/empty/case/
  nesting/round-trip all pinned; 820-spelling probe, no
  dialog-vs-playback mismatch), pin extended for
  interior-NUL/NBSP/tab/escape-literal names. Residuals:
  launchd UID/GID/InitGroups + LowPriorityIO family
  unjudged, real Windows/macOS/desktop DOC-20;
  maintainer decisions, glyph/halftone oracle.

- Audit slice merged 2026-12-29 (merged head 435f8f78,
  targeted green `-j1` flock on merged head: app lib
  launchd 12/0; slice fail-first): externally added
  launchd ThrottleInterval above the 10s default,
  non-Standard ProcessType and soft/hard resource
  limits read as current and survived heals, delaying,
  throttling or killing the scheduled macro; proven
  drift now heals, inert spellings preserved.
  Companion runtime REPEAT-prompt audit clean: the
  `-5` clamp residual was already fixed (31993f79),
  all prompt hosts reject negative/fraction counts.
  Residuals: launchd Nice/stdio/Umask/user keys
  unjudged, real Windows/macOS/desktop DOC-20;
  maintainer decisions, glyph/halftone oracle.

- Audit slice merged 2026-12-29 (merged head e4e5921c,
  targeted green `-j1` flock on merged head: app lib
  launchd 12/0; slice fail-first): externally added
  launchd OnDemand=false (KeepAlive alias),
  WaitForDebugger=true and LaunchOnlyOnce=true read as
  current and survived heals, respawning, suspending
  or single-firing the macro; proven drift now heals,
  inert spellings preserved. Companion clipboard-drain
  audit clean: PlaybackProxy drains stuck chord keys on
  every stop/finish/drop path in-tree. Residuals: other
  unowned launchd keys (ThrottleInterval, ProcessType,
  resource limits, stdio paths), real
  Windows/macOS/desktop DOC-20; maintainer decisions,
  glyph/halftone oracle.

- Two more audit slices merged 2026-12-29 (merged head
  55604c52, targeted green `-j1` flock on merged head:
  app lib launchd 12/0, engine lib clipboard paste/type
  + host 67/0; slice-level fail-first both): externally
  added launchd RunAtLoad/KeepAlive activating spellings
  read as current and survived heals, firing at load or
  respawning the macro; proven drift now heals, sole
  false spellings preserved. Trait-default playback
  hosts with a single held-key registry read stuck
  paste-chord keys as macro-held; chord noting is now
  untracked by default, pairing contract documented.
  Residuals: default hosts cannot drain stuck chord
  keys on stop, real Windows/macOS/desktop DOC-20;
  maintainer decisions, glyph/halftone oracle.

- Two more audit slices merged 2026-12-29 (merged head
  3937d4bf, targeted green `-j1` flock on merged head:
  app lib launchd 12/0, engine lib type_text 33/0;
  slice-level fail-first both): externally added
  launchd Sockets/MachServices demand activation and
  load-restricting LimitLoad* keys read as current and
  survived heals, firing extra or never; proven drift
  now heals, inert spellings (empty sockets, all-false
  MachServices, Aqua-only session) preserved. Faults
  in TYPE TEXT before the paste chord, after the
  clipboard overwrite landed, skipped restoring prior
  contents; a restore guard now covers every fault
  after overwrite. Residuals: launchd LaunchEvents
  still a user extra, pre-existing failing clipboard
  warnings test on base, real Windows/macOS/desktop
  DOC-20; maintainer decisions, glyph/halftone oracle.

- Two more audit slices merged 2026-12-29 (merged head
  955e05dc, targeted green `-j1` flock on merged head:
  app lib launchd drift/preserves 2/0, engine lib
  type_text_/paste_panic 45/0; slice-level fail-first
  both): extra launchd launch triggers (WatchPaths,
  QueueDirectories, StartOnMount) in a LaunchAgent plist
  read as current and survived rewrites, firing the
  macro at unscheduled times; they are now proven drift
  and dropped on heal, genuine user keys still preserved.
  A backend fault inside TYPE TEXT's paste chord left the
  typed text on the clipboard instead of restoring the
  prior contents; the chord tail now restores the
  snapshot (after the post-paste wait) and re-raises.
  Residuals: launchd Sockets/MachServices and load-
  restricting keys still user extras, TYPE dance faults
  before the chord can still skip restore, real
  Windows/macOS/desktop DOC-20; maintainer decisions,
  glyph/halftone oracle.

- Two more audit slices merged 2026-12-29 (merged head
  7132765c, targeted green `-j1` flock Xvfb on merged
  head: engine lib broadcast/stage/scheduler_handoff
  4/0, ui lib settings untouched-OK/round-trip 2/0;
  fail-first on the fix slice): a failed or partial
  Windows broadcast hand-off registry write was swallowed
  and WM_SHOWME posted anyway, so the running instance
  could consume a stale file path and/or stale `/sched`
  flag from an earlier hand-off; staging is now checked
  (invalidate flag, write path, write flag last) and a
  failed stage posts nothing and exits non-zero.
  Settings untouched-OK audit found no defect: unusual
  stored values already round-trip, now pinned by a
  form-level test. Residuals: concurrent-sender slot
  interleaving and consume-clear race inherent to the
  registry slot protocol, real Windows/macOS/desktop
  DOC-20; maintainer decisions, glyph/halftone oracle.

- Two more audit slices merged 2026-12-29 (merged head
  b389abf9, targeted green `-j1` flock on merged head:
  app lib schtasks_xml_ 13/0, engine lib single_instance
  42/0; slice-level fail-first both): a Windows task
  externally edited to carry MaintenanceSettings (Period
  >= 1 day) additionally fired during Automatic
  Maintenance while reading current; proven drift now
  heals at startup, UseUnifiedSchedulingEngine and
  NetworkSettings pinned unjudged (no firing change
  alone). A forwarded `/sched` over the Windows
  registry+broadcast fallback (socket unanswered) was
  still silently dropped after the second instance
  exited 0; the flag now rides a sibling hand-off value,
  written every broadcast and consumed on read.
  Residuals: broadcast registry write failures still
  swallowed (pre-existing, own slice), forwarded
  `/a`/`/c` maintainer decision, real Windows/macOS/
  desktop DOC-20; maintainer decisions, glyph/halftone
  oracle.

- Two more audit slices merged 2026-12-29 (merged head
  e89b43cd, targeted green `-j1` flock Xvfb on merged
  head: ui lib close_paths_are_single_shot 5/0, ui bin
  forwarded/show_me 3/0; slice-level fail-first both):
  a forwarded `/sched` (second instance while recorder
  running) was silently dropped instead of opening the
  scheduler like a first-instance launch; it now
  dispatches the schedule action after the forwarded
  file loads (or on the current document bare), deferring
  behind counted modals, and opens nothing after a
  declined discard/missing/load error. The pre-existing
  failing `batch2_close_paths_are_single_shot` pin was
  stale (split on first `#[cfg(test)]` after a test-helper
  demotion), not a behaviour regression; pin repaired and
  batch4 hardened the same way. Residuals: forwarded
  `/a`/`/c` still silently no-op by documented design
  (maintainer decision to honour or refuse), schtasks
  MaintenanceSettings/UseUnifiedSchedulingEngine
  unjudged, real Windows/macOS/desktop DOC-20;
  maintainer decisions, glyph/halftone oracle.

- Two more audit slices merged 2026-12-29 (merged head
  c0f8312f, targeted green `-j1` flock on merged head:
  app lib schtasks_xml 12/0, ui lib regex_toggle/
  combo_preselect 5/0 Xvfb; slice-level fail-first
  both): the Windows scheduler drift probe never judged
  `AllowHardTerminate`/`AllowStartOnDemand`/`Priority`
  (nor same-shape `Volatile`/
  `DisallowStartOnRemoteAppSession`), so a task edited
  to be unstoppable, un-runnable on demand, reprioritised,
  auto-disabled at startup or suppressed in remote-app
  sessions kept reading current; proven drift now
  re-registers at startup, absence/default/out-of-schema
  still trusts the marker. A window/process dialog loaded
  in regex mode, toggled off, refreshed, then toggled
  back on stored the listed spelling, flipping escape
  case (`\d` to `\D`); refresh now preselects exact-only
  whenever the dialog loaded in regex mode, all 8 family
  dialogs. Residuals: schtasks MaintenanceSettings/
  UseUnifiedSchedulingEngine unjudged, pre-existing
  failing ui test batch2_close_paths_are_single_shot
  (source-split pin, own slice), real Windows/macOS/
  desktop DOC-20; maintainer decisions, glyph/halftone
  oracle.

- Two more audit slices merged 2026-12-29 (merged head
  74109b56, targeted green `-j1` flock Xvfb on merged
  head: ui lib repeat_ 15/0, app lib schtasks_xml
  11/0; slice-level fail-first both): the Windows
  scheduler drift probe never judged `RestartOnFailure`,
  so a task edited to retry a failed start kept reading
  current and could fire long after the picked time;
  a complete in-schema policy now re-registers at
  startup, absence/incomplete still trusts the marker.
  A stored REPEAT count (or random upper limit) of 0
  was rejected on untouched OK although playback
  honours it; the stored zero now survives, newly
  entered zeros still reject. Residuals: schtasks
  AllowHardTerminate/Priority/AllowStartOnDemand
  unjudged, regex off-on toggle cycle spelling
  hypothesis unverified, real Windows/macOS/desktop
  DOC-20; maintainer decisions, glyph/halftone oracle.

- Two more audit slices merged 2026-12-29 (merged head
  0846de68, targeted green `-j1` flock Xvfb on merged
  head: ui lib regex_toggle 2/0, app lib schtasks_xml
  10/0; slice-level fail-first both): toggling regex on
  after a window/process dialog opened stored the
  case-insensitive preselect's listed spelling as the
  pattern, flipping escape-letter case (`\d` to `\D`);
  the stored spelling now wins when the field differs
  only by case. The Windows scheduler drift probe never
  judged `MultipleInstancesPolicy`, so a task edited to
  Parallel/Queue/StopExisting kept reading current and
  never healed; proven drift now re-registers at
  startup, absence/default still trust the marker.
  Residuals: case-only edit in the same session as the
  regex toggle is indistinguishable from preselect sync,
  schtasks duplicate elements / other Settings fields
  unjudged, real Windows/macOS/desktop DOC-20;
  maintainer decisions, glyph/halftone oracle.

- Two more audit slices merged 2026-12-28 (merged head
  9f942650, targeted green `-j1` flock Xvfb on merged
  head: ui lib window_combo 1/0, app lib schtasks_xml
  9/0, engine lib title_matcher_regex 2/0): window
  dialogs preselected the listed title case-insensitively
  even in regex mode, where escape-letter case is syntax
  (`\d` vs `\D`), so untouched OK could rewrite a stored
  pattern into a different matcher; preselect is now
  case-exact in regex mode. The Windows scheduler drift
  probe never judged `RunOnlyIfIdle` /
  `RunOnlyIfNetworkAvailable`, so a task edited to wait
  for idle/network kept reading current and never healed;
  proven condition drift now re-registers at startup,
  absence still trusts the marker. Residuals: regex
  toggled after dialog open, schtasks
  MultipleInstancesPolicy / duplicate elements / other
  Settings fields unjudged, real Windows/macOS/desktop
  DOC-20; maintainer decisions, glyph/halftone oracle.

- Two more audit slices merged 2026-12-28 (merged head
  0376fb80, targeted green `-j1` flock Xvfb on merged
  head: ui lib process_combo 1/0, app lib schtasks
  24/0; slice-level fail-first both): WAIT FOR PROCESS
  and IF PROCESS EXISTS preselected the listed process
  name case-insensitively even in regex mode, where
  playback matching is case-sensitive, so untouched OK
  rewrote a stored spelling and changed the matched
  process set; preselect is now case-exact in regex
  mode (window combos stay case-insensitive, matching
  playback). The Windows scheduler drift probe never
  judged principal `UserId`/`GroupId`, so a task edited
  to another user, a group or a service account kept
  reading current and never healed; proven user drift
  now re-registers at startup, SID/UPN/cloud-account
  spellings and absence still trust the marker.
  Residuals: window regex escape-case rewrite, regex
  toggled after dialog open, schtasks same-name other
  domain / SID principals / RunOnlyIfIdle /
  RunOnlyIfNetworkAvailable / MultipleInstancesPolicy /
  duplicate elements unjudged, real Windows/macOS/
  desktop DOC-20; maintainer decisions, glyph/halftone
  oracle.

- Two more audit slices merged 2026-12-28 (merged head
  f2d03c13, targeted green `-j1` flock Xvfb on merged
  head: ui lib ras_ 17/0, app lib schtasks_xml 7/0;
  slice-level fail-first both): the DIAL-UP/VPN dialog
  preselected the listed connection case-insensitively,
  so a stored name differing only in case was rewritten
  to the listed spelling on untouched OK — inert under
  exact-name Linux/macOS dial lookup, active after;
  preselect is now case-exact. The Windows scheduler
  drift probe ignored `<Principals>`, so a task edited
  to a non-interactive logon type or LeastPrivilege
  kept reading current and never healed; proven
  principal drift now re-registers at startup, absence
  still trusts the marker. Residuals: window/process
  combo spelling-only rewrite, schtasks UserId/other
  Settings fields unjudged, real Windows/macOS/desktop
  DOC-20; maintainer decisions, glyph/halftone oracle.

- Two more audit slices merged 2026-12-28 (merged head
  2ea68467, targeted green `-j1` flock Xvfb on merged
  head: ui lib move_wnd/ignore_coordinates 15/0;
  slice-level fail-first both): the MOVE WINDOW dialog
  mapped a stored state outside 0..=2 to the Normal
  radio, so untouched OK rewrote it to a real Normal
  move; it now shows no selection and survives
  untouched OK verbatim (file-layer parse/serialize
  still normalizes unknown codes to Normal, pinned
  deliberate). A stored Mouse Move with the
  ignore-coordinates flag set is inert, but the Mouse
  dialog cleared the flag on any OK, turning it into
  a real cursor move; the stored flag now survives
  while the box stays checked on an already-Move
  command. Residuals: native picker overwrite prompt
  can still precede Save As rejection (macOS/Linux),
  real Windows/macOS/desktop DOC-20; maintainer
  decisions, glyph/halftone oracle.

- Two more audit slices merged 2026-12-28 (merged head
  d79402d0, targeted green `-j1` flock Xvfb on merged
  head: ui lib save_pick/repeat_ 19/0; slice-level
  fail-first both): Save As was the only save flow with
  no validate step, so picking a read-only file,
  non-regular node or missing-directory target asked
  to confirm the overwrite first, then failed in the
  guarded writer and left the document re-pointed at
  the unwritable file; certain-rejection picks are now
  refused and re-picked before the confirm. A stored
  REPEAT with several mode flags set (hand-edited)
  lost all but the effective mode on untouched OK;
  the stored flag combination now survives verbatim
  while the radio still names the effective mode.
  Residuals: native picker overwrite prompt can still
  precede rejection (macOS/Linux), MOVE WINDOW stored
  state outside 0..=2 still normalizes on OK, DOC-20;
  maintainer decisions, glyph/halftone oracle.

- Two more audit slices merged 2026-12-28 (merged head
  ca56487d, targeted green `-j1` flock Xvfb on merged
  head: ui lib dirty_file_open/dirty_gate/shutdown_
  7/0; slice-level fail-first both, opengate red was
  compile-level): File > Open with unsaved changes
  prompted discard before the picker, so No kept the
  picker closed and Yes+cancel/unloadable pick read as
  a discard that never happened; the picker now shows
  first and discard prompts only for a pick that can
  load (shared probe, Welcome recent pick included).
  The SHUTDOWN dialog clamped a stored out-of-range
  type to Lock, so untouched OK turned an inert line
  into a real lock-workstation command; out-of-range
  now shows no selection and survives untouched OK
  verbatim. Residuals: shell prompt ordering compile-
  verified only, probe/confirm TOCTOU, DOC-20;
  maintainer decisions, glyph/halftone oracle.

- Two more audit slices merged 2026-12-28 (merged head
  a5ace3d0, targeted green `-j1` flock on merged head:
  engine lib paste_ 29/0, app scheduler 217/0;
  slice-level fail-first both): TYPE TEXT/DATE/ENV and
  PASTE re-pressed a macro-held 'V' after the Ctrl+V
  chord, typing a stray `v` (or a second paste under
  held Ctrl); a held 'V' now stays released with a
  warn-once. A commented-out crontab job line beside
  an active one counted as disabled intent and blocked
  every startup heal forever (duplicate blocks never
  deduped, stale spec never installed); disabled now
  requires no active job line left in any complete
  block, awk heal guard mirrored. Residuals: awk
  commented-shape broader than Rust probe, partial
  hourly comment-out healed back, real Windows/macOS/
  desktop DOC-20; maintainer decisions, glyph/halftone
  oracle.

- Two more audit slices merged 2026-12-28 (merged head
  19f69b34, targeted green `-j1` flock on merged head:
  ui lib undo/redo 74/0 Xvfb, engine lib settings_store
  166/0; slice-level fail-first both): a single-row
  dialog edit logged no undo entry, so undoing then
  redoing a bulk paste/delete/bulk-edit/paste-replace
  restored the rows as logged and silently lost the
  later dialog edit; removal-time rows are now captured
  so undo+redo round-trips exactly. Settings load judged
  stored numbers through f64, so overflow spellings
  (`1e999`) resurrected field defaults (a garbage
  RecordKey came back as Ctrl+R) and underflow (`1e-999`)
  coerced to 0 (NumberOfPlaybacks became the infinite
  sentinel); coercion now uses exact decimal value.
  Residuals: real Windows/macOS/desktop DOC-20;
  maintainer decisions, glyph/halftone oracle.

- One more audit slice merged 2026-12-28 (merged head
  b75eaf63, targeted green `-j1` flock on merged head:
  engine lib play_macro 30/0; slice-level fail-first):
  PLAY MACRO relative anchoring accepted any filesystem
  entry beside the parent macro, so a directory,
  dangling symlink, symlink-to-directory or device named
  like the child silently shadowed a real child reachable
  from the CWD, which then never played; anchoring now
  requires a regular file (symlinks followed, so a
  symlink to a real child still anchors). Residuals: a
  corrupt/unreadable regular sibling still anchors with
  no CWD fallback (deliberate), real Windows/macOS
  DOC-20; maintainer decisions, glyph/halftone oracle.

- Two more audit slices merged 2026-12-28 (merged head
  3148e34b, targeted green `-j1` flock on merged head:
  ui lib dialogs_edit1/dialogs_edit3/record_play 188/0
  Xvfb; slice-level fail-first both): the remaining
  zero-is-a-value edit-dialog fields (mouse randomize,
  DELAY components/randomize, FIND/IF IMAGE similarity)
  clamped negative/sub-1 fraction input to the
  deliberate `0` (exact coords, no delay, near-exact
  match), and the delay live resync rewrote the typed
  text to a displayed `0` before OK; they now reject,
  explicit `0` keeping its meaning. Changing
  Record/Abort-record chords mid-recording left the old
  STOP chord OS-registered forever and the new RECORD
  chord never armed, because the finish tail
  unregistered by new settings values; teardown now
  drops the chords actually armed, by action.
  Residuals: runtime REPEAT prompt still clamps `-5`
  to 0 repeats, record pause-toggle trim still keys on
  current settings chord, stopped-strip settings
  reachability unverified, real desktop DOC-20;
  maintainer decisions, glyph/halftone oracle.

- Two more audit slices merged 2026-12-28 (merged head
  63671572, targeted green `-j1` flock on merged head:
  engine lib recording 100/0, recording_flow 16/0,
  ui lib dialog-number filters 6/0 Xvfb; slice-level
  fail-first both): Keyboard KeyCode, scheduler Every
  hours/minutes and bulk-edit delay fields clamped
  negative/sub-1 fraction input to the deliberate `0`
  value (unbound key, silently shortened interval,
  reset-all zeroing every selected delay); they now
  reject like the WAIT timeout, explicit `0` keeping
  its meaning. Recording chose the mouse coordinate
  frame per event, so a drag crossing the foreground
  rect boundary mixed relative press with absolute
  move/release (or the reverse) and the drop landed
  in the wrong frame at playback; the frame is now
  pinned at the first recorded press until the last
  held button releases, relative coords still using
  the per-event foreground origin playback adds back.
  Residuals: other spin fields where `0` is deliberate
  not yet audited, foreground-window identity change
  mid-drag still re-bases relative coords, title-bar
  drags record a steady relative point, real
  desktop DOC-20; maintainer decisions,
  glyph/halftone oracle.

- Two more audit slices merged 2026-12-28 (merged head
  d4330854, targeted green `-j1` flock on merged head:
  ui lib dialogs_edit1 59/0 Xvfb, engine lib macos_pure
  39/0; slice-level fail-first both): the WAIT FOR
  WINDOW/PROCESS/USER timeout clamped `-5`/`0.5` to the
  `0` wait-forever sentinel, silently storing a timeout
  that can hang playback indefinitely; negative and
  fraction-to-zero now reject like the Settings spin,
  explicit `0` still means unbounded. The macOS playback
  click tracker kept a completed double-click's press
  count after release, so a later orphan button-up
  re-stamped count 2/3 instead of 1; the count is now
  stamped only while the press is held and cleared on
  release. Residuals: Keyboard dialog KeyCode and
  scheduler Every negative components still clamp,
  relative-to-foreground-window drag recording needs
  press-anchored coordinates, real macOS/desktop
  DOC-20; maintainer decisions, glyph/halftone oracle.

- Two more audit slices merged 2026-12-28 (merged head
  7734f6e7, targeted green `-j1` flock on merged head:
  engine lib last_cmd_played/collection/breakpoint 55/0,
  ui lib spin_text_invalid 2/0 Xvfb; slice-level
  fail-first both): stopping or hitting BREAKPOINT
  between two PLAY MACROs (or inside the first child)
  mapped the stop position back by subtracting every
  imported row in the document, including children of
  PLAY MACRO rows after the stop, so selection restore
  landed nowhere; only imported rows before the stop
  are subtracted now, and stopping inside a child
  reports the PLAY MACRO row itself. The Play-X-times
  prompt clamped `-5`/`0.5` to the `0` infinite-playback
  sentinel, silently starting infinite playback; it now
  rejects negative/fraction-to-zero like the Settings
  spin, explicit `0` still means infinite. Residuals:
  GUI selection restore and prompt click-through not
  exercised (unit-level only), future collection
  mutation paths must maintain the imported-rows vec,
  real Windows/macOS/desktop DOC-20; maintainer
  decisions, glyph/halftone oracle.

- Two more audit slices merged 2026-12-28 (merged head
  cb12802d, targeted green `-j1` flock on merged head:
  app lib strip_state_ 4/0, ui lib playback_strip 7/0,
  ui bin startup_open + forwarded_open 2/0, Xvfb;
  slice-level fail-first both): the launcher strip and
  the compiled-runner strip still ignored WAIT FOR USER
  under HidePlayWnd/hideplaybox, so the waiting status
  stayed invisible and Stop unreachable in those hosts
  (main strip fixed in the previous batch); both now
  show for the wait and hide again on resume. A
  first-instance CLI open of a missing, directory, or
  unloadable macro was a silent empty GUI (hanging
  scheduled launches) or an unnamed error dialog with
  exit 0; it now names the file on stderr and in the
  dialog and exits as failure, matching forwarded
  open. Residuals: startup dialog still precedes the
  trial gate, one-tick launcher pause-disable race
  (clicks dropped engine-side), real
  Windows/macOS/desktop DOC-20; maintainer decisions,
  glyph/halftone oracle.

- Two more audit slices merged 2026-12-28 (merged head
  8125eb2c, targeted green `-j1` flock on merged head:
  ui lib wait_for_user + tray:: 21/0, launcher bin tray
  5/0, Xvfb): with HidePlayWnd on, the playback strip
  stayed hidden while a macro blocked in WAIT FOR USER,
  so the waiting status was invisible and the enabled
  Stop button unreachable; the strip now shows for the
  wait (the engine's waiting status no longer re-hides
  it) and hides again on resume. On Linux a tray whose
  StatusNotifier service died mid-session stayed in the
  slot forever, so minimise-to-tray silently degraded
  for the session and a tray-hidden window was stranded
  behind a dead icon; the creation retry now also fires
  for a dead service, and a failed recreation restores
  a tray-hidden window instead of stranding it.
  Residuals: launcher strip visibility still ignores
  the wait state under HidePlayWnd, compiled-runner
  strip wait visibility unchecked, Windows/macOS tray
  service-gone stub not compile-verified here, real
  desktop DOC-20; maintainer decisions,
  glyph/halftone oracle.

- Two more audit slices merged 2026-12-28 (merged head
  d2f0270c, targeted green `-j1` flock on merged head:
  ui lib file_drop:: + copy/cut filters 37/0 Xvfb;
  slice-level fail-first both): a readable but unloadable
  dropped `.mcr` (malformed line, past the size cap)
  claimed the single open slot, so dropping
  `[broken.mcr, good.mcr]` ran the dirty-discard prompt,
  failed to load, and turned the good file away; the
  would-be opener is now probed with the loader's own
  bounded read + parse, unloadable files are named with
  their load error, and planning continues (also covers
  Finder open-documents; launcher planning unchanged).
  Copy/cut that failed to land on the clipboard (another
  process holding or overwriting it) was silent, so a
  later paste inserted the previous clipboard contents
  and a failed cut looked dead; both now notify that the
  clipboard could not be updated (no-selection stays a
  silent no-op). Residuals: no real desktop drop gesture
  or contended OS clipboard exercised, probe/loader
  TOCTOU surfaces via the loader error path, unloadable
  drops no longer land in Recent, real
  Windows/macOS/desktop DOC-20; maintainer decisions,
  glyph/halftone oracle.

- Two more audit slices merged 2026-12-28 (merged head
  5bb3fb4d, targeted green `-j1` flock on merged head:
  engine lib wheel 17/0, ui bin forwarded_open 1/0 Xvfb;
  slice-level fail-first both): high-resolution wheel
  steps below one notch (e.g. 60 of 120 units) truncated
  to `Wheel: 0` on every step on the generic/Windows
  recording feed, so playback scrolled nothing; sub-notch
  remainders now accumulate per axis (cleared on
  start/pause/clear), zero-delta timing preserved.
  Forwarded open (second instance / file association) of
  a missing macro or a `*.mcr` directory was a silent
  no-op after a needless dirty-discard prompt; the file
  is now named in an error before the prompt, and the
  delete-between-probe-and-load race surfaces the same
  notice. Residuals: X11 wheel capture is button-per-notch
  (no hi-res valuator path), first-instance CLI open of a
  missing file stays silent, real hi-res
  Windows/desktop DOC-20; maintainer decisions,
  glyph/halftone oracle.

- Two more audit slices merged 2026-12-28 (merged head
  df34d174, targeted green `-j1` flock on merged head:
  ui lib find_ 27/0 Xvfb, engine lib command_parsers::
  18/0, corpus_roundtrip 7/0; slice-level fail-first
  both): Find's display search text joined command name
  and detail columns with a space but kept empty middle
  columns (and leading blanks), so a row shown as
  e.g. `WAIT FOR WINDOW appear` carried two spaces and
  the as-displayed query matched neither display nor
  serialization; blank-edged/empty detail columns are
  now trimmed/skipped, interior blanks preserved. SET
  CLIPBOARD text and IF CLIPBOARD compared text are
  middle fields: raw ` : ` in the text (hand-edited
  macro, or the writer's own output when text ends
  ` :` with a non-default tail) truncated the value at
  the first separator and shifted flag/compare tail
  into the wrong fields, silently; both parsers now
  anchor on the flag/compare tail and re-join the
  text, canonical forms unchanged. Residuals: no
  Replace feature exists (Find only); format ambiguity
  keeps the positional reading when a text segment is
  itself `0`/`1` at the flag position or a non-0/1
  flag spelling now reads as text; real GUI/desktop
  DOC-20; maintainer decisions, glyph/halftone oracle.

- Two more audit slices merged 2026-12-28 (merged head
  12c44f78, targeted green `-j1` flock on merged head:
  engine lib mapper_/capture_pairing/type_text_/fake-portal
  55/0; slice-level fail-first both): Wayland portal
  recording emitted every key/button release
  unconditionally, so a press held before activation,
  pressed while paused, or dropped while the cursor was
  unknown landed in the macro as an orphan up once any
  other press recorded; the portal mapper now owns the
  shared capture pairing plus the accepting gate and
  clears pairing on deactivation. TYPE TEXT via clipboard
  evaluated its text producer after clearing the
  clipboard, so a producer failure (bad TYPE DATE format,
  environment value read as a date format) destroyed the
  user's previous clipboard for a command that typed
  nothing; the snapshot is now restored before the
  original error propagates. Residuals: gate race parity
  with X11 (pause between mapper and handler checks),
  press delivered then deactivation while held leaves a
  dangling down, panic after the clipboard write still
  leaves typed text unrestored, real
  compositor/Windows/macOS/desktop DOC-20; maintainer
  decisions, glyph/halftone oracle.

- Two more audit slices merged 2026-12-28 (merged head
  da622052, targeted green `-j1` flock on merged head:
  engine lib 3/0; slice-level fail-first both):
  "Ignore timeouts entirely" zeroed only the speed
  coefficient, so a DELAY randomize span still waited
  out a random draw up to the full span; the add-on
  now collapses with the timeout (the pinned <30ms
  quirk under ignore-timeouts is unchanged). A
  settings save could spin forever at 100% CPU if a
  non-regular entry (directory/FIFO/symlink) sat at
  the save-lock path past the stale threshold, or a
  stale lock could not be removed; both now degrade
  to the unlocked save, leaving the foreign entry
  untouched (shared by settings/recent/license).
  Residuals: stale-lock break TOCTOU between two
  waiters, fresh crashed-holder lock still delays up
  to the stale threshold by design, real
  Windows/macOS/desktop DOC-20; maintainer decisions,
  glyph/halftone oracle.

- Two more audit slices merged 2026-12-28 (merged head
  2c006a93, targeted green `-j1` flock on merged head:
  engine lib recent 31/0, ui launcher-bin 48/0 Xvfb;
  slice-level fail-first both): "Clear recent items"
  could never remove a foreign entry another writer
  added after session load - the empty merge-save kept
  it by design, it stayed invisible in-session and
  resurrected next launch; explicit Clear now wipes
  the whole list under the store lock and resets the
  merge snapshot, while ordinary record/prune saves
  keep foreign entries. Launcher keyboard selection
  conflated focused row with the Shift-range anchor:
  a second Shift+Down never grew the range past one
  row, Shift+Up ranged above the anchor instead of
  shrinking, plain Down jumped back, and Ctrl+arrow
  dragged the anchor; focus is now tracked apart from
  anchor across click/marquee/delete/sort/type-ahead.
  Residuals: foreign recent entries stay invisible
  until next launch (Clear can now remove them),
  Windows registry-peer emptying code-path only,
  launcher reveal follows focus.or(anchor), real
  Windows/macOS/desktop DOC-20; maintainer decisions,
  glyph/halftone oracle.

- Two more audit slices merged 2026-12-28 (merged head
  4083dbbb, targeted green `-j1` flock on merged head:
  engine lib license:: + capture_pairing +
  linux_button_event_mapping + deliver_captured 40/0;
  slice-level fail-first both, Xvfb orphan-release
  integration pass at slice): X11 recording let a
  key/button release whose press was never delivered
  (pressed before record start, during pause, or on
  another screen) into the macro as an orphan up once
  any other press had been recorded, and side-button
  chords / same-VK keycodes synthesized mid-chord
  releases; capture-thread pairing now drops
  undelivered-press releases and refcounts chords.
  Trial marker birth time trusted verbatim: a zero
  birth-time sentinel (statx btime 0, zero FILETIME on
  a redirected profile) read as 1970/1601 and expired
  a fresh trial on day one, and out-of-range
  filesystem timestamps panicked at startup; zero/
  out-of-range birth times now fall back to the
  write-once marker's mtime via checked conversion.
  Residuals: Wayland portal recording has no pairing
  yet, zero-btime mount behaviour unit-verified only,
  real desktop/Windows/macOS DOC-20; maintainer
  decisions, glyph/halftone oracle.

- Two more audit slices merged 2026-12-28 (merged head
  b7ac3c76, targeted green `-j1` flock on merged head:
  app lib runner_settings_compiled 1/0, engine
  aarch64-apple-darwin check --tests exit 0; slice-level
  fail-first for runopts, macOS tests compile-verified
  only): recording started while a macOS modifier was
  already held (e.g. the start hotkey) inverted its
  release into a recorded KeyDown, leaving the modifier
  stuck for every later command and inverting the next
  genuine pair; a flagsChanged with the side flag clear
  is now never a press. A compiled exe/.mcrpack runner
  built isolated settings that reset the local UI scale
  to 100, so its strip/prompts ignored the user's
  accessibility scaling while a plain .mcr honoured it;
  the local scale now carries into the isolated set,
  trailer options still win. Residuals: both same-side
  modifier variants held at record start still
  mis-infer one release (bounded by flag-clear purge),
  orphan modifier KeyUp recorded, real Mac/desktop
  DOC-20; maintainer decisions, glyph/halftone oracle.

- Two more audit slices merged 2026-12-28 (merged head
  796cc057, targeted green `-j1` flock on merged head:
  engine lib faulted-first-start 1/0, ui lib
  insert_cancel_after_save 1/0 under Xvfb; slice-level
  fail-first both, playback::tests 96/0 and dirty set
  14/0 at slice): a first playback start that faulted
  before the worker spawned could retain a failed
  held-modifier/block release that Drop and the
  signal/quit interrupt cleanup both refused to retry
  because the engine had never started, leaving input
  stuck; both now retry retained state while an idle
  engine still injects nothing. Cancelling an insert
  dialog after a save landed under it restored the
  pre-insert clean flag verbatim even though Cancel
  removed a row the file now contains (or the Save-As
  had failed and invalidated the snapshot), so closing
  discarded the difference with no prompt; the restored
  flag is now a floor against the saved snapshot.
  Residuals: duplicate KeyUp for a macro-held fixed
  modifier in cleanup (no-op), timer/keep-awake state
  on a pre-finish start fault, serialization-based
  dirty misses dormant-field-only changes a save would
  not persist either; maintainer decisions,
  glyph/halftone oracle.

- Two more audit slices merged 2026-12-28 (merged head
  96c5f058, targeted green `-j1` flock on merged head:
  engine lib abs_coord 2/0, app lib write_launchd 5/0;
  slice-level fail-first both): Windows absolute mouse
  positioning normalized as `rel * 65535 / (extent - 1)`
  while Windows maps back as `extent * abs / 65536`, so
  many recorded positions replayed one pixel left/up
  (e.g. x=1 on a 1920-wide screen landed on x=0); it now
  emits the smallest normalized value landing on exactly
  the requested pixel, clamped at the edges. A macOS
  schedule disabled via `launchctl disable` kept its
  override in launchd's database, so an explicit
  re-schedule reported Applied and recorded the dedup
  marker while never firing; explicit re-schedule now
  probes `print-disabled` and clears a proven override
  (enable, then load) before applying, while startup
  heal still respects it as user intent. Residuals:
  real Windows multi-monitor and real launchd behaviour
  DOC-20, unprobeable `print-disabled` leaves a possible
  override uncleared (deliberate); maintainer decisions,
  glyph/halftone oracle.

- Two more audit slices merged 2026-12-28 (merged head
  1b92027e, targeted green `-j1` flock on merged head:
  app compile bin 38/0, engine lib mapper_ 11/0;
  slice-level fail-first both): `openrecorder-compile
  -o=out.exe` reported an unknown option and suggested
  the very `-o` flag just typed, without saying the
  `=value` spelling was the problem; it now names the
  accepted `-o <path>` / `--output=<path>` spellings,
  and the usage line lists `--output`. Wayland
  input-capture scroll banked during one capture
  activation (whole notches awaiting a cursor seed,
  plus sub-notch remainders) survived deactivation
  and was recorded at the next activation's position;
  deactivation now drops the accumulators. Residuals:
  portal scroll remainder across recording pause,
  EIS events queued before deactivation mapped after
  it, real Wayland desktop DOC-20; maintainer
  decisions, glyph/halftone oracle.

- Two more audit slices merged 2026-12-28 (merged head
  c66e51e8, targeted green `-j1` flock on merged head:
  engine lib repeat_ 40/0, app lib
  schtasks_xml_mismatch 2/0; slice-level fail-first
  both): a stop landing while the REPEAT
  prompt-for-count dialog was open still resolved the
  answer afterwards, rewriting the displayed/saved
  repeat_count for an already-aborted run; the prompt
  arm now re-checks stop like the clipboard arm and
  keeps the previous count. The Windows scheduler
  dedup gate short-circuited on a stale applied-spec
  marker without probing the installed task, so a
  task the user disabled in Task Scheduler was
  silently re-enabled by the startup heal after an
  exe move or entry edit; disabled now wins over a
  stale marker, matching Linux/macOS. Residuals:
  real-Windows disabled-task gate verification
  (DOC-20), disabled stale entries probed once per
  startup, real desktop DOC-20; maintainer
  decisions, glyph/halftone oracle.

- Two more audit slices merged 2026-12-28 (merged head
  de462252, targeted green `-j1` flock on merged head:
  engine lib wait_/clipboard 222/0, 9 ignored;
  slice-level fail-first both): a pause landing during
  a slow WAIT FOR WINDOW/PROCESS poll (or WAIT FOR
  CURSOR query) was only noticed after the poll
  answered, so the wait could expire or complete
  behind the Paused status instead of freezing; it
  now re-enters the freeze and re-polls on resume,
  stop still wins. INCREMENT CLIPBOARD and REPEAT
  count-from-clipboard reported an unreadable
  clipboard (locked, no backend, undecodable) as
  "does not contain an integer"; a failed read now
  warns as a read failure under its own keys,
  re-armed by the next landed read. Residuals:
  sub-millisecond pause window before WAIT FOR
  WINDOW's blank-caption/regex side effects, X11
  invalid-UTF8 aborting format fallback, Linux/macOS
  text-only clipboard snapshot, real desktop DOC-20;
  maintainer decisions, glyph/halftone oracle.

- Two more audit slices merged 2026-12-27 (merged head
  48fd8819, targeted green `-j1` flock on merged head:
  engine lib play_macro 28/0, ui bin openrecorder +
  openrecorder-launcher forward_failure 1/0 each;
  slice-level fail-first both): the PLAY MACRO cycle
  guard never seeded the top-level macro file, so a
  macro playing itself (or A<->B from the top) ran the
  top body twice before truncation; the anchor file now
  seeds each top-level row's import stack. A second
  instance whose forward to the running instance failed
  (server bind lost, port squatted, oversized request)
  exited 0, so double-clicking a macro file opened
  nothing yet reported success; both binaries now exit
  failure on an undelivered forward. Residuals:
  unnamed/payload top macro still inlines once via a
  child, GUI double-click forward failure shows no
  dialog (stderr + exit code only), no server rebind
  self-heal, real desktop/macOS DOC-20; maintainer
  decisions, glyph/halftone oracle.

- Two more audit slices merged 2026-12-27 (merged head
  ef52edf8, targeted green `-j1` flock on merged head:
  engine lib linux_desktop 6/0, ui lib
  unknown_launcher_args 1/0; slice-level launcher:: 32/0):
  OPEN FILE macro arguments were appended after the
  document in a Linux desktop entry's argv, so entries
  guarding the operand with `--` (e.g. `Exec=player
  --mode=gui -- %U`) received options like
  `--fullscreen` as further file operands; extra
  arguments now insert before the program's standalone
  `--` (env-owned and shell `-c` separators excluded).
  The launcher CLI skipped any number of leading `--` /
  `-psn_...` prefixes, so repeated prefixes silently
  started instead of usage error; each is now skipped at
  most once, mirroring the main binary. Residuals:
  `--` as an option value in an entry, `env sh -c`
  wrapper, `--help` after `-psn_` still errors, real
  desktop/macOS DOC-20; maintainer decisions,
  glyph/halftone oracle.

- One more audit slice merged 2026-12-27 (merged head
  c2fd8993, targeted green `-j1` flock Xvfb on merged
  head: ui launcher type_ahead/space/sorted_row_order
  13/0; slice-level fail-first, full launcher-bin
  46/0): Space pressed within 1s after a launcher
  type-ahead jump extended the search buffer instead
  of toggling the landed row's checkbox — a rule
  copied from the command list, but launcher hotkey
  column text (`Ctrl+F9`, `F10`) never contains a
  space, so the needle could never match and repeat
  Space stayed dead until the buffer timed out.
  Space is now always the checkbox toggle in the
  launcher and resets the buffer. A parallel
  playback-timing audit (DELAY fixed/random, speed
  scaling, pause-freeze, stop latency, recorded-delay
  accounting, WAIT timeouts) found everything pinned
  (51 targeted tests green) and landed no commit.
  Residuals: real-desktop keyboard interplay DOC-20;
  maintainer decisions, glyph/halftone oracle.

- Two more audit slices merged 2026-12-27 (merged head
  2ea60ace, targeted green `-j1` flock on merged head:
  engine lib pause_held 3/0, app compile bin
  dangling_output_link 1/0, app lib compile_output 8/0;
  slice-level fail-first both, engine recording:: 94/0
  and compile bin 38/0 at slice level): recording stop
  paired pause-held holders keys-first then buttons, so
  a modifier-drag released during pause played back
  releasing the modifier before the button and the drop
  lost its modifier; synthesized releases now emit in
  reverse press order. Compile output guard stat'ed only
  the typed `-o` parent, so a dangling output symlink
  into a nonexistent directory prompted "create it?" and
  failed only after confirmation (a symlink loop failed
  after the template read with no prompt); the guard now
  resolves the link target and checks its parent first,
  covering CLI, UI picker and compile re-check.
  Residuals: dangling-link target name Windows-mangling
  (ADS/reserved/trailing dot) checked only on the typed
  path, real Windows/macOS symlink behaviour DOC-20;
  maintainer decisions, glyph/halftone oracle.

- Two more audit slices merged 2026-12-27 (merged head
  2d79ac85, targeted green `-j1` flock on merged head:
  engine lib peer_/license/recent 73/0, engine
  settings_edges 9/0; slice-level fail-first, Windows
  engine cross-check pass): license and recent-files
  registry peer exports swallowed every write/delete
  error — recent deleted slots first so a failed delete
  on shrink/clear left a tail import resurrected, and an
  interrupted export left a silently-accepted prefix;
  license wrote Email then Code unchecked, so one failed
  write left a mismatched pair, and import accepted a
  lone half and persisted it, shadowing a complete pair.
  Exports now write current values first with checked,
  retried writes, tombstone+delete stale slots, roll a
  failed license overwrite back to the previous complete
  pair (or neutralise both), and license import requires
  a complete pair. Also the long-failing settings_edges
  wrong-field-types test was stale after the deliberate
  unambiguous-spelling load (string "true"/"100" coerce);
  the test now pins coercion plus ambiguous-spelling
  per-field fallback — no production change there.
  Residuals: peer exports still not crash-transactional
  if both tombstone and delete persistently fail, real
  Windows registry DOC-20; maintainer decisions,
  glyph/halftone oracle.

- Two more audit slices merged 2026-12-27 (merged head
  17957278, targeted green `-j1` flock on merged head:
  engine lib hotkey_export_plan 2/0, app lib
  describe+file_assoc 31/0; slice-level fail-first both,
  Windows engine+app cross-check pass, app lib 393/0):
  the launcher-hotkey registry peer export deleted only
  rows 1..255 before writing while the store cap is
  4096, so shrinking past 255 left a stale tail that a
  later regrowth made contiguous and import resurrected
  deleted hotkeys, and a failed export destroyed the
  peer into a silently-accepted prefix; export now
  writes current rows first (each row's key value last,
  the import commit marker), then deletes every present
  stale Hotkey row beyond the count. File association
  now writes the prog-id icon/open command before
  pointing `.mcr` at it. Scheduler calendar edges
  (monthly 29-31, Feb 29, hourly non-divisors, past
  OneTime, 24:00, DST) were verified already pinned/
  honestly refused on all backends; the one defect was
  `describe()` quoting the raw store time/interval
  ("Daily at 25:99", "Every 0h 90m") instead of the
  effective clamped/normalised values it fires with.
  Residuals: registry exports still best-effort and not
  crash-transactional (license/recent swallowed-error
  resurrection windows), real Windows registry /
  launchd / schtasks calendar semantics DOC-20;
  maintainer decisions, glyph/halftone oracle.

- Two more audit slices merged 2026-12-27 (merged head
  e911307e, targeted green `-j1` flock on merged head:
  engine lib trial+license+macos_open+pin+spawn+launcher
  46/0; slice-level fail-first both, Windows/macOS engine
  cross-checks pass): the trial marker was created with a
  plain truncating write — no file/dir fsync, racing first
  launches could rewrite each other, loose umask could leave
  it group/world-writable — so a power loss could roll the
  trial back to a fresh term; creation is now exclusive,
  synced (file + dir chain), mode-capped, existing markers
  never rewritten but synced best-effort. macOS OPEN FILE
  sent every target through LaunchServices, whose cwd is
  `/`, so relative arguments and the opened program's own
  relative reads missed the macro folder (Windows/Linux
  already pinned); plain executables now spawn directly
  with the recorder cwd and relative argument paths naming
  existing entries are absolutised for document/app arms.
  Residuals: Windows dir-sync no-op (FlushFileBuffers +
  NTFS journal), document/app's own relative opens still
  resolve against LaunchServices cwd (no cwd option in
  `open`), real macOS/Windows DOC-20; maintainer
  decisions, glyph/halftone oracle.

- Two more audit slices merged 2026-12-27 (merged head
  1c8c52c5, targeted green `-j1` flock on merged head:
  engine lib csharp_runner+recent_ 91/0; slice-level
  fail-first both): RUN CSHARP scripts ran with the
  throwaway temp project as working directory, so a
  script's relative reads missed the launch folder and
  relative writes landed in a temp folder deleted on
  completion, silently; the run phase now inherits the
  process working directory like every other command
  (build stays hermetic in the temp project). The
  recent-files store was atomic but a blind whole-list
  replace with no merge or cross-process lock, unlike
  every sibling store, so an entry added by another
  writer since load was silently dropped by the next
  record/prune/clear save; it now replays only this
  session's delta onto the on-disk list under the
  store lock (foreign additions survive, removals stay
  removed). Residuals: script AppContext.BaseDirectory
  still the temp folder, macOS OPEN FILE child cwd not
  pinned, trial-marker creation not fsynced, Windows
  registry peer exports not transactional, real
  dotnet/desktop DOC-20; maintainer decisions,
  glyph/halftone oracle. Note: engine
  settings_edges wrong_field_types_fall_back_per_field
  fails on base too (pre-existing, unrelated).

- Two more audit slices merged 2026-12-27 (merged head
  717b04ee, targeted green `-j1` flock on merged head:
  engine lib macos_admin 2/0, app non_utf8 13/0;
  slice-level: app scheduler:: 213/0, ui schedule
  17/17 incl. Xvfb): the scheduler now records
  non-UTF-8 macro paths verbatim (platform-tagged unit
  array like Recent, foreign/padded tags lossy so the
  save .bak-preserves), Linux cron fires the exact
  bytes via a printf-octal word, and launchd/schtasks
  — which cannot represent such paths — report
  UnrepresentablePath, save the entry, and remove any
  same-slot old registration instead of registering a
  U+FFFD namesake; task names hex-encode non-UTF-8
  basenames so slots stay distinct. This closes the
  "scheduler still visibly refuses non-UTF-8" residual
  below. Also, OPEN FILE with admin rights on macOS
  backgrounded the elevated program with output
  discarded and reported success even when exec or the
  working-directory cd failed; the shell now waits a
  short grace period and surfaces exec-failure
  statuses (126/127) like the Linux pkexec reaper,
  while a running or self-exited program still counts
  as launched. Residuals: Windows schtasks / macOS
  launchd unrepresentable paths, Windows wide-unit
  store round-trip, macOS elevated exec, and
  real-desktop cron firing are code-reviewed/unit
  only (DOC-20); maintainer decisions,
  glyph/halftone oracle.

- Two more audit slices merged 2026-12-27 (merged head
  97775484, targeted green `-j1` flock on merged head:
  engine lib recent+lossy 37/0, ui lib non_utf8 13/0
  Xvfb; slice-level fail-first both): Recent entries
  were String end-to-end and record_recent silently
  skipped non-UTF-8 macro paths, so a just-opened macro
  never appeared in Recent/Welcome; entries are now
  PathBuf throughout, UTF-8 paths keep the plain-string
  JSON form, non-UTF-8 use the platform-tagged unit
  array (foreign tag undecodable + lossy, so the save
  .bak-preserves instead of destroying), Windows
  registry export/import carries raw wide units, and
  menu/Welcome emit row indices resolved against the
  verbatim list. The launcher, launcher-settings and
  scheduler lossy predicates coerced numeric fields
  through f64, so precision-distinct spellings that
  only round onto an integer were judged
  value-preserving and destroyed by the healing save
  with no backup; they now judge exact decimal value
  like the settings store (respelled-equal stays
  preserving, precision-distinct counts lossy and
  earns the .bak). Residuals: Windows registry/tagged
  paths code-reviewed only, not run on Windows;
  scheduler still visibly refuses non-UTF-8 paths
  rather than recording verbatim; real-desktop
  DOC-20; maintainer decisions, glyph/halftone
  oracle.

- Two more audit slices merged 2026-12-27 (merged head
  153df435, targeted green `-j1` flock on merged head:
  engine lib settings_store 152/0, ui lib
  elevated_relaunch 2/0; slice-level fail-first both,
  Windows + macOS ui cross-checks pass): restart-as-
  administrator still interpolated the application path
  itself lossily into the PowerShell/AppleScript string
  command, so a non-UTF-8 (or CR/LF) install path named
  a mangled namesake and only failed via the generic
  handoff verdict after the auth prompt; it now refuses
  visibly and stays open before prompting, macro paths
  with CR/LF likewise, and a current_exe() failure shows
  the stay-open dialog instead of only logging (Linux
  pkexec argv relay unchanged). Settings number
  judgements are now by exact decimal value, not
  spelling: known keys stored as 7.00/1e2/-0 no longer
  churn to canonical integers on a no-change save, a
  respelled-but-equal value no longer blocks the heal
  or counts as lost, and a precision-distinct known
  number (7.000000000000000001) is backed up before
  its heal instead of being judged value-preserving
  via f64 and destroyed silently. Residuals: real
  Windows/macOS GUI/auth behaviour DOC-20; other
  control characters in macOS paths pass through to
  the handoff verdict; 1e2 respells once to 1e+2 then
  is stable; launcher/scheduler lossy predicates still
  judge via f64; maintainer decisions, glyph/halftone
  oracle.

- Two more audit slices merged 2026-12-27 (merged head
  46251ce7, targeted green `-j1` flock on merged head:
  engine lib settings_store 149/0, ui lib
  elevated_relaunch 1/0; slice-level fail-first both,
  Windows ui cross-check pass): restart-as-administrator
  interpolated the open macro path lossily into the
  PowerShell/AppleScript string command, so a non-UTF-8
  macro name reached the elevated instance mangled
  (wrong/no file) while the original exited as if the
  hand-off succeeded; it now refuses visibly and stays
  open on string-command platforms (Linux pkexec argv
  relay unchanged; scheduler/recent/launcher/last-open
  stores were already exact or guarded). Foreign/future
  settings keys holding numbers beyond f64 precision
  were silently rounded on any unrelated save with no
  backup; serde_json arbitrary_precision now preserves
  them digit-for-digit in every round-tripped store
  (settings/license/launcher/scheduler), no format
  break. Residuals: exe path in the elevated relays is
  still lossy-rendered (failure surfaces via the
  handoff verdict); number equality is now
  spelling-sensitive (7.00 != 7.0, heal may rewrite
  spellings, no spurious backup); real Windows/macOS
  GUI behaviour DOC-20; maintainer decisions,
  glyph/halftone oracle.

- Two more audit slices merged 2026-12-27 (merged head
  f7dca945, targeted green `-j1` flock on merged head:
  app lib file_assoc+non_utf8 34/0; slice-level
  fail-first both): the Linux .desktop entry builders
  rendered a non-UTF-8 exe path lossily into `Exec=`
  (registration itself already rejected it, but the
  public builders bypassed that guard), and a
  non-UTF-8 XDG data home silently dropped `Icon=`
  even though the embedded icon was installed under
  it; builders now refuse non-UTF-8 exe paths instead
  of mangling them, and registration falls back to
  the themed icon name that resolves to the installed
  file. The CLI's non-UTF-8 `.mcr` suffix fallback was
  a raw byte test, so a non-UTF-8 macro name with a
  collation-ignorable in/after the suffix was rejected
  as unknown (or swallowed as a `-psn_` argument)
  while its UTF-8 twin opened; classification now
  applies the same culture suffix rules, path bytes
  still carried exact. Residuals: themed-icon
  resolution under a non-UTF-8 data home and Windows
  WTF-8 behaviour are DOC-20; non-UTF-8 macro paths
  into String-typed stores (scheduler/recent) can
  still mangle; maintainer decisions, glyph/halftone
  oracle.

- Two more audit slices merged 2026-12-27 (merged head
  197c1948, targeted green `-j1` flock on merged head:
  app lib launchd 10/0, ui lib schedule_register_notice
  1/0; slice-level fail-first both, macOS app cross-check
  pass): the scheduler dialog never read
  RegisterOutcome::marker_error, so an applied task whose
  applied-spec record failed to write closed exactly like
  clean success; the dialog now shows a warning naming
  the record failure and the next-startup re-register,
  and marker detail is appended on every other outcome
  instead of dropped. launchd load/unload passed the
  plist's own path through to_string_lossy, so a non-UTF-8
  home directory wrote the plist exactly but handed
  launchctl a U+FFFD-mangled path (silent unload/load
  failure, or a different directory) while apply reported
  Applied with the dedup marker recorded; write now fails
  loudly before installing anything, remove deletes the
  exact plist without ever unloading a mangled path.
  Residuals: dialog rendering on a real desktop and real
  launchd behaviour are DOC-20; a non-UTF-8 home cannot
  schedule via launchd at all (loud failure by design,
  exact bytes would need an OsString argv runner);
  maintainer decisions, glyph/halftone oracle.

- Two more audit slices merged 2026-12-27 (merged head
  91aea37e, targeted green `-j1` flock on merged head:
  app lib file_assoc+marker 48/0; slice-level fail-first
  both, scheduler module 211/0, file_assoc 28/0,
  windows/macos cross-checks pass): applied-marker
  sidecar write failures were swallowed, so a failed
  marker write after apply resurrected user-deleted
  tasks at next startup, and after remove left a plain
  marker that made a re-added identical entry look
  applied and never register; apply/remove/superseded/
  expired-OneTime heal now surface the failure and keep
  the entry for retry instead of reporting clean
  success. Windows file association baked the exe path
  into the registry lossily (unpaired surrogates became
  U+FFFD, dead DefaultIcon/open command reported as
  success); registry values now carry the exact path
  as UTF-16 OsString, verbatim-prefix stripping at
  native-unit level. Residuals: UI dialog does not yet
  display RegisterOutcome::marker_error (outcome +
  stderr only); real Windows registry/Explorer check
  from a surrogate-named install folder is DOC-20;
  launchd plist-path quoting still lossy; maintainer
  decisions, glyph/halftone oracle.

- Two more audit slices merged 2026-12-27 (merged head
  097c2fe5, targeted green `-j1` flock on merged head:
  engine lib pointer_position 1/0, app lib scheduler
  unrepresentable-exe/heal-retry 3/0; slice-level
  fail-first both, incl. Xvfb two-screen): Linux
  recording/cursor query ignored query_pointer
  same_screen, so a pointer on another X screen
  recorded that screen's coords as bogus local ones;
  other-screen move/button/scroll events now skip with
  a warn-once that re-arms on return, and cursor query
  withholds (None) instead. Scheduler baked the exe
  path into OS registrations lossily, so a non-UTF-8
  install dir installed a mangled dead path yet
  reported Applied with a dedup marker; unrepresentable
  exe now fails apply installing nothing, and heal
  sweeps skip instead of judging a mangled spec.
  Residuals: real multi-screen desktop unverified
  (Xvfb only, DOC-20); launchd plist-path quoting and
  Windows file-association exe path still lossy
  (untestable here); applied-marker sidecar write
  failures swallowed (mostly self-healing); maintainer
  decisions, glyph/halftone oracle.

- Two more audit slices merged 2026-12-27 (merged head
  1d781005, targeted green `-j1` flock Xvfb on merged head:
  engine lib resolved_landing/translated_origin 1/0+1/0,
  app compile confirm_overwrite 4/0, ui lib
  overwrite_confirm 1/0, Xvfb two-screen other-screen
  geometry 1/1): compile CLI `-o` on a dangling symlink
  created its differently-named target unprompted (read
  as missing); it now confirms naming the target to be
  created, decline/EOF abort, `--force` still skips.
  Prompts that already run (CLI overwrite, UI save
  confirm) now also name the resolved landing path when
  a symlinked parent or `..` hides the real file
  (shared `resolved_landing_path`); no new prompt for
  fresh output under a symlinked parent. Linux window
  geometry ignored translate_coordinates same_screen:
  a window on another X screen (reachable via input
  focus there) silently reported a rect anchored at the
  root top-left; it now surfaces as a warn-once
  could-not-read failure (window alive, not dead) on
  foreground-rect and MOVE-probe surfaces. Residuals:
  `--force` names no symlink target (by design);
  fresh output under symlinked parent unprompted
  (routine symlinked dirs); UI existing pick under
  symlinked parent outside Windows relies on native
  dialog confirm; recording pointer query_pointer
  same_screen unchecked (other-screen pointer may
  record bogus coords — follow-up); Windows verbatim-
  prefix strip unverified on real Windows; real
  multi-screen/desktop/native-picker runtime
  unverified (DOC-20); maintainer decisions,
  glyph/halftone oracle.

- Two more audit slices merged 2026-12-27 (merged head
  9d377989, targeted green `-j1` flock Xvfb on merged head:
  ui lib overwrite_confirm/save_pick 5/0, engine lib
  linux_window_dead_error_codes 1/0 + Xvfb geometry
  dead/malformed-extents 1/1): a dangling-symlink save
  pick (macro Save As, compile-to-EXE, COPY FILE browse,
  incl. appended-default-extension) created its
  differently-named target with no prompt; it now
  confirms naming the target to be created on every
  platform, plain paths and existing-target symlinks
  unchanged. Linux dead-window geometry: GetGeometry on
  a window that died after matching fails BadDrawable,
  not BadWindow, so MOVE-probe disappeared and
  foreground-rect clean-withhold legs were unreachable
  and reported could-not-read instead; both codes now
  count as dead. Present-but-malformed
  _NET_FRAME_EXTENTS (short list / wrong format)
  silently collapsed to the client rect; it now travels
  as a warn-once failure on foreground + probe surfaces
  (other CARD32 property reads likewise surface
  malformed format), absent extents stay clean.
  Residuals: symlinked parent directory not named
  (CLI parity, prompting would hit routine symlinked
  dirs); compile CLI `-o` dangling symlink creates its
  target unprompted (explicitly typed path);
  translate_coordinates same_screen=false unguarded/
  untested (unreachable via per-root paths as audited);
  probe-disappeared race not deterministically
  interleaved (legs live-proven individually); real
  Windows/macOS/Linux desktop and native-picker runtime
  unverified (DOC-20); full ui lib suite not run
  (targeted only); maintainer decisions, glyph/halftone
  oracle.

- Two more audit slices merged 2026-12-27 (merged head
  911d4d8e, targeted green `-j1` flock on merged head:
  engine lib linux re-arm family 4/0, app lib
  compiled_exe_reader_cap/capped 3/0, ui lib
  overwrite_confirm/save_pick_confirms 7/0): Linux
  picker/playback enumeration warnings re-armed only
  their own key (picker clean scan left a latched
  playback warning silent and vice versa, window and
  process families, GUI and headless); clean
  enumerations now re-arm the whole family, refusal
  and foreground-determination keys excluded, mirroring
  Windows/macOS. Compile-to-EXE: an exe compiled
  exactly at the size cap then signed (overlay appended
  after payload) exceeded the reader cap and was
  refused on launch despite compile success; the
  reader now grants executable-magic files a 16 MiB
  overlay allowance while compile still refuses to emit
  past the un-extended cap. UI save overwrite confirm
  named only a picked symlink, not the differently-
  named target it replaces (macOS/Linux native confirm
  included); the app-level confirm now runs for
  symlink-to-existing-target picks on every platform
  and names the target, plain paths keep native-only
  confirm. Residuals: overlay over 16 MiB still refused
  by design; dangling-symlink save pick creates its
  target with no prompt naming it; symlinked parent
  directory not named (CLI parity); Linux picker-clean
  direction covered via shared helper, not a live X11
  picker scan; real Windows/macOS/Linux desktop and
  native-picker runtime unverified (DOC-20); full ui
  lib suite not run (targeted only); maintainer
  decisions, glyph/halftone oracle.

- Two more audit slices merged 2026-12-27 (merged head
  d07585d5, targeted green `-j1` flock on merged head:
  engine lib linux_window/macos_pure/windows_pure/
  partial_enumeration 100/0 +2 ignored; slices also ran
  Xvfb routing/probe/foreground failure tests 1/1 each
  and aarch64-apple-darwin + windows-gnu checks): Linux
  has_wm swallowed _NET_SUPPORTING_WM_CHECK read failures
  so CLOSE/SWITCH/MOVE fell back to direct-X11 silently,
  MOVE-probe state/rect post-match failures defaulted
  Normal/EMPTY silently, and foreground-rect consumers
  ignored the failure signal (strict even reported clean
  no-foreground, turning relative moves absolute); all
  now warn-once naming the caption with re-arm after a
  clean read, fallback still runs degraded, undeterminable
  strict rect withholds the move. Picker and playback
  enumeration warnings (Windows/macOS) re-armed only
  their own key, so a clean picker scan left a latched
  playback warning silent on the next failure (and vice
  versa); clean enumerations now re-arm the whole
  window/process family, refusal keys excluded. macOS
  MOVE probed attribute presence only, so present-but-
  read-only AXSize/Position/Minimized/FullScreen warned
  like a refusal; it now probes settability and skips
  read-only writes silently. Residuals: Linux picker/
  playback cross re-arm not yet family-treated; geometry/
  translate and probe-disappeared paths not live-corrupted
  under Xvfb; real Windows/macOS/Linux desktop runtime
  unverified (DOC-20); full ui lib suite not run
  (targeted only); maintainer decisions, glyph/halftone
  oracle.

- Two more audit slices merged 2026-12-27 (merged head
  7773df29, targeted green `-j1` flock on merged head:
  engine lib linux_window_/macos_pure/partial_enumeration
  41/0 +1 ignored; slices also ran Xvfb enumeration-failure
  and window round-trip tests and aarch64-apple-darwin
  check): Linux X11 window enumeration swallowed every
  failure (client-list, query_tree, per-window attrs/type/
  title/state), so IF/WAIT/FOCUS/CLOSE/SWITCH/MOVE/picker/
  MOVE-probe matched from incomplete lists silently; it
  now carries a failure signal (dead-window/absent stays
  clean), pre-failure matches count with warn-once naming
  the caption and re-arm after a clean scan, no-match plus
  failure is could-not-determine, not not-found. macOS
  MOVE rect set position+size in one unprobed script (an
  unsupported half warned like a refusal and blocked the
  other half) and the MOVE state probe collapsed every
  AXMinimized/AXFullScreen failure to Normal; both now
  probe per attribute, unsupported stays silent, refusals
  warn naming the caption, landed halves count. Residuals:
  Linux has_wm routing fallback and MOVE-probe state/rect
  post-match read failures still silent, foreground-rect
  consumers ignore the signal, picker clean scans re-arm
  only their own key; read-only-but-present macOS
  attributes still warn once, rect halves no longer
  atomic; real Linux/macOS desktop runtime unverified
  (DOC-20); full ui lib suite not run (targeted only);
  maintainer decisions, glyph/halftone oracle.

- Two more audit slices merged 2026-12-27 (merged head
  773ecb84, targeted green `-j1` flock on merged head:
  engine lib linux_partial/macos_pure/partial_enumeration
  37/0; slices also ran process 36/0 and aarch64-apple-darwin
  check): a Linux process match collected before a partway
  /proc scan failure was acted on silently on IF/WAIT/Test
  legs (GUI and headless); it now counts with a warn-once
  naming the searched process, re-armed after a clean scan
  on both surfaces. macOS discarded sysctl ENOMEM-copied
  process records, throwing a proven match into the
  enumeration panic and emptying the picker; copied records
  now count with the same warn-once/re-arm semantics, and
  the MOVE dialog position probe no longer collapses
  enumeration failure or withheld window names into silent
  not-found. Residuals: Linux window enumeration still has
  no failure signal (per-window X11 property errors and
  query_tree/client-list failures fall back silently, so
  match/no-match can come from an incomplete list);
  picker clean scans re-arm only their own key; real
  macOS/Linux desktop runtime unverified (DOC-20); full
  ui lib suite not run (targeted only); maintainer
  decisions, glyph/halftone oracle.

- Two more audit slices merged 2026-12-27 (merged head
  b4078b02, targeted green `-j1` on merged head: engine
  lib partial_enumeration 2/0, app lib compile_ 36/0,
  ui lib compile_ 5/0; slice also ran windows-gnu
  check): compile-to-EXE `--force` did not pin the
  resolved symlink target, so a link retargeted during
  the write reported success while the exe landed on
  the old target; force now pins and refuses a
  retarget, the CLI overwrite prompt names the symlink
  target it will replace, and the UI validate step
  mirrors the CLI pre-prompt output guards (runner/
  app identity, mangled name, non-regular/hard-linked,
  missing directory) instead of confirming then
  failing. Windows IF/WAIT partial-enumeration warnings
  never re-armed: after the first partway failure every
  later one stayed silent for host/process lifetime
  even after clean enumerations; a clean enumeration
  now forgets the warning on both GUI-dialog and
  headless-stderr surfaces, repeats without recovery
  still warn once. Residuals: real Windows/GUI-picker
  runtime unverified (DOC-20); native picker confirm
  still names only the link, not its target; Linux
  process partial-match still silent; full ui lib
  suite not run (targeted only); maintainer decisions,
  glyph/halftone oracle.

- Two more audit slices merged 2026-12-27 (merged head
  d357c7d0, targeted green `-j1` on merged head: engine
  lib partial_/enumeration 13/0, ui lib compile_ 5/0;
  slices also ran windows-gnu check + tests): UI
  compile-to-EXE asked for a save destination (and
  overwrite confirm) before the reader-cap size check,
  so an oversize compile prompted misleadingly then
  failed; it now preflights runner/template/exact
  trial-truncated size before the picker and compiles
  from the validated template bytes. Windows matches
  collected before a partway enumeration failure were
  acted on silently (or discarded, for process names);
  window/process matches now count with a warn-once
  naming the target, pickers keep partial lists, and
  not-found / failure / invalid-pattern stay distinct.
  Residuals: real Windows/GUI-picker runtime unverified
  (DOC-20); output-path-dependent compile guards still
  resolve after the pick; IF/WAIT partial-match warnings
  do not re-arm after a later clean enumeration; full
  ui lib suite not run (targeted only); maintainer
  decisions, glyph/halftone oracle.

- Two more audit slices merged 2026-12-27 (merged head
  41fb407d, targeted green `-j1` on merged head: engine
  lib enumeration_failure+proc 40/0; slices also ran
  windows-gnu check, fail-first seam test): headless
  Windows process enumeration failure (Toolhelp32) fell
  through trait defaults and collapsed to the
  invalid-regex result in IF PROCESS EXISTS playback;
  it now panics naming the searched process, distinct
  from not-found and from an invalid pattern, with the
  Test-button variant reporting could-not-determine.
  Linux /proc scan failure (unreadable/missing root,
  unreadable comm, hidepid restriction) read as plain
  not-found / silently empty picker; it is now distinct
  from not-found and invalid pattern on playback, WAIT,
  Test-button and picker (warn-once) legs, GUI and
  headless, while a match found before a partway
  failure still counts and vanished-mid-scan pids still
  skip silently. Residuals: real Windows/hidepid
  desktop runtime unverified (DOC-20); hidepid
  detection needs a readable mounts file; full ui lib
  suite not run (targeted only); DOC-20; maintainer
  decisions, glyph/halftone oracle.

- Two more audit slices merged 2026-12-27 (merged head
  10729fec, targeted green `-j1` on merged head: engine
  lib macos_pure 29/0, ui lib nul 16/0; slices also ran
  aarch64-apple-darwin check, ui trailing-NUL 4/0):
  macOS process enumeration failure (sysctl) was caught
  and collapsed to the invalid-regex result, so
  IF PROCESS EXISTS blamed the pattern; enumeration
  failure is now distinct from not-found and from an
  invalid pattern, naming the searched process, the
  picker list degrades with a warn-once instead of
  panicking, and headless macOS gets its own checked
  playback leg. UI dialogs still refused trailing NUL
  on the stale premise it is unrepresentable; fields
  whose writer shields it (TYPE TEXT, MESSAGE BOX,
  IF MESSAGE, SET CLIPBOARD prompt, TYPE DATE,
  RUN CSHARP) now accept it, LABEL/GOTO keep an
  accurate refusal (unshielded prefix / never matches),
  and RASCONNECT now refuses an interior NUL at edit
  time instead of erroring at playback. Residuals:
  real macOS runtime unverified (DOC-20); headless
  Windows has the same invalid-regex collapse shape
  (next candidate); Linux /proc scan failure still
  reads as not-found; full ui lib suite not run
  (targeted only); DOC-20; maintainer decisions,
  glyph/halftone oracle.

- Two more audit slices merged 2026-12-27 (merged head
  3224a75f, targeted green `-j1` on merged head: engine
  lib enumeration_failure 3/0, app compile-bin
  oversize_compile 1/0; slices also ran windows_pure
  54/0 + x86_64-pc-windows-gnu check, compile targeted
  4/0): Windows window/process enumeration failures
  (EnumDesktopWindows/Toolhelp32) were silent no-ops,
  empty picker lists, or bare panics naming no caption/
  process, and IF PROCESS EXISTS could blame the regex;
  enumeration failure is now distinct from not-found,
  warn-once/stop-gated naming the target, picker lists
  degrade with a warning, snapshot handle closed on
  error paths. Oversize compile prompted overwrite
  before the reader-cap size check (no clobber: inner
  guard already preceded writes); CLI now size-checks
  the exact trial-truncated payload before the prompt.
  Residuals: real Windows runtime unverified (DOC-20);
  match collected before partway enumeration failure
  acted on silently; macOS process_exists_checked_warned
  has the same invalid-regex misattribution shape; UI
  compile path still prompts first (save picker before
  sizing inputs resolve; helper available); signed
  at-cap exe overlay still exceeds reader cap; DOC-20;
  maintainer decisions, glyph/halftone oracle.

- Two more audit slices merged 2026-12-27 (merged head
  de27b401, targeted green `-j1` on merged head: engine
  lib ras_/macos_pure 31/0; slices also ran ras_ 3/0 +
  x86_64-pc-windows-gnu check, macos_pure 28/0 +
  aarch64-apple-darwin check): Windows DIAL-UP/VPN
  pre-dial failures (rasdlg.dll load, RasDialDlgW export
  lookup) surfaced bare loader errors naming no entry;
  they now name the connection like the dial-result and
  Linux/macOS paths. macOS window-operation legs
  (deminiaturize, AXRaise, MOVE WINDOW state writes) were
  bare AppleScript `try` blocks, so a refused operation
  exited 0 exactly like an unsupported attribute and
  SWITCH/MOVE could silently no-op; scripts now probe
  attribute/action support and report an outcome marker,
  refusals warn once naming the caption (unsupported stays
  silent), and Screen-Recording-denied withheld window
  names are detected (denied preflight + other-owned
  windows present but none named) and warn once with the
  remedy instead of reading as not-found forever.
  Residuals: real Windows/macOS runtime unverified
  (probe scripting, marker printing, SR-denied behaviour
  are DOC-20 class); read-only-but-present attributes now
  warn once; Windows EnumDesktopWindows/Toolhelp32
  enumeration panics still bare (shared enumeration, no
  single target at that layer); DOC-20; maintainer
  decisions, glyph/halftone oracle.

- Two more audit slices merged 2026-12-27 (merged head
  58855d79, targeted green `-j1` on merged head: engine
  lib macos_pure/vpn/nmcli 29/0; slices also ran
  macos_pure 25/0, aarch64-apple-darwin check exit 0,
  vpn/nmcli/shutdown 5/0): macOS window lookup collapsed
  a failed window enumeration to an empty list, so
  IF WINDOW EXISTS/IN FOCUS reported false forever and
  CLOSE/SWITCH/MOVE silently no-opped; enumeration
  failure is now distinct from not-found and warns once
  per surface (stop-gated, re-armed after success),
  osascript window-op failures name the caption, and a
  matched window with no owner name warns instead of
  returning silently. Linux DIAL-UP/VPN activation
  failures panicked with the bare nmcli helper error
  naming no connection; the error now names it.
  OPEN FILE/WEBSITE and SHUTDOWN/LOCK error paths
  audited clean. Residuals: macOS try-guarded legs
  (AXRaise, deminiaturize, MOVE state writes) still
  swallow refusals indistinguishably from unsupported
  attributes; Screen-Recording-denied blank window
  names not detected as unavailable; Windows VPN
  DLL-load failures still don't name the entry; real
  Windows/macOS/desktop runtime unverified; DOC-20;
  maintainer decisions, glyph/halftone oracle.

- Two more audit slices merged 2026-12-27 (merged head
  70fd93e2, targeted green `-j1` on merged head: engine
  lib open_url/window_op_refusal 11/0; slices also ran
  open_url 10/0 and Xvfb window-op tests 2/0): OPEN URL
  playback launch failures surfaced the bare backend
  error with no address, so a macro with several OPEN
  URL commands gave no way to tell which one failed;
  the error now names the address, stop-gate silence
  unchanged. Linux window operations (CLOSE/SWITCH/MOVE
  WINDOW, IF WINDOW EXISTS/IN FOCUS) discarded every
  X11 request result, so a refused operation or missing
  atoms silently looked like "window not found"; requests
  are now checked, refusals warn once naming the caption,
  unavailable is distinct from not-found, and MOVE WINDOW
  reports a window that disappears mid-operation.
  Residuals: EWMH requests have no WM acknowledgement to
  surface; macOS window-op warnings name the operation
  but not the caption; real WM/desktop, Windows/macOS
  runtime unverified; DOC-20; maintainer decisions,
  glyph/halftone oracle.

- Two more audit slices merged 2026-12-27 (merged head
  d754369e, targeted green `-j1` on merged head: engine
  lib delete_file/file_exists 19/0; slices also ran
  delete_file 5/0, file_exists 14/0): DELETE FILE's two
  error sites (unstatable path, removal failure) and
  IF FILE EXISTS evaluation errors surfaced as bare OS
  errors with no path, so a macro with several such
  commands gave no way to tell which one failed; errors
  now name the path/pattern/entry, bare wildcard says
  the pattern has no directory part, and stop-gate
  silence is unchanged. OPEN FILE audited clean.
  Residuals: OPEN URL still has the same bare-error
  shape (next slice candidate); Windows/macOS runtime
  unverified; DOC-20; maintainer decisions,
  glyph/halftone oracle.

- Two more audit slices merged 2026-12-27 (merged head
  ba2b1280, targeted green `-j1` on merged head: engine
  lib copy_file_/date_format 24/0, type_date_env 7/0;
  slices also ran copy_file_ 11/0, date_format 13/0):
  COPY FILE writer/source-stat failures surfaced as bare
  OS errors with no path, so a macro with several copies
  gave no way to tell which copy or side failed; errors
  now name source (and destination), stop-gate silence
  unchanged, and empty/directory-source, empty-dest,
  shrink-overwrite and dangling-dest-symlink edges are
  pinned. TYPE DATE audited clean (dialog validator and
  playback formatter agree on invalid shapes); adjacent
  tokens, quoted specifiers and empty-format typing are
  now pinned. Residuals: DELETE FILE still surfaces bare
  OS errors at its two panic sites (same shape, separate
  slice); real Windows/macOS/desktop behaviour remains
  DOC-20; maintainer decisions, glyph/halftone oracle.

- Two more audit slices merged 2026-12-27 (merged head
  8a4d5c1d, targeted green `-j1` on merged head: engine
  lib mouse/macro_path/open-launch 83/0 +1 ignored,
  mcr_parse 52/0 after refreshing two stale fixture lines
  the WAIT i64 slice left behind; slices also ran mouse_
  40/0, corpus/fidelity 21/0, launch neighbours 44/0,
  macOS/Windows engine cross-checks): a dormant wheel
  delta the mouse dialog preserves across an event-type
  switch was dropped by the parser on save/reload, so
  switching back to Wheel lost the user's delta; and an
  empty/whitespace/expands-to-empty OPEN FILE or OPEN
  WEBSITE target planned a launch of "" (elevated Linux
  even reported checked success via pkexec) instead of
  refusing up front with a clear error on all platforms.
  Residuals: macOS/Windows launch arms compile-checked
  only; missing non-empty elevated program still reports
  checked success by pkexec design; real desktop
  behaviour remains DOC-20; maintainer decisions,
  glyph/halftone oracle.

- Two more audit slices merged 2026-12-27 (merged head
  bc6d3e78, targeted green `-j1` on merged head: engine
  type_text_trailing_nul + mapper_extreme_motion 2/0;
  slices also ran engine type_text 38/0, input 70/0,
  mapper_ 10/0): a TYPE TEXT value ending in NUL (and
  every other raw last field sharing the writer) was
  written raw at end-of-line, where the loader's
  line-boundary NUL strip silently ate it on save/reload
  (`":\0"` lost the whole command); the writer now
  appends the existing sacrificial `" :"` shield. And
  Wayland recording's synthetic-cursor zone clamp compared
  f32 dist², so infinite/huge motion overflowed every
  zone to `inf` and the first-listed zone always won —
  a drag flung right on the second monitor recorded its
  release on the first; reports are now clamped to the
  i32 range and compared in f64. Residuals: UI dialogs
  still refuse trailing NUL on the now-stale premise it
  is unrepresentable (safe, overly strict; UI follow-up);
  both-axes-extreme Wayland nearest-zone order is
  approximate after i32 clamping; real Wayland desktop
  unverified (DOC-20); maintainer decisions,
  glyph/halftone oracle.

- Two more audit slices merged 2026-12-27 (merged head
  5623e1d1, targeted green `-j1` on merged head: engine
  macro_path expand 17/0, app schtasks_xml/calendar edges
  8/0; slices also ran engine increment_clipboard 7/0 +
  type_environment 5/0): dollar case variants `$home`/
  `$tmpdir`/`$Home` now expand as ordinary case-sensitive
  variables in OPEN FILE/OPEN WEBSITE paths and arguments
  instead of staying literal when empty/relative (only
  exact `$HOME`/`$TMPDIR` are base directories; `%home%`
  stays case-insensitive); and OneTime schtasks drift is
  judged against the recorded boundary, not stored Time,
  so a rolled/DST-shifted/fallback boundary no longer
  reads as drift and gets pushed forward on every launch
  instead of firing. Residuals: `%%HOME%%` rescan pairing
  unpinned (no Windows oracle here); real schtasks XML
  shape unverified (DOC-20); maintainer decisions,
  glyph/halftone oracle.

- Two more audit slices merged 2026-12-27 (merged head
  fe5fe545, targeted green `-j1` on merged head: engine
  punctuation_glyph 2/0, app compiled_exe_reader_cap 1/0;
  slices also ran engine keyboard/vk 16/0, app compile
  targeted 5/0): punctuation glyph key names (`;`, `=`,
  `,`, `-`, `.`, `/`, backtick, `[`, `\`, `]`, `'`) now
  resolve to their OEM VKs in the shared key-name lookup
  instead of degrading to key 0 / `none` on load, dialog
  entry and `--abortkey`, with canonical `KeyCode<n>`
  saving unchanged and shifted glyphs still unknown; and
  the compiled-exe reader cap now includes the 57-byte
  payload framing, with a compile-time guard refusing to
  emit an exe larger than the runner will read back
  (previously the largest template plus largest payload
  compiled "successfully" into an unlaunchable exe).
  Residuals: oversize compile still prompts overwrite
  before the size check; a signed exe exactly at cap can
  exceed it via overlay; DOC-20, maintainer decisions,
  glyph/halftone oracle.

- Two more audit slices merged 2026-12-27 (merged head
  5aaf3643, targeted green `-j1` on merged head: engine
  wait_timeout_past_i32 1/0, app cron_indented 1/0;
  slices also ran engine wait/delay 112/0, app cron
  33/0): a crontab managed block the user indented in
  `crontab -e` still fires (crontab ignores leading
  blanks) but no marker matcher recognised it, so upsert
  duplicated the job, remove left it firing, the drift
  probe read it absent and OneTime never self-deleted;
  all three matchers now strip leading blanks. WAIT
  timeouts past i32::MAX (stored i64, dialog-preserved)
  flipped WAIT FOR WINDOW/PROCESS to timeout 0 = wait
  forever and aborted WAIT FOR USER loads; all three now
  parse saturating i64, finite and round-tripping.
  Residuals: non-UTF8 exe path lossy upstream (all
  backends); marker respellings beyond indentation
  unrecognised by design; DOC-20, maintainer decisions,
  glyph/halftone oracle.

- Two more audit slices merged 2026-12-27 (merged head
  070c729b, targeted green `-j1` on merged head: engine
  repeat precedence/dialog/structure-index 4/0, app
  launchd 9/0; slices also ran engine repeat/structure
  40/0 + flow/repeat edges 67/0, app plist_ 12/0): a
  macro basename past 241 bytes made the derived launchd
  plist filename exceed the 255-byte filename limit, so
  the macOS schedule could never register and failed
  identically on every retry; over-long names now shorten
  to a char-safe prefix plus a digest of the lowercased
  full task name (case variants keep one slot, fitting
  names byte-identical, Label/ProgramArguments keep the
  full name). REPEAT/IF ITERATION/EXIT LOOP audit found
  no bug; pinning tests added for count-source
  precedence (prompt/clipboard win over an invalid random
  upper limit), REPEAT dialog-field round-trip/mode
  ordering, and structure-index vs general-scan
  equivalence over 40k random small programs. Residuals:
  real launchctl on a Mac unverified; a crafted macro
  named like a shortened slot shares it (accepted
  last-wins class); DOC-20, maintainer decisions,
  glyph/halftone oracle.

- Two more audit slices merged 2026-12-26 (merged head
  e7f78e37, targeted green `-j1` on merged head: engine
  clipboard_matches_decided 1/0, ui open_documents::
  19/0 under Xvfb; slices also ran engine clipboard
  146/0): IF CLIPBOARD EQUALS against an empty compared
  text is constant-false for every clipboard, so it now
  returns without reading the clipboard (no blocking
  portal read, no spurious read-failed warning),
  mirroring the GreaterThan/Contains decided-by-text
  shortcut; and a file URL spelling a macro with a
  trailing separator (`file:///tmp/a.mcr/`, `a.mcr//`,
  `a.mcr/.`, encoded/localhost forms) now heals to the
  file it names in open-document conversion instead of
  being turned away as not found, while root and folder
  spellings keep prior behaviour. Residuals: interior
  `./`/`..`, symlink and case spellings stay verbatim by
  design; INCREMENT/REPEAT oversize-or-failed clipboard
  reads keep the pinned not-an-integer warning; real
  Finder delivery on a real Mac unverified; DOC-20,
  maintainer decisions, glyph/halftone oracle.

- Two more audit slices merged 2026-12-26 (merged head
  da0c9f3d, targeted green `-j1` on merged head: engine
  collection:: 51/0, app schtasks_recurring 2/0; slices
  also ran playback_semantics play_macro 13/0): PLAY
  MACRO inlined label suffixes are now collision-proof
  (`#ext<N>#<expansion>` plus a trailing NUL no authored
  label can carry), so a parent/sibling GOTO or LABEL
  spelled like the old `#ext<N>` suffix no longer jumps
  into or shadows the child, and nested expansions no
  longer share a suffix; and a recurring schtasks entry
  with no picked FirstRun registered in the last five
  minutes of the day now keeps `/sd` on today instead
  of tomorrow, so tonight's weekly/monthly slot is not
  skipped a week/month (cron/launchd already fired it).
  Residuals: split LABEL/GOTO across a nested PLAY
  MACRO keeps its pinned broken jump; hourly intervals
  not dividing the day keep backend-specific phases;
  Windows/macOS runtime unverified; DOC-20, maintainer
  decisions, glyph/halftone oracle.

- Two more audit slices merged 2026-12-26 (merged head
  7a764f34, targeted green `-j1` on merged head: ui
  replay_heals_trailing_separator + replay_path 2/0
  under Xvfb, engine playback_semantics play_macro_
  13/0; slices also ran ui launcher 171+1/0): a stored
  launcher entry spelled with trailing separators
  (`a.mcr/`, `a.mcr//`, `a.mcr/.`) now replays the file
  it names on every route (Play, hotkey, live/ghost/
  queued) via a read-side heal shared with Edit Hotkey,
  instead of staying unreplayable until edited and OK'd
  once; directory/missing/root/literal-backslash
  spellings keep exact prior behaviour and the stored
  spelling/enabled state/unknown keys are never
  rewritten. PLAY MACRO flow-control boundary audited:
  no bug - the child is inlined flat (only LABEL/GOTO
  names are suffixed), so EXIT LOOP in a child with no
  child loop exits the parent loop, a stray child
  ENDREPEAT becomes the parent loop's match, IF
  ITERATION reads the parent iteration, and GOTO/LABEL
  stay scoped per macro; 8 pinning tests added.
  Residuals: sealing the child flow-control boundary
  would be a maintainer design decision, not a fix;
  parent GOTO spelled with the suffixed child label
  name resolves into the child (unpinned); Windows/
  macOS runtime unverified; DOC-20, maintainer
  decisions, glyph/halftone oracle.

- Two more audit slices merged 2026-12-26 (merged head
  17f636ee, targeted green `-j1` on merged head: engine
  label_goto_dialog_fields 1/0 + flow_edges
  exit_loop_after_goto 1/0, ui
  commit_accepts_trailing_separator 1/0 under Xvfb;
  slices also ran ui launcher_dialogs filters 10/0):
  launcher Edit Hotkey now accepts trailing-separator
  macro path spellings (`a.mcr/`, `a.mcr//`, `a.mcr/.`)
  and stores the healed file spelling, instead of
  rejecting with "Please enter a valid path." and
  leaving a stored entry spelled that way unable to
  replay or be OK'd untouched; directory/missing names
  keep their exact spelling and invalid verdict, and
  enabled state/unknown keys are preserved. GOTO/LABEL/
  EXIT LOOP/BREAKPOINT audit found no bug (duplicate
  first-wins, missing-label no-op, exact name matching,
  GOTO in/out of REPEAT/IF all already pinned); two
  pinning tests added for LABEL/GOTO dialog-field
  save/reload round-trip and EXIT LOOP after GOTO into
  a loop body. Residuals: a stored trailing-separator
  launcher entry still will not replay until edited
  and OK'd once (no heal-on-load yet); Windows
  backslash-separator healing compile-reasoned only;
  EXIT LOOP in a PLAY MACRO child exiting the parent
  loop unpinned; DOC-20, maintainer decisions,
  glyph/halftone oracle.

- Two more audit slices merged 2026-12-26 (merged head
  f136882b, targeted green `-j1` on merged head: ui
  wait_resume_chord + claimant_mutations 3/0 under
  Xvfb, app compile_rejects_abort_pause_same_chord +
  win_key_vks_rejected 2/0; slices also ran ui
  launcher_runtime 59/0, engine modal/wait 32/0):
  launcher live-entry and ghost claims sharing the
  WAIT FOR USER resume chord now park while the wait
  owns the chord and restore exactly once at the wait
  tail, playback finish, or dialog resume when the
  wait ends under a dialog, instead of failing
  duplicate registration and staying dead until (or
  past) the next register_all; an already-armed ghost
  likewise yields before a fresh wait claims the
  chord, and disable/edit/delete while parked
  revalidate without unregistering the wait. Compile
  hotkey distinctness now uses the engine collision
  rule, so Win-key codes 91/92 (which trailer/runtime
  heal to unbound) are no longer falsely rejected as
  duplicate abort/pause chords through the public
  compile API; explicit CLI Win keys still reject.
  Residuals: panic inside the wait resume callback
  restores parked claimants only at playback
  finish/re-arm; a claimant failing against a foreign
  chord retries at wait tail and finish; queued
  any-input callback across suspend is
  indistinguishable from fresh input; real-desktop /
  real-Windows runner behaviour unverified; DOC-20,
  maintainer decisions, glyph/halftone oracle.

- Two more audit slices merged 2026-12-26 (merged head
  978b0d41, targeted green `-j1` on merged head: engine
  modal_suspend/wait_user_chords_park 4/0, ui launcher
  edit_toggle/sorted_row_order 5/0 under Xvfb; slices
  also ran engine wait/modal 76/0, ui modal/dialog
  suspend 9/0, app wait_for_user 2/0, launcher bin
  45/0): WAIT FOR USER resume/abort chords and the
  any-input watch now park/drop under modal suspend
  and re-arm on last resume while the wait is live
  (generation-gated, so dialog capture input can no
  longer end/abort the wait and a main-window modal
  no longer strands an unbounded wait or arms the
  playback pair over it); and the launcher re-sort pin
  now asserts the production invariant (one definition
  + one call inside the sort handler) instead of a
  whole-file count that sort unit tests kept breaking
  - the 2 extra sites were legitimate tests, no
  view-position bug. Residuals: launcher entry/ghost
  sharing the wait resume chord can stay unregistered
  after dialog resume until next register_all;
  queued any-input callback across suspend is
  indistinguishable from fresh input; DOC-20,
  maintainer decisions, glyph/halftone oracle.

- Two more audit slices merged 2026-12-26 (merged head
  533557cc, targeted green `-j1` on merged head: engine
  play_macro 27/0, ui dialog_suspend/playback_finish/
  ghost_mutations 4/0 under Xvfb; slices also ran engine
  play_macro+trailing_separator 28/0, ui launcher_runtime
  56/0 and launcher_dialogs+launcher 103/0): PLAY MACRO
  anchored child spellings now heal trailing separators
  (`child.mcr/`, `child.mcr/.`, quoted/padded/backslash
  forms) beside the parent macro, mirroring
  resolve_existing order and literal-backslash precedence,
  while directories, dir-symlinks, roots and missing
  paths still inline nothing; and launcher EditHotkey/
  Settings dialogs now depth-suspend live entry, ghost
  and playback abort/pause chords while capturing, with
  mid-dialog finish/edit/enable/promotion re-arms deferred
  until the last resume re-arms exactly once. Residuals:
  WAIT FOR USER raw wait chords are not dropped by the
  modal suspend; pre-existing ui bin test
  edit_toggle_drop_mutators_keep_view_position failure at
  base (expects 10 sorted_row_order sites, base has 12);
  Windows/macOS runtime unverified; DOC-20, maintainer
  decisions, glyph/halftone oracle.

- Two more audit slices merged 2026-12-26 (merged head
  5b270c3a, targeted green `-j1` on merged head: engine
  trailing_separator 6/0 + wait_for_window 5/0; slices
  also ran engine macro_path 23/0, file_exists 13/0,
  copy_file 9/0, delete_file 4/0, wait_ 67/0 +1 ignored,
  ui wait_ 25/0, and the Windows-gnu engine cross-check):
  the trailing-separator heal is now shared in
  macro_path::resolve_existing (read-side only), so
  IF FILE EXISTS (`file.txt/`, `file.txt/.`,
  `sub\file.txt\`) and COPY FILE source no longer fold
  ENOTDIR into missing/false/no-op, while directory and
  dir-symlink spellings, roots, missing paths, literal
  backslash names, wildcard spellings and COPY
  destinations keep prior behaviour (OPEN FILE / PLAY
  MACRO CWD / OPEN WEBSITE local paths heal likewise);
  and WAIT FOR WINDOW/PROCESS captions ending in " :"
  now load, round-trip and survive an untouched dialog
  OK at the default tail (appear, timeout 0, regex off)
  instead of failing the whole macro parse or silently
  flipping appear to disappear on reload. Residuals:
  PLAY MACRO anchored child spelled `child.mcr/` beside
  the parent still misses; trailing-" :" caption with a
  non-default tail remains unrepresentable (regex
  spelling is the workaround); Windows/macOS runtime
  heal unverified; DOC-20, maintainer decisions,
  glyph/halftone oracle.

- Two more audit slices merged 2026-12-26 (merged head
  e30aeb73, targeted green `-j1`: engine delete_file 4/0 +
  macos_process_state 1/0; slices also ran engine wait_ 68/0
  +1 ignored and the aarch64-apple-darwin engine cross-check):
  DELETE FILE now heals trailing-separator spellings
  (`file.txt/`, `file.txt/.`, Windows `sub\file.txt\`)
  lexically before judging the entry, instead of folding
  ENOTDIR into missing and silently keeping the file (a
  dir-symlink spelling likewise removes the link, not
  no-ops on its target; roots, literal backslash names,
  real directories and missing paths keep prior behaviour);
  and macOS process enumeration skips zombie (SZOMB)
  records, so WAIT FOR PROCESS disappear no longer hangs
  forever on an unreaped child and IF PROCESS EXISTS /
  the dialog combo no longer list the dead process,
  matching the Linux /proc scan. Residuals: the same
  trailing-separator class remains in IF FILE EXISTS
  (`file.txt/` false) and COPY FILE source (silent
  no-op) - a shared heal in macro_path::resolve_existing
  is the wider fix; macOS zombie exclusion verified by
  pure-predicate test + cross-check only, not on real
  hardware; DOC-20, maintainer decisions, glyph/halftone
  oracle.

- Two more audit slices merged 2026-12-26 (merged head
  a099bc46, targeted green `-j1`: engine file_exists
  12/0, ui hotkey::tests 13/0 Xvfb): IF FILE EXISTS now
  counts sockets/FIFOs/device nodes as existing (entry
  exists and is not a directory) in both plain and
  wildcard branches, instead of only regular files, so
  a macro waiting on an IPC socket or serial device no
  longer silently takes the ELSE branch (directories
  and dangling symlinks stay false, unstatable paths
  still error); and the launcher Edit Hotkey capture
  now binds the Stop key (Key.Stop -> BrowserStop 169),
  the one named key missing from the Slint capture
  table while display/mirror tables already mapped it.
  Residuals: other media/browser/volume VKs (166-183
  except Back/Stop) and numpad VKs have no Slint Key
  variant and stay unbindable via capture (stored
  values still render); very-long plain IF FILE path
  errors vs wildcard false stands as documented;
  DOC-20, maintainer decisions, glyph/halftone oracle.

- Two more audit slices merged 2026-12-26 (merged head
  f5aae6d6, targeted green `-j1`: engine linux_open_file
  4/0, app schtasks_ 20/0; slices also ran engine
  linux_open_file/elevated/desktop_entry/run_launcher
  19/0, app scheduler:: 200/0 and the Windows-gnu app
  cross-check): Linux OPEN FILE no longer shell-parses a
  binary the kernel rejects with ENOEXEC (wrong arch,
  foreign format, corrupted download) and reports success
  while nothing ran - the detached launch now uses
  posix_spawnp so the exec failure surfaces, shebang-less
  text scripts still retry via /bin/sh with arguments,
  and a binfmt_misc verdict stays final; and Windows
  schedule removal only confirms on proven absence
  (schtasks /hresult not-found code), so a refused or
  unknown presence probe (access denied, service down,
  spawn failure) keeps the store entry and applied marker
  for retry instead of dropping them while the task may
  still fire. Residuals: the xdg-open arm still spawns
  via Command+pre_exec (system shebang script), the
  text-script heuristic can still misread a NUL-free
  binary head, addchdir_np needs glibc >= 2.29 for an
  associated entry's Path=, real schtasks /hresult and
  service-down behaviour unverified; DOC-20, maintainer
  decisions, glyph/halftone oracle.

- Two more audit slices merged 2026-12-26 (merged head
  c9f9601f, targeted green `-j1`: engine clipboard_matches
  4/0, ui shift_extend 2/0 Xvfb): IF CLIPBOARD Contains
  with a needle made only of collation-ignorable
  characters now decides like an empty needle without
  reading or warning about an oversize clipboard,
  instead of taking the false branch; and Shift-extend
  (click, arrow, Space) after a menu Select-all /
  Select-delays / Invert with no focus or anchor now
  ranges from the head of the current selection instead
  of collapsing onto the target row, with repeated
  Shift+arrow extending the same range (mouse
  coordinate/wheel bounds audited, already handled).
  Residuals: oversize-clipboard Contains/GreaterThan
  bounded approximation stands; live GUI click-through
  of the selection fix not done; DOC-20, maintainer
  decisions, glyph/halftone oracle.

- Two more audit slices merged 2026-12-26 (merged head
  4b60649b, targeted green `-j1`: ui autostart 33/0 Xvfb,
  app cron_ 30/0): an enabled Linux autostart entry whose
  unquoted Exec program token needs quoting (`=[]{}`
  control/shell chars, written by older builds) and names
  the running exe now heals by rewrite at launcher startup
  instead of only on re-register, preserving restrictions,
  gating keys and user keys, and never touching disabled,
  scoped-out, unreadable or other-program entries; and the
  crontab drift/disabled probe now augments PATH like the
  mutation scripts, so under a minimal desktop PATH it can
  no longer miss `crontab`, trust a stale marker forever,
  or re-enable a schedule the user disabled in the
  crontab (the shared flock across upsert/remove/OneTime
  self-delete was audited and already correct). Residuals:
  manual `crontab -e` takes no app lock, no-flock systems
  keep the warned unlocked fallback, probe augmentation
  unverified on a real cron host; DOC-20, maintainer
  decisions, glyph/halftone oracle.

- Two more audit slices merged 2026-12-26 (merged head
  485a7cb0, targeted green `-j1`: ui linux_autostart +
  relative-HOME probes 24/0 Xvfb, engine
  env_rooted_candidate 1/0): launcher autostart desktop
  Exec now quotes exe paths containing `=`, `[`, `]`,
  `{`, `}` or control characters (matching the
  file-association writer; newline/tab/CR keep keyfile
  escapes so no key injection), closing the owed UI
  slice; and relative/empty `HOME` (plus relative
  `XDG_*`/`ProgramData`/`APPDATA`/`USERPROFILE`/
  `DOTNET_ROOT`/`ProgramFiles` where applicable) is now
  treated as missing in read-only probes too —
  fallback file-dialog seed, tilde expansion, portal
  service probes, rasphone.pbk lookup, Linux
  dark/high-contrast config probe, and dotnet SDK
  candidates — so stray files under the launch
  directory can no longer flip detection or be executed
  as the SDK. Residuals: pre-existing unquoted
  autostart entries heal only on re-register/other heal;
  Windows/macOS cfg arms not compile-verified here;
  `macos_home_dir()` still returns relative to its
  filtering consumers; DOC-20, maintainer decisions,
  glyph/halftone oracle.

- Two more audit slices merged 2026-12-26 (merged head
  9df55f50, targeted green `-j1`: ui trailing_colon 3/0
  Xvfb, app file_assoc 27/0; slices also ran ui
  neighbouring reject tests 9/0): edit dialogs now keep a
  loaded trailing-colon value (window/process captions,
  OPEN FILE path/arguments, SET/IF CLIPBOARD text, REPEAT
  prompt) on untouched OK while the tail stays at load
  defaults, closing the UI slice owed by 52841c57 — a
  tail-breaking sibling edit or freshly typed trailing
  colon still rejects; and the Linux file-association
  desktop Exec line now quotes exe paths containing
  `=`, `[`, `]`, `{`, `}` so launchers cannot expand or
  misparse them (verified against GLib parsers by the
  slice). Residuals: launcher autostart Exec quoting in
  crates/ui has the same reserved-set omission (plus no
  control-char quoting) — owed UI slice; non-default-tail
  trailing-colon shape stays unrepresentable; DOC-20,
  maintainer decisions, glyph/halftone oracle.

- Two more audit slices merged 2026-12-26 (merged head
  50714804, targeted green `-j1`: engine
  middle_field_trailing_colon 1/0, relative_base_dir +
  bare_name_search_dirs 2/0, app relative_launchd 1/0;
  slices also ran engine roundtrip/corpus/parse 8+7+52/0,
  engine trial set 11/0, app launchd set 4/0, ui check
  clean): a relative `HOME` is now treated as missing at
  every base-dir lookup, not just `config_dir()` — trial
  marker, launchd LaunchAgents (including the hard-coded
  relative fallback, which could write/remove a plist
  under the launch directory), launcher autostart/icon/
  LaunchAgent paths, and bare-name search folders no
  longer root under the working directory; and a middle
  text field ending in ` :` (window caption, OPEN FILE,
  clipboard text, REPEAT prompt, …) loaded from the
  sacrificial-tail spelling now survives save/reload
  instead of silently losing its trailing colon and
  retargeting the command. Residuals: the same
  trailing-colon shape with a non-default tail stays
  unrepresentable (dialogs already refuse it), and the
  edit dialogs still refuse an untouched loaded
  trailing-colon value on OK — engine save/reload is
  exact, a UI slice is still owed; read-only `HOME`
  probes (file-dialog start dir, tilde expansion) still
  accept a relative value; macOS-only launcher branches
  need a real Mac; DOC-20, maintainer decisions,
  glyph/halftone oracle.

- Two more audit slices merged 2026-12-26 (merged head
  f7324f73, targeted green `-j1`: engine
  relative_config_dir_counts_as_missing 1/0, app compile
  force_space_value_is_not_the_input 1/0; slices also ran
  compile bin 33/0): a relative `HOME` (with no absolute
  `XDG_CONFIG_HOME`) no longer roots every config store
  under the launch directory — `config_dir()` rejects a
  relative result as missing, so settings/recent/license/
  launcher/scheduler stores fall back to defaults instead
  of scattering copies into working directories and
  apparently resetting between launches; the compile CLI
  now treats a space-form `true`/`false` after `--force`
  as a stray value naming `--force`, instead of compiling
  a same-named file with the overwrite prompt skipped
  (a genuine `true`/`false` input still parses before the
  flag or after `--`). Residuals: other direct BaseDirs
  uses (autostart/data/home lookups, trial-marker dir,
  launchd dir) still accept a relative `HOME`;
  `ensure_compile_hotkeys_distinct` counts VK 91/92 as a
  real chord unlike the trailer writer/parser (API-only);
  DOC-20, maintainer decisions, glyph/halftone oracle.

- Two more audit slices merged 2026-12-26 (merged head
  0d3b2fe0, targeted green `-j1`: engine
  keyboard_out_of_range 1/0, app
  plist_xml_escapes_carriage_returns 1/0; slices also ran
  engine commands::input 69/0, app scheduler 197/0):
  KEYBOARD playback now skips stored key codes outside
  0-255 with a warn-once warning instead of handing them
  to the backend, where Windows narrowing could inject a
  different key than stored; launchd plist strings now
  escape carriage returns as `&#13;`, so a CR in a macro
  path or label is no longer normalised to LF by XML
  parsing and handed to launchd as a different path
  (existing raw-CR plists heal via the drift probe).
  Residuals: in-range unmapped key codes stay
  backend-dependent; launchd guards inherit a user-set
  EnvironmentVariables TZ/PATH (needs macOS evidence);
  no real launchd/Windows verification; DOC-20,
  maintainer decisions, glyph/halftone oracle.

- Two more audit slices merged 2026-12-26 (merged head
  6d1da85d, targeted green `-j1`: ui
  if_pixel_color_load_swatch 1/0 under Xvfb, app
  cron_guard_clock 1/0; slices also ran ui dialogs_edit3
  47/0, app scheduler 196/0): the IF PIXEL COLOR dialog
  now syncs its load-time swatch from the stored colour's
  RGB bytes like its sibling pixel dialogs, instead of
  showing the white form default for a stored colour
  above 0xFFFFFF that OK would preserve and playback
  would never match; Linux cron date guards (OneTime
  run/self-delete, recurring start) now read the system
  clock via `unset TZ`, so a crontab `TZ=` set for the
  user's own jobs no longer makes a OneTime schedule
  silently never run and never self-delete (the macro
  itself still inherits the user's TZ; existing blocks
  heal via the drift probe). Residuals: `CRON_TZ=` above
  the block on cronie still shifts firing (documented in
  code; needs a design decision); swatch shows masked
  RGB bytes for >0xFFFFFF and live text-change sync
  keeps the len==6 quirk; no live cron daemon
  verification; DOC-20, maintainer decisions,
  glyph/halftone oracle.

- Two more audit slices merged 2026-12-26 (merged head
  7d5d106f, targeted green `-j1`: ui equivalent_spelling
  1/0 under Xvfb, app cron_command 2/0; slices also ran
  app scheduler 195/0): Linux cron job commands now run
  wrapped in `/bin/sh -c`, so a crontab `SHELL=` set for
  fish/csh no longer breaks every schedule with a syntax
  error at firing time (existing blocks heal via the
  drift probe; `%`/space/quote paths round-trip); the
  pixel/image dialogs compare preserved stored values by
  denoted value, so respelling similarity `150` as
  ` 0150 `, colour hex in lowercase, or a rect edge with
  a `+` no longer clamps or wedges OK. Residuals:
  `TZ=`/`CRON_TZ=` inheritance above the cron block not
  addressed; no live cron daemon/fish verification;
  IF PIXEL COLOR swatch does not sync for stored colour
  >0xFFFFFF; DOC-20, maintainer decisions,
  glyph/halftone oracle.

- Two more audit slices merged 2026-12-26 (merged head
  8997b37e, targeted green `-j1`: ui launcher bin 2/0
  under Xvfb, engine playback+commands_wait 155/0):
  launcher Settings now unregisters entry hotkeys while
  open (re-armed on every close path, kept suspended on
  conflict/persist-error retries), so capturing a new
  abort chord no longer launches the macro bound to that
  chord; a panic after WAIT FOR USER claims its bracket
  now restores abort/pause chords, pause-on-mouse
  polling and play status via worker error-arm recovery
  instead of stranding the waiting shadow and silently
  dropping every later pause. Residuals: panic between
  registering the wait resume and abort chords can leak
  the resume registration; ghost-entry hotkeys still
  survive unregister (existing parity); no real-desktop
  capture/hook verification; DOC-20, maintainer
  decisions, glyph/halftone oracle.

- Two more audit slices merged 2026-12-26 (merged head
  ee5ae664, targeted green `-j1`: ui launcher_dialogs
  71/0 under Xvfb, engine recording 93/0): the launcher
  EditHotkey dialog no longer mistakes editing a
  verbatim-seeded path field to its healed namesake
  spelling (trailing space / quote pair removed, CR
  removed) for "untouched", which wedged OK on the
  missing verbatim file or silently committed it
  instead of the file shown; recording start/clear now
  arm the same start-chord release suppression as
  resume, so a first mouse move/click before the start
  hotkey is released no longer records an orphan
  key-up/button-up into the macro (button side has its
  own flag so double-click press forms still pair).
  Residuals: LF-in-name edited to its space-namesake
  stays indistinguishable from the field load mangle;
  launcher Settings capture does not unregister entry
  hotkeys while capturing the abort chord (follow-up);
  no real-desktop/hook verification; DOC-20,
  maintainer decisions, glyph/halftone oracle.

- Two more audit slices merged 2026-12-26 (merged head
  e8d7b1ed, targeted green `-j1` under Xvfb: ui
  caption/window/move 21/0, app runner_prompt 15/0):
  the window-target dialogs (CLOSE/SWITCH/IF WINDOW
  EXISTS/IN FOCUS/MOVE WINDOW) now reject a picked or
  typed caption carrying a lone CR instead of silently
  stripping it into a pattern that can match a different
  window (pasted-CRLF collapse and untouched stored
  lone-CR captions unchanged); strip-less runner runs
  (no-UI env, strip creation failure, headless payload
  playback) now answer PAUSE PLAYBACK with the terminal
  Enter prompt instead of parking paused with nothing on
  screen. Residuals: no real-terminal/GUI verification of
  the pause prompt; DOC-20, maintainer decisions,
  glyph/halftone oracle.

- Two more audit slices merged 2026-12-26 (merged head
  d8f86d9b, targeted green `-j1` under Xvfb: ui
  if_clip/incr_clip/type_envir 9/0): the IF CLIPBOARD
  dialog refuses newly entered GreaterThan text that
  can never match (non-numeric, NaN, +Infinity,
  whitespace-only — validated with the engine's own
  numeric parser) instead of saving a constant
  condition, while untouched stored text of that
  shape stays saveable incl. a NOT-only toggle; the
  INCREMENT CLIPBOARD dialog now opens for stored
  values outside its field range or zero (loader and
  playback accept full i32) and preserves them on
  untouched OK, editing opts back into clamp/zero
  rejection. TYPE ENVIRONMENT audited, no change
  needed. Residuals: retyping a stored increment in
  another spelling counts as an edit and clamps;
  DOC-20, maintainer decisions, glyph/halftone
  oracle.

- Two more audit slices merged 2026-12-26 (merged head
  718fd325, targeted green `-j1`: ui type_date 2/0 under
  Xvfb, engine stored_spaced_username 1/0): the TYPE DATE
  dialog refuses a newly entered format playback would
  throw on (bad single specifier, unterminated quote,
  trailing %/backslash, fraction run past seven) instead
  of saving it to fail mid-playback, while an untouched
  stored invalid format stays saveable; license username
  cleaning keeps the real space, so a spaced name carrying
  paste artifacts (BOM/NBSP/bidi) still verifies against
  its serial instead of reporting Wrong. Residuals: the
  dialog validator duplicates the engine format rules and
  must track them; username case variants still fail;
  DOC-20, maintainer decisions, glyph/halftone oracle.

- Two more audit slices merged 2026-12-26 (merged head
  07a3a106, targeted green `-j1`: ui if_clip 3/0 under
  Xvfb, app cli:: 37/0): the IF CLIPBOARD dialog no
  longer wedges OK on a stored empty compared text
  outside EMPTY mode (a real condition playback
  honours) on untouched OK or a NOT-only toggle,
  while fresh blank text and mode switches still
  reject; the CLI no longer answers an exact
  `--play=value` in the wrong position with
  "did you mean '--play'?", while near-miss
  suggestions and no-value-flag errors are unchanged.
  Residuals: wrong-position error is still generic
  unknown-argument wording; IF CLIPBOARD GreaterThan
  accepts non-numeric text that can never match;
  DOC-20, maintainer decisions, glyph/halftone
  oracle.

- Two more audit slices merged 2026-12-26 (merged head
  886b5232, targeted green `-j1` under Xvfb: ui
  delay_/wait_user_untouched/file_path_dialogs 16/0,
  engine file_exists_nul 1/0): the DELAY dialog no
  longer zeroes a stored randomize amount while
  Randomize is unchecked (shown clamped, preserved
  verbatim incl. out-of-range until checked/edited);
  a stored hotkey-mode WAIT FOR USER with an empty
  chord no longer wedges OK on a timeout-only edit,
  and stray modifier bits survive untouched OK;
  COPY FILE, DELETE FILE and IF FILE EXISTS dialogs
  now refuse an interior NUL in the path like OPEN
  FILE/PLAY MACRO (ungated, so stored NUL plus
  padded/quoted spelling cannot slip past), and IF
  FILE EXISTS playback reports a NUL path as an
  error instead of a silent never-match. Residuals:
  DOC-20, maintainer decisions, glyph/halftone
  oracle.

- Two more audit slices merged 2026-12-26 (merged head
  9a967384, targeted green `-j1` under Xvfb: ui
  mouse_out_of_range 1/0, app compile invalid_runner
  1/0; slices also ran ui mouse_ 16/0, app compile
  bin 32/0 + lib compile_ 34/0): the Mouse dialog no
  longer rewrites stored wheel-delta/randomize values
  outside its field bounds on untouched OK or a
  sibling-field edit (loader/playback use full i32;
  edited text still clamps, fresh inserts validate);
  the compile CLI validates the runner template
  before the overwrite prompt, so a doomed compile
  (missing/foreign/already-compiled --runner) fails
  without asking to overwrite, and the validated
  template bytes are what gets compiled. Residuals:
  retyping the exact clamped bound text is
  indistinguishable from untouched (same accepted
  rule as X/Y); declining the overwrite prompt now
  happens after the template read; DOC-20, maintainer
  decisions, glyph/halftone oracle.

- Two more audit slices merged 2026-12-26 (merged head
  094f5ba8, targeted green `-j1` under Xvfb: ui
  image_and_pixel_region 1/0, schedule_prefill 1/0;
  slices also ran ui 29/0 + 16/0, app 2/0): FIND/IF
  IMAGE and FIND/IF PIXEL region fields are now
  preserved per field — editing one field no longer
  clamps untouched out-of-range siblings, wedges OK on
  an untouched stored zero size, or overflows edge
  math; the Schedule dialog no longer prefills
  backend-refused entries (negative Hourly interval
  operand, nonexistent FirstRun date) as plausible
  running schedules that an unchanged OK would
  silently install, and recurring far-future FirstRun
  clamps like OneTime instead of prefilling today.
  Residuals: FIND IMAGE empty-payload dialog gate
  still traps OK (product decision, guards fresh
  inserts); refused-FirstRun prefill shows 9998 with
  no warning text; DOC-20, maintainer decisions,
  glyph/halftone oracle.

- Two more audit slices merged 2026-12-26 (merged head
  8137d1c0, targeted green `-j1` under Xvfb: ui
  repeat_out_of_range 1/0, engine linux_elevated_launch
  1/0, linux_open_file_admin 1/0): the REPEAT dialog no
  longer rewrites out-of-range stored count/random upper
  limits (incl. inactive upper, negative values) on
  untouched OK — edited text still clamps, genuine 0
  still rejects; Linux OPEN FILE run-as-admin now passes
  pkexec `--keep-cwd` (relative paths no longer resolve
  against /root) and a declined elevation (pkexec
  126/127) surfaces a GUI warning naming the target
  instead of a stderr-only line, while the launched
  program's own exit code stays silent. Residuals:
  pkexec not installed on this VM (argv/status-mapping
  unit tests only, real auth prompt DOC-20); a program
  exiting 126/127 itself is indistinguishable from
  declined elevation; DOC-20, maintainer decisions,
  glyph/halftone oracle.

- Four more audit slices merged 2026-12-26 (merged head
  ce82e98c, targeted green `-j1` under Xvfb: ui
  file_watch_symlink 2/0, url/set_clip 5/0, engine
  type_text_overlapping 1/0): declining a symlink-retarget
  file-watch prompt is now noted (no duplicate re-prompt)
  and the save guard follows retargets; the OPEN URL
  dialog rejects host-less/bad-port web addresses instead
  of storing them to fail at playback (untouched stored
  targets still survive OK); SET CLIPBOARD dialog OK no
  longer trims padded stored text or traps whitespace-only
  text; stored TYPE TEXT with overlapping " : "/" :: "
  separators now writes an encoding that reloads exact
  instead of corrupting on save (shared last-field writer,
  so MESSAGE BOX/IF MESSAGE too; texts with no exact
  encoding keep the standard spelling and dialog refusal).
  Residuals: DOC-20, maintainer decisions, glyph/halftone
  oracle.

- Two more audit slices merged 2026-12-26 (merged head
  3636ad03, targeted green `-j1` under Xvfb: app
  playback_strip 12/0, ui file_watch_rearm 1/0): the
  long-reported app playback_strip "flake" was
  deterministic test wiring (bare HeadlessHost reported
  stopped, so PAUSE/WAIT tests bailed; 50/50 fail
  before, 0/50 after, production wiring was correct)
  plus event-based synchronization in those tests; a
  same-file file-watch re-arm (dead backend or
  renamed/recreated parent directory) now inherits
  queued reload prompts and known content, so a later
  dirty Save still refuses instead of silently
  overwriting an unseen external change, and a failed
  re-arm keeps the old watcher for retry. Residuals:
  declining a symlink-retarget prompt is not noted
  (a queued duplicate can re-prompt once); clean Save
  after re-arm does not proactively prompt; DOC-20,
  maintainer decisions, glyph/halftone oracle.

- Two more audit slices merged 2026-12-26 (merged head
  fa0f2986, targeted green `-j1` under Xvfb: app 3/0,
  engine 4/0, ui 8/0): a queued RECORD overwrite
  confirm now carries its press generation and drops
  behind a suspending modal (Settings/edit/Welcome)
  instead of stacking there, and a confirm answered
  while suspended or stale is refused; one unambiguous
  whitespace-padded spelling of a known key
  (" Enabled ", " AutoStart ", " Frequency ") now loads
  as that key in the settings, license, launcher,
  launcher-settings and scheduler stores and heals on
  save, while ambiguous padded spellings stay foreign
  verbatim. Residuals: app playback_strip tests flaky
  pre-existing in this environment; DOC-20, maintainer
  decisions, glyph/halftone oracle.

- Two more audit slices merged 2026-12-26 (merged head
  89c2dafa, targeted green `-j1` under Xvfb: ui
  launcher-generation/STEP-modal 5/0): launcher entry
  and ghost hotkeys now carry per-chord arming
  generations with serialized dispatch, so a press
  accepted before disable/delete/edit/re-arm (or queued
  during playback then edited) no longer replays the
  old/new macro after the mutation; a queued STEP
  request now carries its press generation and drops
  if a suspending modal (Settings/edit/Welcome) opened
  before drain, instead of playing behind it.
  Residuals: ConfirmRecordOverwrite prompt can stack
  behind a modal opened after the RECORD press; padded
  store keys left foreign; app playback_strip tests
  flaky pre-existing in this environment; DOC-20,
  maintainer decisions, glyph/halftone oracle.

- Two more audit slices merged 2026-12-26 (merged head
  227b6e2a, targeted green `-j1` under Xvfb: engine
  string-spelling/hotkey-lock/queued 3/0, ui launcher
  spelling/queued-pause-after-finish 2/0): playback
  chords now invalidate at natural finish/autoclose
  (recorder, launcher, headless --play; stopped-strip
  Play-again re-arms for a fresh press) and dispatch
  serializes check+action under a reentrant hotkey lock,
  so a queued press can no longer restart a finished
  macro or slip past teardown; recording teardown/start
  and shutdown disarm before the session slot moves.
  Settings, launcher entries and launcher settings now
  load one consistent set of unambiguous spellings
  (decimal/integral-float strings, "true"/"false"/"1"/"0"
  bools, integral floats, oversize clamped into each
  field's own rule) instead of defaulting — a disabled
  launcher entry no longer arms from `Enabled:0.0`/`"0"`,
  `EnableKeyboardRecording:"false"` no longer records,
  `AutoStart:1` registers; ambiguous spellings keep
  per-field fallback, value-preserving heals skip `.bak`,
  clamped/sanitized originals stay `.bak`-preserved.
  Residuals: launcher entry/ghost hotkeys have no arming
  generation (press past the revalidation check can replay
  after disable/delete/edit); STEP UiRequest can drain
  behind a modal that opened after the press; padded
  store keys left foreign; app playback_strip tests flaky
  pre-existing in this environment; DOC-20, maintainer
  decisions, glyph/halftone oracle.

- Two more audit slices merged 2026-12-25 (merged head
  ddf31f8b, targeted green `-j1` under Xvfb: engine
  hotkey 37/0, app scheduler spelling 1/0, ui queued
  record hotkey 1/0): a pause/abort/record hotkey press
  accepted while a strip/session was up but dispatching
  after teardown no longer restarts a closed macro,
  aborts a successor session, or starts a new recording
  (per-chord arming generations, invalidated before
  strip close/stop; stopped-strip Play-again by button
  and hotkey unchanged); scheduled entries with
  unambiguous numeric spellings (integral float, decimal
  string, oversize clamped) or a padded Frequency now
  load and heal on save instead of never running or
  firing as Daily, while ambiguous values stay
  unparsed verbatim. Residuals: dispatch already past
  the generation check at the teardown instant;
  autoclose/natural-finish invalidation window;
  app playback_strip tests fail pre-existing on clean
  main in this environment; DOC-20, maintainer
  decisions, glyph/halftone oracle.

- Two more audit slices merged 2026-12-25 (merged head
  6e38b106, targeted green `-j1` under Xvfb: ui welcome/
  launcher-strip/drop/modal 4/0): Welcome now joins the
  counted modal set and suspends the main hotkeys for its
  lifetime, so RECORD/PLAY/STEP chords and main-window
  menu/toolbar/accelerator/list actions no longer mutate
  the document behind it (owner-modal was OS-level only,
  a WM hint on X11 and absent on Wayland-native); the
  launcher playback strip's Pause/Play click after Close
  or an OS close no longer restarts the macro the user
  just closed (dismissed latch, cleared on fresh replay;
  Play-again after Stop/finish stays specified).
  Residuals: caption minimize/maximize/drag behind
  Welcome (no mutation); queued pause-hotkey press
  dispatching after teardown; DOC-20, maintainer
  decisions, glyph/halftone oracle.

- Two more audit slices merged 2026-12-25 (merged head
  a9898304, targeted green `-j1` under Xvfb: ui
  main_drop_refused_behind_welcome_dialog +
  playback_strip_pause_click_after_close_or_autoclose 2/0):
  a file drop onto the exposed main window no longer loads
  behind the Welcome dialog (refused with a notice like
  other modal/transport drops; every other open drain
  already gated on Welcome); the recorder playback strip's
  Pause/Play click after Close or an AutoCloseAfterPlayback
  finish no longer restarts the macro invisibly under the
  restored main window (the stopped strip that stays open
  keeps its Play-again restart). Residuals: DOC-20,
  maintainer decisions, glyph/halftone oracle.

- Two more audit slices merged 2026-12-25 (merged head
  527cdcbd, targeted green `-j1` under Xvfb: app
  playback_strip pause-after-stop 1/0, ui show_me drain
  1/0): the compiled-runner strip's pause button stayed
  clickable until the auto-close tick, and a click after
  Stop or natural finish restarted the macro only for
  the tick to quit the process mid-replay — the click
  is now dropped once the engine is stopped; a
  forwarded second-instance open (double-clicked .mcr
  while the app runs) no longer loads behind the
  Welcome dialog, where a Record/recent choice would
  silently replace it — it defers like Finder
  open-documents and the file-watch prompt already
  did. Residuals: DOC-20, maintainer decisions,
  glyph/halftone oracle.

- Two more audit slices merged 2026-12-25 (merged head
  c575f332, targeted green `-j1` under Xvfb: engine
  flow_edges 59/0 + play_macro 24/0, ui win_key 5/0):
  GOTO/EXIT LOOP/ELSE/ENDREPEAT gained entry stop gates
  like BREAKPOINT/PAUSE PLAYBACK, so a stop landing after
  the worker boundary check no longer dispatches the jump
  (post-abort selection moved to the jump target, repeaters
  popped/iterated for an over run, EXIT LOOP popped its
  modal "Stack empty." over the aborted run); the
  flow_edges rig's own stop latch (the red-on-base
  breakpoint rig) was removed so it models real hosts.
  PLAY MACRO's stored-NUL-path warning got its own
  once-latch instead of sharing the truncation latch, so
  it can no longer be silenced by an earlier truncation
  warning; launcher ghost-entry Win-key (vk 91/92)
  registration is now pinned directly (set_ghost_enabled,
  promote_duplicate, restore_suspended_ghosts,
  ghost_update). Residuals: REPEAT pushes its repeater
  before stop checks (pinned C# push-first, cleared on
  restart); other test rigs keep stop latches; DOC-20,
  maintainer decisions, glyph/halftone oracle.

- Two more audit slices merged 2026-12-25 (merged head
  60a959d5, targeted green `-j1` under Xvfb: engine
  win_key/unarmable/play_macro 27/0, ui win_key/play_macro/
  file_open 9/0): in-memory Settings/launcher entries pushed
  straight to hotkey registration no longer arm LWin/RWin
  (vk 91/92) at any registration point (playback, WAIT FOR
  USER, recording, main, launcher entry/ghost), closing the
  residual below; PLAY MACRO refuses a stored NUL path
  anywhere on untouched OK and warns once at playback
  instead of silently inlining nothing, and OPEN FILE's
  NUL/URL-control refusal is no longer skipped when the
  stored spelling also carries quotes/padding/CR-LF.
  Residuals: ghost registration paths guarded but only
  entry-path pinned by tests; PLAY MACRO NUL warning shares
  the once-latch with other truncation warnings; DOC-20,
  maintainer decisions, glyph/halftone oracle.

- Two more audit slices merged 2026-12-25 (merged head
  debedec0, targeted green `-j1`: engine caption/wait/window
  NUL 4/0, app compile bin 31/0): compile CLI now rejects
  an explicit Win-key --abortkey/--pausekey (vk 91/92, any
  spelling) with a clear error instead of compiling an exe
  whose trailer silently has no hotkey; title/process
  regex captions with a grouped, optional or classed
  literal NUL are accepted when a NUL-free witness string
  is generated and verified against the playback regex
  engine, while every unverifiable or NUL-only spelling
  still refuses. Residuals: in-memory Settings pushed
  directly to registration still arm vk 91/92; regex
  spellings without a generatable witness (backreference,
  most \p{...}, huge repetition, deep nesting) still
  refuse conservatively; DOC-20, maintainer decisions,
  glyph/halftone oracle.

- Two more audit slices merged 2026-12-25 (merged head
  8931155f, targeted green `-j1` under Xvfb: engine
  trailer_ 12/0 + caption/wait/window NUL 5/0, ui nul
  13/0): a hand-edited compiled-EXE trailer binding
  abortkey/pausekey to the Win key (vk 91/92) now drops
  to unbound at parse/apply/write like stored Settings
  and launcher entries, instead of arming Win/Super/
  Command in the runner; title/process regex captions
  with a literal NUL in one top-level alternation branch
  are accepted by the dialogs and play back when another
  branch can match, while non-regex NUL captions and
  regexes whose every branch needs the NUL still refuse.
  Residuals: in-memory Settings pushed directly to
  registration still arm vk 91/92; compile CLI accepts
  --abortkey 91 and the trailer writer silently writes
  unbound; grouped/optional/classed NUL regex spellings
  still blanket-refused; DOC-20, maintainer decisions,
  glyph/halftone oracle.

- Three more audit slices merged 2026-12-25 (merged head
  41e3338f, targeted green `-j1` under Xvfb: engine
  settings_store 144/0 + nul 12/0, ui settings_draft_win_key
  1/0 + nul 11/0): stored Settings hotkeys bound to the Win
  key (vk 91/92, all five chords) heal to unbound at
  load/save/draft with the original store preserved as
  `.bak`, instead of arming Win/Super/Command invisibly;
  title/process dialogs refuse a stored NUL caption on an
  untouched OK (including line-break+NUL spellings that
  bypassed the preserved-value gate), and WAIT/CLOSE/
  SWITCH/MOVE playback errors clearly on a hand-edited NUL
  caption instead of hanging or silently doing nothing;
  launcher entry paths bearing an embedded NUL heal to
  empty at load/save/merge/draft with `.bak` preserved,
  keeping the entry editable instead of an unreplayable
  garbage row. Residuals: compiled-EXE trailer
  abortkey/pausekey=91/92 and in-memory Settings pushed
  directly to registration still arm; regex captions with
  literal NUL still blanket-refused by dialogs; DOC-20,
  maintainer decisions, glyph/halftone oracle.

- Two more audit slices merged 2026-12-25 (merged head
  dc60e516, targeted green `-j1` under Xvfb: ui vk_draft+wait_
  23/0, engine settings_store 142/0): a stored launcher entry
  bound to the Win key (vk 91/92, hand-edited/imported) showed
  "None" in the edit dialog while the runtime still armed the
  real Win/Super/Command key - it now heals to unbound at
  load/save/draft with the original store preserved as `.bak`;
  the three WAIT dialogs keep a stored timeout beyond the
  field bound on an untouched OK instead of silently clamping
  it (parser/playback accept far larger values). Residuals:
  main recorder Settings abort/record/step vk 91/92 still arm
  (same class, own slice); launcher path with NUL stays an
  unreplayable garbage entry; retyping the exact clamped WAIT
  timeout text is indistinguishable from untouched; DOC-20,
  maintainer decisions, glyph/halftone oracle.

- One more audit slice merged 2026-12-25 (merged head
  c3a7ac6b, targeted green `-j1`: engine recent 25/0;
  compile CLI/runner argv audited clean, app compile
  bin 30/0 + runner bin 12/0, no commit): Recent
  entries bearing an embedded NUL (hand-edited or
  corrupt store) are dropped at load/save/record
  instead of occupying a Recent/Welcome slot forever
  as an unopenable, unprunable row. Residuals:
  DOC-20, maintainer decisions, glyph/halftone oracle.

- Drain batch merged 2026-12-25 (merged head c1822f07,
  targeted green `-j1` under Xvfb: ui record_strip +
  command_list_ops 4/0): closing the focused record
  strip with Alt+F4 no longer leaves the unmatched
  close chord at the end of the macro (it would close
  the foreground window at playback), while a balanced
  Alt+F4 tap ahead of a bare close stays as genuine
  content; a deterministic mixed-ops walk over the
  command list pins selection/anchor/current validity,
  dirty tracking and undo/redo round-trips. Residuals:
  DOC-20, maintainer decisions, glyph/halftone oracle.

- Two more audit slices merged 2026-12-25
  (merged head 2a8365ec, targeted green
  `-j1` under Xvfb: ui move_wnd+url_ 24/0;
  Settings dialog/persistence audited clean,
  no commit): MOVE WINDOW keeps a stored
  non-positive size on an untouched OK (or
  caption-only edit) instead of trapping the
  user in an invalid-size rejection, while
  editing the size to 0 or switching a stored
  Maximize/Minimize to Normal still requires
  a real size; OPEN WEBSITE keeps untouched
  stored playback targets (scheme handlers,
  local paths, env spellings, non-http
  schemes) on OK instead of rejecting them,
  while newly typed targets still must be
  http/https and blank/control/separator
  stored values still reject. Residuals:
  caption NUL accepted by title dialogs and
  never matches at playback (systemic, own
  slice if wanted); retyping the exact stored
  URL is indistinguishable from untouched;
  DOC-20, maintainer decisions,
  glyph/halftone oracle.

- Five more audit slices merged 2026-12-25
  (merged heads 309068d9 and 1b9255c4,
  targeted green `-j1` under Xvfb: ui 65/0
  across the batch): FIND IMAGE keeps a
  stored search region when foreground mode
  is also set instead of deleting it on an
  untouched OK; the KEYBOARD editor refuses
  out-of-range stored key codes with an
  explanation instead of clamping them; the
  schedule dialog prefills Weekly/Monthly
  on the stored entry's first firing day so
  an unchanged OK no longer lowers the start
  boundary; TYPE TEXT keeps untouched
  whitespace-only stored text (blank typed
  fresh is still rejected); IF ITERATION /
  IF PIXEL COLOR / IF PIXEL FOUND / IF IMAGE
  (and FIND PIXEL / FIND IMAGE via the
  shared drafts) keep out-of-range stored
  values on an untouched OK instead of
  clamping or rejecting them. Residuals:
  retyping the exact clamped display text is
  indistinguishable from untouched; DOC-20,
  maintainer decisions, glyph/halftone
  oracle.

- Three more audit slices merged 2026-12-25
  (merged head ea7bdb21, targeted green `-j1`:
  engine set_clipboard_prompt 3/0, ui
  repeat+mouse 16/0): prompted SET CLIPBOARD
  values normalize line endings to CRLF in
  the engine, matching the explicit form on
  every host; the REPEAT editor shows the
  mode playback resolves (prompt > clipboard
  > random) when a hand-edited file sets
  several mode flags, so an untouched OK no
  longer rewrites the effective mode; mouse
  coordinates stored beyond the dialog bound
  survive an untouched OK (including with
  "ignore coordinates" on) instead of being
  silently clamped to the bound. Residuals:
  NUL inside SET/IF clipboard text stays a
  format limit; retyping the exact clamped
  mouse text is indistinguishable from
  untouched; wheel-delta/randomize still
  clamp on load+OK by existing pin; DOC-20,
  maintainer decisions, glyph/halftone
  oracle.

- Five more audit slices merged 2026-12-25
  (merged heads ed5b1325 and 880c6886,
  targeted green `-j1`: ui 3/0 + engine/ui
  3/0): an out-of-range DELAY row now explains
  why its editor cannot open instead of
  refusing silently; launcher entries whose
  stored path paste-healing would rewrite
  (e.g. a real trailing space) keep that path
  verbatim on edit; TYPE ENVIRONMENT name
  spellings that only miss at playback heal
  to the defined spelling in the dialog;
  OPEN FILE refuses URL-shaped paths carrying
  control characters at dialog and launch, so
  a tab before `@` cannot open a different
  host than shown (local paths with tabs stay
  valid); Settings refuses moving the
  Record/Step-by-step chord onto an enabled
  launcher entry's chord, matching the
  launcher-side check, while pre-existing
  untouched conflicts stay saveable.
  Residuals: env expansion producing a
  control-char URL is unguarded after
  expansion (same limit as OPEN WEBSITE);
  ghost launcher entries still armed at
  runtime are invisible to the Settings
  check; DOC-20, maintainer decisions,
  glyph/halftone oracle.

- Three more audit slices merged 2026-12-25
  (merged head 0af37d3d + 3204e25b, targeted
  green `-j1`: engine mcr_parse 52/0, app
  bins 42/0 + payload pin 1/0, ui autostart
  31/0 Xvfb): autostart entries with a BOM or
  keys before the first group are read as
  systemd reads them (verified against GLib
  and systemd-xdg-autostart-generator) — a
  BOM no longer hides `Hidden=true`, stale
  entries heal into a plain entry every
  desktop agrees on, healthy ones are not
  rewritten; .mcr parsing iterates lines
  lazily so a blank-line-heavy file under the
  size cap no longer allocates gigabytes of
  line slices, with encoding edges pinned;
  `--play -- <file>` works, extra `--play`
  arguments are named in the error, and
  compile to a missing output directory fails
  fast naming the directory. Also fixed a
  stale app test expectation left failing at
  HEAD by the NUL-padding strip. Residuals:
  healthy BOM/pre-header autostart entries
  stay GLib-rejected by design (rewriting
  would steal a live other-copy entry);
  KConfig BOM parsing unverifiable on this
  VM; corrupt byte inside a .mcr keyword
  still skips the line (forward-compat,
  deliberate); DOC-20, maintainer decisions,
  glyph/halftone oracle.

- Three more audit slices merged 2026-12-25
  (merged head 84ac74ee, targeted green `-j1`:
  engine file_exists 10/0, app compile bin
  30/0, ui linux_autostart 18/0 Xvfb):
  spaced autostart groups (`[ Desktop Entry ]`)
  stay inert and verbatim through heal (GLib,
  systemd and KConfig all treat them as a
  different group, verified empirically), and
  conflicting duplicate launch keys decline
  heal instead of last-wins stealing a live
  systemd entry; compile CLI space-form
  boolean values (`--licensed false`) are no
  longer taken as the input file or misnamed
  in errors; IF FILE EXISTS wildcard matching
  uses simple case folding over UTF-16 units
  (U+0130, final sigma, long s, micro sign and
  astral `?` now match name-filter semantics).
  Residuals: BOM / key-before-first-group
  autostart entries (systemd accepts, GLib
  rejects; heal stays conservative);
  drive-relative wildcard and trailing-dot
  patterns need a Windows oracle; DOC-20,
  maintainer decisions, glyph/halftone
  oracle.

- Three more audit slices merged 2026-12-25
  (merged head aa80aa42, targeted green `-j1`:
  app scheduler 192/0, ui notice 11/0 and
  autostart 28/0 Xvfb): launcher autostart
  heal on Linux now matches desktop handling
  of malformed entries and `TryExec` guards
  (empty/invalid-escape `TryExec` no longer
  marks a healthy entry broken, structurally
  malformed entries never heal into
  every-desktop entries, and the `TryExec`
  probe uses the desktop `access(X_OK)`
  lookup); the crontab OneTime self-delete
  vs upsert serialisation pairing is pinned
  functionally; notice lines are pinned
  against the full invisible-char set.
  Residuals: `[ Desktop Entry ]` headers
  still do not heal (conservative); manual
  `crontab -e` does not take the app lock;
  DOC-20, maintainer decisions,
  glyph/halftone oracle.

- Three more audit slices merged 2026-12-25
  (merged head c5f0f267, targeted green `-j1`:
  engine recent/keycode/unbound exit 0, app
  scheduler 191/0, ui keyboard 16/0 Xvfb),
  closing the previous batch's residuals: the
  Keyboard edit dialog (and compile CLI) accept
  the unbound key name `none` in any case, not
  only lowercase; Recent dedupes at the save
  boundary too, so direct-caller duplicates no
  longer persist; the schtasks drift probe
  compares mixed-frame OneTime end boundaries
  instead of misreading them as drift.
  Residuals: DOC-20, maintainer decisions,
  glyph/halftone oracle.

- Three more audit slices merged 2026-12-25
  (merged head e3be1637, targeted green `-j1`:
  engine recent_files/keycode 14/0, app
  file_assoc/compile-key 30/0, ui
  keyboard_apply 3/0 Xvfb): `KeyCode0` (and
  Kelvin-overflow wording) is now recognised
  in the compile CLI and edit dialog through
  the same escape-tail helper the key lookup
  uses, so a Kelvin-sign spelling the lookup
  accepts is no longer refused as unbound;
  ignorable-insensitive key names remain
  deliberately absent at every entry point,
  now pinned. Recent trailing-separator
  spellings heal at the save boundary too,
  not only on load/record. Linux file
  association has no unregister by design
  (no UI toggle; registration re-asserts at
  startup and a moved binary self-heals,
  pinned); a real opt-out would be a new
  settings feature. Residuals: dialog
  accepts only lowercase `none` (CLI is
  case-insensitive); save does not dedupe
  direct-caller duplicates; DOC-20,
  maintainer decisions, glyph/halftone
  oracle.

- Three more audit slices merged 2026-12-25
  (merged head e51ee971, targeted green `-j1`:
  engine grapheme/window-blank 6/0, app
  grapheme/bounded 9/0, ui grapheme/
  window_caption/dialog_text 16/0 Xvfb),
  closing the previous batch's residuals:
  CLOSE/SWITCH/MOVE WINDOW and IF WINDOW
  EXISTS/IN FOCUS dialogs and playback now
  reject ignorable-only captions via the
  shared `window_caption_is_blank` check
  instead of trim-only; `truncate_error_text`
  and `crash_detail` cut on grapheme
  boundaries; app/ui bounded message, prompt
  and label text keeps grapheme clusters
  whole at verbatim head/tail cuts.
  Residuals: Windows/macOS title-matcher
  overrides mirror-verified only; DOC-20,
  maintainer decisions, glyph/halftone
  oracle.

- Three more audit slices merged 2026-12-25
  (merged head 56346eb4, targeted green `-j1`:
  engine wait_+display_text 72/0, ui
  wait_window 4/0 Xvfb): the WAIT FOR WINDOW
  edit dialog now rejects ignorable-only
  captions via the shared engine blank check
  instead of its own trim check; WAIT FOR
  PROCESS polls through a stoppable query so
  its regex warning is suppressed (and the
  dedup slot unburned) when stop lands
  mid-poll, matching WAIT FOR WINDOW;
  verbatim display elision drops a joiner
  cluster whole at the head cut instead of
  stripping only the ZWJ/ZWNJ and splitting
  the grapheme. Residuals: CLOSE/SWITCH/IF
  WINDOW EXISTS and MOVE WINDOW dialogs
  still trim-only (playback blank semantics
  unchecked); other verbatim cuts
  (truncate_error_text, crash_detail, app/ui
  bounded message text) still cut by
  char/byte; Windows/macOS stoppable
  overrides mirror-verified only; DOC-20,
  maintainer decisions, glyph/halftone
  oracle.

- Three more audit slices merged 2026-12-25
  (merged head 68079a4f, targeted green `-j1`:
  engine license+commands_wait 93/0, app
  compile_ 32/0): the compile-output guard in
  app lib now delegates to the engine's
  byte-wise namespace-prefix parser, so
  legitimate output targets under
  `\\?\GLOBALROOT\...` DosDevices aliases,
  `\\.\C:\...` and redirector server/share
  names are no longer refused on Windows
  while reserved/ADS/trailing names under
  those prefixes stay refused (closing the
  residual noted below); stored-credential
  verification retries a paste-artifact-
  cleaned username (BOM/zero-width/NBSP in a
  hand-edited or imported license record no
  longer locks out a valid serial, and an
  expired serial reports Expired, not Wrong);
  WAIT FOR WINDOW/PROCESS blank guards now
  treat collation-ignorable-only captions
  and disguised `.exe` spellings (`.e\u{AD}xe`,
  `..exe`) as blank instead of polling for a
  name nothing can match or matching every
  process. Residuals: the WAIT FOR WINDOW
  edit dialog still uses its own trim check
  (playback now errors clearly instead of
  hanging); WAIT FOR PROCESS regex warning
  lacks the stop-suppression variant; DOC-20,
  maintainer decisions, glyph/halftone
  oracle.

- Three more audit slices merged 2026-12-25
  (merged head 121f16a6, targeted green `-j1`:
  engine mangled/reserved/file_exists/
  if_clipboard 19/0, app cron 27/0): the
  settings-store write guard now shares the
  byte-wise Windows namespace-prefix parser
  with the macro-path guard, so legitimate
  save targets under `\\?\GLOBALROOT\...`,
  `\\.\C:\...` and `\\.\UNC\...` are no
  longer refused on Windows (server named
  `con`, drive colon read as ADS) while
  reserved/ADS/trailing-dot names under
  those prefixes stay refused, and the
  verdict no longer depends on the host OS;
  a OneTime crontab self-delete now removes
  the whole marked block including user
  comment/env lines preserved inside it
  (an orphaned `DISPLAY=:0` no longer leaks
  onto later user jobs; fingerprint bumped
  `cron9:` to `cron10:` so old blocks
  re-register); the IF FILE EXISTS DOS
  trailing-dot wildcard `*.` matches only
  extensionless names again (`archive.tar.`
  no longer counts). Residuals: the third
  copy of the mangled guard (compile output
  in app lib) still over-flags namespace
  prefixes on Windows; IF clipboard
  Contains is not canonical-Unicode
  equivalent (NFC vs NFD, needs an oracle);
  unterminated crontab block leaks by
  design; DOC-20, maintainer decisions,
  glyph/halftone oracle.

- Three more audit slices merged 2026-12-24
  (merged head 0519fb62, targeted green `-j1`:
  engine display_text/macro_path/recent/bounded
  61/0, ui dialog_text/display_name 14/0 Xvfb):
  display elision (`bounded_display_line/text`,
  `bounded_title_line`, licensing display name)
  never splits a grapheme cluster or a rendered
  escape at the cut (regional-indicator pairs,
  ZWJ/tag sequences, orphan combining marks at
  a middle-elision tail, truncated `\u{...}`);
  the Windows mangled-write guard parses
  `GLOBALROOT` prefixes (Mup/Lanman/WebDav
  server/share skipped like UNC, DosDevices
  aliases return to drive/UNC/device rules)
  without letting reserved/ADS/trailing-dot
  names through under them; Recent entries
  with trailing-separator spellings (`a.mcr/`,
  `a.mcr/.`) heal on load and record instead
  of holding a dead slot and defeating dedup.
  Residuals: verbatim (non-escape) cuts can
  still split a grapheme; the Path-based
  settings-store guard still over-flags exotic
  GLOBALROOT save targets on Windows;
  `save_recent_files` direct calls write
  verbatim (healed on next load); DOC-20,
  maintainer decisions, glyph/halftone oracle.

- Three more audit slices merged 2026-12-24
  (merged head d6b1337f, targeted green `-j1`:
  engine macro_path/display_text 28/0, app
  file_assoc 26/0, ui file_drop 27/0 Xvfb):
  the Windows mangled-write guard now parses
  device/extended namespace prefixes
  (`\\.\`, `\\?\`, UNC server/share inside
  them, mixed separators) so ordinary targets
  under `\\.\C:\...` are no longer refused
  while device names under `\\.\UNC\...` and
  `\\.\Volume{...}\` no longer slip through;
  double-delivered file-drop gestures no
  longer double-count overflow past the queue
  bound and `./a.mcr` vs `a.mcr` de-duplicates
  in the drop queue; `mimeapps.list` merging
  drops lines GKeyFile would reject wholesale
  (NBSP/em-space/U+2028/VT padding, ASCII
  control in group names, invalid locale
  charset in localised keys) instead of
  preserving them verbatim and silently
  losing the registered default. Residuals:
  display elide can split an escape/combining
  sequence at the cut (cosmetic); exotic
  `\\?\GLOBALROOT\...` server/share may be
  over-flagged; file-drop overflow memory is
  capped at 4096 rejected paths; no
  unregister API for the Linux association;
  DOC-20, maintainer decisions,
  glyph/halftone oracle.

- Three more audit slices merged 2026-12-24
  (merged head 510102b5, targeted green `-j1`:
  app compile bin 28/0, ui open_documents 18/0
  Xvfb; slice macOS engine cross-check
  aarch64-apple-darwin pass incl. tests): the
  dead macOS `run_tool` wrapper is removed
  (no caller on any cfg; the bounded-wait
  contract doc moved to `run_tool_stoppable`,
  no other dead helper proven in that file);
  compile CLI `--abortkey`/`--pausekey` now
  accept `KeyCode0` (every zero tail) and
  `none` as the unbound spelling instead of
  reporting them unrecognised, key/mod errors
  name the actual flag, i32-overflow values
  read out-of-range, and whitespace-only
  values ask for a non-empty value; the macOS
  open-documents queue audited clean (caps,
  order, duplicate/overflow accounting and
  URL filename identity pinned by 4 new
  tests, no behaviour change). Residuals:
  culture-ignorable `KeyCode0` variants still
  unrecognised in the CLI (verbatim prefix
  only, matching the edit dialog); empty
  bool-flag value wording; open-documents
  drain-then-handle refusal shape unproven
  without a real GUI probe; DOC-20,
  maintainer decisions, glyph/halftone
  oracle.
- Three more audit slices merged 2026-12-24
  (merged head ec6de2f1, targeted green `-j1`:
  app scheduler 190/0, app cli 35/0, engine
  backends 307/0 +23 ignored; macOS engine
  cross-check pass): the schtasks drift probe
  now flags a foreign trigger RandomDelay and
  trigger ExecutionTimeLimit, and a settings
  ExecutionTimeLimit other than the documented
  72h default (equivalent spellings read
  current, disabled still wins); the dead
  MacOsPlaybackHost latch factory is removed
  (no production caller on any target, latch
  unreachable through the trait object, every
  real playback path builds its own host); GUI
  entry no longer silently swallows
  -h/--help/-V/--version after a switch with
  no macro file (usage error instead of an
  empty GUI), while info flags after a .mcr
  stay ignored as pinned. The probe-rotation
  ceiling test timings were scaled up after
  parallel test load flaked it twice in-suite
  (rig margin, not product). Residuals:
  schtasks PT72H materialisation and settings
  limit absence trusted per docs, not real
  Windows (DOC-20); dead run_tool wrapper in
  the macOS backend; --abortkey KeyCode0
  message wording; maintainer decisions,
  glyph/halftone oracle.
- Three more audit slices merged 2026-12-24
  (merged head 8fb7804a, targeted green `-j1`:
  engine flow_edges 59/0, engine vk_by_key_name
  2/0, app scheduler 189/0): the red flow_edges
  breakpoint pin was a rig latch, not product —
  the test host's stop flag never reset on
  restart, suppressing the second run; the pin
  now clears it and counts stop dispatches in
  both runs. Key aliases (PgUp/PgDn/Ins/Del/
  Backspace/CapsLock/ScrollLock/Esc/Spacebar/
  bare modifiers) now live in the shared
  `vk_by_key_name` table, so the edit dialog
  and `--abortkey`/`--pausekey` accept what
  `.mcr` loading already accepted, canonical
  save/display unchanged. The schtasks drift
  probe now flags a foreign EndBoundary on
  recurring tasks and a repetition Duration on
  hourly ones (the app never writes either, so
  presence is foreign and self-created XML
  cannot false-drift); a OneTime end at/before
  its start is drift, a later end is left alone
  so a fired task never re-registers. Residuals:
  schtasks RandomDelay/ExecutionTimeLimit probe,
  dead MacOsPlaybackHost latch factory, DOC-20,
  maintainer decisions, glyph/halftone oracle.
- Three more audit slices merged 2026-12-24
  (merged head 0636e7b1, targeted green `-j1`:
  engine playback 88/0, engine command_parsers
  15/0, app schtasks 17/0), rotating to less-mined
  areas: loading the next macro no longer blocks
  forever on a run paused inside REPEAT or wipes
  its live loop counter — the snapshot is pending
  until the next start promotes it, and resume
  finishes the old macro intact; Keyboard lines
  accept the key names the app itself displays
  (PgUp/PgDn/Ins/Del) plus Backspace/CapsLock/
  ScrollLock/Esc/Spacebar/bare modifiers instead
  of silently loading key 0 and losing intent on
  save; the Windows schtasks drift probe now
  date-checks a recurring StartBoundary, so a
  dormant future-dated task no longer reads
  Applied and an early boundary heals. Residuals:
  flow_edges breakpoint rig test red on base
  (test latch, not product), key aliases not yet
  in the edit-dialog/abortkey name path, schtasks
  EndBoundary/Duration probe, DOC-20, maintainer
  decisions, glyph/halftone oracle.
- Three more audit slices merged 2026-12-24
  (merged head c635b137, targeted green `-j1`:
  engine recording 92/0, engine clipboard
  145/0 +8 X11-ignored, app first_run 23/0):
  a key pressed unseen during pause (or before
  start) and held through resume no longer
  marks its first auto-repeat Fresh — the first
  press of each key after the gate reopens
  stays unmarked until the feed resolves it;
  shared-modifier re-press and disarmed-first-
  press shapes are proven identical-list
  mirrors, pinned with doc. Scheduler FirstRun
  enclosures (bracket/brace/angle/quote) no
  longer detach weak day-month fragments and
  bare ordinals from surrounding date context
  (weekday/label before, weekday/time after),
  and more date/moment labels (starts/begins/
  scheduled for/next run/expiry and kin) are
  recognised; enclosed weak day-month behind
  generic junk, bare ordinals and generic
  labels stay applied as version/ranking
  mirrors. Linux X11 clipboard counter
  suppresses a slow identical-text takeover
  stamped with the anchor's exact assertion
  millisecond (trigger-time TIMESTAMP) and
  earns it a strike, and a manager takeover
  now earns a preserver strike so its later
  identical re-assertion after release is
  suppressed; fresh-TIMESTAMP strike-free
  preservers and text-only identical copies
  in grace/after-death/strike shapes remain
  verbatim mirrors. Residuals: caller-signal
  needs for shared-modifier/disarm trim,
  FirstRun generic-junk mirrors, clipboard
  fresh-TIMESTAMP/text-only mirrors, DOC-20,
  maintainer decisions, glyph/halftone
  oracle.
- Three more audit slices merged 2026-12-24
  (merged head e3dc2a88, targeted green `-j1`:
  engine recording 89/0, engine clipboard
  143/0 +7 X11-ignored, app first_run 22/0):
  the Recorder now marks each recorded press
  row Fresh (release seen since the last down)
  or Repeat (down-on-down) from its own input
  feed, so a genuine trigger re-press separated
  only by delay/move/modifier rows survives the
  pause/stop trim while held auto-repeat still
  trims; unmarked/identity-unknown keeps the
  legacy list-only trim and `.mcr` output is
  unchanged. Scheduler FirstRun also rejects
  year-bearing weak fragments quoted in matched
  `{}`/`<>` behind junk, near and far (incl.
  `Vec<209906>`); quoted day-month, bare year,
  template, comma-pair and mismatched quotes
  stay applied. Linux X11 clipboard counter
  suppresses a slow strike-free identical-text
  takeover whose TIMESTAMP equals the anchor's
  acquisition millisecond (preserved acquisition
  time) and earns it a strike; no-TIMESTAMP,
  zero, differing or same-ms values stay
  no-evidence and count. Residuals: shared-
  modifier re-press keeps only its bare press,
  a key held through pause can mark its first
  post-resume repeat Fresh, disarming the
  hotkey mid-session breaks the first-exact-
  press assumption; bracketed/quoted day-month
  behind junk, bare ordinals and generic labels
  stay indistinguishable; text-only identical
  copies still suppress in grace/after-death/
  strike shapes and a fresh-timestamp preserver
  still counts; DOC-20, maintainer decisions,
  glyph/halftone oracle.
- Three more audit slices merged 2026-12-24
  (merged head b531a08d, targeted green `-j1`:
  engine recording 87/0, engine clipboard
  141/0, app first_run 21/0): a genuine
  re-press of the recording trigger separated
  only by delay/move/modifier rows is proven
  indistinguishable from auto-repeat (every
  candidate signal has an identical-list
  mirror; trim-miss is worse than trim-extra),
  pinned with doc — separating it needs the
  backend to mark the trigger's recorded row
  or flag repeat presses. Scheduler FirstRun
  now also rejects year-bearing bracketed weak
  fragments, ordinal date forms and weak dates
  behind moment labels (when/due/deadline and
  localized equivalents), near and far;
  bracketed day-month behind generic junk,
  bare ordinals and generic/component labels
  stay applied as indistinguishable from
  versions/rankings/rooms. Linux X11 clipboard
  counter counts an identical-text assertion
  in grace / after owner death / from a
  strike pid when rich formats prove a real
  change (text/html bytes differ from the
  anchor, or an image target the anchor never
  offered); subset/byte-identical rich formats
  stay suppressed and a slow identical
  takeover by a strike-free pid still counts.
  Residuals: trigger re-press trim (needs
  backend row marking), FirstRun bracketed
  day-month / bare ordinal / generic labels /
  {}<>-quoted forms behind junk, clipboard
  text-only identical copies suppressed and
  strike-free slow takeover counted, DOC-20,
  maintainer decisions, glyph/halftone oracle.
- Three more audit slices merged 2026-12-24
  (merged head ae0aa2ea, targeted green `-j1`:
  engine recording 86/0, engine clipboard
  140/0, app first_run 20/0): recording trim now
  receives the identified pause/stop chord from
  settings, so genuine keys queued after the
  trigger are kept and only the exact chord
  (auto-repeat, drained release, partnerless
  chord modifiers) is trimmed; identity known but
  unmatched trims nothing, unknown identity keeps
  the legacy list-only behaviour. Scheduler
  FirstRun weak/invalid fragments detached from
  junk with trailing date context (weekday, clear
  time, zone for compact/year forms) are now
  rejected near and far instead of silently
  falling back while reporting Applied; bare
  invalid compact forms and weak dates behind
  generic junk stay applied as indistinguishable
  from identifiers/versions. Linux X11 clipboard
  counter suppresses a slow identical-text
  takeover by a pid already carrying a preserver
  strike (and earns the next strike), while
  identical text from a strike-free pid still
  counts. Residuals: genuine re-press of the
  trigger key separated only by delay/move rows
  reads as auto-repeat, FirstRun label words
  outside the known list / ordinal / bracketed
  weak fragments still fall back, slow identical
  takeover by a strike-free pid still counts and
  genuine identical copies in grace / after owner
  death / from a strike pid stay suppressed,
  DOC-20, maintainer decisions, glyph/halftone
  oracle.
- Three more audit slices merged 2026-12-24
  (merged head 43314ae0, targeted green `-j1`:
  engine clipboard 139/0, engine recording
  85/0, app first_run 19/0): a modifier-only
  pause/stop trigger buried behind drained
  delay/mouse-move rows is now trimmed (unmatched
  downs, balanced taps, interleaved two-modifier
  and auto-repeat cases) instead of stranding a
  modifier that chords the next genuine input;
  scheduler FirstRun weak dates behind a whole-word
  date label (incl. glued labels, near and far) and
  stated-but-invalid dates under a date context are
  now rejected instead of silently falling back
  while reporting Applied, weak dates behind
  generic junk stay applied as indistinguishable
  from identifiers/versions; Linux X11 clipboard
  counter fingerprints the anchored owner's text so
  a slow identical-text preserve after owner death
  is suppressed past the grace window and a
  different-text copy inside grace counts.
  Residuals: genuine key queued after the trigger
  still eaten as the tail-most key (list-only trim
  cannot distinguish; needs trigger-chord identity
  plumbed from settings), weak FirstRun behind
  generic junk / bare invalid compact forms still
  fall back, slow immediate identical-text takeover
  while the owner lives still counts and genuine
  identical-text copies inside grace / after owner
  death stay suppressed, DOC-20, maintainer
  decisions, glyph/halftone oracle.
- Three more audit slices merged 2026-12-24
  (merged head 799f03fc, targeted green `-j1`:
  engine clipboard 137/0, engine recording
  84/0, app first_run 18/0): pausing/stopping
  no longer leaves the trigger chord behind
  when queued delay/mouse-move rows drain in
  after the trigger main key and push it out
  of the trim window (buried tap and held
  auto-repeat presses also trimmed; genuine
  holder/chord/click/wheel preserved, a
  non-input command still blocks the scan);
  scheduler FirstRun weak dates (space
  year-month, day-month both <=12, compact
  yyyyMM) behind a full-length weekday name
  glued to junk are now rejected near and
  far instead of silently falling back while
  reporting Applied, short glued weekday
  names and legacy garbage still apply;
  Linux X11 clipboard counter suppresses
  unclaimed clipboard-preserver takeovers
  (500ms grace after owner-gone/counted
  assertion, learned preserver pids, slow
  CLIPBOARD_MANAGER claim un-counts an
  unexposed takeover) while same-owner
  same-text re-copies still count. Residuals:
  genuine key queued after the trigger is
  eaten as the tail-most key, modifier-only
  trigger buried behind move rows, weak
  FirstRun glued to generic junk / invalid
  space month / label forms still fall back,
  preserver slower than grace and unlearned
  still counts and a genuine other-owner
  copy inside grace is suppressed, DOC-20,
  maintainer decisions, glyph/halftone
  oracle.
- Three more audit slices merged 2026-12-24
  (merged head c4b216a3, targeted green `-j1`:
  engine clipboard 130/0, engine recording
  83/0, app first_run 18/0): pausing/stopping
  with only the trigger recorded no longer
  leaves orphan DELAY rows or a chord modifier
  stranded behind delay/move rows (synthesized
  tap / Ctrl+A on resume); scheduler FirstRun
  dates stated past the 8192-byte/160-byte
  leading-scan bounds are now rejected by a
  linear far sweep instead of silently falling
  back while reporting Applied, legacy garbage
  still applies; Linux X11 clipboard gained a
  real change counter (XFixes selection events
  with clipboard-manager takeover suppression
  by window/pid) so same-text copies during
  TYPE TEXT are detected there too, XWayland/
  Wayland stay counter-less. Residuals:
  clipboard check-to-act gaps, manager without
  CLIPBOARD_MANAGER claim, trigger main-key
  outside the trim window, weakly-incomplete
  FirstRun glued to junk, DOC-20, maintainer
  decisions, glyph/halftone oracle.
- Three more audit slices merged 2026-12-24
  (merged head 8333fa77, targeted green `-j1`:
  engine clipboard 122/0, engine recording
  81/0, app first_run 17/0): pausing/stopping
  when the strip click is the only recorded
  command no longer leaves an orphan mouse-down
  (or a synthesized click on resume/stop) - the
  mouse trim reaches index 0 and recognises a
  raw double-click press; TYPE TEXT adopts a
  copy landing between its clipboard clear,
  write and paste as the new snapshot instead
  of overwriting it or pasting it into the
  target, and pastes nothing (with a warning)
  if the clipboard keeps changing; scheduler
  FirstRun scan bounds (8192-byte junk window,
  160-byte statement) are pinned as deliberate
  and dense junk inside the bound no longer
  costs seconds per validate. Residuals:
  check-to-act clipboard gaps without an atomic
  conditional clear/write, same-text copy on
  counter-less backends (Linux), DELAY left by
  a strip-click-only pause, chord modifier
  outside the trim scan window, FirstRun date
  after 8192 bytes of junk still falls back,
  DOC-20, maintainer decisions,
  glyph/halftone oracle.
- Three more audit slices merged 2026-12-24
  (merged head f03366e9, targeted green `-j1`:
  engine clipboard 119/0, engine recording
  79/0, app first_run 16/0; slice cross-checks
  windows/macos engine pass): pausing/stopping
  when only the trigger chord has been recorded
  no longer leaves the chord in the macro as a
  synthesized tap - the trim reaches index 0 on
  short lists and drops an index-0 modifier only
  when no genuine content survives; TYPE TEXT
  detects a same-text or rich-format copy made
  during the clipboard dance via a host change
  counter (Windows sequence number, macOS
  pasteboard change count; own clear/write
  re-baseline so they never false-positive,
  counter-less backends keep the text-only
  checks); scheduler FirstRun rejects dates
  glued to identifier junk or behind up to
  8192 bytes of leading junk instead of silently
  falling back while reporting Applied, legacy
  garbage still applies. Residuals: mouse
  analogue of the chord-only pause (strip Pause
  click as the only command), chord modifier
  outside the trim scan window behind many
  delay/move rows, Linux clipboard has no safe
  change counter (X11 owner-id false-positives
  under clipboard managers, Wayland portal has
  none) so same-text copies stay undetected
  there, copy between clipboard clear and write
  still overwritten, FirstRun statement after
  8192 bytes of junk or over 160 bytes itself
  still falls back (anti-DoS bound), DOC-20,
  maintainer decisions, glyph/halftone oracle.
- Three more audit slices merged 2026-12-24
  (merged head c19610ab, targeted green `-j1`:
  engine clipboard 115/0, app first_run 15/0,
  ui record/modal 7/0 Xvfb): the two ui record
  tests failing on base were stale, not a bug -
  pause-held pairing appends synthesized
  releases so macros no longer end in orphan
  downs; tests now pin exact sequences and the
  trim actually runs; TYPE TEXT keeps a copy
  made during the snapshot pause (baseline text
  read before the snapshot, re-check before
  clear, re-snapshot up to 3x on positive
  evidence of change, stop aborts before
  clear); scheduler FirstRun rejects complete
  or strongly-incomplete dates behind leading
  junk and weekday names in many languages
  instead of silently falling back while
  reporting Applied, legacy garbage still
  applies. Residuals: same-text/rich-format
  clipboard changes and the final re-read-to-
  clear gap need a host change-counter;
  identifier-shaped junk glued to a date and
  >160-byte junk still fall back; pause with
  only the trigger chord recorded keeps the
  chord as a tap; DOC-20, maintainer
  decisions, glyph/halftone oracle.
- Three more audit slices merged 2026-12-24
  (merged head 28fc96f7, targeted green `-j1`:
  engine lib clipboard+csharp 194/0, ui
  modal_suspend 5/0 Xvfb): RUN CSHARP's
  throwaway nuget.config now also clears
  inherited audit sources and package-source
  mapping and re-enables automatic restore
  (an inherited audit source was still
  contacted over the network; the project
  declares no package references), and
  temp-tree removal clears read-only flags
  between retries so the in-project package
  cache no longer strands the project on
  Windows; recording stop/pause chords keep
  modal-suspend ownership - a modal opened
  mid-recording no longer kills the stop
  chord for good or arms PLAY/STEP over the
  strip, and recording started under a modal
  arms nothing until the last resume;
  TYPE TEXT clipboard restore no longer
  overwrites a copy the user made during the
  dance - a determinably changed text channel
  keeps the newer copy and warns once.
  Residuals: copy made in the snapshot pause
  before clear, newer copy identical to the
  typed text / non-text copy / restore-time
  read failure still undetectable, text-only
  backend rich-format fidelity, record-start
  vs modal-suspend thread race, two ui
  record tests failing identically on base
  (pause_toggle_hotkey_trims_key_event,
  stop_while_paused_keeps_last_recorded_commands),
  DOC-20, maintainer decisions,
  glyph/halftone oracle.
- Three more audit slices merged 2026-12-24
  (merged head aff3a48e, targeted green `-j1`:
  engine lib wait/modal/park/restore 43/0,
  app first_run 14/0, ui modal_suspend 2/0
  Xvfb): playback chords stay down under modal
  suspend (depth-counted engine gate mirrored
  from the UI; WAIT FOR USER tail, start and
  stopped-strip restore no longer re-arm
  abort/pause under a dialog) and a stop
  landing inside the resume callback or the
  re-arm itself tears the chords back down
  instead of reviving the aborted macro;
  screen-search cursor park now lands on a
  real monitor - a park target in a
  multi-monitor dead zone moves to the nearest
  on-monitor point outside the region, so the
  OS no longer clamps it to an edge the
  restore gate mistakes for a user move (stop
  during monitor enumeration parks/captures
  nothing); and scheduler FirstRun rejects
  incomplete, trailing-junk and non-English
  month-name date spellings (incl. CJK and
  Vietnamese forms) instead of silently
  falling back while reporting Applied, with
  a length guard fixing a panic on 5-6 char
  digit-led values in the apply path.
  Residuals: stop after the tail's final
  re-check is Finished-handler territory,
  modal suspend still ends the 2ms timer
  resolution until next start and drops the
  WAIT resume chord, backends that cannot
  enumerate monitors keep the old park,
  full-cover regions park in-region,
  FirstRun month names beyond the listed
  languages / non-English weekdays / leading
  junk keep the garbage fallback, DOC-20,
  maintainer decisions, glyph/halftone oracle.
- Three more audit slices merged 2026-12-24
  (merged head e6e99e52, targeted green `-j1`:
  engine lib wait_for_user/cursor/screen-stop
  41/0, app scheduler 177/0): WAIT FOR USER
  resume tail no longer re-arms playback chords,
  calls the host resume callback or flashes
  "Playing..." when stop landed during the wait
  (a revived pause chord could restart the
  aborted macro; Finished handlers own the
  stopped-strip restore); screen-search cursor
  restore after capture is no longer
  unconditional after abort - unparked searches
  inject no warp back over the user's own move,
  parked searches restore only while the cursor
  still sits at the (possibly OS-clamped) park
  spot; and FirstRun fractions beyond 9 digits
  are pinned as truncated, not rejected (error
  <1ns, never rounds across a second or moves
  the day consumers read; rejecting would break
  legacy entries that apply on the right day).
  Residuals: check-then-act race between the
  resume gate and re-arm, modal-suspend tail
  re-arm under a modal, portal cursor query
  cannot see physical moves (parked restore
  still runs there), park target in a monitor
  dead zone leaves the cursor at the clamped
  edge, DOC-20, maintainer decisions,
  glyph/halftone oracle.
- Three more audit slices merged 2026-12-24
  (merged head 73601317, targeted green `-j1`:
  engine lib screen/prompt/wait filters 128/0
  +1 ignored, app scheduler 176/0): screen
  search re-checks stop after each blocking
  host query (cursor pos, monitor rects,
  capture, needle cache hit), so an abort
  mid-query starts no park/capture/portal
  consent or dead-zone enumeration; prompt/wait
  commands gained entry stop gates — PAUSE
  PLAYBACK no longer blocks on a terminal Enter
  prompt after abort, BREAKPOINT does not
  re-run the host stop path, WAIT FOR USER
  claims no bracket and arms no watch/chords
  when already stopped (MESSAGE BOX/IF MESSAGE
  were already gated, now pinned); and
  scheduler FirstRun time-of-day spellings that
  plainly state a time (signed/compact/
  separator-variant/AM-PM-dotted/zone forms,
  leap-second 60) are rejected instead of
  silently falling back to a wrong start, with
  valid legacy entries still applying/prefilling.
  Residuals: WAIT resume tail still re-arms
  chords + flashes "Playing..." when the bracket
  was claimed before stop, cursor restore after
  capture stays unconditional, fraction >9
  digits truncates, DOC-20, maintainer
  decisions, glyph/halftone oracle.
- Three more audit slices merged 2026-12-24
  (merged head 6bb0c40d, targeted green `-j1`:
  engine lib repeat+clipboard 111/0, ui
  restore_payload_rows/delete_undo_clones 6/0
  Xvfb): REPEAT random count gained the entry
  stop gate its prompt/clipboard siblings had —
  an aborted command shows no invalid-upper-limit
  dialog and does not draw/rewrite the count;
  TYPE TEXT/DATE/ENVIRONMENT + PASTE re-check
  stop after the blocking suspend/clear host
  calls and per key during suspended-key restore
  (incl. Drop), so no paste modifier or restored
  key is pressed fresh after abort, restore-fail
  warnings keep their dedup slot, and a stopped
  clear restores the clipboard snapshot instead
  of running the text producer; and undo clone
  fallback retries with the snapshot row's own
  fields when the logged field snapshot does not
  read back, keeping the exact row at its index
  instead of dropping the slot. Residuals: slot
  still drops if neither field set reads back,
  transforming fields (resolved REPEAT count,
  prompted SET CLIPBOARD text) normalize on
  restore, DOC-20, maintainer decisions,
  glyph/halftone oracle.
- Three more audit slices merged 2026-12-24
  (merged head 64f2e1e1, targeted green `-j1`:
  engine lib keyboard/repeat-clipboard/window
  stop 7/0; window slice cross-check Windows +
  macOS pass): KEYBOARD gained the missing entry
  stop gate — no fresh KeyDown/KeyPress injection,
  phantom held-input entry or pause after abort,
  while KeyUp still releases a key pressed before
  the stop; REPEAT clipboard-count now skips the
  read when already stopped and re-checks after a
  blocking read, so an aborted command queues no
  warning, burns no one-shot dedup slot and does
  not rewrite the repeat count; and window
  commands (CLOSE/SWITCH/MOVE, IF/WAIT FOR WINDOW)
  re-check stop after regex warnings and backend
  enumeration/legs, suppressing backend warnings
  and invalid-pattern dialogs after abort with
  dedup slots kept. Residuals: REPEAT random
  upper-limit dialog has no entry stop check,
  undo slot still lost when field readback
  mismatches, Windows/macOS window arms
  cross-checked only (DOC-20), maintainer
  decisions, glyph/halftone oracle.
- Three more audit slices merged 2026-12-24
  (merged head 86b68cc8, targeted green `-j1`:
  engine lib delete/copy-stop + mouse_relative
  5/0, ui lib undo/redo 68/0): DELETE/COPY
  FILE failures after a stop lands mid-command
  (stat/remove/writer/metadata) stay silent
  instead of popping the aborted command's
  error dialog, and the directory-symlink
  fallback no longer runs after abort; MOUSE
  gained the missing stop gates — no move,
  click or unknown-cursor warning (and no
  burned one-shot dedup slot) after abort;
  and undo snapshot slots whose line does not
  parse back (multiline COPY FILE filename)
  now clone from a fresh row plus the logged
  field snapshot, with neighbours keeping
  their own original indices if a slot still
  cannot clone. Residuals: KeyboardCommand
  entry stop gate, REPEAT clipboard-count /
  window-backend warnings after stop, undo
  slot still lost when field readback
  mismatches, Windows arms unverified
  (DOC-20), maintainer decisions,
  glyph/halftone oracle.
- Three more audit slices merged 2026-12-24
  (merged head cffe2f37, targeted green `-j1`:
  app lib crafted_hourly 3/0, engine lib
  run_csharp 3/0, ui lib undo/redo/
  restore/adopt 70/0 Xvfb): crafted hourly
  intervals past each backend's exact ceiling
  (cron/schtasks >1439 minutes, launchd past
  i32::MAX seconds) are rejected with a clear
  failure instead of clamping/approximating
  while reporting Applied (exact large launchd
  intervals still install); a stop landing
  during RUN CSHARP probe/build/run waits no
  longer surfaces the aborted command's
  failure dialog (real failures without stop
  still surface); and undo restore never
  re-parses the joined payload — empty or
  field-mismatched snapshots restore exact
  cloned rows or nothing, and a stale
  recording-adopt index recovers the exact
  recorded rows instead of inventing rows from
  multiline operands. Residuals: DELETE FILE /
  REPEAT clipboard-count / mouse-cursor /
  window-backend warnings after stop, launchd
  near-max StartInterval unverified on a real
  Mac, clone-fail undo slots are skipped,
  DOC-20, maintainer decisions, glyph/halftone
  oracle.
- Three more audit slices merged 2026-12-24
  (merged head a4cdfb0d, targeted green `-j1`:
  app lib first_run 11/0, engine lib
  stays_silent 2/0, ui lib undo 57/0 Xvfb):
  textual/month-name, ISO week/ordinal and
  mixed-separator FirstRun dates are rejected
  with a clear failure instead of falling back
  to now+5min or an unbounded recurrence while
  reporting Applied (empty/non-date garbage
  keep the fallback); a stop landing during
  OPEN URL / OPEN FILE / Linux shutdown/lock /
  macOS VPN waits no longer surfaces an error
  dialog or warning for the aborted command
  (real failures without stop still surface);
  and undo snapshot slots that cannot restore
  as the exact object are cloned per-row with
  their field snapshot instead of re-parsing
  the joined payload, so multiline filenames
  no longer invent rows and dormant chords
  survive. Residuals: non-English month names
  and incomplete/trailing-junk FirstRun keep
  the garbage fallback, Windows modal-backend
  warnings after stop, macOS arms not run on
  a real Mac, empty/mismatched undo snapshots
  keep the joined re-parse, DOC-20, maintainer
  decisions, glyph/halftone oracle.
- Three more audit slices merged 2026-12-24
  (merged head 1929ce65, targeted green `-j1`:
  app lib first_run/payload_name_kind 11/0,
  ui lib undo/redo 63/0 Xvfb; slice Windows
  cross-check pass): non-ISO and near-ISO
  date-shaped FirstRun values (slash/dot/
  compact, lowercase t, comma fraction, AM/PM,
  malformed zone) are now rejected with a clear
  failure instead of silently falling back to
  now+5min or an unbounded recurrence while
  reporting Applied; add/delete/replace undo
  restores the exact row objects from a strong
  snapshot instead of re-parsing the joined
  payload, so multiline filenames no longer
  invent rows and guard-skipped dormant fields
  (WAIT FOR USER chord) survive; and Windows
  device-namespace spellings classify like the
  canonical name — only the exact verbatim
  prefix skips trailing-dot/space folding,
  while alternate-stream suffixes fold even
  under verbatim (Linux/macOS stay exact).
  Residuals: textual/month-name, week/ordinal
  and mixed-separator FirstRun dates keep the
  garbage fallback, undo fallback re-parse when
  the snapshot row is already in the document,
  8.3 short-name pack spelling needs a
  filesystem lookup, Windows paths not yet run
  on a real machine, DOC-20, maintainer
  decisions, glyph/halftone oracle.
- Three more audit slices merged 2026-12-24
  (merged head 5c6352a3, targeted green `-j1`:
  app lib firstrun/pack-name 5/0, ui lib
  undo 31/0 + dormant-state 4/0 Xvfb; slice
  Windows cross-check pass): a crafted
  ISO-shaped FirstRun date that does not exist
  (30 Feb, month 13, hour 25, offset past
  ±14:00) is rejected with a clear failure on
  every scheduler backend instead of silently
  falling back to now+5min or an unbounded
  recurrence while reporting Applied (empty and
  non-date garbage keep the deliberate fallback;
  a stale registration warns instead of
  gate-skipping silently); bulk/delete/replace/
  add undo now restores the exact editor row
  state from a field snapshot instead of
  re-parsing the serialized line, so a DELAY
  row's dormant randomize tail and a non-wheel
  MOUSE row's wheel delta survive undo/redo;
  and Windows trailing-dot/space and
  alternate-stream spellings of `.mcr`/
  `.mcrpack` names classify like the canonical
  name on both --play and the runner (verbatim
  `\\?\` paths and Linux/macOS stay exact).
  Residuals: nonexistent dates in non-ISO
  formats keep the garbage fallback, rows
  without dialog fields still restore by
  re-parse, `\\.\` device-namespace pack
  spelling unhandled, Windows paths not yet
  run on a real machine, DOC-20, maintainer
  decisions, glyph/halftone oracle.
- Three more audit slices merged 2026-12-24
  (merged head 62ab258d, targeted green `-j1`:
  engine lib clipboard 18/0, app lib scheduler
  crafted/garbage 3/0, ui lib paste/delete/cut
  5/0 Xvfb): a stop landing mid-read no longer
  queues IF CLIPBOARD oversize/read-failed or
  INCREMENT CLIPBOARD not-an-integer warnings
  for the aborted command; a crafted hourly
  interval of zero or negative minutes is
  rejected with a clear failure on every
  backend instead of silently firing every
  minute while reporting Applied (an existing
  every-minute registration now warns at
  apply_all instead of gate-skipping silently);
  and pasting identical rows over their own
  contiguous selection is a no-change edit
  instead of logging a phantom undo step and
  truncating the redo tail. Residuals: very
  large hourly intervals still differ per
  backend (cron fails, schtasks clamps, launchd
  approximates), a nonexistent FirstRun date
  still falls back instead of rejecting, an
  old every-minute registration is warned about
  but not auto-removed, DOC-20, maintainer
  decisions, glyph/halftone oracle.
- Three more audit slices merged 2026-12-24
  (merged head c88fd1bf, targeted green `-j1`:
  engine lib copy/delete 10/0, app lib cli
  35/0, ui lib bulk/undo/redo 52/0 Xvfb):
  bulk delay/coordinate edits are now one
  undo step and invalidate redo (previously
  Ctrl+Z skipped past them and undid an
  earlier insert, and a stale redo could
  remove a just-edited row; no-change bulk
  edits log nothing); COPY FILE has the same
  entry stop gate as DELETE/OPEN, so a stop
  landing before it no longer surfaces a
  copy error for a copy that never ran; and
  a leading-dot `.mcrpack`/`.MCRPACK` name
  is a pack under `--play` like the runner
  instead of plain text with trailer ignored.
  Residuals: bulk-undo row re-parse leniency
  (same as delete-undo), Windows
  trailing-dot/space pack spelling and
  mangled-destination stop path not yet run
  on a real machine, DOC-20, maintainer
  decisions, glyph/halftone oracle.
- Three more audit slices merged 2026-12-24
  (merged head 20f41d01, targeted green `-j1`:
  engine lib recording+mangled 79/0, ui lib
  failure_log 3/0 Xvfb): a mouse holder
  released during pause and never re-pressed
  now pairs at stop (release on the pinned
  side at the current position, stop-from-pause
  and drag included; double-click/side-button
  codes never synthesise), closing the last
  holder-orphan residual; save/copy and every
  atomic writer (JSON stores, UI guarded save)
  now refuse Windows-mangled names beyond
  reserved devices (ADS colon, trailing
  space/dot per component, spelling and
  symlink-resolved target) instead of reporting
  success for a stripped name or alternate
  stream, Linux/macOS verbatim; and the
  fallback-prompt diagnostic log never writes
  through a symlink/hardlink/FIFO/device at
  its app-chosen path (rotation no longer
  truncates a linked user file, open no longer
  blocks on a FIFO, new/tightened mode 0600).
  Other write paths audited clean (stores,
  scheduler, file association, autostart,
  RUN CSHARP temp, locks, trial marker).
  Residuals: moves recorded after resume still
  play as drag when the holder was released
  during pause (indistinguishable from
  held-through, now bounded by the stop
  release), Windows refusal paths not yet
  executed on a real machine, a regular-to-FIFO
  swap race on the log path, DOC-20, maintainer
  decisions, glyph/halftone oracle.
- Three more audit slices merged 2026-12-24
  (merged head e0bc60b9, targeted green `-j1`:
  engine lib recording/reserved/mangled 90/0,
  app lib compile/reserved/mangled 35/0, slice
  ui guarded 12/0 Xvfb + Windows cross-check):
  a modifier holder (sided, generic 16/17/18,
  Win/Cmd 91/92) with a recorded partner
  released during pause now pairs on the next
  press instead of orphaning its down and
  chording everything after it at playback, a
  pause-held key never re-pressed pairs at
  stop, and the pause/stop trimmer removes
  generic/Win trigger chords whole; saving a
  macro (and every atomic writer: copy, JSON
  stores) as a reserved Windows device name is
  refused on Windows via a shared engine
  helper instead of writing to a device, with
  Linux/macOS names untouched; and COPY FILE /
  DELETE FILE targets that Windows would
  silently mangle (reserved stem, ADS colon,
  trailing space/dot) are refused with a clear
  error, read paths deliberately unguarded.
  Residuals: commands between resume and
  re-press still chorded by a holder released
  during pause (indistinguishable from
  held-through), mouse holder released during
  pause and never re-pressed still orphans at
  stop, mangled-name refusal beyond compile
  still open for save/copy, Windows refusal
  paths not yet executed on a real machine,
  DOC-20, maintainer decisions, glyph/halftone
  oracle.
- Three more audit slices merged 2026-12-24
  (merged head c9471af, targeted green `-j1`:
  engine lib recording 73/0, app lib compile
  2/0, Windows cross-check EXIT=0): compile
  output names that are reserved Windows device
  names (CON/PRN/AUX/NUL/CONIN$/CONOUT$/COM1-9/
  LPT1-9 plus superscript COM/LPT 1-3, any path
  component, with or without extension) are now
  refused like the silently-mangled names
  instead of reporting success for a write to a
  device; a non-modifier key holder released
  during pause no longer orphans its recorded
  down (the first press after resume synthesizes
  the missing up, which also normalises the
  first held-through auto-repeat without changing
  its down count); and generic Shift/Ctrl/Alt
  (VK 16/17/18) count as chord modifiers across
  recording filter toggles, since the Windows
  hook forwards injected VKs verbatim and
  playback sends 17/18 verbatim, so they really
  can reach the recorder. Residuals: modifier
  holder with a recorded partner released during
  pause still orphans, a key released during
  pause and never re-pressed stays an orphan
  down, the pause/stop trimmer stays sided-only
  for synthetic generic trigger chords, other
  file-write paths (e.g. saving a macro as a
  reserved name) are not yet guarded, Windows
  reject paths not yet executed on a real
  machine, DOC-20, maintainer decisions,
  glyph/halftone oracle.
- Three more audit slices merged 2026-12-24
  (merged head 69d2206, targeted green `-j1`:
  engine lib recording 71/0, app compile
  33+1/0, Windows cross-check EXIT=0):
  modifier-only chords and Win/Command
  (VK 91/92) now stay whole across recording
  filter toggles like ordinary chords — a
  second modifier counts as the chord partner
  and Win/Cmd is a chord modifier, so no bare
  modifier/Win tap or partner without its
  modifier is recorded; a mouse holder
  released during pause no longer orphans its
  recorded down (the next press synthesizes
  the missing up on the pinned side) and a
  split-modifier mark no longer survives
  resume to eat a genuine tap; compile output
  names Windows would silently mangle (colon
  alternate-data-stream components, trailing
  space/dot per component) are refused with a
  clear message instead of reporting success
  for an invisible or renamed file, while
  special-character input/output paths stay
  byte-for-byte elsewhere. Residuals:
  generic VK 16/17/18 not chord modifiers
  (no backend feeds them), non-modifier key
  holder released during pause still orphans
  (indistinguishable from auto-repeat),
  reserved device names (CON/NUL/COM1) not
  yet refused, Windows reject path not yet
  executed on a real machine, DOC-20,
  maintainer decisions, glyph/halftone oracle.
- Three more audit slices merged 2026-12-24
  (merged head 83304b6, targeted green `-j1`:
  engine lib recording 67/0, engine lib
  last-field colon 1/0, app lib scheduler
  170/0): startup `apply_all` now collapses a
  proven healed-spelling twin into its verbatim
  entry regardless of store order (same-slot
  included; a real namesake, missing verbatim
  file, or unverifiable probe keeps both), and
  schedule-dialog prefill prefers the exact
  entry over its twin; toggling a recording
  filter mid-chord keeps the chord whole —
  a filtered partner no longer leaves a bare
  modifier tap/unmatched down, and a recorded
  partner after a filtered modifier press gets
  the modifier down synthesized before it;
  a last field ending in ` :` plus
  collation-ignorable characters (zero-width
  space, soft hyphen, BOM, ...) now survives
  save/reload exact instead of being stripped
  by the loader (a lone `:` plus ignorable
  previously dropped the whole command).
  Residuals: modifier-only split chords and
  mouse-button-as-holder remain, hand-edited
  old files with the ignorable spelling still
  load stripped, real Windows/macOS/desktop
  behaviour remains DOC-20, maintainer
  decisions, glyph/halftone oracle.
- Three more audit slices merged 2026-12-24
  (merged head 187a819, targeted green `-j1`:
  engine lib recording 66/0, app lib scheduler
  165/0, ui lib browse 12/0 Xvfb): the three
  residuals named by the previous batch are
  closed — pause/stop key trim now pins the
  enable-keyboard-recording gate at the trigger
  press, so toggling it before trim neither
  leaves the trigger chord nor eats a genuine
  key event recorded before a filtered trigger;
  the schedule dialog prefills from a
  healed-spelling twin entry (same proof as
  register/remove) instead of opening with
  defaults that would silently reset the old
  schedule on OK, and no longer reports that
  twin as a same-name collision; launcher
  edit-dialog Browse seeds from the edited
  field like the main app, re-capturing the
  display text after each pick so a second
  untouched Browse still seeds the picked
  file's real folder. Residuals: gate toggled
  mid-chord can orphan a recorded modifier,
  apply_all dedup does not yet collapse a
  verbatim entry plus its healed twin at
  startup, real Windows/macOS/desktop
  behaviour remains DOC-20, maintainer
  decisions, glyph/halftone oracle.
- Three more audit slices merged 2026-12-24
  (merged head 19e6c9d, targeted green `-j1`:
  engine lib recording 65/0, app lib scheduler
  163/0, ui lib browse 11/0 Xvfb): the three
  residuals named by the previous batch are
  closed — pause/stop click trim now pins the
  enable-mouse-recording gate at the trigger
  press too, so toggling it before trim neither
  leaves the trigger pair nor eats a genuine
  pair recorded before a filtered trigger;
  registering/removing a schedule replaces a
  healed-spelling twin entry left by older
  mangled registrations when the verbatim file
  exists and the healed spelling provably is
  not a regular file (a real namesake, a missing
  verbatim file, or an unverifiable probe keeps
  the old entry); edit-dialog Browse seeds from
  the edited field instead of the open-time
  capture when the user changed the text, even
  to a spelling that normalizes identically to
  the stored value. Residuals: trim-last-key
  still reads the keyboard gate live, schedule
  dialog prefill does not surface a mangled
  twin, launcher edit-dialog Browse still uses
  the normalized comparison, real
  Windows/macOS/desktop behaviour remains
  DOC-20, maintainer decisions, glyph/halftone
  oracle.
- Three more audit slices merged 2026-12-24
  (merged head 366e849, targeted green `-j1`:
  engine lib trim_last_mouse_clicks 3/0 +
  invert_toggle_mid_hold 1/0, ui lib browse 10/0
  + schedule_dialog_entry 1/0 Xvfb): the three
  residuals named by the previous batch are
  closed — pause/stop click trim qualifies by
  the swap at the trigger press instead of the
  live swap, so toggling invert/OS-swap before
  trim no longer leaves the trigger pair in the
  macro while eating a genuine opposite-side
  click; the Schedule dialog registers the open
  macro's path verbatim on OK instead of running
  it through single-line healing (a CR/LF file
  name was scheduled under a mangled spelling,
  duplicating instead of replacing its entry);
  edit-dialog Browse buttons seed the picker
  from the stored verbatim folder when the
  field text is mangled, and the PLAY MACRO
  picker now actually receives its seed
  directory. Residuals: trim's
  enable-mouse-recording gate still reads live,
  pre-existing mangled schedule entries do not
  self-heal, Browse seed is the value captured
  at dialog open, real Windows/macOS/desktop
  behaviour remains DOC-20, maintainer
  decisions, glyph/halftone oracle.
- Three more audit slices merged 2026-12-23
  (merged head 9999f70, targeted green `-j1`:
  engine lib recording 63/0, ui lib dialogs_edit
  197/0 Xvfb): toggling invert-mouse-buttons (or
  the OS button swap) mid-hold no longer skews the
  stored side — the release pairs with the side
  the press was recorded as, including with the
  mouse filter, pause/resume and double-click
  presses; edit dialogs keep an untouched
  single-line field verbatim on OK, so a loaded
  CR/LF or padded/quoted path is no longer mangled
  when only another field was edited (a changed
  field still wins, representability rejects only
  refuse values this OK introduces); macOS scroll
  recording accumulates sub-notch trackpad deltas
  per axis instead of recording `Wheel: 0`
  commands and losing slow gestures. Residuals:
  trim-last-click qualifies by the live swap,
  scheduler dialog path field can still mangle on
  OK, Browse seed still comes from the mangled
  field text, real Windows/macOS/desktop
  behaviour remains DOC-20, maintainer decisions,
  glyph/halftone oracle.
- Three more audit slices merged 2026-12-23
  (merged head 68969eb, targeted green `-j1`:
  engine lib recording+clipboard_matches 65/0,
  ui lib save_as_expecting/save_pick 2/0 Xvfb):
  toggling a recording filter mid-hold no longer
  breaks down/up pairing (a recorded press keeps
  its release, a filtered press drops its release,
  so playback cannot stick a key/button or fire an
  orphan up); IF CLIPBOARD warns once when the
  clipboard cannot be read instead of silently
  evaluating as empty; Save As honours the
  overwrite-confirm snapshot, so a target that
  appears or changes while the prompt is open is
  refused instead of overwritten unseen.
  Residuals: invert-mouse-buttons toggled together
  with the mouse filter mid-hold can still skew the
  stored side, native-picker confirm-to-return gap
  on macOS/Linux, real Windows/macOS/desktop
  behaviour remains DOC-20, maintainer decisions,
  glyph/halftone oracle.
- Three more audit slices merged 2026-12-23
  (merged head 60a2660, targeted green `-j1`:
  engine lib play_macro 22/0, app runner bin
  12/0 + compiled PLAY MACRO anchor 1/0, ui lib
  browse seed/reject 10/0 Xvfb): Browse pickers
  now seed from the field's real folder (deleted
  folder falls back to the nearest existing
  ancestor instead of a dead picker; edit-dialog
  Browse seeds from the current field) and a
  CR/LF pick into a single-line String field is
  rejected with re-pick instead of being mangled
  on OK; relative PLAY MACRO children anchor
  verbatim inside non-UTF-8 folders instead of
  falling back to the CWD (silently skipping the
  child or running a CWD namesake); the bare
  runner honours first-arg `--help`/`--version`
  over a positional file instead of playing the
  macro. Residuals: an imported macro anchors
  to the document file, compiled exes still read
  PLAY MACRO children from disk at run time,
  edit-dialog fields loaded with a CR/LF path
  still mangle on OK, real Windows/macOS/desktop
  behaviour remains DOC-20, maintainer decisions,
  glyph/halftone oracle.
- Three more audit slices merged 2026-12-23
  (merged head 50e08b1, targeted green `-j1`:
  engine lib play_macro+duplicate_label+mouse-drag
  pins 26/0, app headless_play 7/0, ui lib
  duplicate_label 3/0 Xvfb): relative PLAY MACRO
  child paths now anchor to the parent macro's
  folder first with a CWD fallback (nested children
  re-anchor to the folder actually found; compiled
  exes anchor to the exe folder), so a macro and
  its sibling child keep working when launched
  from another CWD instead of silently skipping
  the child or running a CWD namesake; duplicate
  LABEL warnings coalesce into one dialog/stdout
  line in the launcher and headless playback
  instead of one modal per duplicate; mouse
  drag hold semantics across pause, command
  faults and repeated down/stray up audited clean
  and pinned. Residuals: a non-UTF-8 anchor
  folder falls back to CWD, an imported macro
  anchors to the document file, compiled exes
  still read PLAY MACRO children from disk at run
  time, real Windows/macOS/desktop behaviour
  remains DOC-20, maintainer decisions,
  glyph/halftone oracle.
- Three more audit slices merged 2026-12-23
  (merged head 2d7ee98, targeted green `-j1`:
  engine lib play_macro+type_environment 22/0,
  engine type_date_env 4/0, ui lib
  browse_seed/browse_initial/field_unholdable 4/0
  Xvfb): launcher Browse now seeds the picker
  from the verbatim folder when the directory name
  contains CR/LF or padded non-UTF-8 (the field's
  mangled spelling no longer falls back to a
  nonexistent folder, first Browse included);
  TYPE ENVIRONMENT with an undefined or
  defined-but-empty variable types nothing in
  compiled runners too, instead of the current
  date/time, with the undefined warning saying so
  in both modes; PLAY MACRO expansion truncated
  by a cycle, the depth cap, or the command budget
  now warns once per build naming the path and
  reason instead of silently running a shortened
  macro. Residuals: a missing/corrupt PLAY MACRO
  child stays silent by design (optional-child
  macros rely on it), relative PLAY MACRO paths
  resolve against the process CWD not the macro
  folder, compiled exes read PLAY MACRO children
  from disk at run time, real picker/desktop
  behaviour remains DOC-20, maintainer decisions,
  glyph/halftone oracle.
- Three more audit slices merged 2026-12-23
  (merged head c08d212, targeted green `-j1`:
  engine flow_edges 6/0 + lib compiled_trailer 1/0,
  app compile-bin pause_key 1/0, ui lib
  field_unholdable 1/0 Xvfb): launcher Edit Hotkey
  now keeps CR/LF and padded non-UTF-8 macro paths
  verbatim, so editing only the hotkey no longer
  mangles the path, fails OK, and loses the entry
  even on Cancel; the compile CLI/trailer
  pausekey=19 residual is closed as not-a-bug (the
  trailer persists the chord itself and the runner
  never writes the settings store, so Pause arms
  and fires for compiled macros, now pinned);
  REPEAT/loop semantics audited clean with new pins
  for dynamic re-resolution per outer entry, nested
  IF ITERATION reads, save-after-play staying
  dynamic, and EXIT LOOP inside IF/ELSE. Residuals:
  a second Browse from a CR/LF directory name may
  seed the picker in the wrong folder (no data
  loss), real Windows/macOS/desktop behaviour
  remains DOC-20, maintainer decisions,
  glyph/halftone oracle.
- Three more audit slices merged 2026-12-23
  (merged head 40e054f, targeted green `-j1`:
  engine lib open_file+digit 29/0 and
  vk_by_key_name 1/0, ui lib settings_commit+
  file_open_rejects 11/0 Xvfb; windows-gnu and
  aarch64-apple-darwin engine checks green):
  a hand-authored Keyboard line with a bare digit
  key name (the spelling the hotkey surfaces
  display) now resolves to the D0-D9 row instead
  of loading as key 0 and re-saving with the
  intent destroyed; the Settings dialog refuses
  the Pause key for Play/Pause, which the stored
  settings migration would silently revert to
  Ctrl+P on the next load (Pause stays assignable
  to other actions); OPEN FILE refuses a NUL in
  the path or parameters at the dialog and in
  every checked-launch backend instead of letting
  the shell launch a truncated prefix. Residuals:
  compile CLI/trailer pausekey=19 still bypasses
  the Settings refusal (does not persist to the
  settings store), real Windows/macOS/desktop
  behaviour remains DOC-20, maintainer decisions,
  glyph/halftone oracle.
- Four more audit slices merged 2026-12-23
  (merged head ee4bbfc, targeted green `-j1`:
  engine lib freezes_before_entry 1/0, ui lib
  raw_last_fields 2/0 + caption 2/0 Xvfb; schedule
  calendar test passed 3/0 at ee49daa, rerun at
  ee4bbfc blocked by missing system
  libxkbcommon-x11, not a code failure): Schedule
  calendar picks now reach the OK draft instead of
  silently scheduling the previous date; window
  caption dialogs reject a picked title containing a
  real line break instead of rewriting it to a space;
  WAIT FOR PROCESS freezes at entry while paused like
  WAIT FOR WINDOW/CURSOR; every raw last field dialog
  (SET CLIPBOARD prompt, GOTO, LABEL, PLAY MACRO,
  DELETE FILE, COPY destination, IF FILE EXISTS,
  TYPE DATE/ENVIRONMENT, RUN CSHARP, RASCONNECT,
  OPEN WEBSITE) refuses a trailing NUL the macro
  file would drop on save/reload, interior NULs
  still round-trip. Residuals: real
  Windows/macOS/desktop behaviour remains DOC-20,
  maintainer decisions, glyph/halftone oracle.
- Three more audit slices merged 2026-12-23
  (merged head be117e3, targeted green `-j1` Xvfb:
  engine lib file_exists+wait_ 65/0, ui lib
  unrepresentable 5/0): TYPE TEXT / MESSAGE BOX /
  IF MESSAGE dialogs now refuse a trailing NUL the
  macro file format would silently drop on
  save/reload (interior NULs still round-trip);
  IF FILE EXISTS wildcard checks surface a matching
  entry that cannot be stat'ed (and mid-scan
  enumeration errors) instead of silently taking the
  ELSE branch, while a real matching file still
  proves existence; WAIT FOR WINDOW / WAIT FOR
  CURSOR freeze at entry while playback is paused
  instead of firing warnings/errors or consuming an
  unsupported-cursor wait behind the Paused state,
  and a pre-existing red extreme-timeout test was
  repaired. Residuals: WAIT FOR PROCESS has the same
  pause-at-entry twin, other raw last fields (e.g.
  SET CLIPBOARD prompt text) still lose a trailing
  NUL, real Windows/macOS/desktop behaviour remains
  DOC-20, maintainer decisions, glyph/halftone
  oracle.
- Three more audit slices merged 2026-12-23
  (merged head 0abdcd5, targeted green `-j1` Xvfb:
  engine lib set_clipboard 11/0, ui lib comment_pasted
  + commit_edit_rejects 4/0): a SET CLIPBOARD value
  entered at the playback prompt is no longer persisted
  into the macro on a later save, shown in the command
  list, or prefilled into the edit dialog (it is for
  that run only); the COMMENT dialog keeps pasted
  CR-only line breaks as the one space the editor shows
  instead of joining the words, and drops NULs that
  would not survive save/reload (a NUL-only comment is
  now rejected as blank); launcher EditHotkey reports
  a chord conflict before an invalid path, so the
  failed-OK field-sticking cannot write and re-arm a
  conflicting chord (live and ghost entries alike).
  Residuals: real Windows/macOS/desktop behaviour
  remains DOC-20, maintainer decisions, glyph/halftone
  oracle.
- Three more audit slices merged 2026-12-23
  (merged head e81c775, targeted green `-j1` Xvfb:
  engine lib recent 21/0, type_environment 5/0, ui lib
  mouse_ 13/0; Windows/macOS engine cross-checks pass
  in slice): the mouse dialog no longer keeps a stuck
  checked-but-disabled "ignore coordinates" on Move
  (which saved a silent no-op command) - it can be
  unchecked and saving Move clears the flag while
  keeping stored coordinates; TYPE ENVIRONMENT with an
  undefined variable now warns once (naming the
  variable and what was typed instead) instead of
  silently typing nothing, or the current date/time in
  a compiled runner; Recent dedupes hard-link names of
  the same macro by file identity (device+inode /
  volume+file index) instead of letting one file take
  two of five slots. Residuals: hand-edited Move+ignore
  still plays as no-op, defined-but-empty TYPE
  ENVIRONMENT in a runner still types the date,
  identity-less filesystems keep two Recent slots, real
  Windows/macOS/desktop behaviour remains DOC-20,
  maintainer decisions, glyph/halftone oracle.
- Three more audit slices merged 2026-12-23
  (merged head ff7a490, targeted green `-j1`: engine
  lib single_instance 40/0, app compile/run bins
  24/0+11/0, ui lib file_watch 46/0 Xvfb; Windows
  engine cross-check pass in slice): retargeting the
  symlink an open macro was opened through (or
  delete+recreate of the watched file) now queues the
  external-change reload prompt instead of letting the
  next save silently overwrite a file that was never
  loaded; a squatted/unreadable auxiliary lock
  directory (or, on Windows, an unusable lock file)
  no longer defeats single-instance exclusion and
  drops callers to unguarded duplicate instances or
  concurrent headless playback; dash-leading
  non-UTF-8 CLI args are unknown options rather than
  positional inputs, and `--help=x`-style no-value
  flags say so instead of "unknown option".
  Residuals: real Windows/macOS/desktop behaviour
  remains DOC-20, maintainer decisions,
  glyph/halftone oracle.
- Two more audit slices merged 2026-12-23
  (merged head 9a1c9ea, targeted green `-j1` Xvfb:
  ui lib 11/0): importing a file with no commands no
  longer logs a phantom undo entry - Undo no longer
  lights up for a no-op Ctrl+Z, a pending redo tail
  survives an empty import, and no scroll jump is
  queued; Save As / Compile-to-EXE on Linux/macOS now
  confirm before overwriting when the default
  extension was appended after the native picker
  returned (typing `foo` no longer silently overwrites
  an existing `foo.mcr`/`foo.exe` the picker never
  asked about), while an exact-name pick still relies
  on the native prompt and is not asked twice.
  Residuals: dangling-symlink save targets do not
  prompt (no existing data is lost), real
  Windows/macOS/desktop behaviour remains DOC-20,
  maintainer decisions, glyph/halftone oracle.
- Two held audit slices drained and merged 2026-12-23
  (merged head a6f908d, targeted green `-j1`: engine lib
  7/0 open_url, ui lib 48/0 + launcher bin 12/0 Xvfb):
  launcher sort and type-ahead search now fold canonical
  spellings together (precomposed vs decomposed accents
  and NBSP vs space sort/search in one place, repeated
  decomposed type-ahead cycles instead of extending into
  a needle that matches nothing; compatibility spellings
  like ß/ﬁ stay distinct); the OPEN URL dialog only saves
  http:// or https:// targets without control characters
  (previously any text containing "http" saved, including
  file:/protocol-handler/javascript: spellings and tab/NUL
  host spoofs), test-launch refuses control characters,
  and hand-edited playback fails as a launch error on NUL
  anywhere or control characters in a URL-shaped target
  (including quoted/padded spellings), while handler
  schemes and local paths still dispatch verbatim.
  Residuals: real Windows/macOS/desktop behaviour remains
  DOC-20, maintainer decisions, glyph/halftone oracle.
- Two held audit slices drained and merged 2026-12-23
  (merged head b1fe6a9, targeted green `-j1`: engine lib
  4/0, ui lib 3/0 Xvfb; a third slice, FIND PIXEL/IMAGE
  bounds, audited clean with no commit): crafted settings
  values beyond i32 now clamp like in-range extremes
  instead of falling back to defaults (a huge
  PlaybackSpeed no longer resets to 5, a huge hotkey VK
  no longer resurrects the default chord), crafted
  hotkey chords normalise on dialog prefill and
  write-back (VK outside 0..=255 becomes unbound,
  modifiers masked) instead of round-tripping an
  unarmable chord into live settings, and the speed
  slider mapping no longer overflows at i32::MIN;
  WAIT FOR PROCESS now rejects blank names (empty,
  whitespace, or a bare ".exe") in the dialog and at
  playback instead of matching every running process
  (appear returned instantly, disappear waited forever
  at timeout 0). Residuals: WindowLeft/Top beyond i32
  clamp to i32::MAX and stay raw like in-range extremes
  (apply-time getter handles off-screen), collation-
  ignorable characters around ".exe" are not blank but
  cannot match-all, real Windows/macOS/desktop behaviour
  remains DOC-20, maintainer decisions, glyph/halftone
  oracle.
- Three more audit slices merged 2026-12-23 (merged head
  a065270, targeted green `-j1`: engine lib 34/0 commands_if
  + 27/0 license, app lib 1/0 scheduler describe, ui lib
  14/0 schedule_ + 21/0 licensing Xvfb): the five IF
  commands that still lacked stop guards (FILE EXISTS,
  WINDOW EXISTS, WINDOW IN FOCUS, PROCESS EXISTS,
  ITERATION) now honour stop at entry and after
  evaluation, so an abort no longer enumerates
  windows/processes, scans wildcard directories, queues
  regex warnings, pops a blocking error dialog, or
  applies an ELSE jump for a branch that never ran -
  closing the IF entry stop-check residual; crafted
  scheduler store values no longer change cadence on a
  no-op OK (Weekly DayOfWeek out of range prefills Daily
  instead of Sunday, intervals normalise by effective
  total instead of per-operand clamp, OneTime FirstRun
  outside the picker range clamps to the nearest picker
  edge instead of today, Weekly picker-edge dates keep
  their weekday, describe() matches the real cadence);
  stored license credentials over the Register form's
  4096-char cap now verify as Wrong instead of being
  compacted/regex-scanned/base64-decoded in full on
  every UI-thread check, and a non-regular trial marker
  (FIFO/device) fails fast instead of hanging startup
  before the trial gate. Residuals: backend-internal
  warn-once can still queue if stop lands mid-enumeration
  (needs stop flag in the backend trait), IF FILE EXISTS
  stop-mid-scan unpinned (no fs hook), OneTime garbage
  FirstRun still prefills today+stored time, interval
  totals over 23h59m force re-pick or Cancel, trial
  clock-rollback window can show at most one extra day,
  username case/NFC mismatch stays Wrong by exact-byte
  signature, real Windows/macOS/desktop behaviour
  remains DOC-20, maintainer decisions, glyph/halftone
  oracle.
- Three more audit slices merged 2026-12-23 (merged head
  2842cef, targeted green `-j1`: engine lib 12/0 clipboard
  stop + REPEAT/DELAY, app lib 8/0 first_run, ui lib 1/0
  Xvfb schedule prefill): IF CLIPBOARD EQUALS now honours
  stop at entry and after the clipboard read, so an abort
  no longer triggers a blocking portal read, an oversize
  warning, or an ELSE branch jump for a branch that never
  ran. REPEAT counts beyond i32 (hand-edited .mcr or
  clipboard count) no longer truncate through an i32 cast
  (2^31 ran near-forever, 2^32+5 ran 5 times), and a DELAY
  base near i32::MAX no longer saturates away its random
  tail; a negative randomize in a multi-chunk plan errors
  immediately instead of after the base delay. The Schedule
  dialog prefills the FirstRun date through the backend's
  own parser, so a zone-offset FirstRun crossing local
  midnight no longer shows the wrong day and shifts the
  schedule by one day on a no-op OK. Residuals: an oversize
  clipboard warning can still queue if stop lands mid-read,
  other IF commands lack an entry stop-check, crafted
  scheduler store values (DayOfWeek out of range, oversize
  interval, FirstRun year outside picker range) still
  prefill approximately, real Windows/macOS/desktop
  behaviour remains DOC-20, maintainer decisions,
  glyph/halftone oracle.
- Three more audit slices merged 2026-12-23 (merged head
  d9f56a9, targeted green `-j1`: engine lib 7/0 IF WINDOW
  IN FOCUS + 20/0 recent + 13/0 command parsers, ui lib
  1/0 + 2/0 Xvfb dialog rejects): IF WINDOW IN FOCUS with
  a blank or whitespace-only caption (hand-edited .mcr;
  the dialog already rejects blank) now matches nothing
  on all three paths (playback plain, playback regex,
  dialog test button) instead of running the IF body for
  any foreground window, closing the residual left by
  the window-caption slice; explicit match-any (`*`,
  `.*`) and the pinned empty-name IF PROCESS EXISTS
  semantics are unchanged. Recording a recent file when
  the caller hands in an over-cap list no longer evicts
  the just-recorded entry: the cap is enforced before
  the swap-to-front, so a past-cap entry records as new
  and the last visible entry drops. The REPEAT edit
  dialog refuses prompt text that mimics the random tail
  (e.g. `How many : 1`, `x : 0 : 5`), which previously
  saved fine but reloaded with the prompt truncated and
  the mode flipped; near-miss prompts still round-trip
  byte-identical. Residuals: a hand-edited .mcr line
  mimicking the REPEAT tail still loads positionally
  (indistinguishable from canonical tail plus trailing
  extras, pinned), recent hardlink names still take two
  slots and a failed clear/prune persist only logs,
  real Windows/macOS/desktop behaviour remains DOC-20,
  maintainer decisions, glyph/halftone oracle.
- Three more audit slices merged 2026-12-23 (merged head
  73b3e58, targeted green `-j1`: engine lib 4/0 blank
  caption, app lib 2/0 truncated-exe gate, ui lib 1/0
  Xvfb detail flatten): CLOSE/SWITCH/MOVE/WAIT FOR WINDOW
  with a blank or whitespace-only caption (hand-edited
  .mcr) now fail clearly instead of matching any window —
  an empty pattern previously closed/switched/moved an
  arbitrary window, WAIT appear returned instantly and
  disappear could hang; explicit match-any (`*`, `.*`)
  still works. A compiled exe truncated to the 2-byte
  `MZ` signature is rejected as an executable image by
  compile input and the runner instead of decoding as an
  empty text macro with a silent success. TYPE TEXT
  payloads containing U+2028/U+2029 no longer paint over
  the next command-list row; the separators flatten to a
  space in the detail column like other line breaks.
  Residuals: IF WINDOW IN FOCUS blank caption still
  matches any foreground window (own matcher, next IF
  slice), bidi controls in row detail stay verbatim
  (legitimate for RTL text), macOS matcher guard needs
  real-machine verify, real Windows/macOS/desktop
  behaviour remains DOC-20, maintainer decisions,
  glyph/halftone oracle.
- Three more audit slices merged 2026-12-23 (merged head
  66e780f, targeted green `-j1`: app lib 1/0 alert sound,
  engine lib 3/0 VPN/RAS, ui lib 4/0 Xvfb shutdown clamp +
  RAS listing): a stored SHUTDOWN type of i32::MIN clamps
  to the empty selection instead of underflowing to Lock
  (an OK would have rewritten the inert line into a real
  lock command); Dial-up/VPN playback rejects empty or
  NUL-bearing connection names before any backend runs,
  the edit-dialog connection listing is bounded even when
  a listing-tool grandchild holds stdout open, dial-up
  types (pppoe/gsm/cdma) are listed alongside vpn/
  wireguard, and duplicate connection names are deduped;
  the compiled runner plays the system alert sound for
  MESSAGE BOX / IF MESSAGE like the native boxes, while
  icon-less and PromptForm modes stay silent. Residuals:
  audible playback and real dial-up need a real
  Windows/macOS desktop (DOC-20), Linux runner stays
  silent (no standard alert-sound call), maintainer
  decisions, glyph/halftone oracle.
- Three more audit slices merged 2026-12-23 (merged head
  7f86c13, targeted green `-j1`: engine lib 11/0 covering
  stoppable launch defaults, macOS admin shell command,
  key-name/event parsing, side-button orphan release):
  OPEN FILE / OPEN WEBSITE trait defaults no longer launch
  when stop is already set at entry, and macOS run-as-admin
  OPEN FILE keeps the working directory and abandons the
  password-prompt wait on stop instead of holding playback
  finish for up to ten minutes; Keyboard lines now accept
  the key names the UI itself displays (PageUp, LWin,
  LShiftKey, Oem1, …), any ASCII case and padding, instead
  of silently parsing to VK 0, and a mis-cased event name
  (keydown/KEYPRESS) no longer degrades to KeyUp and breaks
  chord pairing; recording drops orphan side-button
  releases (Other(524) with no recorded press) like
  Left/Right/Middle, so playback no longer teleports the
  cursor to a stray release point. Residuals: unknown key
  names in a .mcr still parse to 0 and unknown events to
  KeyUp (historical catch-arm), the EditKeyboard dialog
  still validates event case exactly, side-button
  press/release stays inert on playback by design, an
  approved-after-stop macOS admin prompt can still launch,
  and real Windows/macOS/desktop behaviour remains DOC-20,
  maintainer decisions, glyph/halftone oracle.
- Three more audit slices merged 2026-12-23 (merged head
  9153480, targeted green `-j1`: engine lib 9/0 covering
  overflow-inverted region, inverted/offscreen find-pixel,
  tolerance extremes, pick_stream, mapper NaN, IF MESSAGE /
  REPEAT stopped prompts): FIND/IF IMAGE regions inverted by
  i32 overflow (wrapping width looking sane) no longer pass
  the capture gate to platform capture with a far-offscreen
  origin, and a full-span region clamps to the screen instead
  of being refused; Wayland absolute playback no longer
  overflows its monitor-distance math (extreme targets could
  teleport clicks to the farthest monitor, degenerate portal
  streams could swallow them) and libei recording no longer
  lets a NaN motion sample poison the synthetic cursor so
  later moves and the button release record at (0,0);
  IF MESSAGE and REPEAT prompt-for-count no longer pop a
  blocking prompt after stop, and dismissing IF MESSAGE
  after stop no longer applies the ELSE branch jump.
  Residuals: a prompt already open when stop lands stays
  until dismissed (auto-dismiss needs the prompt service to
  poll the stop flag), real Wayland compositor/portal,
  Windows/macOS capture and native dialogs remain DOC-20,
  maintainer decisions, glyph/halftone oracle.
- Three more audit slices merged 2026-12-23 (merged head
  a416899, targeted green `-j1`: engine lib mapper_ 8/0,
  repeated_stop_retries 1/0, printscreen_alias 1/0, ui lib
  cancelled_or_failed_capture 1/0): Wayland smooth-scroll
  recording coalesces whole notches into one bounded event
  instead of one command per notch (huge/NaN/inf steps no
  longer hang the capture thread or poison the
  accumulator); repeated stop/finish now retries a
  retained held-input release, so a modifier left stuck by
  a failed cleanup release can be freed by pressing abort
  again instead of only by restarting; cancelling or
  failing a region capture in the image/pixel dialogs
  keeps the previously captured image and rect instead of
  clearing them, and the `PrintScreen` key name parses to
  VK 44 (serializes as `Snapshot`) instead of silently
  becoming key 0. Residuals: real Wayland compositor
  smooth-scroll amounts, real OS release-failure recovery
  (UIPI/Accessibility/portal), real capture overlay and
  permissions, and macOS Snapshot having no keycode
  (warn-once skip) remain DOC-20, maintainer decisions,
  glyph/halftone oracle.
- Three more audit slices merged 2026-12-23 (merged head
  1b9f4b0, targeted green `-j1`: engine mcr_parse 47/0,
  corpus_roundtrip 7/0, flow_edges 55/0, lib
  commands_wait 50/0): i64-stored count fields (REPEAT
  count/upper, IF ITERATION) saturate on .mcr load
  instead of aborting the whole file, and a REPEAT extra
  trailing field after a complete canonical tail is
  ignored again instead of being re-read as the upper
  limit — the two owed corpus tests
  (all_valid_fixtures_parse, corpus_covers_all_command_types)
  are green again; WAIT FOR USER paused+stopped at entry
  no longer busy-spins forever, and WAIT degradation
  warnings no longer fire after the user already aborted;
  GOTO/LABEL exact-name, IF-crossing, empty-label and
  tight-loop pause behaviour audited clean and pinned.
  Residuals: REPEAT prompt/tail ambiguity when the prompt
  tail mimics a canonical tail, WAIT FOR ms overflow
  still falls back to default 0 by pinned try-semantics,
  dialog trim/verbatim asymmetry and silent
  missing-label GOTO stay deliberate, real
  Windows/macOS/desktop behaviour remains DOC-20,
  maintainer decisions, glyph/halftone oracle.
- Three more audit slices merged 2026-12-23 (merged head
  21aefcd, targeted green `-j1`: engine mcr_parse
  encoding/NUL 3/0, engine lib vararith 4/0, ui step
  4/0 Xvfb): NUL padding at .mcr line boundaries (EOF,
  line start/end) no longer silently drops bare-keyword
  or LABEL lines on load, interior NUL stays verbatim,
  and the encoding/line-ending matrix (UTF-16/32 BOM,
  cp1252 bytes, CR/CRLF/mixed, no trailing newline)
  save/reloads identically; step-by-step playback
  advance, flow-row stepping and pause/stop/restart
  transitions audited clean and pinned; clipboard
  counter / IF ITERATION / REPEAT count / DELAY
  arithmetic edges (overflow, MOD 0, negative counts)
  audited clean and pinned. Residuals: a TYPE TEXT
  payload truly ending in NUL is now treated as padding
  (indistinguishable), legacy double-byte codepages
  without BOM stay mojibake by deliberate pin, and two
  pre-existing mcr_parse corpus tests
  (all_valid_fixtures_parse, corpus_covers_all_command_types)
  fail on base and merged head alike over fixture
  36-field-edge-numeric line 15 (REPEAT random upper
  99999999999999999999 int.Parse overflow) — owed as its
  own slice; real Windows/macOS/desktop behaviour
  remains DOC-20, maintainer decisions, glyph/halftone
  oracle.
- Three more audit slices merged 2026-12-23 (merged head
  970ef79 + pin fix d647fc0, targeted `-j1`: engine
  flow_edges 49/0, ui launcher 133/0 + edit_toggle_drop
  1/0 Xvfb; ui schedule_ 11/13 — 2 calendar-keyboard
  tests fail on this VM for missing system
  libxkbcommon-x11.so, environmental, not the diff):
  a past OneTime schedule pick now asks for confirmation
  (it runs about a minute after registering) instead of
  silently firing right away, with typed invalid
  time/date pins; launcher entries on the main Record /
  Step-by-step chords are refused on edit/enable and
  warn once when stored enabled, instead of racing the
  recorder first-wins (Play/Pause + Abort stay dual-use);
  and crossing IF/REPEAT structures plus 64-deep nesting
  are pinned clean (unbalanced macros truncate silently
  by design, no hang/crash). Residuals: changing
  Record/Step in main Settings after an entry exists is
  only warn-once at launcher register, confirm prompt
  and real Windows/macOS/desktop behaviour remain
  DOC-20, maintainer decisions, glyph/halftone oracle.
- Three more audit slices merged 2026-12-23 (merged head
  2ffb0d0, targeted green `-j1`: engine mcr_roundtrip_losses
  7/0, speed/delay 8/0, ui find_/raw_fields_reject 26/0
  Xvfb): Find now matches the row's display text (command
  name + detail columns) as well as its serialization, so
  END IF, DIAL-UP/VPN, formatted labels/numbers and
  unescaped text are findable as shown, with visits merged
  per row so repeat never double-visits a spelling pair;
  interior " : " in the four raw non-re-joined last fields
  (DELETE FILE, COPY FILE destination, OPEN WEBSITE,
  RASCONNECT) is a proven format limit — every encoding
  either breaks existing files or truncates dangerously
  under an older parser — so the dialog refusal stays and
  is now pinned on both dialog and load/save sides (two
  stale loss pins fixed); and the playback speed
  coefficient clamps at the accessor (an unsanitised
  programmatic speed can no longer freeze or vanish every
  DELAY), while a scaled DELAY past i32::MAX keeps its
  randomize add-on as a trailing pause instead of
  saturating it away. Residuals: serialized-only Find
  queries still match by design, the <30ms delay quirk
  still applies under ignore-timeouts (pinned, needs an
  oracle/maintainer call to change), real
  Windows/macOS/desktop behaviour remains DOC-20,
  maintainer decisions, glyph/halftone oracle.
- Three more audit slices merged 2026-12-23 (merged head
  ffa4628, targeted green `-j1`: engine mapper_ 7/0, ui
  find_ 21/0 + launcher sorted_row_order/type_ahead 11/0
  Xvfb): Find now folds control characters to the plain
  space the command row shows, on both query and row
  sides, so rows containing VT/FF/NEL or other controls
  are reachable by a plain-space query and a pasted
  multi-line query no longer matches across rows;
  Wayland portal recording coalesces motion reports that
  round to the last emitted point instead of recording
  duplicate moves with fragmented delays (fractional
  cursor still accumulates, total timing preserved); and
  launcher sort/type-ahead fold case-variant letters
  (long s, dotless i, micro sign, final sigma) with their
  twins instead of sorting/searching them apart.
  Residuals: Find still searches the serialized spelling
  rather than the display name, real Wayland compositor
  and Windows/macOS/desktop behaviour remain DOC-20,
  maintainer decisions, glyph/halftone oracle.
- Three more audit slices merged 2026-12-23 (merged head
  658e560 + test-pin fix 3f4b65f, targeted green `-j1`:
  engine raw_text_fields/add_recent/same_recent 5/0, ui
  raw_trailing/validate_hotkeys/settings_respelling/
  open_recent_missing 9/0 Xvfb): raw last-field free text
  (paths, env/date formats, prompt texts, RUN CSHARP code)
  ending in " :" or exactly ":" now survives save/reload
  via a sacrificial suffix instead of losing its tail or
  vanishing, and dialogs accept those spellings; alias
  hotkey spellings (e.g. left/right modifier variants) are
  treated as the same chord in WAIT FOR USER and Settings
  conflict checks without rejecting pairs never armed
  together; and Recent drops duplicate spellings of the
  same file on record and prunes every spelling when the
  file is missing. Residuals: interior " : " in
  non-re-joined last fields stays refused by dialogs,
  native picker behaviour and real Windows/macOS/desktop
  behaviour remain DOC-20, maintainer decisions,
  glyph/halftone oracle.
- Two more audit slices merged 2026-12-22 (merged head
  5b002fa, targeted green `-j1`: engine trailing_colon
  4/0 + lone_colon 2/0, app unknown_arg_hint 1/0, ui
  unrepresentable 5/0 Xvfb; third slice, schedule-dialog
  prefill, audited stale with no commit): MESSAGE BOX /
  IF MESSAGE text ending in " :" (or exactly ":") now
  survives save/reload like TYPE TEXT, middle-field
  IF CLIPBOARD / SET CLIPBOARD lone ":" is no longer
  refused by its dialog, and the GUI/launcher binaries
  suggest near-miss options in unknown-argument errors
  (known flag given an =value says so) like the
  compile/runner tools. Residuals: other free-text
  fields' trailing-colon round-trip under audit,
  native picker behaviour and real Windows/macOS/desktop
  behaviour remain DOC-20, maintainer decisions,
  glyph/halftone oracle.
- Three more audit slices merged 2026-12-22 (merged head
  82ac8cc + stdio-guard fix 3cd7958, targeted green `-j1`:
  engine type_text_ 29/0, app option_suggestion/stdio
  guard 2/0, ui failed_save/save_pick 5/0 Xvfb; slice ui
  lib 1014/0): a failed plain Save or Save-As onto the
  open file now keeps the document dirty instead of
  reading clean and closing without a prompt; near-miss
  CLI options in compile/runner usage errors suggest the
  intended option and known flags given a value say so
  instead of "unknown option"; and TYPE TEXT ending in
  " :" (or exactly ":") survives save/reload instead of
  losing its tail or vanishing. Residuals: MESSAGE BOX /
  IF MESSAGE share the trailing-strip loss, GUI binary
  unknown-arg has no suggestion yet, native picker
  overwrite/case behaviour is DOC-20, maintainer
  decisions, glyph/halftone oracle.
- Three more audit slices merged 2026-12-22 (merged head
  0979652, targeted green `-j1`: engine rearm 10/0 +
  display_text 5/0, ui spin_step/bounded_ 20/0 Xvfb, app
  runner_prompt 12/0): non-clipboard warn-once latches
  (shutdown/lock, wait, playback-hotkey, mouse-relative,
  backend pending/block warnings) now re-arm after the
  corresponding operation succeeds, so a second distinct
  failure in one session warns again while consecutive
  failures stay warn-once and caps are not refunded;
  backend-warning dialog and title-bar surfaces escape
  isolated zero-width characters instead of dropping them
  (joining ZWJ/ZWNJ spelling kept); and spin fields step
  from the clamped typed text, so stepping an out-of-range
  typed value lands next to the bound instead of rewriting
  from the old value. Residuals: real Windows/macOS/desktop
  behaviour remains DOC-20, maintainer decisions,
  glyph/halftone oracle.
- Three more audit slices merged 2026-12-22 (merged head
  76b6246, targeted green `-j1`: engine rearm/display_text
  11/0, app bounded_display_line 1/0, ui mouse_ 12/0 Xvfb):
  clipboard warnings outside snapshot/restore (write/clear/
  not-integer/too-large/paste-chord, Linux backend set/clear/
  unavailable/portal) now re-arm after the corresponding
  operation succeeds, so a second distinct loss in one
  session warns again while consecutive failures stay
  warn-once and dialog caps are not refunded; app CLI/log
  lines escape isolated zero-width characters like the
  window-title path instead of dropping them (joining
  ZWJ/ZWNJ spelling kept, the drop mode removed from the
  shared helper); and the Mouse edit dialog accepts
  far-monitor coordinates to ±100000 like the other
  coordinate fields, so opening it on a multi-4K desktop no
  longer clamps a recorded click to ±10000 on a no-op OK.
  Residuals: backend-warning dialog and title-bar surfaces
  still drop isolated zero-width (dedup/title design),
  non-clipboard warnings still warn once per host lifetime,
  spinner stepping from out-of-range typed text rewrites
  from the old value, real Windows/macOS/desktop behaviour
  remains DOC-20, maintainer decisions, glyph/halftone
  oracle.
- Three more audit slices merged 2026-12-22 (merged head
  47fd0c0 + pin fix 19e393a, targeted green `-j1`: engine
  clipboard/warning-gate 103/0, ui dialog_text/hotkey 50/0
  and launcher_dialogs/dialogs_misc/dialogs_edit1 138/0
  Xvfb): a lost-clipboard warning now re-arms after a clean
  restore, so a second loss in the same session warns again
  (rendered as a distinct occurrence line past the UI
  seen-set; repeats with no successful restore between stay
  silent, dialog caps are not refunded); isolated zero-width
  characters in the window-title path are escaped like other
  invisible/format chars instead of dropped (a zero-width
  name no longer displays identical to the plain name, while
  joining ZWJ/ZWNJ spelling is kept); and the hotkey capture
  control now displays and assigns the Win modifier on every
  surface (Settings, launcher Settings/EditHotkey, WAIT FOR
  USER, menu labels), with conflict/duplicate checks treating
  Win+Ctrl and Ctrl as distinct chords instead of masking Win
  away on dialog OK. Residuals: clipboard warnings outside
  snapshot/restore still warn once per host lifetime, backend
  -warning/CLI lines still drop isolated zero-width, OS
  interception of Win chords and other real
  Windows/macOS/desktop behaviour remain DOC-20, maintainer
  decisions, glyph/halftone oracle.
- Three more audit slices merged 2026-12-22 (merged head
  e744698 targeted green `-j1`: engine clipboard
  unreadable-snapshot 3/0, ui autostart/title/notice 32/0
  Xvfb): an autostart entry with no recognisable
  `[Desktop Entry]` group header (spaced header, trailing
  note, BOM, action-only, empty file) is now declined like
  an unreadable entry instead of healing into an
  every-desktop entry that drops an `OnlyShowIn` the
  reader never saw, while relative `TryExec` resolution
  (incl. trailing-slash guards resolving nowhere) audited
  clean and pinned; the composed licensing window title
  now renders the file path through the same bounded
  one-line escaping as the main title (no forged second
  line, bidi/control/zero-width no longer verbatim, an
  all-invisible name no longer reads as Untitled), with
  notice lines audited clean; and the clipboard
  lost-restore residual proved stale — unreadable/partial/
  too-large snapshots and failed restores already warn
  with dedicated keys on every exit path, now pinned for
  stop-after-clear. Residuals: warn-once latch suppresses
  repeat lost-clipboard warnings within one app session,
  Settings OK re-register still rewrites plain (explicit
  action, by design), title drops isolated zero-width
  instead of escaping it, capture control still cannot
  display or assign a Win modifier, real
  Windows/macOS/desktop behaviour remains DOC-20,
  maintainer decisions, glyph/halftone oracle.
- Three more audit slices merged 2026-12-22 (merged head
  570ad4f targeted green `-j1`: engine recording 59/0,
  ui autostart/settings/hotkey 62/0 Xvfb): the autostart
  `%c` heal probe now also models KDE's single normalised
  locale (first `LANGUAGE` entry only, bare entry refining
  the base country, `C`/`POSIX` base ignoring `LANGUAGE`,
  `@modifier`/script-only names never selected) and
  declines unless spec, GLib and KDE chains agree, so a
  KDE session can no longer heal-check a path it would
  never launch; a stored Win-modifier hotkey chord
  survives an unrelated Settings OK instead of silently
  rebinding to the visible Alt/Ctrl/Shift subset (and no
  longer false-conflicts with the plain chord); recording
  capture fidelity (fast double-click, key repeat,
  overlapping modifiers, negative coordinates, drag
  endpoint with moves off, wheel notches, stop while
  held) audited clean and pinned. Residuals: capture
  control still cannot display or assign a Win modifier
  (stored chord only preserved), press-before-pause
  released-in-pause leaves a dangling Down by design,
  KDE/Plasma and real Windows/macOS/desktop behaviour
  remains DOC-20, maintainer decisions, glyph/halftone
  oracle.
- Three more audit slices merged 2026-12-22 (merged head
  662bcaf targeted green `-j1`: engine clipboard 95/0,
  app scheduler 158/0, ui launcher 130/0 Xvfb, launcher
  bin check pass): the Windows registry exports now mirror
  the merged launcher document while the store lock is held
  (foreign edits included; a second copy's newer export can
  no longer be overwritten by an older one), and the
  launcher Settings commit resolves untouched fields to
  current state instead of the stale dialog seed, with the
  merged AutoStart driving the OS registration and the
  merged StartMinimized adopted by the runtime; crontab
  lock failure/timeout now warns instead of proceeding
  unlocked or aborting silently (proven contention still
  aborts, fingerprint cron9 re-registers once); and the
  mock clipboard snapshot of an unreadable state reports
  partial and warns like the shipped backends, with a
  foreign restore payload reported as a failed restore.
  Residuals: KDE locale chain unverified offline, real
  Windows/macOS/desktop behaviour remains DOC-20,
  maintainer decisions, glyph/halftone oracle.
- Three more audit slices merged 2026-12-22 (merged head
  039bda3 targeted green `-j1`: engine settings_store 130/0,
  app scheduler 157/0, ui launcher 128/0 Xvfb): launcher
  store merge saves are serialised with a bounded cross-
  process lock (directory flock on Unix, sibling .lock on
  Windows, 2s fail-open with warning) so two copies saving
  together no longer lose each other's merged changes; the
  wrapped scheduled store preserves its wrapper spelling and
  sibling keys verbatim across save (foreign wrap/unwrap/
  sibling edit after load wins, bare stays bare, lone entry
  still heals, clean wrapper save no longer churns .bak);
  and the settings save now threads its store identity into
  the writer race check like the license save, while a
  direct identity-less write of the ambiguous Email/Code +
  settings-keys payload is judged under both stores so
  verbatim-carried content is neither refused nor waved
  through. Residuals: Windows HKCU export / dialog commit
  still use in-memory/draft state and registry exports run
  after the launcher lock is released, crontab cross-process
  lost-update race has no shared lock, clipboard snapshot
  read-failure restore is a no-op without a dedicated
  lost-restore warning, KDE locale chain unverified offline,
  real Windows/macOS/desktop behaviour remains DOC-20,
  maintainer decisions, glyph/halftone oracle.
- Three more audit slices merged 2026-12-22 (merged head
  703fcf2 targeted green `-j1`: engine license 30/0, app
  scheduler 156/0, ui foreign/app_changes_win 4/0 Xvfb;
  slice suites ui launcher 121/0): launcher stores now
  three-way merge on save, so a foreign known-key/entry
  edit after load (a hand-disabled hotkey, AutoStart)
  survives instead of losing to a whole-store save, while
  session edits and deletions still win and a deleted
  file is not resurrected; the license writer race check
  is judged by caller store identity instead of payload
  signature, so foreign keys spelling several settings
  keys no longer misjudge it in either direction
  (spurious refuse, or a foreign edit overwritten with
  no backup); and the scheduled store rescues a wrapped
  (`{"entries":[...]}`) or lone-entry top-level shape and
  refuses to overwrite an unrecognised strictly-parseable
  shape instead of `.bak`+overwriting it, while an
  unknown-key-only entry edit no longer re-applies the
  OS task (spec fingerprint covers known fields only,
  legacy markers judged the same way). Residuals:
  launcher merge has no cross-process lock and Windows
  HKCU export / dialog commit still use in-memory/draft
  state, direct identity-less writes of an ambiguous
  license payload still follow the signature heuristic,
  wrapper sibling keys survive only in `.bak` and an
  unrecognised scheduled shape blocks scheduling until
  fixed/moved, KDE locale chain unverified offline, real
  Windows/macOS/desktop behaviour remains DOC-20,
  maintainer decisions, glyph/halftone oracle.
- Three more audit slices merged 2026-12-22 (merged head
  9769e59 targeted green `-j1`: engine settings_store 127/0,
  app scheduler 152/0, ui launcher/launcher_settings 29/0
  Xvfb; one stale direct-write pin aligned on the merged
  head): the sibling stores now match settings.json — a
  known key written in the wrong case by hand loads and
  heals to the canonical spelling instead of being ignored
  (launcher_settings/launcher at every level, where a
  variant `enabled:false` could re-arm a disabled hotkey;
  license Email/Code, exact canonical authoritative and
  wrong-typed never coerced into a credential; scheduled
  entry fields and Frequency values), and unknown/future
  keys survive verbatim instead of living only in `.bak`
  (launcher top-level merged from disk + per-entry, license
  foreign keys across save/register/clear with the pair
  written as a unit, scheduled per-entry incl. re-register
  and cross-process merge inheritance). Residuals: launcher
  foreign known-key/entry edits after load still lose to a
  whole-store save, license foreign keys spelling several
  settings keys can misjudge the writer race check,
  scheduled top-level non-array shape still
  `.bak`+overwrites and an unknown-key change re-applies
  the OS task once, KDE locale chain unverified offline,
  real Windows/macOS/desktop behaviour remains DOC-20,
  maintainer decisions, glyph/halftone oracle.
- Two more audit slices merged 2026-12-22 (merged head 764c3e9
  targeted green `-j1`: engine settings 131/0 + settings_edges
  9/0, ui clean_save 2/0 + edit_flow 182/0 Xvfb): a known
  settings.json key written in the wrong case by hand
  (playbackspeed, uiscalpercent) is now recognised on load
  and healed to the canonical spelling on save instead of
  being ignored forever and left as a stale shadow — exact
  canonical wins over a variant, a foreign variant edit after
  load wins over the heal, the original is .bak-preserved,
  and genuinely foreign/future keys still stay verbatim; and
  editor Save on an unchanged document is now a no-op, so
  opening a hand-edited .mcr and pressing Save no longer
  strips blank/unknown/hand-comment lines, BOM and CRLF,
  churns mtime or clobbers an external edit, while a real
  edit still writes canonical form, a deleted file is
  recreated and Save-As to another path always writes.
  Residuals: sibling stores (launcher_settings.json,
  launcher.json, license.json, scheduled.json) still only
  .bak-preserve unknown keys instead of keeping them
  verbatim, non-case aliases (typos, snake_case) stay
  foreign, a dirty .mcr save still drops blank/unknown lines
  by canonical contract, KDE locale chain unverified offline,
  real Windows/macOS/desktop behaviour remains DOC-20,
  maintainer decisions, glyph/halftone oracle.
- Three more audit slices merged 2026-12-22 (merged head 4152dda
  targeted green `-j1`: app scheduler 150/0, ui combo 12/0 and
  autostart 23/0 Xvfb): a commented-out Linux crontab job line
  is disabled intent and apply_all no longer heals it back on,
  the drift probe is semantic (whitespace, field spellings,
  @daily-style specials, reordered hourly lines, CRLF, user
  comment/environment lines inside the block are not drift) and
  a heal preserves those user lines in place, marker lines with
  trailing blanks/CR are replaced instead of duplicated;
  Linux autostart heal respects hand edits — Hidden=1 /
  X-GNOME-Autostart-enabled=0 probe as disabled (GLib keyfile
  boolean) instead of being rewritten back on, X-systemd-skip
  and 1/0-spelled known booleans are carried across the heal,
  a malformed last duplicate key supersedes an earlier carried
  value, and the launcher's nominimize Exec argument survives
  a stale-path heal; and an open edit-dialog combo now commits
  the highlighted item on Enter, Alt+Up/Alt+Down, F4 and
  Tab/Shift+Tab (Tab still moves focus), only Esc cancels,
  with F4/Alt+arrow as exact chords so Alt+F4, Ctrl+F4 and
  Ctrl/Shift+Alt+arrow fall through. Residuals: KDE locale
  chain unverified offline, real Windows/macOS/desktop
  behaviour remains DOC-20, maintainer decisions,
  glyph/halftone oracle.
- Three more audit slices merged 2026-12-22 (merged head d27f479
  targeted green `-j1`: app scheduler 149/0, ui type_ahead 37/0
  and combo 11/0 Xvfb): menu/context/popup type-ahead now
  canonically decomposes needle and label (decomposed Recent
  names reachable precomposed and reverse, Vietnamese mark
  order, Hangul jamo; compatibility forms stay distinct, a
  decomposed letter/jamo syllable counts as one typed unit for
  extend/cycle); read-only combo type-ahead folds space
  separators (NBSP/Zs from typographic layouts) to plain Space
  on the typed side instead of sticking the prefix, other
  non-ASCII still rejected without poisoning, editable-combo
  preselect deliberately does not fold stored pattern data;
  and the macOS launchd drift probe parses the plist
  semantically — serialisation variants and user-added keys
  (WorkingDirectory, EnvironmentVariables, RunAtLoad,
  KeepAlive, Disabled) no longer read as drift, Disabled is
  never healed back on at startup, only proven app-owned
  field differences heal, and a rewrite preserves extra
  top-level user keys. Residuals: command-list/launcher
  type-ahead stay ASCII-label-only by design, KDE locale
  chain unverified offline, real Windows/macOS/desktop
  behaviour remains DOC-20, maintainer decisions,
  glyph/halftone oracle.
- Three more audit slices merged 2026-12-22 (merged head 3955af9
  targeted green `-j1`: ui find/type_ahead/space 62/0 Xvfb, app
  schtasks 16/0; slice Windows cross-check pass, ui bin check
  pass): plain Space now extends a live menu/context/popup
  type-ahead search across label blanks ("play" + Space + "f"
  reaches "Play from cursor") instead of activating the
  highlighted row mid-search, while Space with no live search
  still activates and Alt+Space/Alt+letter stay with modifier
  routing by design (pinned); Find folds tab/U+2028/U+2029 to
  a plain space on both sides and canonically decomposes
  (NFD, via icu_normalizer already in the tree, no new crate)
  query and row text, so decomposed and precomposed spellings
  match both ways (Vietnamese mark orders, Hangul jamo;
  U+0130 and compatibility forms stay verbatim, newline stays
  a row boundary); and the Windows schtasks XML drift probe
  no longer ignores Enabled (a disabled task is never healed
  back on), parses namespace prefixes/attributes/self-closing
  tags/comments/CDATA/UTF-16/32, and catches MonthDOW, wrong
  trigger kind, Repetition drift, WeeksInterval>1 and empty
  schedule sets, while unparseable shapes still trust the
  marker. Residuals: type-ahead/launcher/menu labels still
  match decomposed text verbatim (Find-only fix), KDE locale
  chain unverified offline, schtasks shape/encoding on real
  Windows and other real Windows/macOS/desktop behaviour
  remain DOC-20, maintainer decisions, glyph/halftone oracle.
- Three more audit slices merged 2026-12-22 (merged head 7375ea8
  targeted green `-j1`: ui find_/type_ahead 49/0 Xvfb, app
  scheduler/schtasks_ 146/0; slice Windows cross-check pass):
  Find now folds every Unicode space separator (NBSP, Ogham,
  U+2000-200A, narrow NBSP, medium math, ideographic) to a
  plain space on both query and row text, and blank
  placeholders (Hangul fillers, braille blank) outside their
  script context map to a space instead of dropping, so a
  row that reads "alpha beta" no longer matches only
  "alphabeta" (in-script spelling stays significant, tab and
  line/paragraph separators stay verbatim); menu/context/
  popup and command-list type-ahead fold space separators on
  both needle and label sides (mid-search only, a lone blank
  still falls through as activation), while launcher
  type-ahead keeps dropping them (its Hotkey column has no
  blanks to cross) and edit-dialog combos have no prefix
  type-ahead; and the Windows scheduler drift probe stays one
  scoped schtasks query per marker-current entry by design —
  schtasks has no folder-scoped query, an unscoped dump would
  blow the capture bound and cost more than it saves, and
  PowerShell/COM batching needs real-machine evidence first —
  now pinned by host and cfg(windows) tests. Residuals:
  plain Space alone still cannot cross a blank in menu
  type-ahead (activation key), Alt/Option+Space is stopped
  by modifier routing, Windows probe cost remains until
  real-machine evidence, KDE locale chain unverified
  offline, real Windows/macOS/desktop behaviour remains
  DOC-20, maintainer decisions, glyph/halftone oracle.
- Three more audit slices merged 2026-12-22 (merged head b092410
  targeted green `-j1`: ui find_/type_ahead 44/0 Xvfb, app
  scheduler 145/0; slice Windows/macOS cross-checks pass):
  Find now drops the shared invisible set from both query and
  row text (script-context spelling stays significant), an
  invisible-only query counts as empty, and the scan is KMP
  linear instead of quadratic on a pasted over-long query;
  the Linux scheduler drift probe reads crontab once per
  apply_all pass (lazily, invalidated after any crontab
  mutation by the pass) instead of once per marker-current
  entry, Windows staying per-task by design (unscoped
  schtasks dump would blow the capture bound and lose heal);
  command-list type-ahead audited CLEAN (ASCII command names,
  ASCII-graphic filter already drops the whole invisible set)
  and pinned. Residuals: Windows schtasks probe still one
  query per marker-current entry, Find filler/braille-blank
  placeholder drops rather than mapping to space, NBSP-vs-
  space outside the shared set, KDE locale chain unverified
  offline, real Windows/macOS/desktop behaviour remains
  DOC-20, maintainer decisions, glyph/halftone oracle.
- Two more audit slices merged 2026-12-22 (merged head dd15b9e
  targeted green `-j1` Xvfb: ui launcher type_ahead 8/0, ui
  autostart 22/0; edit-dialog combo type-ahead audited CLEAN,
  no commit): launcher type-ahead now drops the full shared
  invisible set from the typed prefix instead of poisoning it
  (previously only control chars and BMP private-use were
  blocked), with script-context marks kept; and autostart %c
  declines when an encoding-bearing Name key (Name[lang.encoding]
  and kin) may be the one the desktop selects, instead of
  probing/healing with a guessed name, while intermediate
  Name[zh_Hans]/Name[zh_CN] and Name[C]-beside-plain remain
  decline-by-design. Residuals: KDE locale chain unverified
  offline, stored username with invisible chars the signature
  does not cover stays Wrong by design, Windows schtasks XML
  shape needs a real-machine smoke, scheduler drift-probe cost
  is one crontab -l / schtasks /query per marker-current entry
  at startup, real Windows/macOS/desktop behaviour remains
  DOC-20, maintainer decisions, glyph/halftone oracle.
- Three more audit slices merged 2026-12-22 (merged head c048f5c
  targeted green `-j1`: engine license/display_text 30/0, app
  scheduler 144/0, ui type_ahead 27+7+7/0 Xvfb; slice Windows/
  macOS cross-checks pass): menu/context/popup type-ahead now
  drops the full shared invisible set from the typed prefix
  instead of poisoning it until the 1s timeout (invisible-only
  key events fall through without consuming the key or flipping
  keyboard mode; script-context VS/filler/flag/ZWJ-ZWNJ kept,
  Recent rows match on the displayed label); pasted serials
  strip the full invisible set before classification so a valid
  key copied from web/email/PDF with tag chars, fillers, bidi
  overrides or space-lookalikes still activates, while visible
  lookalikes and altered serials still fail and
  artifacts-only credentials count as empty; and the scheduler
  same-slot race residual was wrong — a present-but-drifted OS
  registration (Linux crontab block, Windows schtasks XML
  fields) now heals at apply_all instead of the marker making
  the wrong schedule permanent (macOS plist drift already
  healed, now pinned; hand-deleted OS entries still stay
  deleted by design on all backends). Residuals: launcher and
  edit-dialog combo type-ahead are separate paths still
  unaudited for the invisible set, stored username with
  invisible chars the signature does not cover stays Wrong by
  design, Windows schtasks XML shape needs a real-machine
  smoke (unparseable shapes trust the marker, the old
  behaviour), probe cost is one crontab -l / schtasks /query
  per marker-current entry at startup, real Windows/macOS/
  desktop behaviour remains DOC-20, maintainer decisions,
  glyph/halftone oracle.
- Three more audit slices merged 2026-12-22 (merged head 66c560c
  targeted green `-j1`: engine display_text/fold/macos bare-name
  8/0, app runner title 1/0, ui fallback_prompt/licensing/
  dialog_text/autostart 70/0 Xvfb): the ui fallback-prompt bound
  text, app runner-prompt title and register-username cleanup
  now use the shared invisible set (tag chars, Hangul fillers,
  braille blank, stray variation selectors escaped or dropped,
  joining ZWJ/ZWNJ, flag sequences and script-context marks
  intact, editable initial text verbatim) instead of the older
  subsets; macOS bare-name bundle lookup folds all 104 Unicode
  full case-fold expansions (Armenian ligatures, Greek
  prosgegrammeni/ypogegrammeni and dialytika forms, remaining
  Latin) with exact case winning and ambiguous variants
  declining; and autostart %c expands for script locales
  (zh_Hans_CN, zh_Hant_TW, sr_Latn_RS) only where the desktop
  spec chain and the GLib chain (probed live: full form then
  bare lang, modifier before country, trailing C) select the
  same Name, declining on any disagreement instead of probing
  or healing with a guessed name. Residuals: intermediate
  Name[zh_Hans]/Name[zh_CN] and Name[C]-beside-plain decline by
  design, KDE chain unverified offline, menu type-ahead and
  engine serial cleanup invisible sets unaudited, same-slot
  OS-side scheduler races self-heal at the next apply_all,
  real Windows/macOS/desktop behaviour remains DOC-20,
  maintainer decisions, glyph/halftone oracle.
- Three more audit slices merged 2026-12-22 (merged head 662a3b4
  targeted green `-j1`: engine display_text/bounded_warning/
  macos bare-name 8/0, app scheduler/bounded 145/0 on rerun
  after one unnamed flaky fail at 144/1, ui dialog_text/
  licensing 33/0 Xvfb; slice Windows/macOS cross-checks pass):
  the bounded-line invisible set now lives in one shared
  engine display_text module, so app bounded lines, engine
  warning lines and the licensing display escape/drop tag
  chars, Hangul fillers, braille blank and stray variation
  selectors like the UI labels instead of showing blank or
  space-lookalike text, while joining ZWJ/ZWNJ and script-
  context marks stay intact; scheduled.json saves merge
  across processes under a bounded advisory lock (three-way
  merge of the saver's delta onto fresh disk state, unlocked
  fallback with warning on timeout) so a stale snapshot can
  no longer drop a concurrent registration or resurrect a
  removed entry; and macOS bare-name bundle lookup folds
  exotic case spellings (ſ, ß/ẞ→ss, Latin ligatures, İ)
  with exact case still winning and ambiguous variants
  declining. Residuals: ui fallback-prompt bound text, app
  runner-prompt title and the register-username cleanup
  still use the older invisible set, same-slot OS-side
  scheduler races self-heal at the next apply_all, non-Latin
  fold expansions (Armenian ligatures, Greek prosgegrammeni)
  do not match, real Windows/macOS/desktop behaviour remains
  DOC-20, maintainer decisions, glyph/halftone oracle.
- Three more audit slices merged 2026-12-22 (merged head 8455449
  + stale-assert fix 15dcde9, targeted green `-j1`: ui
  dialog_text/welcome 14/0 Xvfb, app scheduler 138/0, engine
  macos bare-name 3/0; slice Windows/macOS cross-checks pass):
  tag chars, Hangul fillers and braille blank (plus stray
  variation selectors and other default-ignorables) are now
  escaped in bounded labels / dropped in titles outside their
  script context, while subdivision-flag tag sequences, braille
  and Hangul spelling, emoji/CJK variation selectors and
  joining ZWJ/ZWNJ stay intact; scheduled.applied.json marker
  updates serialise across processes with a bounded advisory
  lock (directory flock on Unix, never-deleted sibling lock
  file on Windows, unlocked fallback on timeout) so a lost
  tombstone can no longer re-arm an expired OneTime task or
  strand a re-added entry unregistered; and macOS bare-name
  OPEN FILE folds app-bundle case on case-sensitive volumes
  (exact case wins, ambiguous variants decline with a warning).
  Residuals: app/engine bounded-line twins and the licensing
  display still use the older invisible set, operation-level
  stale-snapshot and scheduled.json store RMW remain unlocked
  cross-process, exotic case folds (ſ/ß/ligatures) do not
  match, real Windows/macOS/desktop behaviour remains DOC-20,
  maintainer decisions, glyph/halftone oracle.
- Three more audit slices merged 2026-12-22 (merged head f4da080
  targeted green `-j1`: app scheduler 136/0, ui autostart/
  dialog_text/menu_nav/recent/launcher 171/0 Xvfb): invisible-
  format chars (zero-width, bidi, soft hyphen, deprecated format,
  annotation anchors) are now bounded/escaped in message-box and
  prompt titles and in Recent/Welcome/launcher row labels,
  tooltips and accessible names, while ZWJ/ZWNJ in a joining
  context (emoji sequences, Indic conjuncts) stay intact and the
  stored path/action payload remains verbatim; the stale
  relative-TryExec and OnlyShowIn-heal residuals turned out
  already fixed, now pinned by a combined heal test (stale
  relative guard dropped, restriction and user keys preserved);
  and the crontab lockfile open is hardened against a FIFO swap
  (`exec 9<>`, no indefinite block in the timeout-less OneTime
  self-delete) and age-cleanup split-brain (touch after acquire),
  fingerprint cron8. Residuals: message-body text stays verbatim
  by design, tag chars/Hangul fillers/braille blank unescaped,
  manual `crontab -e` still races the app lock, deliberate
  lockfile unlink still split-brains, scheduled.applied.json
  marker RMW unlocked (idempotent re-apply), real
  Windows/macOS/desktop behaviour remains DOC-20, maintainer
  decisions, glyph/halftone oracle.
- Three more audit slices merged 2026-12-22 (merged head 36f0a1d
  targeted green `-j1`: engine sweep/orphan/staging/bare_name
  12/0, ui autostart 21/0 Xvfb, engine windows-gnu and slice
  aarch64-apple-darwin cross-checks pass): autostart %c expands
  from the localised Name selected by the session locale
  (LANGUAGE list, then LC_ALL/LC_MESSAGES/LANG, spec fallback
  chain, localised match wins over the plain Name) instead of
  declining whenever any Name[locale] is present; staging-orphan
  sweeps reclaim orphans for non-UTF-8 destination names by
  matching native name units (Unix bytes, Windows UTF-16)
  instead of skipping them forever, lossy lookalikes never
  attributed; and macOS bare-name OPEN FILE also searches
  ~/Applications first, both Utilities folders and the system
  bin dirs, so Terminal/Activity Monitor and system tools
  resolve from a stripped PATH. Residuals: spec-vs-GLib
  modifier/country chain order, script locales (zh_Hans_CN)
  decline, bare document names outside cwd still unresolved on
  macOS (needs a maintainer decision to search home folders),
  lowercase app names on case-sensitive APFS, real
  Windows/macOS/desktop behaviour remains DOC-20, maintainer
  decisions, glyph/halftone oracle.
- Three more audit slices merged 2026-12-22 (merged head bafff14
  targeted green `-j1`: engine macos_/launcher_/sweep_orphan
  41/0, ui autostart/guarded_write 26/0 Xvfb; slice
  aarch64-apple-darwin engine cross-check pass): autostart
  probing expands embedded unquoted %c (entry Name) and %k
  (desktop file location) in the Exec program token instead of
  healing over a working entry, and declines (no probe, no
  heal) on embedded %i, missing/localized Name or unknown
  location; macOS OPEN FILE resolves bare names (cwd file,
  PATH executable, standard bin dirs incl. Homebrew, then app
  bundles) instead of handing them verbatim to `open`, which
  never searches PATH, so `OPEN FILE python3`/`Safari` work
  from the GUI's minimal PATH; and legacy plain
  `.omr-save.tmp.*` staging orphans are reclaimed by the
  per-destination sweep instead of leaking forever in macro
  folders. Residuals: localized-Name %c entries decline rather
  than expand per locale, unknown Exec codes stay literal,
  bare document names outside cwd still unresolved on macOS,
  non-UTF8 destination names skip per-destination sweep,
  real Windows/macOS/desktop behaviour remains DOC-20,
  maintainer decisions, glyph/halftone oracle.
- Three more audit slices merged 2026-12-22 (merged head 8f7c469
  targeted green `-j1`: ui autostart/prompt_label/bounded_message
  pass Xvfb, engine linux_open_file/desktop_entry/
  unresolved_association 15/0): autostart target probing expands
  embedded unquoted Exec field codes in the program token
  (`"/opt/a b"%f` probes `/opt/a b`) instead of treating a working
  entry as stale and healing over it, with mixed quoted/unquoted
  tokens pinned; Linux OPEN FILE keeps arguments for documents
  whose handler only resolves via [Added Associations], a
  subdirectory desktop entry, or legacy applnk/, instead of
  falling back to xdg-open and dropping them; and main-UI prompt
  labels wrap/grow/elide instead of clipping, fallback message
  bodies scroll, and native message boxes bound body/title at the
  choke point. Residuals: %c/%k/%i embedded in the program token
  stay literal, truly unassociated documents still drop arguments
  with a warning, message-dialog visual/native checks and real
  desktop behaviour remain DOC-20, maintainer decisions,
  glyph/halftone oracle.
- Three more audit slices merged 2026-12-22 (merged head 93c606c
  targeted green `-j1`: engine url 2/0, app runner_prompt 12/0,
  ui autostart 18/0): opaque URLs with slashes but no query
  (`custom:open/item`, fragment-only, backslash in query) now
  dispatch to their scheme handler instead of being absolutised
  as paths or env-expanded; long REPEAT/SET CLIPBOARD runner
  prompt labels wrap and grow the dialog (elide past 6 lines)
  instead of clipping silently, with message/title display
  bounds; and quoted Exec field codes in autostart entries stay
  literal instead of marking the entry broken. Residuals:
  real scheme-handler/desktop and macOS dispatch, runner
  prompt visual check, mixed quoted/unquoted Exec token pin,
  DOC-20, maintainer decisions, glyph/halftone oracle.
- Three more audit slices merged 2026-12-22 (merged head 3f6c34e
  targeted green `-j1`: engine linux_open_file/desktop_entry/
  window_title/decode_title 21/0; slice Windows/macOS
  cross-checks pass): OPEN FILE spawn failures with arguments
  no longer fall back to xdg-open and silently drop them (the
  failure is reported; the no-arguments fallback and the
  unresolved-association document fallback now warn through
  the pending-warning GUI queue instead of stderr alone);
  associated desktop-entry launches honour Path= as the
  working directory (spawn, /bin/sh retry and pkexec) and
  TryExec= as a launch guard, declining with a logged reason
  instead of launching in the wrong directory or past a
  missing guard; and window titles share one 4096-character
  bound on every backend instead of 255 UTF-16 units
  (Windows), 255 chars (Linux X11) or vanishing past 1023
  UTF-8 bytes (macOS). Residuals: unresolved-association
  documents still drop arguments with a warning, pkexec cwd
  inheritance and real Windows/macOS/desktop behaviour remain
  DOC-20, macOS bare-name PATH resolution unverified,
  HWND/X11-id reuse race.
- Three more audit slices merged 2026-12-21 (merged head 6d92320
  targeted green `-j1`: engine split/title/like 15/0, launcher
  bin 41/0 Xvfb): OPEN FILE argument splitting on Linux/macOS
  now treats only space/tab as separators (NBSP and other
  Unicode whitespace inside an argument, e.g. screenshot file
  names, no longer split it in two; tilde word-boundary aligned);
  window-title wildcard and regex-evaluator case folding now
  covers variant lowercase letters (final sigma and kin) so a
  Greek title matches the same in wildcard and regex arms; and
  a tray Show/double-click while the launcher's save-confirm
  modal is open defers until the modal closes instead of
  stranding the launcher with neither window nor tray icon.
  Residuals: desktop-entry Path=/TryExec ignored on associated
  launch, macOS bare-name PATH resolution unverified, silent
  xdg-open fallback drops arguments, title truncation differs
  per backend, HWND/X11-id reuse race; real Windows/macOS/
  desktop behaviour remains DOC-20.
- Three more audit slices merged 2026-12-21 (merged head bf87d55
  targeted green `-j1`: ui open_documents 14/0 Xvfb, app
  file_assoc 25/0, engine linux_wayland_clipboard 6/0; slice
  macOS cross-check pass): empty open-documents records
  (direct-object or list entries with no items) are now a no-op
  like empty list/null, while non-empty records still notice as
  malformed; mimeapps.list commits serialise between the app's
  own processes with a bounded advisory flock on the containing
  directory (timeout/failure falls back unlocked, no lockfile
  left behind); and Wayland portal clipboard refusals with a
  specific DBus error kind now surface as read failures instead
  of folding into empty, with only the generic Failed kind
  (ambiguous with no-owner/non-text) still folding silently.
  Residuals: external mimeapps writers do not honour the lock
  (re-read guard only), generic-Failed portal refusals still
  fold by design, real Windows/macOS/desktop behaviour remains
  DOC-20.
- Two more audit slices merged 2026-12-21 (merged head 784c58c
  targeted green `-j1`: ui open_documents 14/0 Xvfb, engine
  clipboard/windows_pure/linux_wayland 159/0+4 ignored; slice
  macOS/Windows cross-checks pass): empty macOS open-documents
  events (empty list/null direct object, blank URL entries) are
  now a no-op instead of queueing a spurious could-not-resolve
  notice, while broken aliases and malformed/non-local URLs
  still notice; and the last clipboard error-vs-empty folds are
  split — the Wayland portal propagates owner-answered drain/
  decode failures to the snapshot warn-once path (refused calls
  before any owner signal still read as empty/non-text, UTF-8
  MIME types decode strict instead of lossy-restoring U+FFFD),
  and a Windows snapshot retaining nothing but skipped GDI
  formats reads as partial instead of clean-empty. File-assoc
  residuals (mimeapps race, current_exe silent skip) audited
  stale — already fixed in ab18097, pin tests rerun green
  (app file_assoc 23/0, ui 1/0), no commit. Residuals: portal
  refused-before-owner-signal still folds silently by design,
  mimeapps re-read-to-rename window has no cross-process lock
  other writers honour, empty-record open-documents payloads
  still notice as malformed; real Windows/macOS/desktop
  behaviour remains DOC-20.
- Three more audit slices merged 2026-12-21 (merged head 0165f78
  targeted green `-j1`: ui autostart/open_documents 30/0 Xvfb,
  app scheduler 134/0): autostart heal preserves user comment
  lines verbatim per group (preamble/entry/action, comment-only
  entries carried, commented-out disabling/Exec keys stay
  comments, oversize/control-char comments decline the heal
  instead of being dropped; blank lines and key order remain
  formatting-only); crontab no-crontab recognition is anchored
  (bare/prefixed `no crontab for`, BusyBox can't-open ENOENT,
  empty-stdout guard, fingerprint cron7) so a real read error
  whose spool path contains those words no longer reads as
  empty and clobbers existing jobs; and open-document file URLs
  reject percent escapes with a leading `+` instead of decoding
  them into control bytes. Residuals: unverified cron wordings
  still abort safely, empty macOS open-documents events can add
  a spurious notice; real Windows/macOS/desktop behaviour
  remains DOC-20.
- Three more audit slices merged 2026-12-21 (merged head 75f8320
  targeted green `-j1`: ui autostart/heal/dialog_text/file_drop/
  bounded 59/0 Xvfb, app scheduler 134/0): autostart heal now
  preserves other user desktop keys and action groups verbatim
  (custom/localized Name/Comment/Icon/Terminal, Categories,
  X-Custom, live TryExec guard) without resurrecting disabling
  or Exec-bypass keys, and declines to heal instead of dropping
  data when preserved content exceeds caps; the bounded display
  line implementation moved into the shared dialog_text module
  with bounded prefix+tail retention (byte-identical output,
  exact elision boundary pinned; app/engine copies stay separate
  by design, semantics differ); and crontab scripts work under a
  minimal PATH (/bin/sh absolute, system dirs appended so
  profile-only tools still resolve, fingerprint cron6) instead
  of scheduling silently never firing or OneTime blocks leaking.
  Residuals: desktop comment lines not preserved, oversize user
  keys leave entry unhealed (Settings OK is the manual path),
  unknown "no crontab" wordings still abort safely, inherited
  writable PATH entries still win by design; real
  Windows/macOS/desktop behaviour remains DOC-20.
- Three more audit slices merged 2026-12-21 (merged head d49d494
  targeted green `-j1`: app scheduler 133/0 on rerun — one
  timing-ceiling probe-rotation test flaked once under load and
  passes isolated, ui autostart 15/0 Xvfb, engine csharp_runner
  58/0): crontab upsert/remove/OneTime self-delete now serialise
  their read-modify-write across processes with a per-uid flock
  inside the scripts (fingerprint cron5 reinstalls old blocks;
  no-flock/symlink lockfile falls back unlocked, manual
  `crontab -e` still races); autostart heal preserves desktop
  gating/scheduling keys (KDE condition/after, GNOME phase/delay,
  MATE delay, LXQt need-tray) verbatim or declines to heal; RUN
  CSHARP temp cleanup retries with bounded backoff plus a
  detached background retry, and the throwaway build is NuGet-
  isolated (project-local config clearing sources, cache env
  inside the temp project) so a parent nuget.config cannot
  redirect or break restore. Residuals: other user desktop keys
  still dropped on heal, real dotnet SDK run and real
  cron/desktop behaviour remain DOC-20.
- Two more audit slices merged 2026-12-21 (merged head a1f766b
  targeted green `-j1`: engine clipboard 62/0 +1 ignored, app
  file_assoc 21/0; slice Windows/macOS cross-checks pass):
  TYPE TEXT now warns once when the clipboard snapshot could not
  be read, instead of overwriting the user's clipboard and
  silently losing the original contents (empty/non-text still
  restores quietly); and .mcr file association heals a corrupt
  mimeapps.list (junk lines, broken group headers, BOM, CR-only
  endings no longer make GIO ignore every default while
  registration reports success), absolutizes exe/base/icon paths
  before persisting, quotes control chars in Exec, and skips
  rewriting unchanged files so re-registering over a correct
  read-only file succeeds without inode/mtime churn. Insert-spec
  audited clean (57 buttons/49 ids, clone view, icons, Slint menu
  twins all match; ui insert_spec 8/0, palette/context_menu
  14/0), no commit. Residuals: some backends fold clipboard
  read-failure into empty text and Windows all-formats snapshot
  can restore partial formats silently (needs backend error-vs-
  empty split); mimeapps.list concurrent-edit race and silent
  skip when current_exe() fails in the UI caller; no automated
  spec-vs-Slint-menu drift test; real Windows/macOS/desktop
  behaviour remains DOC-20.
- Three more audit slices merged 2026-12-21 (targeted tests green
  on the merged head 8437241: ui file_drop/dialog_text/edit_flow/
  autostart 215/0, Xvfb `-j1`): notice lines now escape zero-width
  chars (U+200B-200D), word joiner (U+2060) and soft hyphen
  (U+00AD) so crafted filenames cannot hide or reshape text; the
  macro path in the window title is bounded and escaped instead
  of verbatim lossy text; and autostart healing covers relative
  TryExec guards while preserving desktop-entry restrictions
  (Windows cross-check pass). Residuals: real Windows/macOS/
  desktop behaviour remains DOC-20.
- Three more audit slices merged 2026-12-21 (targeted tests green
  on the merged head 54efae0: engine backend_warnings 6/0, ui
  dialog_text/backend_warning/bounded 21/0, app
  bounded/malformed/scheduler_warning 7/0, Xvfb `-j1`): backend
  overrides (Linux/macOS/Windows/mock/headless/Wayland-hotkeys/
  process-match) now log and queue bounded escaped warning lines
  with dedup still on the raw key+message; the recorder/launcher
  dialog-text twins are one shared `dialog_text` module
  (semantics unchanged, macro-authored length-only cap kept
  separate by design); and app CLI/compile/runner/scheduler
  error and log text bounds untrusted argv/path/store/parser
  text at the splice point, with malformed/unparseable reports
  capped at 8 lines plus a true total. Residuals:
  bounded_display_line copies remain in dialog_shell.rs, main.rs
  and the launcher bin (source pins to update when sharing);
  macOS/Windows backend code verified by rustfmt/mirror only;
  OS io::Error chain text and per-entry apply-all warning count
  stay as-is; real Windows/macOS/desktop behaviour remains
  DOC-20.
- Three more audit slices merged 2026-12-21 (targeted tests green
  on the merged head e82b31c: ui record_play 66/0, ui bin bounded
  4/0, engine host 20/0 with 4 pre-existing X11 ignores, Xvfb
  `-j1`): recorder-side backend warnings drained in
  `take_ui_requests` are now bounded escaped lines (zero-width
  dropped, dedup on the rendered line, cap 8 dialogs per drain
  plus an omitted-count summary, seen set capped/reset, empty
  warnings skipped; dialog and status both get the rendered
  line); the 13 remaining verbatim `{e}`/`{error}` splices in
  main.rs (cannot-create-main-window log + dialog, single-instance
  forward/lock, association, instance server, startup-load,
  strip creation, reload/ShowMe/drop load lines,
  cannot-load error half, window.run) render as one bounded
  escaped line; and the engine default warning queue logs a
  bounded escaped line to stderr (dedup still on the raw key+msg)
  with per-kind tracking keyed by hash instead of raw kind
  strings. Residuals: backend overrides (Linux/macOS/Windows/
  mock) still log/queue warning text verbatim — they can now call
  the pub(crate) `bounded_warning_line`; the recorder/launcher
  dialog-text helpers are twins pending a shared module;
  exception/panic and macro-authored text stay verbatim by
  design; real Windows/macOS/desktop behaviour remains DOC-20.
- Three more audit slices merged 2026-12-21 (targeted tests green
  on the merged head c7360b6: ui dialog_shell/launcher_runtime/
  record_play 179/0, Xvfb `-j1`): the remaining verbatim `{e}`
  error strings in dialog_shell (load/import read+parse errors,
  dialog-failure, startup-gate, task-scheduler, licence-persist,
  exception-dialog fallback, geometry, handoff, relaunch) now
  render as one bounded escaped line like the save/schedule
  surfaces (the PickSaveFile arm was already bounded and is now
  pinned); backend warnings drained in the launcher are bounded
  escaped lines (zero-width dropped), deduped on the rendered
  line, capped at 8 dialogs per drain plus an omitted-count
  summary, and the seen set is capped/reset instead of retaining
  raw strings for the process lifetime; duplicate-LABEL warnings
  during playback coalesce into one counted dialog per play,
  playback dialog text/titles are capped (4096/256 chars), and
  merge-index/scroll-delta arithmetic saturates. Residuals:
  recorder-side `take_ui_requests` still drains backend warnings
  verbatim; main.rs "cannot create main window: {e}" stays
  verbatim; engine-side warning queue/stderr stays verbatim;
  exception/panic and macro-authored text stay verbatim by
  design; real Windows/macOS/desktop behaviour remains DOC-20.
- Three more audit slices merged 2026-12-21 (merged head fadffe3;
  verify of previous head fa17ca1: ui command_list/dialog_shell/
  menu_nav/dropdown 134/0; merged-head targeted ui licensing/
  dialogs_misc/launcher 165/0 and launcher bin 40/0, Xvfb `-j1`):
  command-list phantom selection/reveal rows dropped and detail
  text flattened; save/schedule error text bounded in the dialog
  shell; dropdown type-ahead buffer resets on open-state change;
  the duplicated display-name sanitiser is now one shared
  pub(crate) helper (title + About, semantics unchanged); launcher
  error/path/argv text is a bounded escaped line in dialogs and
  log lines, and the duplicate-chord warning caps groups/paths
  with an omitted count. A stale launcher re-sort source pin
  (count 4, now 8 with added unit tests) was updated. Residuals:
  backend warnings drained in the launcher stay verbatim (engine
  side); PickSaveFile `{e}` strings in dialog_shell stay verbatim
  where not yet bounded; real Windows/macOS/desktop behaviour
  remains DOC-20.
- Two more audit slices merged 2026-12-21 (targeted tests green on
  merged head 0eb48a4: ui dialog_shell 69/0, bin bound 4/0 and
  type_ahead 7/0 under Xvfb, `-j1`; the type_ahead run also closes
  the owed bin rerun from the lost-libxkbcommon batch): IF-dialog
  chrome (Test/Help) now shares the close-claimed guard, so a
  queued Test/Help after Cancel/X/OK no longer re-commits a
  cancelled edit or shows a zombie popup; and every "Cannot
  load/import {path}" error box and log line in dialog_shell.rs
  and main.rs (open/recent/import, file-watch reload, ShowMe,
  file-drop) plus the unknown-argument diagnostic now render the
  untrusted path/arg as a bounded escaped line instead of
  verbatim. Residuals: the display-name sanitiser is still
  duplicated; the PickSaveFile "cannot save {name}" log line and
  the `{e}` error strings stay verbatim; TrialForm caption stays
  stale after a refused register exit (deliberate); close+reopen
  of a menu within one 50ms shell tick can keep a stale type-ahead
  prefix; real Windows/macOS/desktop behaviour remains DOC-20.
- Two more audit slices merged 2026-12-21 (targeted tests green on
  merged head 090d61d: ui dialogs_edit2 48/0, dialog_shell 67/0
  under Xvfb, `-j1`; the previous batch's owed merged-head
  re-verify also closed on 16aa2aa: dialogs_edit3/4/misc 130/0):
  batch-2 edit-dialog aux callbacks are single-shot — a queued
  Test/IF-Test/browse/refresh/title-picked/get-size after
  Cancel/X no longer commits a cancelled edit, launches a file,
  or opens a zombie picker; and a refused exit after a successful
  Register now syncs the licensed snapshot (menu + title suffix)
  before the exit attempt instead of staying stale until restart.
  Residuals: `attach_if_chrome` in dialog_shell still lacks the
  shared close-claimed guard (queued Help can show a zombie popup;
  queued IF Test can surface a zombie error popup); the
  display-name sanitiser is still duplicated; TrialForm caption
  stays stale after a refused register exit (deliberate — refresh
  would clear the retry fields); real Windows/macOS/desktop
  behaviour remains DOC-20.
- Three more audit slices merged 2026-12-21 (merged head e272b45;
  per-slice targeted tests green under Xvfb `-j1`: dialogs_edit3
  41/0, dialogs_edit4 50/0, dialogs_misc 39/0; merged-head
  re-verify closed on 16aa2aa, 130/0): batch-3
  edit dialogs (FindPixel/IfPixel/FindImage/IfImage) and batch-4
  (13 dialogs incl. code editor) close paths are single-shot — a
  queued OK/Test after Cancel/X no longer commits a cancelled
  edit, queued pick/capture/help/browse/Test-launch no longer run
  on a closed dialog, and a picker/overlay restore can no longer
  re-show a finished dialog as a zombie; the About dialog now
  sanitises the registered name at its boundary (one bounded
  line, no forged lines/bidi/zero-width). Residuals:
  dialogs_edit2 close paths still unaudited; the display-name
  sanitiser is duplicated (licensing.rs copy is private — make
  pub(crate) and share); stale licensed state after a refused
  exit (dialog_shell apply_register_result); real
  Windows/macOS/desktop behaviour remains DOC-20.
- Three more audit slices merged 2026-12-21 (targeted tests green
  on merged head 74dc9c2: ui dialogs_edit1/licensing/context_menu
  72/0 under Xvfb, `-j1`): batch-1 edit dialogs (Mouse/Keyboard/
  Delay/WaitForWindow/WaitForUser/WaitProcess) are single-shot —
  a queued OK after Cancel/X no longer commits a cancelled edit,
  a second OK cannot re-commit a stale draft, and queued capture/
  F3-hide/help/refresh no longer run on a closed dialog;
  licence registration rescues paste artefacts in the username
  like the serial (exact form first, cleaned retry persisted),
  format-only/whitespace-only credentials classify correctly,
  extreme pastes are capped before verify, the registered name
  renders as one bounded line, and an Ok/Expired serial no
  longer touches the trial marker via the Register dialog;
  context-menu leaf/separator rows carry submenu height 0 per
  the Slint contract (was border-only 2), with tree invariants
  pinned. Residuals: batch-3/4 edit-dialog close paths still
  unaudited; About dialog bypasses the display-name sanitiser
  (dialog_shell/dialogs_misc); stale licensed state after a
  refused exit; real Windows/macOS/desktop behaviour remains
  DOC-20.
- Three more audit slices merged 2026-12-21 (merged head 37070fd;
  ui lib file_drop + strips + type_ahead 77/0 under Xvfb, `-j1`;
  bin type_ahead 6/1 — the one failure is environmental, the VM
  lost `libxkbcommon-x11.so` and apt was wedged, so that bin test
  is still owed a rerun once the library is back; it passed 7/7
  in the slice run): context-menu and popup type-ahead now share
  the main-menu buffer semantics (printable Unicode incl.
  Vietnamese, same-letter case cycling, synchronous reset on nav
  keys and submenu/popup identity change, 256-char cap) instead
  of ASCII-only filtering with a stale prefix surviving nav keys;
  dropped-path text is a bounded escaped line from creation on
  every plan branch, and the file-drop load-error/not-found/log
  path renders through the same helper instead of verbatim (a
  newline in a name can no longer forge a line there); and the
  Recent popup is sized for its real row chrome (58px, was 50)
  and wide glyphs (CJK/emoji/m/w), so the longest recent path is
  no longer always elided. Residuals: similar verbatim
  `Cannot load {path}` text in dialog_shell.rs (open/recent/
  import) and the ShowMe path in main.rs; close+reopen of a menu
  within one 50ms shell tick can keep a stale type-ahead prefix;
  wide-glyph width is a class heuristic, not the system fallback
  face measured; real desktop behaviour remains DOC-20.
- Three more audit slices merged 2026-12-20 (targeted tests green
  on the merged head 52bd9ae: ui icons/record_tap 14/0 under
  Xvfb, `-j1`; chrome_monitor is macOS-cfg-gated so it was
  verified by `cargo check --target aarch64-apple-darwin`
  instead): the macOS dialog close button no longer fires on
  mouse-down — press arms, release inside the button closes,
  drag-off cancels, and armed drag/close state cannot latch
  across AppKit's tracking loop; unknown icon names are no
  longer cached, so distinct bogus names cannot grow the
  thread-local icon cache without bound (bundled names still
  decode once); and the Wayland portal recording-error reason
  is trimmed, flattened to one line and capped at 512 chars
  instead of interpolating an unbounded compositor string into
  the warning dialog. Residuals: real macOS press/drag-off
  feel and Wayland portal behaviour remain DOC-20.
- Three more audit slices merged 2026-12-20 (targeted tests green
  on the merged head a589193: engine macro_path 17/0, ui
  file_watch/open_documents 50/0, `-j1`): the file-watch
  self-write window no longer drops external writes at its
  open/close edges (snapshot before the window opens, recheck
  after it closes), and reload prompts coalesce across path
  spellings of the same file instead of prompting twice; the
  deferred open-documents queue caps retained skipped notices
  at 256 and folds overflow into the counted summary instead
  of growing without limit while a modal defers the drain; and
  OPEN WEBSITE local paths resolve Windows separator spelling
  like OPEN FILE already did, instead of handing the launcher a
  literal backslash name that misses silently. Residuals: an
  external change landing before a deliberate save's snapshot is
  still overwritten by that save (caller behaviour), notice/path
  string length is uncapped (count only), UNC spelling on Unix
  still translates when it exists, and real Windows/macOS/
  desktop behaviour remains DOC-20.
- Six more audit slices merged 2026-12-20 (targeted tests green
  on the merged head a481832: engine clipboard/csharp_runner/
  command_parsers 119/0, ui edit_flow/fallback_prompt/popup_nav
  200/0 under Xvfb, `-j1`): GOTO/PLAY MACRO/IF FILE EXISTS no
  longer truncate label/filename text containing the field
  separator on reload, and REPEAT anchors its last two fields so
  separator text in the prompt cannot shift the random flag;
  the fallback prompt bounds extreme text and keeps the first
  answer; stale popup highlight is cleared instead of pinned;
  the paste chord aborts with a warn-once when a checked key
  injection fails instead of typing a literal `v`, pasting
  nothing silently, or leaving the held-key registry lying;
  RUN CSHARP keeps head+tail of capped build output so late
  `Line N: msg` diagnostics survive warning spew; and a pending
  edit dialog resolves its row by identity after a record merge
  shifts the list instead of overwriting an innocent row (or a
  just-recorded one) and collapsing selection onto it.
  Residuals: compile-error message length uncapped, a narrow
  temp-dir leak window if quit lands during post-exit drain,
  clipboard owner-death/binary behaviour lives in the backends,
  and real Windows/macOS/desktop behaviour remains DOC-20.
- Four more audit slices merged 2026-12-20 (targeted tests green
  on the merged head 3d1a9e4: engine interrupt 8/0, ui
  palette/insert_spec 12/0, launcher bin click filters 6/0
  under Xvfb, `-j1`; interrupt cross-check for
  x86_64-pc-windows-gnu and aarch64-apple-darwin pass):
  interrupt cleanup is serialized and deduped, picks up
  cleanups registered mid-pass, guards re-entrancy, a second
  signal/console event during cleanup force-exits instead of
  queueing behind a wedge, the signal pipe write end is
  non-blocking, a broken pipe restores the default handler,
  and a failed install no longer latches the process without
  handlers for life; launcher Ctrl+Shift+click unions the
  anchor range into the existing selection like the command
  list (stale anchor re-anchors, stale selected ids drop,
  ghost rows in view survive); palette entries without an
  icon fall back to the documented default instead of a blank
  rail button (separators stay blank); and insert-spec
  coverage/entry-shape invariants are pinned with no
  behaviour change. Residuals: a second signal arriving
  before the first is read still queues (bounded by the 2s
  watchdog), a narrow late-registration race and partial
  sigaction success remain, GUI-quit cleanup has no watchdog,
  the palette fallback icon renders 16px (no 24px asset),
  launcher click routing is unit-verified only, and real
  Windows/macOS/desktop behaviour remains DOC-20.
- Four more audit slices merged 2026-12-20 (targeted tests green
  on the merged head e3aa708: engine recording 52/0, ui
  command_list/type_ahead/tray/context_nav/popup_nav 85/0,
  `-j1`): recording saturates extreme mouse coordinates instead
  of overflowing offsets/foreground-relative subtractions,
  guards a degenerate wheel units-per-notch against division by
  zero, and splices a long merge-at-cursor in one pass instead
  of O(n*m) inserts; Ctrl+Shift+click in the command list now
  adds the anchor range to the existing selection (anchor kept
  for re-extend, stale rows dropped) instead of replacing it;
  context-menu and dropdown-popup type-ahead lowercase the
  needle like the menu strip, so Shift/uppercase/IME input
  matches again; and the Linux tray icon flag rolls back when
  the StatusNotifierWatcher dies mid-show, so the icon cannot
  latch Active and pop over a restored window. Residuals: the
  launcher has its own click_selection copy with the same
  Ctrl+Shift pattern (separate slice), plain `I` also matches
  `İ...` rows (consistent with menu_nav), ksni swallows D-Bus
  update errors, and real watcher-restart/Windows/macOS tray
  behaviour remains DOC-20.
- Three more audit slices merged 2026-12-20 (targeted tests green
  on the merged head 5082263: engine license/collection 55/0,
  app cli 33/0, compile bin 21/0, run bin 8/0, `-j1`): CLI parse
  errors now name the problem instead of a bare usage dump —
  `-o -x.exe` and friends point at the `--output=-x.exe`
  spelling, an empty input path is a parse-time usage error,
  extra/missing positionals are named, dash-leading inputs hint
  at `--`, and the GUI no longer silently swallows a repeated
  `--`/`-psn_` prefix; stored/imported licence credentials
  tolerate paste artifacts (NBSP/BOM/zero-width in a pasted
  serial, whitespace around a stored username) instead of
  locking a valid licence out as `Wrong`, and extreme
  `trial_days` values saturate instead of panicking; and the
  command collection's `last_cmd_played` saturates at extreme
  indices like every other collection API, with boundary and
  600-operation mixed-sequence invariants pinned against a Vec
  model. Residuals: `-o=x`/`-ox` stay rejected, licence expiry
  at midnight on the expiry date and case-sensitive usernames
  are pinned spec (changing either is a maintainer policy
  call), an inserted LABEL is not registered in the document
  label map (no current consumer; playback rebuilds fresh),
  and real Windows/macOS/desktop behaviour remains DOC-20.
- Three more audit slices merged 2026-12-20 (targeted tests green
  on the merged head c269364: engine flow_edges 46/0, engine
  date/text/environment/keyboard 42/0, app compile/licensed
  32/0, `-j1`): TYPE DATE (and the compiled runner's TYPE
  ENVIRONMENT format) no longer expands literal private-use
  characters as format specifiers when a pasted format contains
  the whole BMP private-use block — the marker pool now spans
  all three private-use areas — and format expansion is
  single-pass instead of quadratic on long pasted formats full
  of fraction/year tokens, so playback no longer hangs past
  the stop check; compile-to-EXE now rejects an executable
  image as input instead of reporting "Build successful" with
  zero commands, rejects an unreplaceable output (FIFO,
  hard-linked) before reading the runner template or prompting
  to overwrite, and `--licensed` overrides no longer load (or
  sweep/import into) the persisted licence store; and playback
  control flow was audited clean — multiple ELSE, pause/resume
  and breakpoint inside nested REPEAT, REPEAT prompt counts
  0/negative, and side effects inside a skipped IF branch are
  now pinned by tests with no behaviour change. Residuals: a
  format containing every private-use character of all three
  areas could still collide (longer than the macro file cap),
  compile peak memory is template plus a copy, `-o -x.exe`
  reports a misleading missing-value error, and real
  Windows/macOS/desktop behaviour remains DOC-20.
- Three more audit slices merged 2026-12-20 (targeted tests green
  on the merged head 7a255cb: engine wait/if/open-file filters
  61/0, ui launcher bin focus/sort/type-ahead 11/0 under Xvfb,
  `-j1`; slice cross-check for aarch64-apple-darwin pass): WAIT
  FOR WINDOW/PROCESS no longer expires behind a pause landing in
  the final sleep chunk (freeze wins over expiry, negative
  timeout still exits unpolled) and polls once more at the
  deadline, so a condition turning true during a sub-500ms
  timeout or a pause spanning the deadline is seen instead of
  slept through; OPEN FILE/URL launches on Linux are now truly
  detached (setsid plus stdio to /dev/null for the direct,
  associated, elevated, shell-fallback and xdg-open arms), so
  Ctrl-C/SIGHUP aimed at a `--play` run no longer kills the
  launched program, it cannot steal playback-prompt stdin, and
  a piped `--play` sees EOF without waiting for it, while the
  macOS launcher/elevated helper now actually pipes the stdio
  it claimed to drain so elevated-launch stderr detail can
  surface; and launcher keyboard focus fallback (arrow nav,
  type-ahead, Space) when the anchor row is gone now starts at
  the first selected row in view order instead of the smallest
  entry id, matching Play/Edit/sort-reveal under sort, with
  sort semantics pinned (lexicographic digits, deterministic
  case-only duplicates, unicode names, missing-file rows sort
  by path text, stable hotkey ties). Residuals: WAIT condition
  detection latency stays up to the 500ms poll interval and a
  backend check is not interrupted mid-call by stop; launched
  program output on Linux is discarded by design, macOS
  relative arguments resolve in the opened app's cwd and bare
  program names do not search PATH; launcher sort state is not
  persisted and has no sort-arrow indicator; and real
  Windows/macOS/desktop behaviour remains DOC-20.
- Five more audit slices merged 2026-12-20 (targeted tests green
  on the merged head 1195960: engine recent/lossy/preserve/
  single_instance 82/0, app scheduler 128/0, ui file_watch 35/0
  under Xvfb, `-j1`): a save now aborts when the file changes
  while the replacement is staged — the pre-rename recheck
  compares bytes plus mode/owner/link shape (fingerprint for
  unreadable or over-cap files, missing-file and symlink-target
  identity), removes the tmp and keeps the document dirty so the
  end-of-write recheck queues the reload prompt instead of the
  external write being renamed over unseen; delegated in-place
  saves (hard-linked, other-owned, read-only-directory shapes)
  now write in verified chunks — each chunk re-verifies the
  before-bytes and expected intermediate length, growth-tail
  first, rollback on write error but not on an external change —
  so an external write landing mid-save aborts with the document
  dirty and the external bytes intact, while snapshot-less
  delegated saves gained a post-check that catches a replaced
  file; single-instance connection handlers are capped at 16
  concurrent slots claimed before spawn, so a local connection
  flood can no longer force unbounded thread growth while
  legitimate forwards below the cap are unchanged; scheduler OS
  registrations no longer outlive their entries — a slot
  duplicate is pruned only once the winner is settled, register
  and remove respect a slot held by a kept entry and remove
  also clears same-file aliases, a proven-missing replacement
  clears the stale slot registration on Windows/Linux, and a
  launchd label change unloads the old plist before replacing
  it; and the Recent alias-duplicate preserve check now probes
  same-file-name alias candidates before unique names within
  the same shared budget and keys unresolved spellings by
  normalised form (`..` collapse, case-fold only where the
  platform folds), so an alias pair behind a dead spelling is
  reached instead of missing the preserve. Residuals: the
  recheck-to-rename gap and an external change confined to the
  chunk being written remain unclosable without cooperative
  locking, a snapshot-less file's same-inode external in-place
  write can still be overwritten undetected, an OS schedule
  orphan with no store entry is deliberately not enumerated
  (a user-deleted task stays deleted), macOS proven-missing
  same-slot replacement and case-sensitive-volume label
  orphans remain, a renamed-file Recent alias pair behind a
  dead spelling still misses the preserve (only the redundant
  spelling's `.bak` trace is lost), and real
  Windows/macOS/desktop behaviour remains DOC-20.
- Three more audit slices merged 2026-12-20 (targeted tests green
  on the merged head 6e4b851: engine recording/single_instance
  87/0, ui file_watch 30/0, `-j1`; slice cross-checks for
  x86_64-pc-windows-gnu and aarch64-apple-darwin pass): an
  external revert landing during a successful save (disk back to
  the pre-write bytes, or a first Save-As target deleted in the
  window) now prompts instead of reading as a failed save and
  being silently overwritten by the next save, with the recheck
  bounded by the larger of the before/written snapshots;
  recording no longer anchors offsets-mode deltas at the strip
  Pause click that gets trimmed (the next click re-bases
  absolute), pre-ready captured events keep their real gap
  instead of inflating to the ready stamp, and pause/resume
  outside a session can no longer resurrect a finished
  recording or latch paused past stop; and single-instance
  auxiliary state can no longer defeat exclusion or forwarding
  — the anti-rmdir marker is best-effort and non-blocking, a
  read-only lock file still flocks on Unix, non-UTF-8 config
  dirs scope to distinct ports losslessly, a file literally
  named like the v2 magic forwards instead of dropping, a
  silent peer squatting the port stalls a forward ~500ms per
  address instead of ~10s, a shutdown error after a full write
  no longer double-dispatches, and on Windows a squatted TCP
  port degrades to the broadcast listener instead of losing
  it. Residuals: an external write landing before our rename
  is still overwritten undetected, the Windows broadcast-only
  path is cross-checked only, per-connection threads are
  uncapped against a local connection flood, and real
  Windows/macOS/desktop behaviour remains DOC-20.
- Three more audit slices merged 2026-12-20 (targeted tests green
  on the merged head 53c96ff: engine settings_store/recent/
  clipboard 196/0+2 ignored, app scheduler 123/0, ui launcher bin
  check pass, `-j1`; slice cross-checks for x86_64-pc-windows-gnu
  and aarch64-apple-darwin pass): a Recent save past its shared
  canonicalisation deadline now still triggers the alias-duplicate
  preserve from a bounded cache of spellings resolved earlier in
  the process (lossy check only, never load/add dedupe, fresh
  missing wins), and the writer's own lossy re-check shares the
  record deadline instead of probing a further dead spelling on a
  fresh budget; expired OneTime heal now retries inside long-lived
  processes — a heal-only background sweep in recorder and launcher
  (60s first retry, backoff to 15 minutes while a removal stays
  unconfirmed, idle wake every 15 minutes) reloads the store and
  only heals, never registers or runs a macro, skips superseded
  duplicates and untrusted markers, and serialises against
  register/apply/remove; and clipboard snapshot/restore outside
  paste is bounded — the TYPE TEXT dance caps its snapshot at
  32 MiB (Windows all-formats checked by size before copying,
  open failure no longer masquerades as an empty snapshot,
  oversize falls back to the text channel or skips restore with a
  warn-once), IF CLIPBOARD reads are bounded by compare type, and
  integer-from-clipboard reads cap at 64 KiB. Residuals: an alias
  pair never resolved in this process and sitting behind a dead
  spelling still misses the preserve past the deadline (only the
  redundant spelling's `.bak` trace is lost), a leftover OneTime
  registration can still fire inside one sweep interval or while
  the OS keeps refusing removal, macOS still materialises one
  pasteboard data object before its length is known, and real
  Windows/macOS/desktop behaviour remains DOC-20.
- Three more audit slices merged 2026-12-20 (targeted tests green
  on the merged head 9e51179: engine clipboard/pasteboard/recent
  84/0+2 ignored, app scheduler 119/0, ui lib check pass, `-j1`;
  engine aarch64-apple-darwin and app x86_64-pc-windows-gnu
  cross-checks pass): capped clipboard reads on Linux/X11 now go
  through a direct bounded reader that peeks the property size
  before draining, refuses oversize plain and INCR transfers from
  the declared size, aborts INCR mid-stream past the cap and
  drains in-cap payloads in chunks, keeping the previous format
  order and empty-on-failure semantics, while macOS checks the
  pasteboard data length before building a String so an oversize
  paste no longer makes a second full copy; expired OneTime
  scheduler heal now only tombstones once the OS registration is
  confirmed gone (Windows `schtasks /query` probe, Linux cron
  exit status, macOS plist absence, one shared confirm helper),
  otherwise the entry and marker stay and the next startup
  retries instead of a leftover registration running the macro
  late beside a store that calls it done; and recording a Recent
  file shares one 500ms canonicalisation deadline across
  load/add/save (including the save-side lossy probe), so dead
  entries first entering the skip registry can no longer stack a
  second budget and block the UI for ~1s, with phases past the
  deadline keying lexically and probing nothing. Residuals:
  macOS still materialises one pasteboard data object before its
  length is known (no size-query API), a leftover OneTime
  registration can still fire late until a retry removes it, a
  Recent save past its deadline can miss an alias-duplicate
  preserve trigger, and real Windows/macOS/desktop behaviour
  remains DOC-20.
- Three more audit slices merged 2026-12-20 (targeted tests green
  on the merged head 8963415: engine block_/warning_gate/
  step_limit/recent 42/0+1 ignored, app scheduler 118/0, `-j1`;
  slice cross-checks for x86_64-pc-windows-gnu and
  aarch64-apple-darwin pass): on Linux every block-input
  success-to-failure transition now warns again — a success
  re-arms the re-block warning identity without refunding the
  per-kind/total dialog caps, so a flapping grab still stops at
  5 dialogs plus a summary and then logs only, while the generic
  unavailable warning is not re-armed and repeated failures with
  no success between stay silent; step-limit regexes with zero
  candidates were audited and deliberately not probed (the limit
  is a property of pattern × candidate, the empty-candidate
  branch is correct, and a synthetic probe would both miss real
  shapes and false-warn on correct runs), with the zero-candidate
  behaviour now pinned for IF/WAIT PROCESS and IF/WAIT WINDOW;
  Recent canonicalisation was audited already bounded (one shared
  500ms budget per load, detached worker, 5-minute skip registry),
  and the skip now also outlives its TTL while the abandoned
  worker is still parked in the filesystem call, so a hard-mounted
  dead share parks at most one worker per distinct spelling
  instead of one per TTL expiry; and scheduler startup heal now
  prunes a displaced duplicate entry from the store once its OS
  registration is confirmed gone (same-slot duplicates prune
  without a delete, unconfirmed deletes keep the entry and retry
  next startup, unknown identity is never displaced, and Windows
  probes `schtasks /query` so a refused delete is no longer
  tombstoned into running beside the winner forever). Residuals:
  a pattern catastrophic only on a future candidate warns when
  that candidate appears (by design), one Recent record can still
  spend up to ~1s across add+save while dead entries first enter
  the skip registry, Windows `heal_expired_onetime` still
  tombstones an unconfirmed delete, and real Windows/macOS/
  desktop behaviour remains DOC-20.
- Three more audit slices merged 2026-12-20 (targeted tests green
  on the merged head ef57e3e: engine warn/process_match/block_/
  macos_pure/session filters 103/0+2 ignored `-j1`; engine
  `--lib --tests` cross-check for aarch64-apple-darwin pass):
  macOS key-injection failures now warn per cause and per key —
  unmapped keys and event-creation failures no longer share one
  warning kind whose dialog cap a run of unmapped keys could
  exhaust, hiding a later real creation failure, and a mapped
  creation failure also raises the Accessibility warning like the
  mouse arm already did; IF PROCESS EXISTS / WAIT FOR PROCESS
  unsupported-regex and step-limit warnings were audited already
  warn-once via the GUI queue per pattern (shared across IF/WAIT,
  dialog Test stays stderr-deduped) and are now pinned end to
  end at command level, as are CLOSE/SWITCH/MOVE WINDOW sharing
  the IF/WAIT WINDOW warning; and on Linux a block-input
  re-grab that fails after an earlier success (e.g. another
  client grabbed during pause) now warns in the GUI even when
  the generic block-input-unavailable warning was already spent
  by an earlier run, the hotplug-watch failure got its own
  warning kind, and the session diagnostic was audited already
  queued for the GUI (pending buffer drained when a window is
  presented, headless keeps stderr) and pinned against swallowing
  the separate portal warnings. Residuals: a second
  success-to-failure block-input transition after both warnings
  are spent stays silent by the warn-once policy, a step-limit
  regex with zero candidates never evaluates so does not warn,
  and real Windows/macOS/desktop warning display remains DOC-20.
- Three more audit slices merged 2026-12-20 (targeted tests green
  on the merged head ed08820: engine settings_store+csharp_runner
  165/0, app scheduler 117/0, ui schedule_/launcher 112/0 under
  Xvfb `-j1`; slice cross-checks for x86_64-pc-windows-gnu and
  aarch64-apple-darwin pass): the shared JSON store writer now
  judges `launcher.json` and the scheduler store (`scheduled.json`)
  itself, not just via their callers' preserve step — the launcher
  lossy predicate moved into the engine (ui caller shares it), a
  new scheduler lossy predicate covers non-object elements, unknown
  keys and unparseable Frequency/File/Time/numeric fields, and
  renamed stores are recognised by unambiguous payload signatures
  (exact launcher shape; scheduler entries with File+Frequency and
  at least four known keys) without refusing opaque payloads or an
  ambiguous empty array, so a direct writer call or another process
  preserves or refuses instead of overwriting when every `.bak`
  slot is blocked; RUN CSHARP on Linux now runs each phase under a
  supervisor process that holds the subreaper role past phase exit,
  so a daemon that setsids, orphans and loses its phase child
  inside one sweep interval is adopted by the supervisor and still
  dies on a pending stop/timeout, while a genuine normal completion
  releases detached helpers to survive and a phase with no adopted
  children exits immediately mirroring its status (socketpair or
  old-kernel failure degrades to the previous polling behaviour);
  and the dead pairwise schedule-prefill helper in dialogs_misc
  (plus two other proven-dead schedule items) is removed, with the
  production batch-lookup-to-dialog-spec path pinned by a new test.
  Residuals: a renamed recent store and the probe-rotation sidecar
  remain ambiguous array-of-strings payloads judged only by their
  callers, an externally killed supervisor or a SIGKILLed recorder
  still lets adopted setsid grandchildren escape, macOS has no
  subreaper so its daemonise-and-orphan sweep window remains, and
  real Windows/macOS/desktop behaviour remains DOC-20.
- Three more audit slices merged 2026-12-20 (targeted tests green
  on the merged head af8cc8c: engine settings_store 113/0 +
  csharp_runner 50/0, app scheduler 117/0, ui launcher_settings
  3/0 + existing_schedule_spec 3/0 under Xvfb `-j1`; slice
  cross-checks for x86_64-pc-windows-gnu and aarch64-apple-darwin
  pass): the shared JSON store writer now judges a lossy
  `launcher_settings.json` itself (predicate moved into the
  engine, ui caller shares it), so a direct writer call or
  another process that never ran the preserve step preserves or
  refuses instead of overwriting it when every `.bak` slot is
  blocked, and renamed stores are recognised by unambiguous
  payload signatures (exact `{AutoStart: bool}`, exact
  `{Email, Code}`, settings documents with at least four known
  keys) without refusing opaque payloads; RUN CSHARP honours a
  stop/timeout already pending when the phase child exits
  instead of treating a daemonize-and-exit inside one poll
  interval as normal completion (recorded descendants and the
  leftover process group are killed, detached helpers still
  survive a genuine normal completion), `try_wait` errors kill
  like a timeout, and descendant sweeps run densely for the
  first 250ms of a phase (5ms Linux, 10ms macOS) before the
  50ms steady state; and schedule-dialog prefill/collision now
  probe identity in one shared app-level batch
  (`scheduled_files_match`/`matching_scheduled_entry`, one
  worker, progress deadline, 10s cap, rotation) instead of
  pairwise per distinct spelling, with unknown still NOT-SAME,
  last-match-wins, and no verdict caching across dialog opens.
  Residuals: `launcher.json` and the scheduler store still rely
  on their caller's preserve step for direct writes, a renamed
  recent store cannot be inferred safely, a daemon that
  orphans and loses its phase child inside one sweep interval
  still escapes (closing it needs a supervisor holding the
  subreaper past phase exit), the pairwise prefill helper in
  dialogs_misc now has no production caller, and real
  Windows/macOS/desktop behaviour remains DOC-20.
- Three more audit slices merged 2026-12-20 (targeted tests green
  on the merged head b429b44: engine settings_store+csharp_runner
  159/0, mcr_parse 44/0; slice cross-checks for
  x86_64-pc-windows-gnu and aarch64-apple-darwin pass): the shared
  JSON store writer now checks the on-disk bytes itself before
  overwriting, so a corrupt, wrong-shape, duplicate-key or (for
  the canonical settings/recent/license stores) lossy original is
  preserved to a `.bak` slot or the save is refused with the
  original intact even when this process never ran the preserve
  step and the unpreserved registry is empty — another process or
  a direct writer call can no longer overwrite it when all 16
  slots are blocked (valid stores and opaque payloads still save
  as before); RUN CSHARP phase children on Linux are marked
  PR_SET_CHILD_SUBREAPER, so a grandchild that daemonizes and
  setsids before the first 50ms sweep is adopted by the phase
  child instead of init and still dies on stop/timeout/interrupt,
  without marking the recorder (unrelated children keep their
  exit status, detached helpers still survive normal completion);
  and U+FEFF stripping now follows each parse entry point's line
  definition, so a payload U+FEFF after a lone CR survives
  verbatim in multiline/single-line parsing instead of being
  eaten as a line-start BOM (whole-text and file paths unchanged).
  Residuals: lossy detection for sibling stores whose predicate
  lives in the caller (launcher) and renamed engine stores still
  relies on the caller's preserve step, a check-to-rename TOCTOU
  against another process remains, macOS has no subreaper so its
  daemonize-before-first-sweep window remains, a Linux grandchild
  whose phase child also exits before any sweep still escapes,
  and real Windows/macOS/desktop behaviour remains DOC-20.
- Three more audit slices merged 2026-12-20 (targeted tests green
  on the merged head 449e003: engine settings_store+csharp_runner
  153/0, app scheduler 115/0; slice cross-checks for
  x86_64-pc-windows-gnu and aarch64-apple-darwin pass): a JSON
  store that needs preserving (readable-corrupt, lossy-valid or
  duplicate-key) is no longer overwritten when all 16 backup
  slots (`.bak`…`.bak.15`) are blocked or every slot write fails
  — the shared store writer retries the preserve, then refuses
  the save with the original bytes intact and an error naming
  the slots to free, and freeing one slot lets the next save
  preserve and proceed (valid stores still save with all slots
  blocked; `.bak.N` litter is deliberately not auto-cleaned, the
  slots are bounded and first-usable-reused); RUN CSHARP on
  macOS now tracks descendants like Linux (libproc
  `proc_listallpids`/`proc_pidinfo`, pid+starttime, 50ms sweeps
  in probe/build/run including the terminal-stdin run) so
  stop/timeout/interrupt also kill setsid+orphan grandchildren,
  without killing pid-reused or unrelated processes and without
  killing anything on normal completion, degrading to the old
  process-group + `ps` nets if a snapshot fails; and the
  probe-rotation sidecar salvage path now streams like the
  strict load instead of materializing the repaired document
  (a 3.67 MiB malformed fixture that peaked over 21 MiB live now
  peaks under 1 MiB, pinned by counting-allocator tests, with
  retention/dedup/malformed-tail/refusal semantics unchanged
  and differentially tested against the materializing parse).
  Residuals: the unpreserved-store registry is per-process (a
  direct writer call in another process that never ran the
  preserve step can still overwrite, as before) and holds the
  exact bytes (≤16 MiB) until preserved or stale, a grandchild
  that daemonizes and loses its parent chain before the first
  50ms sweep still escapes polling on Linux and macOS, a
  SIGKILLed recorder cannot clean up setsid grandchildren, the
  macOS libproc tracking is compile-checked only, and real
  Windows/macOS/desktop behaviour remains DOC-20.
- Three more audit slices merged 2026-12-20 (targeted tests green
  on the merged head ceb4845: engine settings_store+csharp_runner
  159/0, app scheduler 113/0; slice cross-checks for
  x86_64-pc-windows-gnu and aarch64-apple-darwin pass): another
  user's JSON store or backup is never moved or replaced —
  preserve-aside leaves an other-owned unreadable/over-cap store
  (incl. via symlink/hardlink) in place and the save is refused
  with the bytes intact, an other-owned or non-regular `.bak`
  slot (regular/symlink/hardlink) is bypassed for the first own
  slot (`.bak`…`.bak.15`, reused across preserves, never written
  through a symlink), and own-file atomic 0600 backup behaviour
  is unchanged; RUN CSHARP on Linux tracks descendants
  (pid+starttime, 50ms `/proc` sweeps while a phase runs) so
  stop/timeout/interrupt also kill grandchildren that setsid
  and orphan themselves, in probe/build/run including the
  terminal-stdin run, without killing pid-reused or unrelated
  processes and without killing anything on normal completion;
  and the probe-rotation sidecar load now streams end to end in
  8 KiB chunks (encoding sniff, incremental decode, strict JSON
  validation that buffers a string only while it fits the
  retention budget), so peak memory no longer scales with the
  16 MiB file cap (measured ~4.96 MiB live for a >12 MiB file,
  pinned <6 MiB) with retention/dedup/malformed-tail/salvage
  semantics unchanged. Residuals: a readable-corrupt store whose
  16 backup slots are all blocked still saves best-effort, a
  small owner-check-to-rename TOCTOU remains on preserve-aside,
  Windows ACL ownership is not visible at this layer, `.bak.N`
  litter is not auto-cleaned, a grandchild that daemonizes and
  loses its parent chain entirely between 50ms sweeps (or before
  the first) still escapes polling, a SIGKILLed recorder cannot
  clean up setsid grandchildren, macOS setsid+orphan
  grandchildren still escape, sidecar salvage still materializes
  within its proven 4 MiB bound, and real Windows/macOS/desktop
  behaviour remains DOC-20.
- Three more audit slices merged 2026-12-20 (targeted tests green
  on the merged head 92346e4: engine csharp_runner+settings_store
  133/0, app scheduler 110/0; slice cross-checks for
  x86_64-pc-windows-gnu and aarch64-apple-darwin pass): RUN CSHARP
  stop/timeout now group-kills daemonised grandchildren — probe/
  build always spawn in their own process group and run does too
  unless stdin is a terminal (SIGTTIN), closing the double-fork/
  reparent escape from ppid enumeration (a grandchild that setsids
  itself still escapes, and a SIGKILLed recorder cannot group-kill
  on Linux); other-owned JSON stores (settings/license/recent and
  every caller of the shared store writer, incl. a single-link
  other-owned `.bak`) are written in place preserving inode/owner/
  mode instead of rename-replaced at 0600, own files keep the
  atomic 0600 rename and mode-tighten, unwritable other-owned
  stores now error; and the probe-rotation sidecar load streams
  through a bounded collector (8192 entries / 4 MiB retained)
  instead of materializing the whole capped-16 MiB document,
  with over-cap elements still fully validated so malformed-tail
  and salvage semantics are unchanged. Residuals:
  preserve-aside of an unreadable/over-cap other-owned store still
  renames it aside, symlink/hardlink other-owned `.bak` still
  rename-replaces (planted-symlink priority), in-place store
  writes keep the crash torn-write window, the sidecar text is
  still read as one capped 16 MiB block and its salvage fallback
  materializes within the 4 MiB salvage bound, and real
  Windows/macOS/desktop behaviour remains DOC-20.
- Three more audit slices merged 2026-12-20 (targeted tests green
  on the merged head 4b8bcef: app scheduler 108/0, engine
  csharp_runner+settings_store 130/0): the probe-rotation sidecar
  load is bounded (8192 entries / 4 MiB spelling bytes retained,
  head kept so the starved tail heals over later batches, HashSet
  dedup instead of quadratic scans), save/remove failures warn
  once per batch instead of silently re-starving the tail every
  launch, and empty-save no longer deletes a FIFO node squatting
  on the sidecar path; RUN CSHARP build output no longer writes
  an unbounded build.log into the temp dir (both streams pipe
  through a capped 4 MiB-head drain) and probe/build no longer
  inherit the terminal stdin (run phase keeps it); and macro
  Save/Save As (plus COPY FILE) to a file owned by another user
  in a writable shared folder now writes in place, preserving
  inode/owner/xattr/ACL, instead of rename-replacing it with a
  file the original owner can no longer write (a no-write
  other-owned file now errors like a truncating writer instead
  of reporting a false success). Residuals: sidecar parse still
  materializes the capped 16 MiB JSON before retention caps
  apply, symlink/hardlink sidecar destinations follow the shared
  store convention, JSON stores owned by another user still
  rename-replace (per-user config dir, mode-tighten decision
  pending), save syscalls on a hard-dead share stay
  FS-timeout-bound on the UI thread, a >256 MiB macro saves but
  cannot be reopened (reader cap; refusing the save would lose
  work), RUN CSHARP real-SDK and kill-tree behaviour remains
  DOC-20, and real-desktop behaviour remains DOC-20.
- Three more audit slices merged 2026-12-20 (targeted tests green
  on the merged head 3551ec0: engine mcr_parse 42/0 +
  fuzz_fixtures 21/0 + corpus_roundtrip 7/0, app lib+bins
  240+15+6/0, ui file_watch 27/0 under Xvfb `-j1`): truncated
  UTF-32 macros now rescue every complete command like UTF-16 —
  no-BOM sniffing runs on the whole-unit prefix and a partial
  tail unit is dropped instead of opening empty or gluing U+FFFD
  onto the last line, and every public parser entry point strips
  line-start U+FEFF in already-decoded text (payload U+FEFF kept;
  truncated UTF-8 tails stay Windows-1252, pinned, since they are
  indistinguishable from legacy payload); scheduler identity
  probes rotate — spellings a batch left unresolved past the 10s
  total ceiling go first next batch, persisted across restarts in
  a best-effort `scheduled.probe-rotation.json` sidecar, so a
  store whose total probe time exceeds the ceiling heals its tail
  over successive startups instead of leaving the same tail
  unknown forever (unknown stays NOT-SAME, a real hang still
  skip-registers only itself); and macro reads fail fast on
  non-regular paths everywhere — CLI `--play`/runner/compile
  inputs reject device/socket/dir (incl. symlinks to them) before
  opening instead of reading a full cap of zeros or hanging, the
  runner's own-exe read is bounded, and file-watch snapshot
  reads are regular-file-and-cap bounded so a watched path
  swapped for a FIFO/device/huge file cannot hang or OOM the
  notify/UI thread (explicit CLI FIFO/`/dev/stdin` playback stays,
  documented and pinned). Residuals: rotation sidecar save is
  best-effort (unwritable config degrades to in-process rotation),
  metadata-to-open TOCTOU can still block on a path swapped
  mid-probe, reads on a dead share stay time-unbounded, Windows
  named-pipe/device metadata behaviour is unverified, and
  real-desktop behaviour remains DOC-20.
- Three more audit slices merged 2026-12-20 (targeted tests green
  on the merged head 6335d2e: app scheduler 106/0, engine
  mcr_parse 39/0 + fuzz_fixtures 21/0 + corpus_roundtrip 7/0, ui
  existing_schedule_spec 3/0 under Xvfb `-j1`): scheduler identity
  probes no longer starve tail spellings on a large slow-but-healthy
  store — the 500ms budget is now a progress deadline renewed by
  each completed probe, with a 10s total batch cap; a real hang
  still goes unknown + skip-registry, and hitting the total cap
  leaves the tail unknown for that batch without poisoning it;
  schedule-dialog prefill caches the identity verdict per distinct
  stored spelling for one dialog open (collision was already a
  single batch), so duplicate entries no longer re-probe a healthy
  share per entry, unknown stays NOT-SAME and nothing is cached
  across opens; and macro loading strips U+FEFF at line starts
  anywhere in the file (payload U+FEFF inside a line kept verbatim,
  so a concatenated/editor-inserted BOM no longer drops that line's
  command or shifts a LABEL), while a truncated no-BOM UTF-16 file
  with a lone tail byte now rescues every complete command instead
  of opening empty (the lone byte is dropped, BOM'd files too;
  even-length truncation and lone surrogates stay lossy, pinned).
  Residuals: a store whose total probe time exceeds the 10s cap
  still leaves its tail unknown that batch with no rotation to heal
  gradually, prefill still probes pairwise per distinct spelling
  (a shared app-level batch-identity API would close it), the
  UTF-32 analogue (no-BOM tail of 1-3 bytes still rejected, lone
  tail still U+FFFD) and already-decoded text fed straight to the
  parser with a line-start U+FEFF are untouched, and real SMB/NFS
  plus real-desktop schedule behaviour remains DOC-20.

- Three more audit slices merged 2026-12-19/20 (targeted tests green
  on the merged head d0f6709: app scheduler 104/0, ui file_watch
  29/0, ui launcher lib 101/0 and launcher bin 33/0 under Xvfb
  `-j1`; app slice cross-checks for x86_64-pc-windows-gnu and
  aarch64-apple-darwin pass): the dead-share hang class left open
  by the Recent slice is now bounded in the scheduler, launcher
  and file-watch too — scheduler identity/presence checks
  (`apply_all` dedup and superseded sweep, register upsert,
  collision/prefill, `apply` presence) probe every spelling once
  in one batch (one worker, 500ms budget, 5-minute skip-registry)
  with a conservative fallback: unknown identity is NOT-SAME (no
  entry merge, no displaced/superseded registration removal; a
  temporary double entry/registration can persist until a later
  startup/register answers) and unknown presence is unverifiable
  (no new registration written, the old one kept, no guessed
  "not found" warning), while the shared compile-guard
  `paths_same` stays unbounded; launcher startup probes
  (relative-path migration `is_file()` per entry, autostart
  self-heal `exists()`) share one bounded batch where unknown is
  never missing (spelling/registration kept, retried next launch,
  no probe when a heal cannot happen), with the explicit
  Play/EditHotkey existence gates deliberately staying synchronous;
  and file-watch canonicalisation is bounded (500ms worker budget,
  skip-registry, 5s result cache, dual canonical+lexical keys so
  self-write echo suppression survives the lexical fallback) and
  the notify callback no longer canonicalizes the watched parent
  per sibling event. Residuals: a very large/slow scheduler store
  can starve tail spellings past one batch budget, UI schedule
  prefill still re-probes healthy spellings per entry, inherent
  file read/write and watcher-arm IO on a dead share stays
  unbounded, a lexical-fallback watch can miss an external-change
  prompt (or prompt once for an own save) until the skip window
  expires and the next open/save re-arms, and real SMB/NFS timeout
  plus real-desktop scheduler/launcher/watch behaviour remains
  DOC-20.
- Three more audit slices merged 2026-12-19 (targeted tests green on
  the merged head e03ec9d: engine settings_store 93/0, regex
  step-limit/unsupported/unmatchable 16/0, app applied_marker 1/0,
  ui launcher_settings 3/0 under Xvfb `-j1`; slice cross-checks for
  x86_64-pc-windows-gnu and aarch64-apple-darwin pass): a lossy
  `launcher_settings.json` (wrong-typed `AutoStart`, unknown keys)
  is now preserved as `.bak` before the first save like the other
  stores, and a shadowed duplicate JSON key in any guarded store
  (settings/license/recent/launcher/scheduler sidecar, including
  sidecar removal) is detected by a raw token scan with
  escape-decoded key comparison and preserved byte-for-byte
  instead of vanishing on save; the CLOSE/SWITCH/MOVE and
  IF PROCESS EXISTS unsupported-regex residuals were already
  stale (warn-once GUI per pattern), and the one remaining
  stderr-repeat path — a regex match aborting at the step limit
  (catastrophic backtracking) logging per candidate/poll with no
  GUI warning — now warns once per pattern through the GUI queue
  across window/process matching on every backend, branch
  semantics unchanged; and Recent Files canonicalisation is
  bounded (one worker thread, 500ms total budget, 5-minute
  skip-registry for the spelling that timed out, lexical-key
  fallback) so a dead network-share entry cannot hang startup or
  file-open. Residuals: scheduler startup identity checks
  (`same_scheduled_file` pairwise canonicalize in `apply_all`,
  plus schedule-dialog prefill/collision) have the same
  dead-share hang class and need their own bounded slice with a
  conservative not-same fallback (the shared `paths_same` must not
  gain a timeout — compile overwrite guards rely on it); launcher
  relative-path `is_file()` migration probe is a narrower instance;
  a live but very slow share can lexical-fallback and temporarily
  double-slot an alias; real SMB/NFS timeout behaviour and
  real-desktop warning display remain DOC-20.
- Three more audit slices merged 2026-12-19 (targeted tests green on
  the merged head 2261c80: engine settings_store+playback_hotkey
  94/0, app compile_expectation 3/0, ui compile_pick/save_pick/
  compile_dialog 5/0 under Xvfb `-j1`; slice cross-checks for
  x86_64-pc-windows-gnu and aarch64-apple-darwin pass): the GUI
  compile path now snapshots the output identity inside the pick
  loop right before the overwrite confirm (re-pick re-snapshots),
  so a file that appears or is swapped while the confirm or
  trial-cap reminder is open is refused instead of clobbered on
  the earlier file's confirmation, matching the CLI; abort/pause
  hotkey registration failures are no longer silent — the
  collision warning now queues after registration with wording
  for abort-armed vs both-dead, each non-collision grab failure
  warns once per effective chord, and unregister matches the
  effective (alias-canonical) chord on X11/macOS/Windows/mock as
  it already did on the Wayland portal; and settings-store loads
  fail fast on non-regular files (FIFO/device symlink no longer
  hangs or OOMs startup, 16 MiB cap), valid-but-lossy stores
  (wrong-typed/out-of-range fields in settings/license/recent)
  and unreadable stores are preserved as `.bak` before the first
  save instead of being silently destroyed. Residuals: the native
  macOS/Linux save picker's own confirm-to-return window cannot
  be snapshotted before the final path is known, a file appearing
  between capture and the confirm's exists-check can false-refuse
  (safe side, same as CLI), `launcher_settings.json` still has no
  lossy `.bak` (one bool, low impact), a shadowed duplicate JSON
  key whose winning value is valid is still lost on save, and
  real-desktop compile/hotkey/settings behaviour remains DOC-20.
- Three more audit slices merged 2026-12-19 (targeted tests green on
  the merged head f8706f0: app lib+bins 232+15+6/0, engine warning
  20/0+1 ignored, engine macos_pure 19/0; slice cross-checks for
  x86_64-pc-windows-gnu and aarch64-apple-darwin pass): compile-to-EXE
  now snapshots the output identity before the overwrite prompt and
  re-verifies it before the rename, so a file that appears or is
  swapped in after the check is refused instead of clobbered, and a
  missing output is created with a no-replace rename where the
  platform offers one (Linux renameat2, macOS renamex_np, Windows
  MoveFileExW without REPLACE_EXISTING); macOS injection now checks
  post-event (Accessibility) access on every send, so input the OS
  would silently drop queues a warn-once GUI warning and reports
  not-landed to the held-input registry instead of success, and a
  failed cursor warp warns once; and portal-thread Linux warnings
  (hotkey session closed/unbound/unrepresentable chord, input-capture
  start/disabled/revoked/barrier/EIS/partial-grant failures) now queue
  per-kind warn-once GUI warnings instead of stderr only, with the
  earlier session-diagnostic and block-input re-grab residuals
  confirmed already closed. Residuals: a confirmed-existing compile
  output swapped in the final verify-to-rename window can still be
  clobbered (no portable compare-and-replace; app-binary/hardlink
  re-checks still apply), the GUI compile path snapshots at entry
  rather than at its confirm dialog, and real-desktop
  compile/Accessibility/portal behaviour remains DOC-20.

- Three more audit slices merged 2026-12-19 (targeted tests green on
  the merged head 008c3f0: engine block 16/0+1 ignored and
  join_bounded 1/0, app lib+bins 250/0, ui type_ahead 19/0 plus
  recorder/launcher bins 1/0 and 7/0 under Xvfb `-j1`): Linux
  block-input thread joins are bounded after a confirmed release
  (100ms grace, then detach; the spawn-abandon join after a setup
  timeout is bounded the same way, so a wedged X setup reply can no
  longer hang `block_input(true)` past its timeout, and no
  unconfirmed release is reported as success); recorder/launcher
  type-ahead is pinned by real-component tests to survive the shell
  publish with no selection echo killing the buffer (the
  programmatic selection handles have no production caller); and
  compile-to-EXE now protects the real app binaries when the
  compiler/GUI runs through a symlink in another folder (both the
  link folder and the canonical install folder are protected, and
  runner-template lookup falls back to the canonical folder).
  Residuals: a compile output created between the overwrite prompt
  and the atomic rename is replaced without asking (concurrent
  compiles to one output are last-wins, file always whole), an exe
  invoked through a hardlink in another folder still cannot reveal
  its install folder, and real-desktop block/type-ahead/compile
  behaviour remains DOC-20.
- Three more audit slices merged 2026-12-19 (targeted tests green on
  the merged head 55d9450: engine playback_hotkeys 5/0, ui lib full
  suite 824/0 under Xvfb with `-j1`; a default-jobs ui build was
  OOM-killed compiling a widget crate, as AGENTS.md warns): the
  pre-existing `playback_hotkeys::nonpositive_vk_leaves_tracking_untouched`
  failure is closed — zero is the explicit unbind (re-arming drops
  the live chord, now pinned), and a VK past the byte range is
  corrupt like a negative one: it no longer drops the tracked
  abort/pause chord, collides with nothing, and WAIT FOR USER never
  arms it as a resume/abort chord; a Replace recording adopt now
  starts a fresh undo history like New/Open, so undo/redo can no
  longer resurrect the replaced macro next to the new recording
  (Append/empty adopt selection, anchor and dirty behaviour pinned);
  and the ui lib suite's 6 pre-existing harness failures are fixed
  — real-component tests (including three that init the Slint
  platform indirectly via the panic-report exception dialog) run on
  one shared UI thread, so the full suite is green instead of
  passing only test-by-test. Residuals: future component-creating
  tests must opt into the harness (documented, not enforced), the
  VM needs libxkbcommon-x11 installed for the ui suite (apt packages
  are ephemeral across VM restarts), Linux block-release join after
  a confirmed reply is theoretically unbounded, and real-desktop
  hotkey/record/dialog behaviour remains DOC-20.
- Three more audit slices merged 2026-12-19 (targeted tests green on
  the merged head 3af66a5: engine playback_resume 6/0,
  wait_for_cursor_edge 1/0, unmatchable 2/0, ui reveal 8/0 and
  bins 19+32/0 under Xvfb; slice-level cross-checks for
  x86_64-pc-windows-gnu and aarch64-apple-darwin pass): the two
  pre-existing failures noted below are closed as stale tests, not
  product bugs — `playback_resume` still assumed a DELAY expires
  behind a pause (the deadline now freezes while paused by design,
  stop still breaks the freeze) and the wait-cursor rigs never
  declared cursor-query support, so the command took the
  unsupported warn-once path instead of polling; both suites now
  pin the current semantics deterministically. Selection-reveal
  candidates (recorder reorder/removal/ensure-visible) are no
  longer consumed by a tick while the window is minimized, hidden
  or unlaid-out — they defer to the first presented tick, stale
  ensure requests drop on list rebuild, and the recorder/launcher
  resize-shrink baseline survives minimize/hide instead of
  resetting. An unmatchable window/process regex now warns once
  per pattern across IF/WAIT/CLOSE/SWITCH/MOVE (and IF/WAIT
  PROCESS) instead of once per command, with the pattern named in
  the message. Residuals: a newly found pre-existing failure
  `playback_hotkeys::nonpositive_vk_leaves_tracking_untouched`
  (fails identically on the base head, still needs a fix), the ui
  lib suite has 6 pre-existing harness failures
  (`dialogs_edit4`/`dialogs_misc`, Slint platform initialized in
  another thread; the tests pass individually under Xvfb), Linux
  block-release join after a confirmed reply is theoretically
  unbounded, and real-desktop pause/reveal/warning behaviour
  remains DOC-20.
- Three more audit slices merged 2026-12-19 (targeted tests green on
  the merged head 857100c: engine block 19/0+1 ignored, engine
  playback 75/0, launcher bin 32/0, ui undo/redo/move/reorder 55/0
  under Xvfb; macOS/Windows cross-checks pass): input-block release
  is now checked end to end — `block_input(false)` reports
  confirmed-unblocked (hosts that never blocked included), a
  failed/panicking release warns once and is retained for retry at
  finish/repeated stop/next start/interrupt/drop, pause-release
  failure warns and resume re-blocks, and the Linux backend keeps
  its grab client until ungrab is confirmed instead of reporting a
  false success on retry; launcher delete/shrink reveal now bounds
  scrolling by a still-visible anchor, so an anchor/selection span
  wider than the viewport keeps the anchor on screen (sub-row
  viewports and stranded viewports included) instead of
  bottom-aligning the lowest candidate; and the recorder now
  reveals a selection a direct move or reorder undo/redo hid
  outside the viewport (anchor-first when the span exceeds the
  viewport, restored insert/delete heads revealed, no fighting a
  manual scroll). Residuals: Linux block-release join after a
  confirmed reply is theoretically unbounded (the thread returns
  right after sending), reveal candidates are consumed each tick
  even if the window is minimized inside the tick window, a
  selection scattered wider than the viewport can only show the
  anchor side, and real-desktop grab/list behaviour remains
  DOC-20. Pre-existing failures proven on the base head, not from
  these slices: `playback_resume` 2/5 (worker does not exit within
  8s after pause) and `playback_fixtures::wait_for_cursor_edge`
  1 fail — both fail identically on d0e6d63 and still need a fix.
- Three more audit slices merged 2026-12-19 (targeted tests green on
  the merged head 8328933: engine playback+clipboard 116/0, app
  scheduler 99/0, ui reveal 3/0 under Xvfb): fixed-modifier cleanup
  and the paste-chord guard drop now release through checked host
  variants, so a failed/panicking release retains a registry entry
  retried in the same cleanup and at finish/restart/interrupt/drop
  instead of leaving a modifier (incl. macOS Cmd) stuck down; the
  recorder list now considers every selected/focused row on window
  shrink (a visible head no longer masks a clipped selection),
  removal-only undo/redo reveals a surviving selection the removal
  shifted above the viewport, and a stranded viewport is clamped
  when the list shrinks (load/New/delete-all); and scheduler
  removal only drops the entry/marker once the OS backend confirms
  the task is gone, otherwise the entry is kept for retry (remove
  returns Err, displaced entries retry via the superseded sweep).
  Residuals: block_input(false) cleanup still ignores its result,
  reorder undo/redo does not queue a reveal, schtasks /delete
  cannot distinguish already-deleted from refused without a real
  Windows machine, and real-desktop key/list/scheduler behaviour
  remains DOC-20.
- Three more audit slices merged 2026-12-19 (targeted tests green on
  the merged head 2aa482a: engine checked-release/drop 4/0, ui
  find_ 14/0, launcher bin 31/0): held-input release now goes
  through checked host variants, so a backend release that reports
  failure (Linux enigo/portal, macOS post, Windows SendInput short
  count) keeps the registry entry for retry instead of forgetting a
  key/button that may still be down, and dropping a paused/stopped
  engine holding input runs the stop cleanup instead of leaking it
  (a running engine is left to its worker); deleting or shrinking
  the launcher now considers every anchor/selection candidate, so a
  scrolled-away or still-visible anchor no longer masks revealing a
  selection the delete shifted above the viewport or the shrink
  clipped, still without fighting a manual scroll; and recorder
  Find now folds case per character with the engine's simple fold
  (no more false match inside an expanding lowercase, and ſ/µ fold
  like elsewhere) and treats a repeat query differing only in case
  as a repeat that advances. Residuals: fixed-modifier cleanup
  stays unchecked by design, drop of a running engine waits for
  finish, a launcher anchor/selection span wider than the viewport
  reveals the bottommost candidate only, Find searches the
  serialized form (no find-prev/replace exists), and real-desktop
  key/list behaviour remains DOC-20.
- Four more audit slices merged 2026-12-19 (targeted tests green on
  the merged head effa2d4: engine clipboard 66/0+1 ignored, engine
  playback 65/0, ui resize_reveal 1/0, launcher bin 30/0 under
  Xvfb): TYPE TEXT now warns once when restoring the previous
  clipboard contents fails instead of silently leaving the typed
  text (or cleared state) in place, its internal clear no longer
  self-reports spuriously/duplicately, and the Linux portal set arm
  warns once at the command; held input whose cleanup release
  faults is retained in the registry and retried on restart or
  interrupt instead of being forgotten while the key/button may
  still be physically down, and a new run releases a previous
  run's leftovers before injecting; deleting launcher rows reveals
  a focused/selected survivor the delete shifted above the
  viewport (or clamps a viewport stranded past the content end)
  with minimum scroll, without fighting a manual scroll; and
  shrinking the recorder main window likewise reveals the
  selected/focused command row the shrink clipped. Residuals:
  backend release failures that do not panic still look released
  to the registry (needs a checked trait variant), dropping a
  paused engine holding keys has no Drop release, an anchor
  scrolled away can still mask a ghost-selection reveal in the
  launcher, and real-desktop clipboard/key/list behaviour remains
  DOC-20.
- Three more audit slices merged 2026-12-19 (targeted tests green on
  the merged head 2ea59e0: engine clipboard 61/0+1 ignored, ui
  type_ahead lib 19/0 + launcher bin 28/0 under Xvfb): CLEAR
  CLIPBOARD now warns once when the clear actually fails on
  Windows/macOS/Linux instead of silently leaving the old content
  (headless/mock no-op stays silent, stop-gate kept); the recorder
  type-ahead buffer now resets on the remaining list mutators
  (import insert, bulk delays/shift-coords, standalone replace,
  marquee change/finish/cancel, programmatic selection handles) so
  typing after them searches from the new anchor — move/undo/paste/
  find already reset and are now pinned; and shrinking the launcher
  window reveals the anchor/selection with minimum scroll when the
  shrink clips a previously visible row, without fighting a manual
  scroll-away. Residuals: the recorder main window has the same
  shrink-hides-selection shape, TYPE TEXT's internal clear stays
  plain (the following set warns on failure), a shell echo through
  the programmatic selection handles would kill the type-ahead
  buffer, and real-desktop clipboard/list/launcher behaviour
  remains DOC-20.
- Three more audit slices merged 2026-12-19 (targeted tests green on
  the merged head 3dd9806: engine clipboard 60/0+1 ignored, ui
  edit_cancel/cancel_after_failed/insert_ok_after_failed 5/0 +
  launcher bin 27/0 under Xvfb): a failed SET CLIPBOARD write now
  warns once instead of silently leaving the old content for the
  next paste, TYPE TEXT/DATE/ENVIRONMENT no longer fire Ctrl+V
  when the clipboard write never landed (snapshot restored,
  warning queued), and CLEAR CLIPBOARD plus the SET prompt mode
  honour stop instead of destroying the user's clipboard or
  popping a prompt after stop; cancelling an edit dialog after a
  Test button already committed the change to the live command now
  recomputes dirty from the saved snapshot, so closing no longer
  loses the tested change without a prompt (insert/edit Cancel
  after a failed validation still prompts — deliberate, now pinned
  for both flows); and re-sorting the launcher reveals the
  anchor/selection with minimum scroll instead of leaving
  Edit/Delete/Play acting on an off-screen row. Residuals:
  prompt text with a newline still cannot round-trip in .mcr
  (format limit), a failed CLEAR on Windows/macOS stays silent
  (no error channel in the trait), Test-committed content stays
  after Cancel with redo untouched (deliberate), shrinking the
  launcher window can still hide the anchor until nav/type-ahead,
  and real-desktop clipboard/dialog/launcher behaviour remains
  DOC-20.
- Three more audit slices merged 2026-12-19 (targeted tests green on
  the merged head 33c4383: app scheduler 97/0, ui dirty/bulk lib
  18/0 + launcher added_rows 1/0 under Xvfb): every recorder content
  mutator now recomputes dirty from the saved snapshot — bulk
  delays/shift-coords previously changed content without ever
  setting dirty (closing lost the edit with no prompt), and
  restoring the exact saved content without undo (paste-then-delete,
  move-there-and-back, edit-back, unchanged edit OK, empty import)
  no longer prompts spuriously; a failed Save-As to a new path
  still stays dirty. Scheduler startup heal now removes a legacy
  superseded same-file registration that has no applied marker
  exactly once (tombstone marker; unconfirmed Linux removal retries
  next startup, a re-winning entry re-registers) instead of leaving
  the old OS task running the macro on its old schedule forever,
  and a missing macro file with a recorded registration now warns
  at startup (registration kept). Launcher rows just added by file
  drop or New-hotkey OK now scroll into view instead of being
  selected invisibly at the end of a long list. Residuals: record
  append-empty/adopt-identical still dirty and insert-Cancel after a
  failed validation still prompts (deliberate), a refused Windows
  scheduler delete tombstones after one log line, sort does not
  scroll to the selection and launcher state persists only at exit
  (parity), and real-desktop editor/scheduler/launcher behaviour
  remains DOC-20.
- Three more audit slices merged 2026-12-19 (targeted tests green on
  the merged head cc2f2a5: engine commands_wait 44/0, copy 12/0,
  delete_file 3/0, canonical 5/0, ui type_ahead lib 17/0 + launcher
  bin 6/0 under Xvfb): hotkey chord comparison and registration now
  canonicalize modifier bits to the Alt|Ctrl|Shift|Win mask, so a
  WAIT FOR USER resume chord carrying stray bits (or MOD_NOREPEAT, or
  a negative hand-edited value) can no longer slip past the abort
  chord collision check and arm a second registration the OS treats
  as the same chord — stored .mcr/settings values still round-trip
  verbatim, only compare/register canonicalize, on every backend;
  COPY FILE now observes stop in its final phase (pre-rename and
  in-place fallback commit points roll back instead of committing
  after stop; rename remains the point of no return) and DELETE
  FILE gained the stop gates every sibling file command already
  had; and the launcher and recorder list type-ahead buffers now
  reset on intervening user actions (click, focus move, marquee,
  arrow navigation, sort, checkbox toggle, delete, dialog
  open/close, select-all family) instead of only on the 1 s timeout,
  so typing after a click searches from the new anchor. Residuals:
  alias-VK chords registered directly still rely on OS grab failure
  for dedup outside the WAIT conflict check, an abort/pause
  effective collision from hand-edited settings fails registration
  without a dedicated warning, COPY FILE sync/rename on a hung
  mount is still uninterruptible (rollback happens after the
  syscall returns), type-ahead buffer survives recorder
  move/reorder/undo/redo/paste/find and launcher play/minimize, and
  real-desktop hotkey/file/list behaviour remains DOC-20.
- Three more audit slices merged 2026-12-19 (targeted tests green on
  the merged head 6db0d1c: engine commands_wait 44/0, app scheduler
  94/0, ui launcher type_ahead/space_extends 5/0 under Xvfb):
  launcher type-ahead now keeps every typed character (IME/dead-key
  multi-char commits were truncated to the first char), keeps the
  full lowercase expansion (İ no longer matches plain I rows), and
  a leading Space no longer starts a live search buffer that eats
  the next Space instead of toggling the checkbox (the no-anchor
  row-0 skip itself was already fixed); WAIT FOR USER in hotkey
  mode no longer arms a stored resume chord identical to the abort
  chord (incl. alias VKs) — the abort chord takes the single
  registration slot and a warn-once GUI warning explains, and an
  abort chord that fails to register for another reason now warns
  once instead of leaving the wait silently without an abort
  hotkey; and scheduler startup heal now removes the OS
  registration of a superseded same-file entry under a different
  task name instead of leaving it running the macro on its old
  schedule in parallel with the winner forever. Residuals:
  type-ahead buffer is not reset by click/arrow/sort, WAIT FOR
  USER modifier bits outside the standard mask still compare
  exact, a legacy schedule registration without an applied marker
  is only cleaned up on re-register, and real-desktop
  launcher/wait/scheduler behaviour remains DOC-20.
- Three more audit slices merged 2026-12-19 (targeted tests green on
  the merged head be1e2ba: app app_binary 2/0 + compile_run output
  2/0, ui settings_validation/settings_commit 6/0 under Xvfb):
  compile-to-EXE refuses output over the running compiler or a
  sibling app binary even with --force; launcher Settings rolls
  back earlier stores when a later commit step fails instead of
  partially committing; and a Settings validation error reveals
  the tab holding the bad field and focuses it. Residuals:
  real-desktop compile/settings behaviour remains DOC-20.
- Three more audit slices merged 2026-12-19 (targeted tests green on
  the merged head bb01a0f: engine collection 31/0, playback_semantics
  play_macro/pause 6/0, app compile_ 20/0 + compile_run e2e 2/0, ui
  settings_playbacks_negative 1/0 under Xvfb): compile-to-EXE now
  rejects abort and pause on the same hotkey chord (including alias
  VKs and chords that only collide after modifier masking, from CLI
  flags or hand-edited settings) instead of embedding a pause hotkey
  that can never fire because the runner arms abort first; typing a
  negative or sub-one fraction in Settings "Number of playbacks" is
  rejected instead of clamping to the 0 = infinite sentinel (explicit
  0 still means infinite, a stored negative seeds as 1); and PLAY
  MACRO was audited clean (children inline at build time, cycle guard
  by canonical path incl. symlink/`./` spellings, depth/budget caps,
  pause/stop/breakpoint and shared clipboard-counter state pinned by
  new tests, plus a stale pause-resume test that still expected the
  worker to exit while parked in a frozen DELAY was repaired).
  Residuals: `-o` naming the running compiler/GUI binary is guarded
  only by the overwrite prompt/`--force`, launcher Settings can
  partially commit before an autostart-registration failure (the
  error names what was already saved), a Settings validation error
  does not switch to the tab holding the bad field, PLAY MACRO child
  errors stay silent and relative paths resolve against cwd (both
  parity), and real-desktop compile/settings behaviour remains
  DOC-20.
- Three more audit slices merged 2026-12-19 (targeted tests green on
  the merged head 2de5320: engine nmcli/needle_decode 7/0, ui
  backend_warning 3/0 under Xvfb): the nmcli already-active probe
  after a failed VPN activation now polls stop and kills/reaps the
  read-only helper instead of holding playback for up to ~10 s
  (no-stop verdict/timeout/failure semantics unchanged; the
  action-issuing helpers still detach, never killed); backend
  warning dialogs now defer whenever the recorder or launcher
  window is minimized, tray-hidden, hidden for transport or covered
  by a modal dialog — not only before first presentation — and
  drain once, in raise order, on the next restore/show/dialog-close
  tick (playback prompts and live-recording portal errors still
  drain while minimized); and strict library needle decode
  (FIND IMAGE / IF IMAGE) runs on a capped worker thread (max two
  concurrent, slot wait also polls stop) so stop abandons it
  promptly instead of waiting out one uninterruptible call —
  abandoned results are discarded, never cached as failures, and
  worker panics propagate as before. Residuals: an abandoned
  decode worker lingers until the library call finishes (bounded
  by the decoder allocation limit) and a later run re-decodes from
  scratch, a single COPY FILE chunk read/write on a hung mount and
  its final sync/rename still do not poll stop, Windows RasDialDlg
  stays modal, and real-desktop tray/minimize/VPN behaviour
  remains DOC-20.
- Three more audit slices merged 2026-12-19 (targeted tests green on
  the merged head 74a9154: engine needle/copy/shutdown 11/0, ui
  backend_warning 3/0 under Xvfb; slice-level engine decode 189/0
  and aarch64-apple-darwin/x86_64-pc-windows-gnu cross-checks):
  FIND IMAGE / IF IMAGE needle decode now polls stop (cache layer,
  fallback boundaries, BMP/PNG row batches, metafile per-record and
  composite per-draw) — an aborted decode is not cached as a
  failure, a decode finishing after stop is cached but discarded,
  and no capture or branch jump follows; COPY FILE streams in
  256 KiB chunks polling stop (abort rolls back, destination kept,
  not counted as copied) and SHUTDOWN/RESTART/LOG OFF/LOCK plus
  DIAL-UP/VPN got entry stop checks and stoppable Linux/macOS waits
  (helper detached, never killed; an action already issued to the
  OS is not recalled); and backend warning dialogs (incl. the
  Linux session diagnostic) defer until the window is first
  presented, so a start-minimized-to-tray launcher no longer pops
  a dialog before its window is ever seen — the warning stays
  queued, shows once on first restore, playback prompts still
  drain. Residuals: strict library image decode is one
  uninterruptible call (result discarded after), a single
  chunk read/write on a hung mount and the final sync/rename of a
  copy do not poll, the nmcli already-active probe (<=10 s) checks
  stop only before/after, Windows RasDialDlg is modal, warnings
  arising after first presentation still dialog while minimized
  (by design), and real-desktop tray/shutdown/VPN behaviour
  remains DOC-20.
- Two more audit slices merged 2026-12-19 (targeted tests green on
  the merged head 1bb63f8: engine lib stop/session 59/0+2 ignored,
  capture integration 7/0, linux warning 5/0): screen capture
  commands now observe stop before capturing — FIND PIXEL/IMAGE
  and IF PIXEL COLOR/FOUND/IMAGE no longer start a capture (on
  Wayland-native possibly a portal consent plus a frame wait)
  when stop already landed, the 200 ms cursor-park wait breaks
  on stop and skips the capture, the find-pixel scan and the
  search probe selection poll stop, and IF screen conditions no
  longer take their branch jump after an abort (pause still parks
  at command boundaries, by design); and the Linux session
  diagnostic is raised when the host is created, so opening the
  GUI or launcher on Wayland-native warns on the first tick
  instead of only when a backend op first touches the session
  (Wayland+XWayland no longer depends on hotkey registration to
  warn; X11 stays silent; headless keeps stderr). A third slice
  closed the remaining stderr-only warning residuals
  (find_window regex on CLOSE/SWITCH/MOVE, IF PROCESS EXISTS,
  macOS send_key, Linux session diagnostic) as stale — already
  warn-once through the GUI queue with pin tests. Residuals: a
  host capture call already in flight is not interruptible from
  the engine (one frame grab; Wayland frame wait and portal
  establishment/consent are bounded and deliberate), needle
  decode does not poll stop internally, the session warning
  shows once per launch including a start-minimized launcher,
  and real-desktop capture/dialog behaviour remains DOC-20.
- Two more audit slices merged 2026-12-19 (targeted tests green on
  the merged head e479fb2: engine csharp_runner 32/0, ui os_close
  5/0 under Xvfb): RUN CSHARP's post-exit pipe drains (probe, run
  success and crash arms) now poll stop every 20 ms and abandon
  promptly when a grandchild holds the pipe, instead of holding
  playback finish (or the crash dialog) for the full ~2-4 s drain
  bound after the user pressed stop; no-stop behaviour is unchanged
  (late grandchild output is still collected, timeout semantics
  kept) and no grandchild is killed. And the playback-strip
  OS-close residual closed as stale — recorder, launcher and
  compiled-runner strips already stop playback on OS close since
  091ac98; source-pin tests now guard the `on_close_requested`
  registration so removing the wiring cannot silently strand a
  run again. Residuals: an abandoned drain thread lingers until
  the grandchild closes the pipe (by design), capture host calls
  and modal elevation prompts are not interruptible from the
  engine, and real-desktop Alt+F4/launcher behaviour remains
  DOC-20.
- Two more audit slices merged 2026-12-19 (targeted tests green on
  the merged head 232eb09: engine misc/launcher 33/0, ui
  copy/save-pick/compile-dialog 6/0 under Xvfb; slice-level
  aarch64-apple-darwin and x86_64-pc-windows-gnu engine
  cross-checks): save picks are now validated before the
  overwrite confirmation — COPY FILE "To" rejects a non-UTF-8
  existing target (and compile-to-EXE rejects output naming the
  open macro) with a re-pick/abort instead of asking "replace
  it?" first and only then refusing the path; and OPEN FILE /
  OPEN WEBSITE now observe stop — a stop landing before the
  command no longer launches anything, and the Linux/macOS
  launcher and association-query waits poll stop and abandon
  promptly instead of holding playback finish for up to ~5 s
  (the spawned launcher is detached, never killed; elevation
  prompts stay deliberate). The rest of the long-command
  pause/stop surface audited already correct or deliberate
  (pause parks at command boundaries). Residuals: native save
  panels still ask overwrite inside the picker before the app
  sees the path, RUN CSHARP's post-exit pipe drain (up to ~2-4 s
  if a grandchild holds the pipe) does not poll stop, capture
  host calls and modal elevation prompts are not interruptible
  from the engine, and real-desktop picker/launcher behaviour
  remains DOC-20.
- Four more audit slices merged 2026-12-19 (targeted tests green on
  the merged head e53773f: engine first_screen/warning 21/0+1
  ignored, ui edit_browse/launcher/non_utf8 96/0 under Xvfb):
  backend warnings now deduplicate per subject within a kind
  (kind + normalized message via a shared WarningGate, dialogs
  capped at five per kind and twenty-five total with a log-only
  summary past the cap; exact repeats in a loop still warn once,
  capped warnings still log); the launcher keeps non-UTF-8 macro
  paths verbatim end to end (HotkeyEntry.path is a PathBuf,
  UTF-8 paths keep the historical plain-string JSON form,
  non-UTF-8 use a platform-tagged unit array, browse/drop/edit
  carry the verbatim path behind the lossy field text, display
  stays lossy); the 300 ms first-screen delay now observes
  stop/pause in ≤50 ms slices instead of sleeping through them
  (stop no longer waits it out, pause parks before the screen
  command instead of running it while Paused; the rest of the
  DELAY/WAIT/REPEAT stop-pause surface audited already correct);
  and the edit-dialog browse residual closed as stale — all six
  String-typed path fields (OPEN FILE, COPY FILE From/To, DELETE
  FILE, IF FILE EXISTS, PLAY MACRO) already reject a non-UTF-8
  pick with a clear message and re-pick, never baking U+FFFD
  into the field, now pinned by tests. Residuals: those six
  commands cannot reference a non-UTF-8 file at all (command
  model and macro format are UTF-8 strings — a format/model
  decision, rejection is explicit), COPY FILE To asks overwrite
  confirmation before the UTF-8 rejection, pause during RUN
  CSHARP / TYPE TEXT clipboard dance / modal prompts still takes
  effect only at the next command boundary (deliberate), and
  real-desktop picker/launcher/warning behaviour remains DOC-20.
- Two more audit slices merged 2026-12-19 (targeted tests green on
  the merged head 675f7db: engine single_instance 33/0, ui
  non-UTF8/file_url/drop 16/0 under Xvfb; slice-level
  windows-gnu engine --tests cross-check): the Open/Save As/Import
  and save-on-close pickers and the main-window file drop (incl.
  Finder open-documents URLs) now take a non-UTF-8 macro path
  verbatim like the argv paths, instead of rejecting it under the
  old UTF-8 guard — Recent still skips it and the scheduler still
  refuses it at their string-store boundaries, so no mangled name
  is recorded; and the Windows LastOpenFile hand-off now writes
  and reads raw REG_SZ wide units, so a path with an unpaired
  surrogate survives the registry round-trip instead of baking in
  U+FFFD (legacy plain-text values read back unchanged).
  Residuals: String-typed surfaces still reject non-UTF-8 with a
  message (edit-dialog browse fields, PLAY MACRO browse, launcher
  browse/drop — verbatim there needs a byte-path model change),
  title display stays lossy, only the first warning per kind gets
  a GUI dialog, and real-desktop picker/drop/registry behaviour
  remains DOC-20.
- Two more audit slices merged 2026-12-18 (targeted tests green on
  the merged head a374ff1: app cli 32/0, engine block_ 10/0+1
  ignored, engine single_instance 31/0; slice-level ui non-UTF8
  6/0 and windows-gnu/aarch64-apple-darwin cross-checks): `--play`
  and the GUI open path now take argv paths verbatim via `args_os`
  like the runner — a non-UTF-8 macro path (legal on Unix) opens,
  saves, reloads and forwards (second-instance wire v2 raw bytes,
  legacy layout kept for plain UTF-8) as the file actually named
  instead of a U+FFFD-mangled namesake; the scheduler refuses a
  non-UTF-8 macro with a message and Recent skips it rather than
  recording a mangled name. And a Linux block-input grab thread
  dying mid-playback (X connection loss or panic) now queues a
  warn-once `block-input-grab-lost` warning instead of leaving
  playback believing input is blocked; revoked device ids are
  forgotten so re-enable/reused ids re-grab, and a dead grab slot
  respawns or reports unblocked honestly. Residuals: picker/
  file-drop still reject non-UTF-8 with a message (old guard, API
  now takes `&Path`), title display and Windows LastOpenFile stay
  lossy, half-open X connections warn only once the socket errors,
  only the first warning per kind gets a GUI dialog, and
  real-desktop GUI/hotplug behaviour remains DOC-20.
- Three more audit slices merged 2026-12-18 (targeted tests green
  on the merged head: app openrecorder-run bin 6/0, ui
  text_field_context_menu 3/0 under Xvfb, engine block_regrab
  1/0): the runner now opens its
  positional macro path verbatim via `args_os` instead of the lossy
  argv conversion, so a non-UTF-8 path (legal on Unix) no longer
  has U+FFFD baked into its name — previously it read a different
  file than named, and played a same-mangled-name macro with exit
  0 when one existed; and the text-field context menu now closes
  on Tab/Shift+Tab and on focus loss like the combo dropdown and
  calendar popup, instead of hanging open and clickable over the
  next control while Escape cancelled the whole dialog. And two
  silent holes in Linux block-input hotplug re-grab now warn once
  through the GUI queue: an XI device query failure during
  re-grab (new device stayed unblocked while playback believed it
  blocked) and a failed hierarchy-event subscription (re-grab
  never ran). Two further slices re-audited the warn-once
  residuals below (unsupported regex in CLOSE/SWITCH/MOVE WINDOW
  and IF PROCESS EXISTS; macOS send_key and the Linux session
  diagnostic) and closed them as stale — already fixed and
  recorded in the 2026-12-18 entry further down (engine warn
  tests 21/0+1 ignored at the base). Residuals: `--play` and the
  GUI open path still take lossy argv paths, a block-input grab
  thread dying on X connection loss mid-playback stays silent,
  only the first warning per key gets a GUI dialog, and
  real-desktop GUI behaviour remains DOC-20.
- Two more audit slices merged 2026-12-18 (targeted tests green on
  the merged head: engine increment/repeat clipboard 10/0, ui
  schedule_calendar tab-away + dropdown-click 1/0 each under Xvfb):
  INCREMENT CLIPBOARD on a non-integer clipboard (or a write that
  does not land) and a REPEAT count taken from an unparseable
  clipboard no longer skip silently — semantics unchanged (no
  write / previous count kept) but a warn-once backend warning now
  names the skip and the count actually used, without echoing
  clipboard content, and a stopped playback does not warn; there
  are no SET/IF VARIABLE commands, and the rest of the numeric
  surface (overflow/wrap, NaN, thousands parsing, random ranges,
  env expansion) audited as already pinned. And the tabbed-dialog
  focus residual closed as stale (Settings is the only tab strip;
  every other dialog surface self-focuses on mouse-down), while a
  same-class bug was fixed: tabbing out of the schedule picker
  field with the calendar open now closes the calendar like the
  combo defocus-close, instead of leaving Esc dead and Enter
  activating whatever control took focus. Residuals: IF CLIPBOARD
  GreaterThan on non-numeric stays silent-false by design (guard
  pattern), only the first warning
  per key gets a GUI dialog, and real-desktop GUI behaviour
  remains DOC-20.
- Two more audit slices merged 2026-12-18 (targeted tests green on
  the merged head: engine macos_pure 16/0, ui
  macos_swapped_default 1/0 + reload_prompt 4/0, plus
  aarch64-apple-darwin engine --tests and ui --lib cross-checks on
  the slices): macOS mouse-move post failures now queue the same
  warn-once backend warning as button/key posts instead of being
  ignored, and CLOSE/SWITCH/MOVE WINDOW with a pattern invalid in
  both regex engines now warn once per command+pattern on macOS
  instead of no-oping silently (Windows/Linux still surface that
  case as a playback error — parity there is a separate semantics
  decision); and the macOS file-watch reload prompt now defaults
  to No when dirty like Windows/Linux, by putting No in the
  default-button slot via the dialog crate's custom-button
  variants (unknown results resolve to Cancel, never Yes;
  user-initiated destructive prompts keep their defaults).
  Residuals: real-Mac warning/prompt behaviour (Return highlight
  on the sheet and the parentless path) remains DOC-20,
  warp_cursor and clipboard restore stay silent by design (the
  move warning covers the joint failure; SET CLIPBOARD has its
  own try+retry path), and only the first warning per key/pattern
  gets a GUI dialog.
- Two more audit slices merged 2026-12-18 (targeted tests green on
  the merged head: engine warning/process_match 28/0+1 ignored, ui
  close/reload/message-box/fallback 19/0, plus windows-gnu and
  aarch64-apple-darwin engine --tests cross-checks on the slice):
  the last silent/stderr-only backend degradations now queue
  warn-once GUI warnings — unsupported regexes in CLOSE/SWITCH/MOVE
  WINDOW (was per-execution stderr, silent on macOS) and IF PROCESS
  EXISTS / WAIT FOR PROCESS (was stderr-only), macOS key-post
  failures (was silent), and the Linux session diagnostic and
  block-input re-grab warning (was stderr-only, one shared Once);
  branch semantics unchanged, headless keeps stderr dedup. And
  cancelling the Save-As picker after Yes on the dirty-exit prompt
  no longer exits and discards the document — only a completed save
  proceeds, cancel/failure stays in the app (all recorder exit
  routes share the fix); the unsolicited file-watch reload prompt
  now defaults to No when Yes would discard unsaved changes on
  Windows (MB_DEFBUTTON2) and Linux (fallback prompt), while
  user-initiated destructive prompts keep Yes. Residuals: macOS
  reload prompt still defaults to Yes (no default-button API in
  the dialog crate), macOS post_mouse_move still ignores its
  result, CLOSE/SWITCH/MOVE with a pattern invalid in both engines
  still no-ops silently on macOS, only the first warning per
  key/pattern gets a GUI dialog, and real-desktop prompt/warning
  behaviour remains DOC-20.
- Two more audit slices merged 2026-12-18 (targeted tests green on
  the merged head: engine shutdown/lock/clipboard/system_command
  6/0, ui file_watch 25/0, plus windows-gnu and
  aarch64-apple-darwin engine --tests cross-checks on the slice):
  Linux SHUTDOWN/RESTART/LOG OFF and LOCK failures no longer panic
  into the playback error dialog — they queue the same warn-once
  backend warning as Windows/macOS (log every failure, GUI dialog
  for the first), naming the refused action and, for LOCK, that
  the workstation is NOT locked; and a Linux clipboard set/clear
  that fails after the clipboard was created (lost X connection)
  now queues a warn-once warning per operation instead of silently
  leaving the previous content in place for the next paste. VPN
  connect failure still panics deliberately on all three platforms
  so later commands do not run believing the VPN is up. And the
  file-watch reload prompt now says unsaved changes will be
  discarded when the document is dirty (read at prompt time, so a
  deferred prompt still warns), instead of a plain "Reload?" whose
  Yes silently dropped them; clean and untitled documents keep the
  old wording. Residuals: only the first shutdown/lock/clipboard
  failure gets a GUI dialog (later ones log only, anti-spam), the
  Linux session diagnostic stays stderr-only once per process,
  clipboard-helper spawn failure with in-process fallback stays
  silent, the reload Yes/No default button is still Yes, and real
  Linux desktop / native prompt behaviour remains DOC-20.
- Two more audit slices merged 2026-12-18 (targeted tests green on
  the merged head: engine pure 57/0, ui blocking_dialog_latch 1/0,
  plus windows-gnu and aarch64-apple-darwin engine --tests
  cross-checks on the slice): SHUTDOWN/RESTART/LOG OFF and LOCK
  failures on Windows/macOS and Windows CLOSE/SWITCH/MOVE WINDOW
  refusals (e.g. an elevated target) no longer vanish to stderr or
  `let _ =` while playback continues as if they worked — each
  queues a warn-once backend warning like OPEN FILE/keep-awake;
  and the recorder now latches native blocking prompts, so the
  50 ms shell tick cannot stack a second prompt or replace the
  document (forwarded open, drop, file-watch reload, playback
  finish, record adopt) underneath an unanswered dirty-exit,
  discard or Save-As prompt — nested dialogs resolve to the safe
  cancel answer and document drains defer until the prompt
  closes. Residuals: Linux shutdown/lock/VPN still panic-surface
  where Windows/macOS warn, Linux X11 clipboard warning is one
  global stderr-only once, file-watch reload does not mention
  unsaved changes, cancelling the Save-As picker after Yes on the
  exit prompt still exits (pinned), and real Windows/macOS
  modal-loop timing remains DOC-20.
- Two more audit slices merged 2026-12-18 (targeted tests green on
  the merged head: engine pure lib 54/0, plus windows-gnu and
  aarch64-apple-darwin engine --tests cross-checks pass on the
  slices): Windows OPEN FILE failures (missing file, no
  association, declined elevation) no longer vanish silently —
  the first failure per host lifetime queues a GUI warning and
  every failure logs, matching OPEN URL and the Linux/macOS
  arms, and Windows keep-awake now reports spawn/execution-state
  failure with the same warn-once instead of counting a phantom
  hold that blocked retries; and on macOS a mouse button event
  whose cursor position cannot be queried is skipped with a
  warn-once instead of dropping silently while the button tracker
  anchored at (0,0) (later moves became drags, later clicks
  chained double-clicks from the corner), AppleScript window ops
  (close/switch/move/activate) surface failure — e.g. denied
  Automation permission — once with status, stderr and a
  permission hint instead of playback continuing as if the
  window had moved, and keep-awake acquire/release failures warn
  like Linux. Residuals: only the first OPEN FILE failure gets a
  GUI dialog (later ones log only, anti-spam), macOS shutdown
  failure stays stderr-only, the AX window-state probe still
  defaults to Normal silently by design, a skipped mouse release
  relies on stop-cleanup retry, and real Windows/macOS desktop
  behaviour remains DOC-20.
- Two more audit slices merged 2026-12-18 (targeted tests green on
  the merged head: engine mouse_ lib 30/0, ui launcher bin 20/0):
  a relative-to-current-cursor mouse move on a host that cannot
  query the cursor (Wayland portal before first injection,
  headless, query failure) no longer anchors at (0,0) and jumps
  to the screen corner — the move is skipped with a warn-once
  backend warning and any button event still lands at the real
  cursor; and right-clicking an already-selected launcher row now
  moves the selection anchor (selection unchanged, matching the
  recorder command list), so a following Shift+click/arrow, Space
  or type-ahead starts from the right-clicked row instead of a
  stale anchor that could make Delete/Play act on unintended
  entries. The launcher type-ahead no-anchor residual was stale
  (already fixed in 85a620d). Residuals: Windows open_file still
  swallows its error (OPEN URL does not), macOS AppleScript window
  ops and macOS/Windows set_keep_awake failures stay silent,
  macOS send_mouse_button can still anchor at (0,0) when the
  cursor query fails, and real-desktop GUI behaviour remains
  DOC-20.
- Two more audit slices merged 2026-12-18 (targeted tests green on
  the merged head: engine playback 58/0, ui launcher bin 19/0):
  "Block keyboard/mouse input during playback" no longer silently
  no-ops where the host cannot block physical input (macOS always,
  Wayland-native/headless, refused Windows BlockInput) — playback
  now queues a warn-once backend warning (GUI queue on
  Windows/macOS/Linux, stderr headless) and continues unblocked
  instead of letting the user believe input was blocked; and
  launcher Ctrl+click now sets the selection anchor like the
  recorder command list, so a following Shift+click/Shift+arrow
  ranges from the Ctrl-clicked row instead of collapsing to one
  row or ranging from a stale plain-click anchor (which could
  make Delete/Play act on unintended entries). Residuals:
  Windows open_file still swallows its error, macOS window ops via
  AppleScript and set_keep_awake failures stay silent, relative
  mouse moves with no known cursor position still anchor at
  (0,0), right-click on a selected launcher row does not move
  the anchor, and real-desktop GUI behaviour remains DOC-20.
- Two more audit slices merged 2026-12-18 (targeted tests green on
  the merged head: engine wait_ 40/0, ui settings 15/0): WAIT FOR
  CURSOR now warns once per process on hosts that cannot query the
  wait cursor (macOS, Wayland-native, headless, X11 without
  XFixes) instead of silently returning at the first poll as if
  the cursor were idle, and suggests WAIT FOR WINDOW or a DELAY;
  and clicking a Settings tab header now moves focus to the tab
  strip, so Esc/Enter/arrow keys keep working instead of focus
  being lost entirely when the page holding the focused control
  is hidden. Residuals: the WAIT FOR CURSOR warning goes to
  stderr like the WAIT FOR USER no-watch warning, not the GUI
  warning queue, and the command stays a no-op where no API
  exists; other tabbed dialogs may share the header-click focus
  pattern (not yet checked); real-desktop GUI behaviour remains
  DOC-20.
- Two more audit slices merged 2026-12-18 (targeted tests green on
  the merged head: ui find_/type_ahead/record-strip 30/0): Find
  repeat no longer resumes from a stale byte offset after the
  document was replaced (open/new/record-adopt clears the resume
  state, and a resume offset must still hold the match on the
  recorded row), and type-ahead with no focus/selection now starts
  at the first row instead of skipping a matching row 0 until
  wrap; and an OS close of the record strip (Alt+F4/WM close)
  now finishes the recording like the Stop button (no trim) and
  only then hides, instead of hiding the strip while the session
  kept recording with the main window hidden and no stop control
  reachable, including a close that lands while recording is
  still starting. Residuals: the launcher type-ahead has the same
  no-anchor skip pattern and the playback strip OS-close handler has since
  landed (091ac98, pinned 2026-12-19); real-desktop Alt+F4/WM behaviour remains DOC-20.
- Two more audit slices merged 2026-12-18 (targeted tests green on
  the merged head: ui edit_flow + save_pick/compile_dialog 149/0,
  app compile 21/0 + compile_run 2/0): direct delete/cut now
  selects the neighbouring row at the first removal position
  (clamped to the new last row, anchor/current follow, empty only
  when the list is empty), matching removal-only undo/redo and
  paste instead of leaving an empty selection; and the typed-path
  save picker (compile-to-EXE, Save As, COPY FILE browse on
  Linux without a portal) now reprompts for directory-like picks
  (trailing separator, `/.`/`/..`, no file name, existing
  directory) instead of appending the default extension to the
  raw string and silently writing a hidden `~/.exe` while
  reporting success. Residuals: the reprompt is silent like the
  native dialog's overwrite-No loop, a non-existent parent path
  still reaches the clear cannot-write error, duplicate CLI `-o`
  stays last-wins, and real-desktop GUI click-through remains
  DOC-20.
- Two more audit slices merged 2026-12-18 (targeted tests green on
  the merged head: ui edit_flow 145/0 + command_list 19/0, engine
  flow 29/0 + flow_edges 41/0): undoing a row move now restores
  the swapped neighbour's original stored indent as well as the
  moved rows' (redo re-applies the post-move indents), and
  removal-only undo/redo (undo add/insert, redo delete, empty-side
  replace) now selects the neighbouring row at the removal point
  instead of leaving an empty selection; and EXIT LOOP with no
  active loop but a stray END REPEAT ahead now reports the error
  directly instead of panicking into the playback catch handler
  (same user-visible message, no panic output on stderr), with
  new pin tests for stray ELSE/ENDIF, IF/REPEAT crossing and
  EXIT LOOP inside an unterminated REPEAT. Residuals: direct
  delete/cut still leaves the selection empty, malformed-structure
  silent semantics (missing GOTO label no-op, stray ELSE/EXIT LOOP
  truncation, REPEAT 0 running once) stay pinned as deliberate,
  and real-desktop GUI click-through remains DOC-20.
- Two more audit slices merged 2026-12-18 (targeted tests green on
  the merged head: ui edit_flow + command_list 158/0, engine
  dotnet_date_format 9/0 + type_date_env 6/0): editor row
  move (Ctrl+Up/Down, menu) and drag-reorder now mark the document
  dirty and log an undo action, instead of silently losing the
  reorder on close with no save prompt and letting Ctrl+Z undo an
  earlier edit (insert-then-move-then-undo deleted the inserted
  row); undo/redo of a move restores the exact prior order
  including non-contiguous selections, re-selects the moved rows,
  and recomputes dirty against the saved snapshot, while boundary
  moves and self-drops stay clean and unlogged. And TYPE DATE
  format semantics now match .NET: non-specifier letters copy
  literally (ISO-style `yyyy-MM-ddTHH:mm:ssZ` and `HH:mm PST` type
  instead of throwing), over-long specifier runs keep the longest
  form, single-character non-standard formats throw as in .NET
  (`%H` still forces custom), doubled quotes and `%`-escapes follow
  .NET literal rules, `z`/`zz` print hours only, `K` at zero offset
  prints `+00:00`, and an empty `F` fraction drops its dot.
  Residuals: undoing a move does not restore a swapped neighbour's
  original stored indent (stale-indent family), culture stays
  pinned en-US pending the maintainer decision below, and
  real-desktop GUI click-through remains DOC-20.
- Two more audit slices merged 2026-12-18 (targeted tests green on
  the merged head: ui edit_flow 135/0, engine settings_store 81/0):
  paste now selects exactly the pasted rows (plain, append and
  replace; anchor/current on the first pasted row) instead of
  leaving the old selection or none, and cancelling an insert
  dialog restores the pre-insert selection and anchor on the same
  rows instead of dropping/shifting them across the pending row,
  so the next copy/delete/edit acts on the rows the user sees;
  and the settings store now loads unambiguous numeric spellings
  as the values they denote (bool fields written 0/1, int fields
  written as integral floats such as an unbound hotkey 0.0)
  instead of silently reverting those fields to their defaults —
  which could re-enable keyboard recording the user had turned
  off or re-arm a hotkey the user had unbound — with the next
  save healing the spelling to the canonical JSON type.
  Residuals: removal-only undo/redo still leaves the selection
  empty rather than picking a neighbour, string-number settings
  spellings still fall back to defaults by pinned policy, and
  real-desktop GUI click-through remains DOC-20.
- Two more audit slices merged 2026-12-18 (targeted tests green on
  the merged head: ui edit_flow + spin + schedule 142/0): undo/redo
  now re-selects exactly the rows it brings back (undo delete/cut
  and paste-replace, redo add/replace, anchor/current on the first
  restored row) instead of leaving the selection empty or on a
  shifted survivor, so the next edit/copy/delete acts on the
  restored rows; and the shared spin field no longer rewrites
  typed text mid-keystroke — typing an in-range value whose prefix
  is out of range (e.g. "150" in the 50-300 interface-scale field)
  was rewritten to the clamped prefix and made the value untypable,
  and "1e3"/"NaN"/"inf" were silently converted past the OK
  parser's validation; typed text now stays verbatim until OK
  validates it, while spinner/arrow/programmatic writes still
  mirror the clamped value. The other edit-dialog, Settings,
  launcher and combo fields were audited for the same
  invalid-text-on-OK class and already reject correctly.
  Residuals: removal-only undo/redo leaves the selection empty
  rather than picking a neighbour, plain paste still does not
  select the pasted rows, stepping a spin field from garbage text
  steps from the old value, and real-desktop GUI click-through
  remains DOC-20.
- Two more audit slices merged 2026-12-18 (targeted tests green on
  the merged head: ui edit_flow 131/0, ui schedule 8/0): undo of a
  non-contiguous delete/cut now restores each row at its original
  index instead of re-inserting the rows as one block at the first
  deleted index, which stranded an ELSE outside its IF/END IF and
  silently changed which branch plays (redo still removes exactly
  the restored rows); and clicking OK with the mouse in the
  Schedule dialog after typing an invalid first-run date/time
  (31/2, 24:00, blank) now rejects with a warning and keeps the
  dialog open, instead of the focus-loss commit silently restoring
  the old date and scheduling it — matching the Enter path, with
  the invalid text left visible for correction. Residuals: undo
  still does not re-select restored rows, and real-desktop GUI
  click-through remains DOC-20.
- Two more audit slices merged 2026-12-18 (targeted tests green on
  the merged head: ui edit_flow 129/0, engine updown 1/0, ui
  updown 4/0): paste now has a byte cap (the same 256 MiB bound
  the macro file reader uses, checked before parsing, no full-text
  clone) on top of the command cap, a paste abort (parse error
  with line number, command cap, byte cap) shows a warning naming
  the reason instead of silently doing nothing, and
  paste-replacing a multi-selection is a single undo entry —
  one undo removes the pasted rows and restores the replaced rows
  at their original indices (a non-contiguous selection previously
  came back as one mis-ordered block after two undos); and the
  numeric up-down field grammar now lives once in the engine
  (`parse_updown_decimal`, with `parse_updown_int` as its
  truncating wrapper), deleting the identical UI copy so GUI,
  runner and terminal parsing cannot drift, with every caller's
  clamp range and fallback unchanged. Residuals: empty/non-macro
  clipboard paste stays a silent no-op by design, the host
  clipboard read itself still allocates before the cap applies
  (Wayland portal already caps at 32 MiB), and undo does not
  re-select restored rows (consistent with undo-delete).
- Two more audit slices merged 2026-12-18 (targeted tests green on
  the merged head: ui paste/copy/cut/clipboard 24/0, engine
  prompt_int 1/0, app int_answer 1/0): pasting clipboard text with
  lone-CR line endings (a clipboard-manager rewrite the copy
  read-back already accepts, so cut could delete lines that paste
  then could not restore) now splits CR/CRLF/LF like the file
  reader, and paste is capped at the same 1,000,000-command bound
  as file parsing instead of bypassing it; and the REPEAT
  prompt-for-count answer now parses with one numeric-field
  grammar in the GUI, compiled runner and terminal prompt, so
  `1,000`, `2.9` or an over-i32 magnitude no longer silently
  revert to 1 outside the GUI. Residuals: paste has no byte cap
  (one huge line still costs what the host clipboard allocated),
  paste abort stays silent, paste-replacing a multi-selection is
  two undo entries, and the UI keeps its own identical copy of
  the numeric-field parser.
- Two more audit slices merged 2026-12-18 (targeted tests green on
  the merged head: ui launcher bin 17/0, ui undo_ 17/0): a second
  launcher instance now forwards before the chrome-theme probe, font
  registration walks, settings load and launcher store load, so it
  cannot panic on a missing display before forwarding or clobber the
  running instance's settings/launcher store via a stale registry
  import (autostart healing still runs first, by design); and the
  undo history is capped at 200 entries / 32 MiB of estimated
  payload with oldest-first eviction, so a long session editing a
  large macro (bulk delete/paste, embedded image payloads) no longer
  grows RAM without bound — the newest entry is always kept, even if
  it alone exceeds the byte budget. Residuals: real Windows
  registry-import and headless second-launch behaviour remain
  DOC-20; a single oversized undo entry is retained until the next
  edit, and the dirty-check document snapshot is separate retention.
- Two more audit slices merged 2026-12-18 (targeted tests green on
  the merged head: engine macos_pure 11/0, ui bin 18/0, plus an
  aarch64-apple-darwin engine tests check PASS on the slice):
  macOS volume/media keys are now received as aux-control
  (system-defined) events — a hotkey bound to VolumeUp/
  MediaPlayPause/etc. actually fires (press and release swallowed
  only when a registered chord matches, otherwise the system
  volume/media behaviour passes through untouched), recording
  captures them as key commands, and WAIT FOR USER wakes on them,
  instead of all three silently ignoring the physical keys; and a
  second GUI instance now forwards to the running instance before
  the chrome-theme probe, font registration walks and settings
  load, so double-clicking a macro while the app is open forwards
  fast, cannot panic on a missing display before forwarding, and
  cannot clobber the running instance's settings via a stale
  registry import. Residuals: whether the HID event tap receives
  aux-control events, modifier flags on real aux events, and the
  swallow behaviour against the volume HUD remain DOC-20;
  MediaStop/brightness have no VK mapping and stay pass-through.
- Two more audit slices merged 2026-12-18 (targeted tests green on
  the merged head: ui bin 17/0, app play_payload/permission 7+2/0,
  plus aarch64-apple-darwin ui and app/runner checks PASS on the
  slices): a second GUI instance now forwards to the running
  instance before any macOS permission prompt, so double-clicking
  a macro while the app is open no longer burns the one-shot TCC
  prompts (first and unguarded instances still prompt before the
  UI); and a compiled runner now requests macOS permissions only
  after payload validation and the playback lock, so a
  lock-refused, corrupt or empty run exits without prompting and
  the platform host is created lazily after the same checks.
  Residuals: real macOS TCC prompt behaviour remains DOC-20, a
  second instance still loads fonts/settings before forwarding,
  and `payload_parses` remains as an unused-by-runner pub API.
- Two more audit slices merged 2026-12-18 (targeted tests green on
  the merged head: ui url_ 8/0, app headless/payload 17/0, plus
  aarch64-apple-darwin ui bin check PASS on the slice): the OPEN
  WEBSITE dialog now strips quoted/padded paste spelling before
  storing and test-launching the URL, matching the path dialogs
  (quoted-empty is blank and rejected, single-quoted and
  mid-URL quotes stay verbatim); and GUI `--play` now validates
  the macro file before the macOS permission prompts — a
  missing/corrupt/empty file, a lock-refused run, or an empty
  pack/compiled payload no longer burns the one-shot prompts,
  while a valid macro still prompts before the platform host is
  created and the file is read exactly once (FIFO/stdin safe).
  Residuals: real macOS prompt behaviour remains DOC-20, a
  compiled runner refused by the playback lock may already have
  prompted, and a second GUI instance still prompts before
  forwarding.
- Two more audit slices merged 2026-12-18 (targeted tests green on
  the merged head: engine macro_path 13/0, aarch64-apple-darwin
  engine tests check PASS): macOS key mapping no longer drops
  Help, Separator (numpad comma) and Kana on playback, and
  recording/hotkeys now see keypad-comma, Kana, keypad "=" and
  the legacy volume keycodes instead of losing them; and a path
  pasted in "Copy as path" spelling (surrounding quotes and/or
  padding) is unwrapped in the path dialogs, launcher and
  scheduler and at playback for already-saved macros, while a
  literal spelling that really exists on disk still wins
  verbatim. Residuals: macOS media/volume hotkeys still cannot
  fire (the hotkey tap only hears KeyDown, media keys arrive as
  aux-control events), single-quoted paths are not unwrapped,
  the OPEN WEBSITE dialog still stores its URL verbatim
  (playback unwraps it), and real Windows/macOS checks remain
  below.
- Two more audit slices merged 2026-12-17 (targeted tests green on
  the merged head: engine keysym/vk 4/0, app cli 30/0, runner and
  compile bins 19/0): the Separator (numpad comma) key now replays
  as the real numpad key on Linux/X11 instead of the main-keyboard
  comma (which also turned into `<` under a held Shift); and CLI /
  runner validation now precedes side effects — `--play ""` is a
  usage error like `--play=`, a compiled runner with a corrupt or
  empty payload exits before any macOS permission prompt, and
  `openrecorder-compile --help/--version`/unknown args no longer
  load (and potentially write) settings. Residuals: GUI
  `--play <bad file>` on macOS still prompts before opening the
  file, non-UTF8 paths stay lossy in runner/`--play`, duplicate
  flags are last-wins, several macOS VKs stay unmapped, and real
  Windows/macOS checks remain below.
- Two more audit slices merged 2026-12-17 (targeted tests green on
  the merged head: engine clipboard/type_text/held/stop 49/0, after
  one interaction fix): a stop landing between the held-input
  registry note and the physical Down injection no longer leaves
  the key/button stuck — every Down (keyboard, mouse, click, key
  press, paste chord, and restored paste-suspended keys) is
  re-noted after injection so the finish drain releases it; and
  the TYPE TEXT / TYPE DATE / TYPE ENVIRONMENT / PASTE chord now
  suspends macro-held interfering modifiers (Shift/Alt/'V') for
  the Ctrl+V and restores them after, and leaves an already-held
  paste modifier (exact or generic spelling) untouched, instead
  of firing Ctrl+Shift+V or silently releasing the macro's Ctrl
  chord. Residuals: physically-held user modifiers during paste
  are still invisible to the registry, cleanup still releases
  the three fixed modifiers unconditionally (pinned), and real
  Windows/macOS checks remain below.
- Two more audit slices merged 2026-12-17 (targeted tests green on
  the merged head: engine recording/mapper 51/0, ui geometry
  writeback 3/0): recording no longer captures an orphan mouse
  button release — a button pressed before recording started (or
  during pause) and released after start/resume is dropped like
  the matching keyup already was, instead of teleporting the
  cursor and firing a stray button-up on playback, while a button
  held through pause still records its release; and Wayland
  discrete wheel steps now accumulate fractional notches
  (high-resolution wheels sending half-notches) instead of
  rounding each step to a zero wheel delta. Also, closing the
  app while its window is minimized no longer overwrites the
  saved window geometry with the minimized frame — the stored
  rect and maximized flag are kept, so the next launch restores
  where the user left the window instead of a caption-sized
  window in the corner. Residuals: an orphan release separated
  from resume by another event is still recorded (mirrors the
  pinned keyup-suppression limit), the minimized-frame behavior
  still needs a real Windows check, and the Wayland portal path
  remains DOC-20.
- Two more audit slices merged 2026-12-17 (targeted tests green on
  the merged head: engine macos_pure 8/0, engine separator pin
  1/0, ui separator 9/0): macOS hotkey dispatch no longer lets a
  subset chord shadow a fuller one — among subset-matching chords
  the one with the most modifiers wins (ties keep registration
  order), so e.g. abort Ctrl+Q no longer silently kills Play/Pause
  Ctrl+Shift+Q, and stored subset pairs need no migration; and
  separator text is now consistent across single-field commands:
  MESSAGE BOX / IF MESSAGE / RUN CSHARP rejoin the tail on load
  like TYPE TEXT already did, and the SET CLIPBOARD prompt, TYPE
  DATE, TYPE ENVIRONMENT, TYPE TEXT, MESSAGE BOX, IF MESSAGE and
  RUN CSHARP dialogs accept " : " text the loader can represent
  (only truly lossy shapes stay rejected). Residuals: equal-
  specificity non-nested macOS chords stay first-registered-wins,
  raw path/name/URL fields still cannot contain " : ", and real
  Windows/macOS checks remain below.
- One more audit slice merged 2026-12-17 (targeted tests green on
  the merged head: engine command_parsers 6/0, corpus_roundtrip
  7/0, mcr_roundtrip_losses 7/0), plus a flow-control audit that
  found no provable bug (EXIT LOOP/REPEAT/IF/GOTO/PLAY MACRO
  nesting, crossing and malformed loads already pinned by
  property tests; flow 29/0, flow_edges 37/0): TYPE TEXT and the
  SET CLIPBOARD prompt no longer truncate authored text at the
  first raw " : " separator on load — the tail is rejoined like
  TYPE DATE already did, so a hand-edited or pasted macro types
  and prompts the full text in the file instead of a silently
  shortened version; the canonical escaped form round-trips
  unchanged. Residuals: the SET CLIPBOARD edit dialog still
  rejects a new prompt containing " : ", IF CLIPBOARD compared
  text still relies on escaping, and real Windows/macOS checks
  remain below.
- Two more audit slices merged 2026-12-17 (targeted tests green on
  the merged head: app scheduler 88/0, ui alias/validate/duplicate/
  ghost 32/0): schedule identity now folds letter case on Windows
  and macOS, where the OS slot does — scheduling `x.mcr` when
  `X.mcr` already has a schedule (any folder) asks for confirmation
  naming both paths instead of silently overwriting the one Task
  Scheduler task / launchd plist and leaving two phantom store
  entries flip-flopping on every startup; Linux keeps case-sensitive
  slots, where both schedules legitimately coexist. And alias-VK
  hotkey chords (generic vs left Shift/Control/Alt, Print vs
  Snapshot — pairs that collapse to one keysym/trigger on
  X11/Wayland/macOS) are now treated as collisions in Settings and
  launcher validation, duplicate enable/promote, and ghost suspend
  against abort/pause, instead of passing exact-match checks and
  shadowing each other at grab time; stored spellings are not
  rewritten and pre-existing alias pairs do not wedge dialogs.
  Residuals: macOS subset-matching can still shadow, a stored
  alias abort/pause pair stays first-wins until the user changes a
  chord, case-sensitive APFS/Windows folders still fold after the
  confirm, and real Windows/macOS checks remain below.
- Two more audit slices merged 2026-12-17 (targeted tests green on
  the merged head: ui launcher 84/0, app scheduler 86/0, ui
  schedule 6/0; first merged-head attempt OOM-killed at -j2 in a
  widget crate, rerun -j1 green): stored launcher duplicate chords
  now surface once per chord per runtime with a warning naming the
  shadowed entries, and when the chord owner is disabled, deleted,
  edited away or its ghost claim released, the next enabled
  duplicate (live entry in store order, then checked ghost) is
  registered immediately instead of staying checked-but-dead until
  the next register_all; and scheduling a macro whose basename
  matches another folder's scheduled macro now asks for
  confirmation naming both paths before replacing that schedule
  (the OS task key stays basename-based on all three backends, so
  same-basename macros still share one schedule slot — full-path
  keys would need legacy task/plist/cron migration). Residuals:
  duplicate warning latch is once per chord per session, Windows
  case-insensitive basename collision (X.mcr vs x.mcr) is not yet
  warned, and real-GUI checks remain below.
- Two more audit slices merged 2026-12-17 (targeted tests green on
  the merged head: engine wait_for_user 20/0, ui launcher 82/0 on
  rerun after one timing flake in
  fresh_replay_drops_stale_strip_events_and_wait_requests, which
  passed alone and in the rerun): the WAIT FOR USER pause-vs-arming
  race is closed — a pause landing between the entry freeze check
  and arming, or inside the arming bracket, no longer sets paused
  mid-wait behind a "Paused" status while the timeout runs (pause
  claim is now atomic with the waiting flag under a gate; a failed
  claim re-freezes and re-anchors the deadline); and enabling or
  editing a launcher entry onto a chord already held by another
  enabled entry (or an armed deleted ghost) is now rejected with a
  message instead of silently leaving the entry checked but dead,
  while pre-existing stored duplicates do not wedge unrelated edits.
  Residuals: stored duplicate pairs still register first-wins with
  no startup surface, disabling the owner does not auto-promote a
  duplicate until the next register_all, and real-GUI checks remain
  below.
- Two more audit slices merged 2026-12-17 (targeted tests green on
  the merged head: app scheduler 85/0, ui wait/settings 9/0): the
  WAIT FOR USER dialog now rejects a resume chord changed to equal
  the abort-playback chord (previously the chord resumed instead of
  aborting for the whole wait), and a pre-existing stored hotkey
  conflict no longer wedges Settings OK for unrelated edits in the
  main or launcher dialog; and the scheduler backends were fixed so
  the macOS launchd agent is actually reloaded after apply
  (`launchctl load`, previously a bare `load` shell error left
  schedules not running until next login) and a Linux crontab
  managed block missing its end marker no longer deletes the user's
  own jobs below it on upsert/remove. Residuals: two enabled
  launcher entries on the same chord still register first-wins with
  no UI status, and real launchctl/schtasks/cron-daemon checks
  remain below.

- Whole-repo user-facing audit batches have been landing continuously
  since the resume: commands, dialogs/flows, CLI/scheduler/compile,
  settings, platform backends, accessibility, tray, high-contrast
  palettes, UI scaling, and packaging (below).
- Three more audit slices merged 2026-12-17 (targeted tests green:
  engine misc+wait 67/0 on the merged head, ui hotkey AltGr pin
  1/0 in its slice): a bare AltGr press in the hotkey capture
  control no longer commits a real "RMenu" chord that OK would bind
  to AltGr alone — it is dropped like Shift/Control/Menu;
  DELETE FILE and COPY FILE no longer silently skip a path that
  cannot be stat'ed for a reason other than absence (permission,
  symlink loop, over-long name) while missing paths and paths
  under a regular file stay silent no-ops; and WAIT FOR USER now
  freezes when playback is already paused at entry (matching the
  other WAIT commands) and counts chord/watch registration time
  inside its timeout. Residuals: a pause landing between the
  waiting-flag check and WAIT FOR USER arming can still set paused
  mid-wait (needs engine ordering work), real Windows/macOS checks remain below.
- Two more audit slices merged 2026-12-17 (targeted tests green on
  the merged head, engine mcr_parse 37/0 + ui dialogs_edit 168/0):
  a no-BOM UTF-16/32 macro whose payload is mostly characters above
  U+00FF (e.g. CJK TYPE TEXT) no longer opens empty — a structural
  fallback rescues it when the decoded text starts with a real
  command line — and repeated leading BOMs are stripped instead of
  silently dropping the first command or shifting a LABEL so GOTO
  misses; edit dialogs now reject a changed caption/process regex
  that can never match (invalid/unsupported pattern, previously a
  silent no-match or an infinite WAIT) and an enabled pixel/image
  search area with zero size, keeping the dialog open with guidance
  (unchanged stored patterns and disabled groups stay lenient).
  Residuals: truncated no-BOM UTF-16 tail stays lossy, a mid-file
  U+FEFF line still drops, and an enabled reversed rectangle loaded
  from file must be fixed or unchecked before OK.
- Two more audit slices merged 2026-12-17 (targeted tests green on
  the merged head, ui schedule/dirty-gate/picker 9/0): the Schedule
  dialog now prefills the macro's existing schedule (exact-path
  match, last entry wins; weekly/monthly day fields round-trip)
  instead of always opening on fresh defaults that OK silently
  wrote over the stored entry, exact-hour intervals are enterable
  (minutes spin reaches 0) and a zero interval is rejected with
  the dialog kept open instead of being clamped to 1 minute; and
  New/Open/recent no longer show the unsaved-changes prompt while
  recording/playback is live (Yes used to re-dispatch into a silent
  transport refusal), while an Open/Import picker path that does
  not exist now surfaces the same not-found error as recent/drop
  instead of closing silently. Residuals: no UI to delete a
  schedule (OS scheduler only, by design), same-basename macros in
  different folders still overwrite each other's schedule entry
  without a confirm, hand-edited intervals over 23h clamp on
  prefill, and real-desktop dialog checks remain below.
- One more audit slice merged 2026-12-17 (targeted tests green on
  the merged head, ui launcher_runtime 33/0): a sorted-mode ghost
  launcher entry (or a live entry) armed on the abort/pause chord
  no longer shadows playback control — the chord is suspended
  (OS registration yielded, armed state kept) before every engine
  (re-)registration (replay, Play-again, mid-run Settings change,
  WAIT FOR USER resume) and restored after the run, so Ctrl+Q
  aborts instead of queueing the ghost macro; enabling/editing a
  ghost onto a playback chord mid-run parks it until finish, and
  deleting a suspended ghost cannot unregister the engine chord.
  Exact-match chords only: alias-VK (X11/Wayland) and macOS
  subset-matching can still shadow. The variable/clipboard-counter
  command surface (INCREMENT/IF CLIPBOARD, REPEAT counter and
  IF ITERATION, TYPE ENVIRONMENT, env expansion, PLAY MACRO scope)
  was audited the same day with no bug found (engine 123/0).
- Two more audit slices merged 2026-12-17 (targeted tests green on
  the merged head, ui launcher_dialogs+edit_flow 139/0): launcher
  Settings now rejects an abort-play chord equal to the stored
  Play/Pause chord before persisting anything (same message as the
  main Settings; previously the abort registration silently won and
  pause/resume-by-hotkey died for every launcher playback), and an
  out-of-range abort VK seeds/commits as unbound instead of garbage.
  Undo/redo row re-pointing now matches restored rows by allocation
  identity instead of serialized text, so identical rows (ELSE/
  DELAY/ENDIF repeats), an unrelated identical paste, or a row kept
  alive by a playback snapshot no longer strand or duplicate rows
  across undo/redo; large payload removal is one document scan
  instead of quadratic, and Ctrl+Shift+Z now redoes alongside
  Ctrl+Y. Residuals: edit-dialog OK /
  move / drag-drop / bulk edits stay non-undoable by design, and
  the undo stack is uncapped (payload-proportional).
- Two more audit slices merged 2026-12-17 (targeted tests green on
  the merged head, engine settings_store+playback 133/0): a lone
  surrogate `\u` escape in a JSON store (settings/recent/license/
  launcher/scheduler) no longer resets every field to defaults —
  the repair pass degrades it to U+FFFD while valid surrogate
  pairs still decode; and playback hotkey re-arm is two-phase, so
  swapping the abort/pause chords in Settings mid-playback no
  longer silently kills abort, and unbinding a chord (vk=0) now
  actually unregisters it instead of leaving it armed behind a
  "None" label. Residuals: hand-edited alias-VK chords can still
  collide effectively on X11/Wayland, macOS subset-matching can
  shadow a fuller chord, and launcher Settings does not validate
  abort == pause.
- Two more audit slices merged 2026-12-17 (targeted tests green on
  the merged head, engine Wayland hotkeys 3/0 + ui message-block
  4/0): Wayland global-hotkey binding now covers the browser/launch,
  OEM102 and IME keys the X11 table already had (20 VKs whose
  hotkeys silently failed to register on Wayland; coverage now
  equal at 151 VKs, fake-portal verified, real compositor check
  below); and a captioned error box (e.g. a RUN CSHARP failure) in
  the GUI recorder and launcher now blocks the playback worker
  until dismissed, matching the runner/headless hosts, instead of
  letting the macro inject input behind the box and queue one box
  per REPEAT iteration. Keyboard modifier pairing/round-trip and
  MESSAGE BOX/IF MESSAGE/COMMENT audited clean in the same slices.
- Two more audit slices merged 2026-12-17 (targeted tests green on
  the merged head, engine file/window 19/0): DELETE FILE now removes
  dangling and directory symlinks (and other non-directory entries)
  instead of silently keeping them because `is_file()` followed the
  link, including Windows-spelled paths on Unix; window commands on
  Linux now pick the topmost same-title window via
  `_NET_CLIENT_LIST_STACKING` instead of map order, and macOS
  CLOSE/SWITCH raise the matched window (AXRaise, best-effort)
  before Cmd+W instead of acting on whichever document was key
  (real-Mac AXRaise check below). COPY FILE, OPEN WEBSITE, MOVE
  WINDOW geometry/state and title matching audited clean in the
  same slices.
- Two more audit slices merged 2026-12-17 (targeted tests green on
  the merged head, engine recording/delay/pause 71/0): a key held
  through a recording pause now records its release after resume
  (the resume-chord suppression swallowed the KeyUp, leaving the
  modifier held for every later command at playback; the chord's
  own release is still suppressed), and DELAY now freezes while
  playback is paused, matching the earlier WAIT freeze (a paused
  DELAY previously kept counting down behind the Paused state).
  PLAY MACRO recursion/cycle/depth/budget, path resolution,
  missing/corrupt child handling, PAUSE PLAYBACK and BREAKPOINT
  audited clean in the same slice.
- Verified counts on this VM (2026-12-17, full suites on local main):
  engine lib 1001/0 (15 ignored) plus all engine integration suites
  green, ui lib 693/0, ui binaries 29/0, app 193/0 lib + 20/0 bins.
  `cargo check --workspace --all-targets --offline` passes on this
  head for both `x86_64-pc-windows-gnu` and `aarch64-apple-darwin`
  (2026-12-17). That is VM evidence only — not a claim that every
  platform is 100%.
- All 27 unmerged audit/verify branches were reconciled against
  main on 2026-12-17: every hunk is superseded or obsolete on main
  (safe to delete; do not merge). The dirty audit-caption worktree
  was likewise superseded; the dirty audit-single-instance tests
  exposed two real bugs, fixed the same day: the single-instance
  port scope now canonicalises the config dir (alternate spellings
  forwarded to a dead port and lost the opened file; the
  raw-spelling port is still tried for the upgrade window), and
  file-watch prompts queue under the parent-canonicalised spelling
  so one external change cannot prompt twice. Regression tests
  pass (engine 1/1, ui file_watch 2/2).
- The merged-slice verify queue has drained on this VM: the full
  engine/app/ui suites above cover the regression tests that landed
  test-pending behind the single-cargo lock. Individual
  "test-pending" notes below now refer only to the real-machine or
  cross-platform checks named with them.
- Worktree/branch prune done 2026-12-17: all 30 stale worktrees and
  838 `resume/*` branches removed (only `main` remains); the 27
  reconciled unmerged branches plus the dirty superseded worktrees
  were archived to a verified git bundle + dirty patches in the
  goal's hidden files before deletion.
- Two more audit slices merged 2026-12-17 (targeted tests green on
  the merged head: app scheduler suite, engine flow/mcr/repeat
  61/0): a launchd OneTime pick missed while asleep no longer
  fires on wake past the same 1-day run window the cron path
  enforces (calendar edges — monthly-31, Feb 29, weekly across the
  year, DST wall-clock specs, hourly anchor past midnight — pinned
  unclamped; actual DST-gap/ambiguous fire timing stays an OS
  decision needing real machines below); and playback crash-safety
  — jumping out of deeply nested REPEATs is linear instead of
  O(depth²) inside one command (stop could not interrupt it), and
  macro loading is bounded (256 MiB file cap, 1M parsed-command
  cap, clear errors). Total playback through extreme nesting is
  now linear across commands too (2026-12-17): REPEAT/IF matching
  pairs are precomputed once at load (O(N), ~9 bytes/command) and
  properly-nested repeater stacks use O(1)/amortised paths, with
  the old scans kept as fallback for crossing/malformed shapes
  (index-vs-scan property test on 300 random structures; engine
  flow/wait/playback/if 130/0). EXIT LOOP targets are likewise
  precomputed in the structure index (2026-12-17, one reverse
  O(N) pass, O(1) lookup, scan kept as no-index fallback;
  property test vs the scan on every row of 300 random
  structures; engine flow 26/0 on the merged head). The
  crossing/GOTO residual was audited 2026-12-17: real playback
  stacks are always properly nested (property-pinned over random
  structures), so the crossing scans are unreachable outside
  hand-built state, but GOTO popping even one loop rescanned the
  whole nested stack (adversarial 20k-deep GOTO cycle 113s);
  nested pops now truncate in O(popped) and the repeat-count
  mirror is O(log n) (adversarial suite now 0.53s). TYPE TEXT
  clipboard-paste honours abort since 2026-12-17: stop during the
  snapshot/clear/set pauses or write retries restores the
  clipboard and never pastes into the newly focused window, and
  the paste chord / KEYBOARD press release their keys via RAII
  guards even if the backend panics mid-chord (engine flow/
  clipboard/input 144/0 on the merged head; pause still finishes
  the paste, the 1s post-paste restore wait is deliberately not
  interruptible, real-desktop paste check above). App CLI byte
  reads are bounded at the engine caps since 2026-12-17
  (`--play`/runner/compile inputs and the runner template fail
  clearly over cap instead of reading unbounded files, devices or
  FIFOs into memory; ordinary FIFO/`/dev/stdin` macros still play
  to EOF; app capped 2/0 on the merged head). Recording gaps
  longer than one DELAY field (~24.8 days, e.g. idle or a
  suspend-counting tick clock) now split into consecutive DELAY
  chunks instead of clamping away the remainder, and scaled
  playback delays chunk likewise (2026-12-17; recording_flow
  16/0 on the merged head). Sleep-gap recording still differs by
  platform clock (Windows tick counts suspend, Linux/macOS
  monotonic excludes it).
  WAIT commands freeze while playback is paused since 2026-12-17:
  the deadline and the condition poll both hold (a pause during a
  timed WAIT no longer lets it time out behind the Paused status,
  and an indefinite WAIT no longer consumes its condition while
  paused; stop still breaks the freeze promptly, WAIT FOR USER
  unchanged, DELAY keeps its pinned boundary-pause semantics).
  Mouse buttons release on backend panic since 2026-12-17, mirroring
  the keyboard chord guards: a click that panics mid-press attempts
  one contained release and otherwise stays registered for stop
  cleanup, and a bare button-down registers before injecting so a
  panic or stop race cannot leave it held untracked (engine
  wait/mouse/pause 72/0 on the merged head; real-desktop pause and
  panic checks above).
- Unknown GUI arguments are usage errors since 2026-12-17: a
  typo'd flag, stray positional, second file, or empty argument
  exits 1 naming the argument instead of silently opening an
  empty GUI (scheduled jobs hung or exited 0 with the macro never
  running); `--` before a dash-leading `.mcr` works and the macOS
  LaunchServices `-psn_…` argument is skipped (app cli 27/0, ui
  bin check pass). The launcher binary follows the same rule
  since 2026-12-17: unknown/extra/empty arguments exit 1 with
  usage before any side effect or single-instance forward, and
  a leading `--`/`-psn_…` no longer shadows `nominimize`
  (ui launcher 74/0 on the merged head; runner/compile arg
  parsing audited already-correct).

## Decisions needed from the maintainer

1. **Bundle Liberation Sans?** Bundle the font (OFL, roughly 825 KB for
   two faces or 1.65 MB for four, plus the license notice) so Linux
   machines without Liberation/Arimo/Tahoma do not fall back to a wider
   font that can clip labels — or keep system-font fallback only.
2. **Culture/locale:** keep the current en-US pin for number/date
   parsing and formatting, or follow the system locale. Needs a
   decision plus reference behaviour to pin the details.
3. **Trial vs free:** the README says "Free, open-source" while the
   code has a 40-day trial gate, serial registration, and an
   unlicensed compile cap. Either remove the trial gate to be truly
   free, or keep the trial and rewrite the README as trialware.

## Real-machine verification still outstanding

None of the following can be proven on the current VM; each item needs
evidence from the named platform before it is marked done.

### Windows (real machine)

- Trial gate, all edit/misc dialogs owner-modal behaviour, low-level
  hook recording/playback, global hotkeys, `block_input`, playback
  strip, scheduled tasks actually firing, compile-to-EXE end to end,
  native message-box icons, `RUN CSHARP` with a real .NET SDK,
  `.mcr` file association (including Program Files double-click and
  UNC installs) and single-instance behaviour, restart-as-admin
  (UAC cancel and approve), tray icon, file-watch event multiplicity,
  console handler / stuck BlockInput state, alternate data streams
  and ACL preservation on save, StartupApproved autostart state and
  logon autostart, version-info resources, OS file drag-and-drop,
  DPI at 125%/200% and mixed-DPI monitors, keep-awake during
  playback, multi-monitor FIND PIXEL/capture including offset-monitor
  dead zones, high-contrast flip, horizontal scroll, ghost-chord
  autorepeat, editor launch from "Edit macro in notepad".

### macOS (real machine)

- Owner-modal overlay, event tap including sleep/wake re-enable, TCC
  permission prompts, playback strip keys, launchd scheduling and
  autostart, `.app` bundle association and open-documents handling
  (packaging shipped 2026-12-16, see below), VPN detection,
  `OPEN FILE --args`, VK_CLEAR and browser/launch virtual keys, tray,
  CGEventPost held-state, injection for OEM_102/Insert/Apps/NumLock/
  media keys, xattr/Finder tags, multiline `IF CLIPBOARD`, Increase
  Contrast, dash-leading `open` targets, admin password prompt,
  Retina DPI, keep-awake during playback, editor launch, capture on
  offset multi-monitor layouts.

### Linux desktop (real GNOME/KDE)

- Wayland portal consent flows for injection, capture, clipboard,
  global shortcuts and input capture; restore token must not
  re-prompt; `clipboard_enabled` on session restore; KDE MemFd vs
  DmaBuf capture; wlroots degradation; portal permission revoke;
  multi-monitor offsets (including overlay pinning and dead zones);
  X11 desktop operations; `WAIT FOR CURSOR` theme names; machines
  with poor font fallback; AltGr/RMENU keysym; pkexec admin path
  (including auth cancel); clipboard-manager interaction; 100k-row
  GUI scrolling; real screen reader pass; live theme/high-contrast
  flip on a real desktop; daemon behaviour across DST and suspend;
  tray watcher death/return; GNOME-disabled autostart entries;
  UI scale other than 100%; keep-awake inhibit; editor launch;
  menu placement at minimum window height.

## Known residuals that are fixable without new hardware

- **Packaging:** macOS `.app` bundle packaging shipped 2026-12-16
  (`packaging/` template, `scripts/package-macos.sh`, `.mcr`
  document type, open-documents handler; assembly test passes,
  real-Mac verification above). Linux desktop/icon packaging also
  shipped (`packaging/linux/` .desktop + mime package,
  `scripts/package-linux.sh` staging tree + tarball;
  `test_package_linux.py` passes 2026-12-16, real GNOME/KDE check
  above). Windows manifest is embedded and a per-user NSIS
  installer shipped 2026-12-16 (`packaging/windows/installer.nsi`,
  `scripts/package-windows.sh --installer`; assembly test passes
  on this VM, real-Windows install/upgrade/uninstall and code
  signing still outstanding above).
- **Screen search:** offset-monitor dead zones are masked to real
  monitor rects since 2026-12-16 (FIND PIXEL/IMAGE and IF PIXEL no
  longer match phantom black pixels between monitors; backends that
  cannot enumerate monitors keep the bounding-box behaviour). Windows
  capture is clamped to the virtual screen and macOS capture is
  strict exact-rect since 2026-12-16. FIND IMAGE adversarial
  near-match tiling cost is bounded by a multi-probe filter since
  2026-12-16 (match results and scan order unchanged, stop flag
  polled mid-comparison; `search_bitmap` tests verified 10/0 on
  2026-12-17, plus find/dead-zone 22/0 — FIND PIXEL/IMAGE
  audited clean the same day, no bug found).
- **Menus/popups:** Insert/IF submenu panels clamp and scroll inside
  the window, re-hovering the open menu title no longer collapses
  its submenu, and disabled context-menu rows cannot open submenus
  (all 2026-12-16). The context-menu root panel height clamp/scroll
  was already in place (audited 2026-12-16, pin tests added,
  test-pending); real-desktop scroll/hover check remains below.
- **Find:** repeating the same Find query advances to the next match
  with wrap, and an empty query matches nothing, since 2026-12-16.
  There is no Replace feature (parity). The Find prompt prefills the
  previous query, selected, since 2026-12-16 (Enter advances, typing
  replaces; a not-found query is still prefilled, an empty submit
  keeps it; test-pending). Type-ahead in menus, context menus,
  popups and the launcher stays on the current match when the
  prefix is extended instead of ping-ponging between same-prefix
  rows, and Find is a no-op while transport is live, since
  2026-12-17 (recovered from an unmerged audit branch during
  reconciliation; the undo/autostart/compile-ACL audit branches
  checked the same day were already superseded on main;
  test-pending).
- **Playback pause:** stale/duplicate pause after stop or finish is
  dropped since 2026-12-16, so a late PauseOnMouse burst cannot
  resurrect a finished run. Keep-awake during playback (Linux
  ScreenSaver/logind, Windows execution state, macOS power
  assertion) shipped 2026-12-16, real-machine checks above.
- **Autostart:** probes honour GNOME-disabled entries, long Windows
  Run values, duplicate desktop keys (last wins), and escaped
  `Icon=` paths since 2026-12-16; the Windows Run value quotes the
  exe path. Windows StartupApproved and macOS launchctl disable
  states are reflected in the probe, and a stale entry after the
  binary moves self-heals at launcher startup (audited closed
  2026-12-16, probe-composition pin test added, test-pending);
  real Windows/macOS toggle checks above.
- **Accessibility:** Welcome/Settings/misc surfaces, the launcher
  toolbar/sort headers (Tab stops, Enter/Delete on the list), and
  Trial/Register initial focus (Username when Evaluate is disabled)
  were fixed 2026-12-16. Scrollbar sliders and the spinbox gained accessible
  set-value semantics 2026-12-16 (test-pending); a real screen-reader pass is in the desktop list above.
- Theme: portal `SettingChanged` instant flip implemented 2026-12-15
  (fake-portal verified). Windows high-contrast captions and client
  surfaces follow system colors since 2026-12-16; menus, palette
  rail, strips, per-form widgets and the image overlay follow the
  palette. macOS Increase Contrast and Linux GTK/KDE high-contrast
  themes are detected with a max-contrast neutral palette
  approximation (no system palette is exposed there).
  Whole-window scaling ships via the `UiScalePercent` setting
  (50-300, applies next launch, Settings > General control);
  Xvfb/real-desktop scale verification pending. Since 2026-12-17
  (test-pending) the compiled runner's strip/prompts scale too,
  a garbage `SLINT_SCALE_FACTOR` no longer vetoes the setting,
  and float/huge stored values clamp instead of resetting to 100.
- Text-field context menu: Delete row, Undo/Paste greying by
  undo-stack/clipboard state, and right-click caret placement are
  blocked on the toolkit exposing delete-selection / can-undo /
  can-paste / byte-offset-for-position (audited 2026-12-15 against
  Slint 1.18.1; enablement matrix pinned by test). Faking Delete via
  cut would clobber the clipboard, and assigning text externally
  would wipe the undo stack. Editor Tab leaves the field (toolkit
  limit).
- Shift+marquee is additive union like Ctrl (pinned 2026-12-16 as a
  deliberate approximation, not reference-verified). The additive
  modifier is sampled live during the drag (move + key events) in
  both the command list and launcher since 2026-12-17
  (test-pending); launcher marquee shares the same intersect bounds
  since 2026-12-16.
- Linux tray backend implemented 2026-12-15 (StatusNotifierItem via
  ksni, watcher-missing fallback preserved, hide-to-tray refused
  when the watcher is gone since 2026-12-16); real GNOME/KDE
  display, click/menu, Passive hiding and shell-restart behaviour
  still need desktop verification.
- Atomic writes since 2026-12-16: orphan temp files in the config
  directory are swept at startup (stale foreign tmp only),
  rename-denied saves fall back to in-place writes, hard-linked
  JSON stores write in place, atomic writers refuse non-regular
  destinations, and hard-linked compile output is rejected (Unix
  inode + Windows volume/file-index identity, re-checked right
  before rename since 2026-12-16, real NTFS run pending). The
  in-place fallback (read-only directory, rename denied,
  hard-linked store) writes growth first and rolls back from a
  snapshot on mid-write failure since 2026-12-16 (test-pending);
  destinations over the 32 MiB memory cap stream the snapshot to a
  sibling tmp since 2026-12-17 (test-pending), degrading to the old
  behaviour in read-only directories or without room for the
  snapshot. Crash/power-loss mid-write can still tear (the streamed
  snapshot survives for manual salvage until the orphan sweep; the
  loader does not auto-restore). Orphan tmp in arbitrary user
  directories is swept for the exact destination being written again
  since 2026-12-16 (exact pattern, stale stamp and mtime, foreign
  pid, once per destination per process; compile output likewise;
  test-pending). Remaining: orphans whose destination is never
  written again are not swept, and the loader does not auto-restore
  a streamed snapshot (audited 2026-12-17: destination state after a
  crash cannot be proven torn vs completed vs later-edited without a
  durable journal; snapshots now use a distinct `.snap.` suffix for
  manual salvage and the sweep keeps orphans whose writer pid is
  still alive, test-pending).
- Launcher typed relative macro paths are stored absolute since
  2026-12-16; pre-existing relative entries that resolve under the
  current cwd are migrated on load, unresolvable ones keep their
  spelling. Launcher entries persist only at exit (parity).
  Dash-leading open targets are absolutized/rejected so
  xdg-open/`open` never see them as options; shebang-less scripts
  run via `/bin/sh` keeping arguments, including under pkexec.
  Linux document opens forward extra arguments to the associated
  application since 2026-12-16, elevated opens included (association
  resolved before elevation, stale associations declined); when no
  association resolves faithfully the open falls back to xdg-open
  and logs that the arguments were dropped (test-pending, real
  pkexec check above).
- Scheduler: launchd/cron recurring start dates honoured, cron
  OneTime missed-window handling, and crontab newline glue fixed
  2026-12-15/16. Already-missed OneTime blocks heal at startup
  (removed without running past the 1-day window, tombstone marker;
  audited closed 2026-12-16, selectivity pin test added,
  test-pending).
  Real launchd/schtasks firing still needs macOS/Windows
  verification.
- Windows kill-on-close Job Object covers the dotnet child since
  2026-12-16 (cross-checked only); OPEN FILE/URL children detach by
  design. Restart-as-admin / bind-hotkeys exit only on a helper
  success verdict since 2026-12-16, so auth cancel no longer makes
  the app vanish.
- JSON store salvage limits: files over 4 MiB or nesting deeper
  than 512 fall back to defaults plus a `.bak` copy. JSONC comments
  and concatenated documents (first complete one wins) salvage since
  2026-12-16. Deleted settings keys are not resurrected on save.
- `.mcr` format: SET CLIPBOARD separator escaping and the
  IF PROCESS EXISTS regex flag round-trip since 2026-12-16; other
  Escaped text fields (TYPE TEXT, MESSAGE BOX, IF MESSAGE,
  IF CLIPBOARD, SET CLIPBOARD) now reject overlapping `" : : "`
  spellings that re-split on reload, and RUN CSHARP rejects a
  literal `{#crlf#}` (2026-12-17, test-pending); remaining raw
  fields were audited exact, COMMENT round-trips by prefix read. UTF-32 without
  BOM is rescued by sniffing; SJIS/GBK/cp1258 without BOM decode as
  cp1252 mojibake (pinned 2026-12-17, test-pending) — structural
  validity cannot distinguish SJIS from GBK and no mapping/detector
  crate is in the offline workspace, so real rescue needs a
  maintainer decision to add a detector dependency.
  FIFO/device macro paths fail fast in the engine text reader; the
  app CLI still reads bytes directly so `--play /dev/stdin` keeps
  working (a FIFO there can block by design).
- Ownership/xattr/ACL preservation verified on Linux tmpfs
  2026-12-16 (incl. setuid/setgid re-apply after write); macOS ACL
  copy is compile-checked only. Compile/save strips an inherited
  default ACL when the previous file has none since 2026-12-17
  (test-pending).
- Release profile audited 2026-12-16: strip-only kept (thin LTO
  shrank the compile tool 15% but grew the runner template, which
  is what compiled macros ship); GUI release size unmeasured on
  this VM. Runner trimmed 30.46 MB -> 27.58 MB by dropping Slint's
  software renderer + system-tray from the app crate (no-GL
  machines now degrade to headless playback); further cuts need
  splitting the runner from the app lib or a rendering change, both
  maintainer decisions.
- File-watch rescan churn no longer re-prompts for byte-identical
  known content and declining a prompt drops duplicates queued while
  it was open; clipboard copy read-back tolerates a leading BOM,
  trailing whitespace-only lines and a trailing NUL run (paste strips
  the BOM too); window/process title dialogs reject spellings the
  macro format cannot store exactly (`" :: "`, trailing `" :"`,
  overlapping `" : : "`) instead of corrupting them on save/reload
  (all 2026-12-17, regression tests added, test-pending behind the
  cargo flock queue).
- Smaller open items: MOVE WINDOW ±100000 clamp audited closed
  2026-12-16 (already consistent across parse/playback/dialog/
  backends; pin tests added, test-pending); settings minors
  closed 2026-12-16 (save-side sanitize, negative window origin,
  compiled-EXE trailer hotkey sanitize, launcher hotkey `vk`
  garbage sanitized to unbound; test-pending); `-0` sign
  and >50-digit mantissa numeric edges pinned closed 2026-12-16
  (exact decimal bound check, signed zero preserved but never
  flipping comparisons, long mantissas judged by value across the
  numeric/integer/clipboard/up-down parsers; test-pending);
  file drag-and-drop delivery shipped (Windows, Linux/X11 XDND and
  macOS via the winit event filter, test-pending, real
  Explorer/Finder/XDND check outstanding; the Windows filter was
  armed 2026-12-17 after audit showed winit's OLE target starved
  the `WM_DROPFILES` subclass) with Wayland-native and text/URL
  drops still undelivered (toolkit-blocked, audited 2026-12-17:
  winit's Wayland backend has no data-device DnD and its
  registrations are file-only on every platform; a Wayland session
  now warns once with the XWayland workaround instead of silently
  swallowing drops); no real
  updater (manual check opens the releases page since 2026-12-16);
  no autosave/crash recovery (parity); Save As not added to Recent
  (parity); RUN CSHARP stdout is captured since 2026-12-16 (bounded
  tail logged when stdout is not a terminal and surfaced in the
  crash report, instead of inherited and invisible in the GUI;
  test-pending, real-SDK run above); DELAY randomize overflow
  (base + draw wrapping to a near-zero wait) and per-pause
  fractional-ms drift fixed 2026-12-17 (saturating add, deadline-
  anchored sleep; test-pending); OPEN FILE `%VAR%` expansion now
  covers Unicode/`-`/`.`/space names and case-insensitive lookup
  of defined mixed-case variables since 2026-12-17 (standalone
  expand tests 7/7, cargo test-pending). COPY FILE write-target
  literal-parent guard fixed 2026-12-17: it never fired for a
  spelling like `lit\dir\new.txt` on Unix (`Path::parent` is the
  fixture dir, the whole tail is one component), so the path was
  translated instead of kept literal; the guard now scans every
  separator prefix for a real directory whose final component
  contains a backslash (standalone module tests 9/9, cargo
  test-pending). OPEN FILE URL targets on Linux fixed
  2026-12-17: a `scheme://` target was absolutised into a bogus
  local path instead of dispatching to the scheme handler, URL
  arguments never resolved a handler, and `$VAR`/`%VAR%` in a URL
  query was expanded; all three now match the other platforms
  (targeted tests 23/0). Clipboard commands audited clean the
  same day (engine clipboard tests 49/0+1 ignored). IF FILE
  EXISTS wildcards use Win32/DOS semantics since 2026-12-17
  (`*.` matches extensionless files, `?` collapses before the
  dot/end; the 8.3 extension anomaly is deliberately not
  emulated and directory-part wildcards still error to ELSE;
  commands_if 22/0 on the merged head), and the IF WINDOW
  EXISTS dialog Test button routes through checked evaluation
  so a window-enumeration failure shows the could-not-test
  error instead of unwinding through the UI callback.
  macOS recording keeps horizontal scroll since 2026-12-17
  (the tap read only axis 1 and dropped pure-horizontal and
  the horizontal part of diagonal scrolls; both axes now
  recorded with sign preserved and clamped, cross-check for
  aarch64-apple-darwin passes, real-Mac recording still
  DOC-20), and the FIND PIXEL / IF PIXEL FOUND dialog no
  longer rejects single-column/row search rectangles that
  playback scans inclusively (only inverted rects are
  rejected; ui pixel_search 10/0, engine wheel/mouse 38/0
  on the merged head). OPEN FILE arguments now split with
  Windows backslash-quote rules on Unix since 2026-12-17, so a
  quoted path ending in a doubled backslash no longer swallows
  the following arguments into one group (engine open-file
  tests 12/0 on the merged head, macOS test target
  cross-checks), and minimise-to-tray shows the tray icon
  before hiding the launcher window, so a tray watcher dying
  mid-minimise or a failed status-item creation can no longer
  strand a hidden window with no restore path (ui tray 12/0,
  launcher bin 3/0 on the merged head; real GNOME/KDE watcher
  death/return and macOS status-item checks remain DOC-20).

- Two more audit slices merged 2026-12-18 (targeted tests green on
  the merged head: ui launcher bin 18/0, engine recent 9/0): the
  launcher exit prompt (tray Exit / forwarded Exit / caption X) no
  longer latches the window shut if saving or the native confirm
  prompt panics, and a second Exit arriving during the first
  prompt's nested modal loop no longer stacks a second save/confirm;
  and Recent Files now dedupes symlink and `..` spellings of the
  same macro by canonical path (existing files only), ignores blank
  paths, and enforces the 5-entry cap even for over-cap caller
  lists. Residuals: real tray behaviour on Windows/macOS, a dead
  network-share Recent entry possibly slowing canonicalisation at
  load, and case-variant spellings of a since-deleted file on
  Windows remain DOC-20.

- Two more audit slices merged 2026-12-18 (targeted tests green on
  the merged head: engine wait/warning 6/0, app apply_all 8/0, ui
  schedule 10/0; cross-checks for aarch64-apple-darwin and
  x86_64-pc-windows-gnu pass): WAIT FOR CURSOR on hosts that cannot
  query the wait cursor, WAIT FOR USER when the any-input watch is
  unavailable, and OPEN FILE failures on macOS/Linux now queue a
  warn-once GUI warning instead of stderr only (headless warning
  dedup is per key per process); and scheduler startup heal now
  logs every non-applied entry with its reason, while the schedule
  dialog's final validation gate shows the error and stays open
  instead of closing as if it had registered. Residuals: Linux
  clipboard/X11-capture/enigo warnings still share one stderr-only
  Once, unmatchable IF WINDOW regexes log per execution without a
  GUI warning, macOS send_key failures are silent, startup-heal
  warnings are log-only by design, schedule prefill matches exact
  paths only (a differently-spelled symlink can duplicate a task),
  and real-desktop warning display remains DOC-20.
- Two more audit slices merged 2026-12-18 (targeted tests green on
  the merged head: engine warning/if_window 16/0, app scheduler
  92/0, ui existing_schedule_spec 2/0; slice cross-checks for
  x86_64-pc-windows-gnu and aarch64-apple-darwin pass, plus an
  Xvfb run queueing all three Linux warnings): Linux clipboard,
  X11-capture and enigo connect failures no longer share one
  stderr-only Once — each queues its own warn-once GUI warning,
  so whichever fails first cannot swallow the others for the
  whole process; an unmatchable IF WINDOW EXISTS / IN FOCUS /
  WAIT FOR WINDOW regex now warns once per pattern through the
  GUI queue instead of logging on every execution (branch
  semantics unchanged, dialog test paths stay stderr-deduped);
  and the schedule dialog, collision check, register upsert and
  apply_all now recognise the same macro file under a symlink,
  `./`/`../` or case-variant spelling, so re-scheduling through
  another spelling prefills and replaces the existing task
  (removing the displaced OS registration) instead of creating
  a second task that runs the macro twice. Residuals: the Linux
  session diagnostic and block-input re-grab warnings stay
  stderr-only, backend find_window unsupported-regex still logs
  per CLOSE/SWITCH/MOVE, IF PROCESS EXISTS unsupported patterns
  stay stderr-only, macOS send_key failures are silent, a
  pre-existing duplicate OS task is only removed on
  re-register, hardlinks share one schedule, and real-desktop
  warning display remains DOC-20.

- Three more audit slices merged 2026-12-19 (targeted tests green
  on the merged head: engine hotkey 30/0+1 ignored, ui type_ahead
  lib 18/0 + launcher bin 6/0, ui edit_flow 154/0, all Xvfb where
  applicable): effective-chord duplicates (alias VK / stray
  modifier bits from hand-edited settings) are now diagnosed
  deterministically — playback abort wins over pause, main/record
  hotkeys are first-wins with a warn-once naming both actions,
  launcher chord comparisons and every backend duplicate check
  compare the canonical effective chord, and stored values still
  round-trip verbatim; the recorder type-ahead buffer also resets
  on move/reorder/undo/redo/paste/find-hit/playback-finish/
  recording-adopt/new-open/insert, while copy, no-op paste,
  find-miss, empty undo and minimize/restore deliberately keep it;
  and a failed Save-As to a different path no longer reads clean
  or lets undo-to-old-content silence the unsaved-changes prompt
  (the saved snapshot is invalidated until the next save/open/new).
  Residuals: real Windows/macOS hotkey grabs and GUI
  minimize/restore behaviour remain DOC-20, non-undo mutators that
  restore saved content still prompt conservatively, and the
  32 MiB undo-cap dirty path is pinned only at engine level.

- Three more audit slices merged 2026-12-20 (targeted tests green on
  the merged head: engine mapper/mouse/clipboard 76/0+1 ignored, ui
  lib paste/clipboard/right-click 24/0, launcher bin right-click/
  shift-arrow 3/0 Xvfb; slice cross-checks for x86_64-pc-windows-gnu
  and aarch64-apple-darwin pass): Wayland libei recording no longer
  seeds a synthetic cursor at the zone origin (or (0,0)) when an
  activation carries no cursor position — mouse events drop with a
  warn-once until a real position is known, scroll accumulates to
  the seed point, and a stale anchor is cleared on re-activation
  (playback relative-move and macOS send_mouse_button anchor
  residuals were already stale); launcher right-click anchor /
  select-under-cursor behaviour was already correct and is now
  pinned end to end (right-click, Ctrl/Shift variants, Shift+click
  and Shift+arrow ranging, Delete/Play targets); and paste now
  reads the clipboard through a capped API — Windows refuses an
  oversize HGLOBAL before allocating the String, the Wayland
  portal drains only up to the caller's cap and reports TooLarge
  instead of a silent empty paste, and copy read-back polls are
  bounded (paste byte/command caps, abort notification and
  one-entry replace undo were already in place). Residuals: Linux
  X11 and macOS clipboard reads still materialize once before the
  cap applies (bounded X11 selection / NSPasteboard length check
  not done), non-paste clipboard snapshot/restore stays uncapped
  by design, the Wayland portal relative-move anchor is the last
  injected position, and real Wayland/Windows/macOS desktop
  behaviour remains DOC-20.

- Three more audit slices merged 2026-12-20 (targeted tests green on
  the merged head: engine macro_path+misc 53/0, app runner_prompt
  10/0): macro-path literal-wins now applies after unquoting (a real
  file whose name contains a backslash, or literally named like an
  environment reference, is no longer redirected to a different
  file when quoted/padded), translated dangling symlinks resolve to
  the named entry, and URL detection no longer mistakes
  drive-relative paths for schemes or expands variables inside
  opaque-URL queries; MESSAGE BOX and the window commands
  (close/switch/move) now honour a stop that lands before they
  start, like the other side-effecting misc commands; and the
  runner message-dialog height scan is capped at the lines that
  can affect the capped height, so huge macro-controlled text can
  neither overflow the height arithmetic nor stall the UI thread
  scanning it. Residuals: opaque URLs with a slash before the
  query are still treated as paths, Windows-case-variant spellings
  still miss on Linux, empty HOME/TMPDIR aliases are unguarded, a
  stop during an already-running window operation or modal still
  waits for it to finish, long runner prompt labels can still clip
  in the prompt dialog, and real Windows/macOS/desktop behaviour
  remains DOC-20.
- Three more audit slices merged 2026-12-20 (targeted tests green
  on the merged head 1529288: app file_assoc/ui_scale 24/0, engine
  primitives/culture 15/0, ui fonts 5/0, `-j1`): `.mcr`
  association entries now escape Exec backslashes to spec (four in
  file), escape the Icon keyfile value, refuse a non-UTF8 exe path
  instead of writing a lossy entry, and map verbatim UNC paths
  back to `\\server\share`; culture-aware search is KMP streaming
  with O(needle) memory instead of quadratic time plus a
  whole-haystack char table (IF CLIPBOARD at its 32 MiB cap);
  UI-scale env handling trims padded overrides, never exports
  NaN/inf/non-positive factors, clamps to 0.5–3.0 and clears
  non-UTF8 env at native; and the font fallback chain only counts
  files the font collection actually accepts, probes absolute
  HOME/XDG dirs (incl. `$XDG_DATA_HOME/fonts`) and matches
  `.otf`/`.ttc`/variable-font substitute names. Residuals: the
  engine headless Exec tokenizer still parses one escape layer, so
  a spec-correct entry with backslashes tokenizes doubled there;
  real Windows/macOS/desktop behaviour remains DOC-20.

- Three more audit slices merged 2026-12-20 (targeted tests green on
  the merged head 8ef08e8: engine linux_desktop+command 36/0, ui
  menu_nav 34/0 Xvfb, `-j1`): the desktop-entry Exec reader now
  undoes both escape layers in spec order (keyfile, then Exec
  quoting; invalid escapes/unterminated quotes decline to xdg-open,
  `%%` no longer reads as a file field code, Name/Icon unescape
  once); wildcard `like()` title/process matching is a single-pass
  NFA instead of quadratic retry-per-start (a long title with a
  small non-matching star pattern no longer stalls polling); and
  menu keyboard navigation recovers from stale highlight/title/
  submenu indices after a rebuild (no invisible-menu activation,
  PageUp/Down land on the edge), all-disabled popups open from the
  keyboard, and type-ahead normalises case/Unicode. Residuals: UI
  autostart Exec writer/reader in launcher_dialogs still uses the
  old single-layer escaping (backslash paths round-trip wrong);
  main.rs type-ahead buffer only accepts ASCII graphic and does not
  reset on arrow/Esc within an open menu; field codes inside quoted
  Exec arguments still expand; real Windows/macOS/desktop behaviour
  remains DOC-20.

- Three more audit slices merged 2026-12-20 (targeted tests green on
  the merged head 295175d: engine linux_desktop 4/0, ui lib autostart
  8/0 Xvfb, ui bin type_ahead 5/0 Xvfb, `-j1`): the launcher
  autostart `.desktop` writer now escapes Exec backslashes to spec
  (four in file; `a\\b` no longer collapses and `a\"b` no longer
  produces an invalid keyfile escape the desktop rejects), its
  reader is a strict two-layer first-token tokenizer (invalid
  escapes decline to no target instead of guessing, quoted+unquoted
  concatenation reads whole), and a non-UTF8 exe path is refused
  before anything is written instead of a lossy entry that launches
  nothing (non-UTF8 icon omitted, edge spaces via `\s`); quoted
  Exec field codes stay literal (`"%f"`/`"%i"`/`"%c"`/deprecated no
  longer expand or place the document, a quoted program path
  containing `%f` is no longer declined, codes split across a quote
  boundary stay literal, `%%` still collapses everywhere); and
  main-menu type-ahead accepts printable Unicode (Vietnamese/IME
  commits included), cycles on same-letter different-case, resets
  synchronously on any nav key and on menu/submenu identity change,
  and caps the buffer at 256 chars. Residuals: context-menu and
  popup type-ahead buffers in main.rs are still ASCII-only without
  nav-key reset (next slice, can share the new helper); decomposed
  or dead-key sequences do not match precomposed labels (needs
  Unicode normalization); embedded unquoted `%F`/`%U`/`%i` still
  expand; an autostart entry with missing/invalid Exec still counts
  as registered (heal leaves it); real Windows/macOS/desktop
  behaviour remains DOC-20.

- Three more audit slices merged 2026-12-20 (targeted tests green
  on the merged head 1eff221: app ui_scale 8/0, ui dock_reopen +
  file_drop 22/0 Xvfb, `-j1`): absurd `SLINT_SCALE_FACTOR` values
  outside 0.1..=10.0 (e.g. a percent typed as `150`) now fall back
  to the saved setting/native DPI instead of opening an unusable
  giant/tiny window; the macOS Dock reopen handler returns YES so
  AppKit default handling (deminiaturise/raise) runs instead of
  being suppressed, with the queue still restoring hidden-to-tray;
  and file-drop notices account for every dropped item (overflow
  weights past the 8-notice cap), render one bounded escaped line
  each (no forged notice lines from crafted names), and dedup
  launcher entries by path component (`.`/`//`/Windows case and
  separator variants). Residuals: load-error text in
  `handle_file_drop` still inserts the path verbatim (a newline in
  a name can forge a line there); real Dock behaviour and other
  Windows/macOS/desktop behaviour remain DOC-20.

- Audit slices merged 2026-12-21 (targeted tests green on merged
  heads: ui fonts/tray/hotkey 59/0 on 030af59, ui dialog_shell
  66/0 on 5350446, `-j1` Xvfb): dialog close paths are now
  single-shot — a queued second OK/Cancel/X event after a modeless
  dialog hides can no longer re-apply its action (double bulk
  coordinate shift, double Play-X-times/scheduled-task/Welcome/
  Trial-gate resolution, edit-dialog re-commit) or double-decrement
  the modal count into another dialog's slot; validation errors
  still keep the dialog alive for retry; welcome/X11 modality and
  centering retries stop once the dialog has closed; owner-disable
  depth saturates instead of overflowing. insert_spec audited
  clean (57 buttons/49 ids resolve, clone spec and menu copies in
  sync, 8/0 tests, no commit). Residuals: edit-dialog batch-1/3/4
  close paths live in other files (bookkeeping stale-id guarded,
  re-commit there unaudited); real Windows/macOS/desktop behaviour
  remains DOC-20.

- Audit slices merged 2026-12-21 (verify 6e202bb targeted 24/0;
  merged head 1dc1359 ui file_watch/file_drop/open_documents/
  dock_reopen/context 119/0 Xvfb `-j1`): near-limit (250-byte)
  macro file names now save via a short staging name when the
  pid/counter/nanos tmp suffix would exceed the 255-byte component
  limit, and watcher error/log lines render paths as bounded
  escaped lines; open-documents state is bounded at classify time
  (lazy URL iteration, retained paths/notices capped during
  classify, skipped notices bounded/escaped from birth, decoded
  paths over 4096 bytes skipped); context-menu keyboard nav no
  longer pins stale highlights on separator/disabled rows, page
  recovery stops at the edge, stale submenu state collapses
  instead of trapping keys, and all-disabled submenus open from
  the keyboard. Residuals: engine `write_file_atomic` still uses
  the long tmp-name shape (delegated snapshot-less save of a
  near-limit name in a read-only directory can still fail there);
  macOS open-documents caller branch and real Finder/Dock,
  Windows/macOS/desktop behaviour remain DOC-20.

- Audit slices merged 2026-12-21 (merged head 22ff4ed targeted
  green Xvfb `-j1`: engine atomic/sweep 33/0, ui lib
  bounded/fallback_prompt 29/0, ui bins bounded 4/0 + 1/0):
  engine atomic writers (`write_file_atomic`, `atomic_replace`,
  streamed in-place backup) retry once with a short hashed
  staging name when the long tmp suffix exceeds the component
  limit, so 250/255-byte destinations save and orphan sweep
  still recognises their staging files per destination; the
  duplicated `bounded_display_line`/`bounded_error_line` copies
  in dialog_shell/main/launcher are now the one shared
  dialog_text pair re-exported at the crate root; fallback
  prompt title/body escape controls and bidi overrides within
  the display cap (body keeps real newline/tab/CRLF, the
  editable initial path stays verbatim). Residuals: ui guarded
  writer staging has no destination hash (per-destination sweep
  misses its orphans); app-crate bounded copy and
  `record_play::bounded_dialog_text` remain separate by design;
  fallback portal connect/hello is not bounded by the 2s method
  timeout; real Windows/macOS/desktop behaviour remains DOC-20.

- Audit slices merged 2026-12-21 (merged head 649c48f targeted
  3/3 green Xvfb `-j1`; clipboard merged head 7b57f11 targeted
  1/1, slice suite engine clipboard 82/0): tray icon-show failure
  latch expires so minimise-to-tray recovers instead of staying
  suppressed; the fallback portal probe bounds connect and Hello
  by its deadline, not only the method call, so a hanging bus no
  longer stalls the UI thread; the guarded save short staging
  name is hashed per destination so orphan sweep recognises it;
  IF CLIPBOARD GreaterThan with a non-numeric/NaN/infinite
  compared text (false for every clipboard) and Contains with an
  empty needle (non-empty test) are now decided without draining
  up to the 32 MiB cap or warning spuriously. Popup/context
  type-ahead audited clean (shared Unicode buffer, cycle, reset
  on nav/identity/open-state, 256 cap, separator/disabled never
  match; 25/0 lib tests) and edit_flow audited clean
  (selection/undo/dirty/cancel/indent/single-shot guards;
  171/0 tests), no commits. Residuals: Linux X11 clipboard
  helper copies whole text with a 5s ready wait (very large text
  can time out and a late helper may still take ownership after
  fallback); snapshot read-failure restore is a no-op without a
  dedicated lost-restore warning; real Windows/macOS/desktop
  behaviour remains DOC-20.

- Three more audit slices merged 2026-12-21 (merged head a18da48
  targeted green `-j1`: engine clipboard_helper 3/0+1 ignored,
  macro_path 18/0, ui autostart 11/0 Xvfb; slice Xvfb clipboard
  round-trip 1/1 and Windows/macOS cross-checks pass): the Linux
  X11 clipboard helper asserts ownership once instead of re-owning
  after ready (a late re-own could overwrite a newer copy), its
  watchdog polls selection owner instead of re-reading the whole
  clipboard unbounded, and the ready wait scales with text size
  (5s + 1s/16MiB, cap 60s); an enabled autostart entry whose
  program is missing/invalid (Linux Exec, Windows Run value, macOS
  plist) now heals by rewrite at launcher startup instead of
  counting as registered while launching nothing, with
  user-disabled entries never healed over; and opaque URLs with a
  slash before the query are no longer treated as local paths
  (no variable expansion/absolutising), while empty HOME/TMPDIR
  aliases decline instead of expanding to root-relative paths.
  Residuals: feeder/helper still hold whole clipboard text (inherent
  to serving), autostart Exec field-code-only/Type/TryExec/
  OnlyShowIn and unreadable entries stay as-is, opaque URLs with a
  slash but no query stay paths (ambiguous with colon paths),
  relative HOME/TMPDIR unguarded; real Windows/macOS/desktop
  behaviour remains DOC-20.

- Two more audit slices merged 2026-12-21 (merged head 80c53dc
  targeted green `-j1` Xvfb: ui autostart 12/0, engine macro_path
  19/0; slice cross-checks windows/macos pass): autostart heal
  now also covers field-code-only Exec and stale/non-executable
  TryExec (and Exec targets that lost +x), while entries the user
  scoped elsewhere are never rewritten - Type other than
  Application, OnlyShowIn/NotShowIn excluding this desktop (or
  desktop unknown), and unreadable entries stay untouched, as do
  user-disabled ones; and relative HOME/TMPDIR (and directly
  defined relative/empty USERPROFILE/TEMP/TMP) decline instead of
  expanding CWD-relative, so a macro resolves the same file from
  UI, scheduler and launcher. File-drop load-error path rendering
  audited clean (already bounded/escaped, 4/0 pin tests).
  Residuals: relative TryExec guards unhealed, restricted-entry
  probe stays checked by design, heal of an included-here
  OnlyShowIn entry drops the restriction, notice_line keeps
  zero-width/soft-hyphen chars, window title shows file path
  verbatim; real Windows/macOS/desktop behaviour remains DOC-20.

- Five more audit slices merged 2026-12-21 (merged heads 8ba8d28
  and 97edea8 targeted green `-j1`: app file_assoc 23/0, engine
  clipboard 90/0 +3 X11-ignored, ui insert_spec 8/0 Xvfb, app
  scheduler 130/0, engine csharp_runner 57/0; macOS engine
  cross-check pass after 5432db9, Windows engine cross-check
  pass): mimeapps.list writes preserve concurrent edits and
  current_exe failure is surfaced; clipboard read failure is
  split from empty with partial snapshots surfaced; insert spec
  is pinned against the Slint menu trees by test; crontab
  upsert/remove/OneTime self-delete abort instead of clobbering
  the user's unrelated jobs when read/filter fails (only a
  "no crontab" read counts as empty, fingerprint cron4); RUN
  CSHARP builds are hermetic against parent-folder build files
  and dotnet is found in standard locations when the GUI PATH
  lacks it. Residuals: crontab cross-process lost-update race
  (GUI vs launcher heal vs self-delete vs manual `crontab -e`,
  no shared lock), crontab scripts need mktemp/grep/awk in PATH
  and unknown "no crontab" wordings abort, RUN CSHARP not yet
  run against a real SDK and parent nuget.config deliberately
  left open, TempDirGuard cleanup is single-attempt; real
  Windows/macOS/desktop behaviour remains DOC-20.

- Two more audit slices merged 2026-12-27 (merged head a518110d,
  targeted green `-j1` flock: engine lib portal/paste/type 40/0,
  engine mcr_parse 53/0; slice-level fail-first both): TYPE TEXT
  and friends no longer silently no-op on a Wayland portal session
  granted pointer without keyboard — a checked paste-chord press
  now reports not-landed so the existing "nothing was pasted"
  warning fires instead of restoring the clipboard over a paste
  that never happened; and a hand-edited macro saved as UTF-16/32
  without BOM that opens with a comment/unknown line is rescued
  by the encoding sniffs instead of opening empty (an edit + Save
  would have baked that loss over the only copy). Residuals: the
  same vacuous-success pattern remains for portal mouse
  button/wheel on a keyboard-only session and plain Keyboard
  commands still discard the checked result under a pointer-only
  grant (no upfront partial-grant warning); real Wayland
  compositor/Windows/macOS/desktop behaviour remains DOC-20;
  maintainer decisions, glyph/halftone oracle.

- Two more audit slices merged 2026-12-27 (merged head
  561f9adf, targeted green `-j1` flock on merged head:
  engine lib portal_ 10/0, app lib compile_output_ 9/0;
  slice-level fail-first both, Windows-gnu app check
  pass): Wayland portal partial-grant injection no
  longer silently no-ops — mouse button/wheel on a
  keyboard-only session now report not-landed, cursor
  move and plain Keyboard on a pointer-only session
  queue a warn-once partial-grant warning naming the
  missing device (re-armed when a later session grants
  it), closing the residual left by the TYPE/PASTE
  paste-chord slice. Compile output name-mangling
  checks (ADS colon, reserved device, trailing
  dot/space) judged only the typed `-o` path, so a
  dangling output symlink landing on `nul.exe`,
  `real.exe:hidden` or `CON/out.exe` reported success
  while writing to a device/stream/stripped name; the
  guard now also judges the resolved link target on
  CLI, UI picker and compile re-check, and runs in the
  pre-rename re-check chain. Residuals: partial-grant
  warning fires on first command needing the missing
  device rather than at connect (deliberate), typed-
  mangled-but-clean-target links remain refused, real
  Wayland compositor/Windows behaviour DOC-20;
  maintainer decisions, glyph/halftone oracle.

- Two more audit slices merged 2026-12-28 (merged head
  d333fb70, targeted green `-j1` flock on merged head:
  app lib cron_ 32/0, ui lib undo 62/0 Xvfb; slice-level
  fail-first both): the Linux scheduler startup heal
  probed crontab drift/disabled state without the lock,
  so a block disabled or deleted between probe and heal
  upsert was re-enabled/resurrected; heal upserts now
  re-check the block under the flock and decline
  untouched (explicit apply still re-enables). The undo
  history byte budget counted only the serialized
  payload, not the retained row/field snapshot copies,
  so large-delete histories could hold ~3x the 32 MiB
  budget before eviction; the estimate now counts each
  copy. Residuals: manual `crontab -e` during the RMW
  still races, no-flock fallback warned, undo estimate
  remains a payload-length proxy, real cron
  host/desktop DOC-20; maintainer decisions,
  glyph/halftone oracle.

- Two more audit slices merged 2026-12-28 (merged head
  7eedd3f6, targeted green `-j1` flock on merged head:
  app write_launchd 6/0, ui compile_preflight 3/0 Xvfb;
  slice-level fail-first both): a macOS launchd agent
  unloaded with no disable record (manual `launchctl
  unload`, failed login load) left an identical plist on
  disk, so an explicit re-schedule reported Applied
  without loading it and the task never fired until next
  login; explicit re-schedule now bare-`load`s it
  (no-op when already loaded, startup heal unchanged).
  A duplicate abort/pause chord in live Settings doomed
  UI compile-to-EXE only after the save picker and
  overwrite confirm; compile preflight now rejects it
  before the pick, matching the CLI. Residuals: real
  launchd/GUI picker DOC-20, duplicate chord still loads
  into Settings by design; maintainer decisions,
  glyph/halftone oracle.

- Two more audit slices merged 2026-12-28 (merged head
  0472e71e, targeted green `-j1` flock on merged head:
  engine lib prompt_int 2/0 + updown 1/0, app lib
  runner_prompt 15/0, ui lib pause_toggle_trim 2/0
  Xvfb; slice-level fail-first both): the runtime
  REPEAT prompt-for-count clamped/truncated a typed
  `-5`/`0.5` into the deliberate `0` (skip loop) on
  all three hosts (GUI, compiled runner, terminal);
  a shared zero-is-value parse now rejects
  negative/fraction-to-zero (GUI/runner OK keeps the
  dialog open, dismiss reverts, terminal re-prompts),
  explicit `0` still skips. The recording pause trim
  keyed on the current settings RECORD chord, so a
  mid-recording settings push left the real armed
  pause-chord keystrokes in the macro; the trim now
  identifies the trigger from the armed RecordToggle
  entry (peeked, stays registered for resume).
  Residuals: real desktop/hotkey behaviour DOC-20;
  maintainer decisions, glyph/halftone oracle.

- One more audit slice merged 2026-12-28 (merged head
  a866c901, targeted green `-j1` flock Xvfb on merged
  head: ui lib launcher-conflict 3/0; slice-level
  fail-first): Abort-record was exempt from launcher
  hotkey conflicts unconditionally because it shares
  Abort-playback's default chord; once moved to a
  distinct chord, an enabled launcher entry could take
  it with no warning and the stop-recording hotkey
  silently never fired. A distinct Abort-record chord
  now conflicts like Record/Step in both directions
  (entry edit/enable and Settings moves, including
  stranding it by moving Abort-playback away); the
  shared dual-use chord stays allowed. Residuals:
  stored entries already on a distinct Abort-record
  chord warn once at startup rather than unregister,
  real desktop hotkey behaviour DOC-20; maintainer
  decisions, glyph/halftone oracle.

- Two more audit slices merged 2026-12-28 (merged head
  48ea6b30, targeted green `-j1` flock on merged head:
  engine lib move_window 5/0; ui lib dirty_gate/
  open_recent/recent_files_swap 6/0 Xvfb; slice-level
  fail-first both): the MOVE WINDOW command-list detail
  printed `top : left : width : height`, transposing
  the position against the file format, edit dialog
  and playback whenever x != y (e.g. -1920,50 showed
  as 50:-1920); it now reports left-first. Clicking a
  Recent entry whose file was deleted/moved or replaced
  by a directory prompted discard-unsaved-changes before
  discovering the target was gone, and answering No
  suppressed the not-found error and stale-entry prune;
  unloadable picks now go straight to the not-found
  surface, loadable picks still pass the dirty gate.
  Residuals: existing-but-unreadable/unparseable recent
  files still prompt first (metadata-only probe),
  untouched MOVE WINDOW dialog OK clamps stored
  out-of-range rect (playback clamps identically),
  DOC-20; maintainer decisions, glyph/halftone oracle.

- Two more audit slices merged 2026-12-28 (merged head
  93afea57, targeted green `-j1` flock Xvfb on merged
  head: ui lib dirty_gate_not_prompted + move_wnd_
  15/0; slice-level fail-first for movedlg, recentbad
  red run lost to flock SIGTERM): an existing-but-
  unreadable or unparseable Recent pick still prompted
  discard-unsaved-changes first, and answering No
  suppressed the load error; the probe now mirrors
  every pre-replace loader step (existence, capped
  read, parse) so such picks surface the error
  directly, loadable picks still pass the dirty gate.
  The MOVE WINDOW dialog clamped a stored out-of-range
  rect on untouched OK (even caption-only, even with
  fields disabled under Maximize/Minimize), marking
  the document dirty with no undo entry to recover
  the stored values; untouched components now survive
  verbatim, edited fields still clamp individually,
  playback clamping unchanged. Residuals: probe/
  confirm TOCTOU, file.open picker gate ordering,
  retyping identical out-of-range text reads as
  untouched (accepted precedent), DOC-20; maintainer
  decisions, glyph/halftone oracle.

- Two more audit slices merged 2026-12-29 (merged head
  84bc57a5, targeted green `-j1` flock Xvfb on merged
  head: engine spawn_open_file 2/0, ui phantom-undo
  1/0; slice-level fail-first both): macOS OPEN FILE
  direct-executable spawn went through execvp, whose
  ENOEXEC fallback shell-parsed a kernel-rejected
  binary and reported success for a program that never
  ran; it now uses posix_spawnp like Linux (own process
  group on macOS, shebang-less scripts still retry via
  /bin/sh). Confirming an insert dialog after a
  record-replace removed its row logged a phantom undo
  entry: next undo was a no-op consuming the recording
  step, redo tail truncated, redo resurrected the
  orphan row; the entry is now logged only when the
  row is still in the document. Residuals: real-macOS
  OPEN FILE runtime DOC-20; pre-existing ui test
  failed_save_of_clean_document_stays_dirty fails on
  clean 01b1b515 too (root env?), worth a look;
  maintainer decisions, glyph/halftone oracle.

- Two more audit slices merged 2026-12-29 (merged head
  b775e8ee, targeted green `-j1` flock Xvfb on merged
  head: engine lib linux_wayland_clipboard 7/0, ui lib
  failed_save_of_clean_document_stays_dirty 1/0;
  slice-level fail-first both): the long-failing dirty-
  save test was a real defect, not root-env — when the
  open file was replaced by a directory, the external-
  change refusal returned early without setting dirty
  or invalidating the saved snapshot, so a clean
  document whose save was refused still read clean and
  closing skipped the save prompt; the refusal now
  mirrors the write-failure path. The Wayland portal
  clipboard reader matched owner MIME types exactly
  against lowercase spellings, so an owner advertising
  only `text/plain;charset=UTF-8` read as an empty
  clipboard (IF CLIPBOARD EMPTY branch, TYPE TEXT
  snapshot restore wiping real contents); matching is
  now case-insensitive, returning the owner's spelling.
  Residuals: refusal message wording when the path is
  a directory ("save again" refuses identically), live
  Wayland portal session unverified, MIME parameter-
  spacing variants unmatched, real Windows/macOS/
  desktop DOC-20; maintainer decisions, glyph/halftone
  oracle.

- Two more audit slices merged 2026-12-29 (merged head
  a530f05a, targeted green `-j1` flock on merged head:
  engine lib linux_wayland_clipboard 9/0, app lib
  cron_/apply/remove linux 48/0; slice-level fail-first
  both): the Wayland portal clipboard reader still
  matched only exact MIME spellings, so an owner
  offering `text/plain; charset=UTF-8` (spacing, quoted
  or extra parameters) read as an empty clipboard, and
  unqualified `text/plain` outranked `UTF8_STRING`;
  essence/parameters are now parsed, ranked by declared
  encoding (UTF-8, UTF8_STRING, UTF-16, unqualified,
  Latin-1/ASCII, STRING, TEXT) and decoded strictly in
  that encoding, unknown charsets skipped rather than
  mojibake-decoded. A Linux crontab heal/re-schedule
  deleted the marked block and appended it at the end,
  moving the macro job under environment assignments
  (`DISPLAY=`/`CRON_TZ=`/`PATH=`) written for later user
  jobs; the replacement block now splices back at the
  first dropped block's position. Residuals: charsets
  beyond UTF-8/16/Latin-1/ASCII read as no text, live
  Wayland portal unverified, env line inside a block
  preserved after job lines, first-install append under
  existing assignments (deliberate), real Windows/macOS/
  desktop DOC-20; maintainer decisions, glyph/halftone
  oracle.

- Two more audit slices merged 2026-12-29 (merged head
  f8c586d3, targeted green `-j1` flock on merged head:
  app lib launchd 12/0, engine lib clipboard_warnings/
  paste_stuck/type_text 46/0; slice-level fail-first
  both): an externally edited LaunchAgent plist
  carrying `LaunchEvents` entries fired the macro on
  matching system events while the drift probe read
  current and a heal preserved the key; event entries
  and malformed shapes are now proven drift dropped
  on heal, inert empty spellings still match and
  survive. The long-failing clipboard_warnings test
  was a real defect: a paste-chord key stuck down
  after failed release was read by the next paste as
  macro-held, emitting a spurious held-key warning
  (consuming its dedup slot) and leaving a stuck
  modifier down; chord keys now carry their origin
  in the held registry, stop cleanup still releases
  them, macro-held suspend/restore unchanged.
  Residuals: trait-default hosts still share one
  registry (no macro-held tracking there), RunAtLoad/
  KeepAlive preserved user keys by precedent, real
  Windows/macOS/desktop DOC-20; maintainer decisions,
  glyph/halftone oracle.

- Two more audit slices merged 2026-12-29 (merged head
  79ed45b0, targeted green `-j1` flock on merged head:
  app lib launchd 12/0, engine lib type_text 46/0;
  fail-first on the fix slice): launchd Sockets/
  MachServices/LimitLoad* drift was already healed
  (stale residual), now pinned across inert, activating,
  malformed and duplicate-key shapes plus heal survival.
  TYPE TEXT restore-check faults (text/counter reads in
  restore_or_warn) were uncontained, so a faulting check
  skipped the snapshot restore and left typed text or the
  cleared state on the clipboard; each check half is now
  contained separately, a faulting read counts as no
  evidence of a newer copy, and the original fault still
  propagates. Residuals: fault inside the restore write
  itself (snapshot consumed, no retry), real Windows/
  macOS/desktop DOC-20; maintainer decisions,
  glyph/halftone oracle.

- Two more audit slices merged 2026-12-29 (merged head
  f6e6386e, targeted green `-j1` flock on merged head:
  app lib cron_ 35/0, engine lib warning 63/0 +1 ignored;
  fail-first on both): systemd-cron control names before the
  job line inside the managed crontab block (DELAY/BATCH/
  CRON_MAIL_*/CRON_CORRECT_MAIL_HEADER, nonempty TZ/
  CRON_BATCH_*/CRON_LOG_NAMESPACE, PERSISTENT except
  no/auto) read as current and survived heals, changing
  firing/mail/journal behaviour; now directive drift, with
  inert spellings (empty TZ, PERSISTENT=no/auto,
  START_HOURS_RANGE, CRON_INHERIT_VARIABLES,
  CRON_UNIQUE_UNITS) pinned as extras. Linux pending-warning
  stash/re-arms retained keys verbatim despite count caps;
  overlong keys now hash-fold (distinct subjects stay
  distinct, no prefix false-dedup), and the block-input
  warning latch is hash-pair + capped instead of verbatim
  uncapped. Residuals: above-block TZ/CRON_TZ moves firing
  (documented), quoted inert spellings dropped on rewrite,
  folded-key hash collision assumption, real Windows/macOS/
  desktop DOC-20; maintainer decisions, glyph/halftone oracle.

- Two more audit slices merged 2026-12-29 (merged head
  38268012, targeted green `-j1` flock on merged head:
  app lib cron_ 35/0, engine lib warning 64/0 +1 ignored;
  fail-first on both): quoted inert cron spellings inside
  the managed block (SHELL="/bin/sh", TZ='', PERSISTENT="no"
  and kin) read as current in the probe but the awk preserve
  filter dropped them on any heal rewrite; the filter now
  exempts the matching quoted forms (octal escapes, gawk/
  mawk verified), while PERSISTENT=false/BATCH=0/DELAY=0
  stay directive drift per systemd-cron docs (pinned).
  Linux direct warning claims/re-arms judged the verbatim
  key while the pending stash hash-folds overlong keys, so
  the same overlong key crossing surfaces dialogued twice
  and re-arms never cleared the other surface; direct claim/
  forget now fold identically (no current caller crosses
  with an overlong key — contract gap closed). Residuals:
  pending message truncation vs direct full message still
  splits gate identity, pending re-arm applies only at
  drain, folded-key hash collision, above-block TZ/CRON_TZ
  (documented), real Windows/macOS/desktop DOC-20;
  maintainer decisions, glyph/halftone oracle.

- Two more audit slices merged 2026-12-29 (merged head
  dca294d4, targeted green `-j1` flock on merged head:
  app lib cron_ 37/0, engine lib warning 65/0 +1 ignored;
  fail-first on both): the Linux pending-warning stash
  truncated stored messages to 1024 chars while direct
  claims used the full message, splitting gate identity
  (duplicate dialogs, re-arm never clearing the drained
  claim, distinct-tail subjects coalescing); overlong
  messages now fold to a bounded hash-marked form on both
  surfaces. Above-block cron env is deliberate user policy
  (generalized doc + pinned, 22-directive stack), but the
  bare cron command form lacked the PATH augmentation, so
  inherited above-block PATH reached the macro verbatim
  only there; bare form now augments PATH and heals via
  drift probe. Residuals: pending re-arm applies only at
  drain (direct recurrence before next drain can be lost),
  folded-form hash collision, above-block directives move
  firing by design with no UI warning, real Windows/macOS/
  desktop DOC-20; maintainer decisions, glyph/halftone
  oracle.

- Two more audit slices merged 2026-12-29 (merged head
  a99a1e48, targeted green `-j1` flock on merged head:
  engine lib non_text 4/0, app compile-bin space 5/0;
  both slices fail-first): parameterized non-text
  clipboard MIME spellings (text/html;charset=utf-8 and
  kin) read as text-only, so TYPE TEXT snapshot/restore
  lost rich/file contents with no warning; classification
  now uses the MIME essence. Compile CLI stray space-form
  values after a bare boolean flag only recognised
  true/false, so `--licensed 0` compiled a file named 0
  with the flag set; 1/0/yes/no/on/off now error like
  true/false. Residuals: app-specific rich clipboard
  flavors unclassified, rarer bool spellings (y/n, t/f)
  still positional, real Windows/macOS/desktop DOC-20;
  maintainer decisions, glyph/halftone oracle.

- Two more audit slices merged 2026-12-29 (merged head
  4829614a, targeted green `-j1` flock on merged head:
  engine lib overlapping_separator 3/0, app runner
  quoted_positional 1/0; both slices fail-first):
  SET CLIPBOARD / IF CLIPBOARD middle-field text with
  overlapping separators (e.g. `a : : 1`) was written
  through the plain escape chain and re-split on reload,
  flipping prompt/notEquals flags and losing text; the
  writer now searches alternative encodings verified by
  parse-back, standard encodings byte-identical. The
  compiled runner did not strip one surrounding quote
  pair from its positional path like `--play` does, so a
  quoted spelling from a script/task failed to read; it
  now strips exactly one pair, non-UTF-8 preserved.
  Residuals: edit dialogs still refuse overlapping-
  separator clipboard text (stricter than needed, UI
  follow-up), texts >512 units keep standard encoding,
  compile CLI quoted path not stripped, real Windows/
  macOS/desktop DOC-20; maintainer decisions,
  glyph/halftone oracle.

- Two more audit slices merged 2026-12-29 (merged head
  2f7b9c6c, targeted green `-j1` flock on merged head:
  app lib scheduler_writes_keep_app_config_dir_owner_only
  1/0, engine lib trial_dir_is_owner_only 1/0; both
  slices fail-first): scheduler-first writes in crates/app
  (scheduled.json, applied marker, probe rotation, plus
  marker-remove/probe-empty-delete) minted or left the
  app config dir group/world-traversable; they now ensure
  the OpenMacroRecorder leaf owner-only (0700 fresh,
  legacy tightened via fd identity re-check, symlink
  targets/unrelated parents never chmod-ed). The trial
  marker dir (data-local GUID leaf and legacy .trial) was
  created 0755 and never tightened, marker 0644; leaf is
  now owner-only with ancestors capped 0755 and fresh
  marker 0600, existing marker timestamps untouched.
  Residuals: pre-existing wide trial ancestors, existing
  marker mode, POSIX ACLs not stripped by chmod, culture
  strip, real Windows/macOS/desktop DOC-20; maintainer
  decisions, glyph/halftone oracle.

- Two more audit slices merged 2026-12-29 (merged head
  d39c1ff9, targeted green `-j1` flock on merged head:
  engine lib pending_warning 10/0, app compile-bin
  space 7/0; both slices fail-first): a pending-warning
  re-arm recorded where no host exists applied only at
  drain, so a direct recurrence before the next drain
  deduped against the pre-recovery gate and its dialog
  was lost; direct claims now consume the same-key
  pending re-arm and drop the pending copy. Compile CLI
  stray space-form `y`/`n`/`t`/`f` after a bare boolean
  flag became the input (`--licensed n` compiled a file
  named n licensed, opposite of intent); they now error
  like `true`/`false`/`yes`/`no`/`on`/`off`, genuine
  such filenames still parse before the flag, after
  `--`, or after `=value`. Residuals: pending re-arm
  consumed by one host does not re-arm another host's
  gate, folded-key hash collision, `enabled`/`disabled`
  still positional, existing trial marker mode, POSIX
  ACLs, app-specific clipboard flavors, above-block
  cron directives with no UI warning, real Windows/
  macOS/desktop DOC-20; maintainer decisions,
  glyph/halftone oracle.

- Two more audit slices merged 2026-12-29 (merged head
  b8897ac2, targeted green `-j1` flock on merged head:
  engine lib trial 16/0, app compile-bin space 8/0;
  both slices fail-first): an existing trial marker left
  0644/0666 by an older build kept that mode forever
  (fresh markers already 0600, leaf 0700); the existing
  marker is now opened (nonblocking, fd identity
  re-checked) and group/other bits stripped best-effort,
  owner bits/content/timestamps preserved, symlink and
  hard-link targets never chmod-ed. Compile CLI stray
  space-form `enabled`/`disabled` after a bare boolean
  flag became the input (`--licensed disabled` compiled
  a file named disabled licensed); they now error like
  the other bool spellings, genuine such filenames still
  parse before the flag, after `--`, or after `=value`.
  Residuals: marker with no owner bit (0066) not
  tightened, POSIX ACLs, `enable`/`disable` verb forms
  still positional, cross-host pending re-arm, app-
  specific clipboard flavors, above-block cron
  directives with no UI warning, real Windows/macOS/
  desktop DOC-20; maintainer decisions, glyph/halftone
  oracle.
- Two more audit slices merged 2026-12-29 (merged head
  240d84b7, targeted green `-j1` flock on merged head:
  engine lib license 40/0, app compile-bin 44/0; both
  slices fail-first): a trial marker with no owner bit
  (0066/0044) could not be opened, so tightening left it
  group/world-accessible forever; it is now chmod-ed by
  path under the same regular-file/owner/nlink guards,
  owner bits/content/timestamps preserved. Compile CLI
  detached `=value` after a bare boolean flag became the
  input (`--licensed =false` compiled a file named
  `=false` licensed) and `enable`/`disable` verb forms
  were positional; both now error like the other bool
  spellings, genuine such filenames still parse before
  the flag, after `--`, or after `=value`.
  Residuals: trial leaf dir without owner execute
  panics at startup, wide-open trial ancestors, POSIX
  ACLs, cross-host pending re-arm, app-specific
  clipboard flavors, above-block cron directives with
  no UI warning, real Windows/macOS/desktop DOC-20;
  maintainer decisions, glyph/halftone oracle.

- Two more audit slices merged 2026-12-30 (merged head
  9d8167e0, targeted green `-j1` flock on merged head:
  engine lib trial 18/0, app lib play_ 22/0; both
  slices fail-first): a trial leaf dir that lost its
  owner execute bit (0600/0400/0077) made marker
  creation fail EACCES and panicked at startup; the
  shared owner-only-dir tightening now heals app-owned
  leaves to `(mode & 0o700) | 0o100` (owner r/w
  preserved, owner-x restored, group/other stripped),
  via fd chmod or guarded path chmod when unopenable,
  symlinked/unrelated/other-owned leaves never
  chmod-ed; config leaf heals the same way. `--play`
  with a quoted-empty file (`--play '""'`,
  `--play='""'`) stripped to the empty path and failed
  with a bare cannot-read instead of the missing-file
  usage error the runner/compile surfaces already give;
  it now reports the usage error, quoted real paths
  still play. Residuals: symlinked trial leaf target
  without owner-x, read-only leaf with no marker,
  wide-open trial ancestors, POSIX ACLs, cross-host
  pending re-arm, app-specific clipboard flavors,
  above-block cron directives with no UI warning,
  quoted-empty GUI positional/extra arg, real Windows/
  macOS/desktop DOC-20; maintainer decisions,
  glyph/halftone oracle.

- Two more audit slices merged 2026-12-30 (merged head
  d03c1b43, targeted green `-j1` flock on merged head:
  engine lib trial 19/0, app lib quoted_empty/unknown_arg
  4/0; both slices fail-first): a read-only trial leaf
  dir with no marker inside made the exclusive marker
  create fail EACCES and panicked at every startup; owner
  write is now restored only when the marker entry is
  truly missing, under the same guards (real owned dir,
  uid match, never symlinks/unrelated, group/other
  stripped, existing entry keeps leaf read-only).
  Quoted-empty GUI arguments (`'""'` positional, extra,
  after `--`, after `--play` file) reported unknown/
  unexpected argument instead of the empty-argument error
  bare empty and runner/compile/`--play '""'` already
  give; they now report in empty form, quoted real paths
  keep parity. Residuals: symlinked trial leaf target
  without owner-x/write, wide-open trial ancestors,
  POSIX ACLs, launcher quoted-empty naming, cross-host
  pending re-arm, app-specific clipboard flavors,
  above-block cron directives with no UI warning, real
  Windows/macOS/desktop DOC-20; maintainer decisions,
  glyph/halftone oracle.

- Two more audit slices merged 2026-12-30 (merged head
  10ef3a5b, targeted green `-j1` flock on merged head:
  engine lib trial 20/0, ui launcher tests 34/0 Xvfb;
  both slices fail-first): a symlinked trial leaf whose
  target lacks owner write/execute panicked at every
  startup (marker create/read EACCES, and the target is
  never chmod-ed by policy); it now logs a clear warning
  and treats the trial as expired without touching the
  target or marker, so fixing the linked dir's
  permissions resumes the real answer. Quoted-empty
  launcher arguments (`'""'` in any position) reported
  unknown argument `""` instead of the empty-argument
  error every other surface gives; they now report in
  empty form, quoted real paths/names stay verbatim
  unknown. Residuals: symlinked trial target on a
  read-only filesystem (EROFS), permission damage on
  trial ancestors, wide-open trial ancestors, POSIX
  ACLs, cross-host pending re-arm, app-specific
  clipboard flavors, above-block cron directives with
  no UI warning, real Windows/macOS/desktop DOC-20;
  maintainer decisions, glyph/halftone oracle.

- Two more audit slices merged 2026-12-30 (merged head
  292c5a27, targeted green `-j1` flock on merged head:
  engine trial 21/0, app compile-bin 45/0; both slices
  fail-first, engine as nobody): permission damage on a
  trial ancestor (config dir / Installer chain losing
  owner execute, or owner write while the leaf is
  missing) panicked startup on every launch, unhealable
  in-app since ancestors are never chmod-ed; a
  PermissionDenied at leaf-ensure or marker-ensure now
  degrades to an expired trial with a warning, modes
  and marker untouched, fixing permissions resumes.
  Compile CLI path arguments stripped one surrounding
  quote pair but key/modifier/bool option values took
  theirs verbatim, so a task definition quoting every
  value broke only on non-path options; they now strip
  one pair too, quoted-empty giving the non-empty-value
  error. Residuals: trial target on a read-only
  filesystem (EROFS), wide-open trial ancestors, POSIX
  ACLs, cross-host pending re-arm, app-specific
  clipboard flavors, above-block cron directives with
  no UI warning, real Windows/macOS/desktop DOC-20;
  maintainer decisions, glyph/halftone oracle.

- Two more audit slices merged 2026-12-30 (merged head
  f41cc54c, targeted green `-j1` flock on merged head:
  engine trial 24/0, app compile-bin 46/0; both slices
  fail-first): trial startup only degraded PermissionDenied,
  so unhealable filesystem conditions panicked every launch
  when the leaf/marker still had to be created — EROFS,
  ENOSPC/EDQUOT, ELOOP, ENAMETOOLONG, EIO, stale handle,
  file-too-large; they now degrade to an expired trial with
  a warning naming the fix, marker/links untouched, fixing
  the condition resumes (shape errors stay fatal). Compile
  CLI detached quoted bool value (`--licensed ="false"`)
  bypassed the stray-boolean guard and compiled a same-named
  file licensed; the guard now strips one quote pair after a
  detached `=` before judging. Residuals: Windows reparse
  loop still panics, partial-marker ENOSPC next-launch
  grants trial (pre-existing), detached `=value` for
  value-taking compile options, wide-open trial ancestors,
  POSIX ACLs, cross-host pending re-arm, app-specific
  clipboard flavors, above-block cron directives with no UI
  warning, real Windows/macOS/desktop DOC-20; maintainer
  decisions, glyph/halftone oracle.

- Two more audit slices merged 2026-12-31 (merged head
  edfd2365, targeted green `-j1` flock on merged head:
  app compile-bin 48/0, ui if_cur_iter 4/0; both slices
  fail-first): compile CLI stray-value guard after a bare
  boolean/`--force` flag only judged detached tails with a
  recognised boolean spelling, so `--licensed =maybe`
  compiled a same-named file licensed (and `--force =maybe`
  skipped the overwrite prompt) while the inline spelling
  rejects it; a leading `=` after a bare bool/`--force`
  now trips the existing stray-value error whatever follows,
  genuine `=name` inputs still parse before the flag, after
  `--`, and after the `=value` spelling. IF ITERATION
  dialog used plain clamping, so typed 0/-5/0.5 silently
  saved 1 (never-matching iteration became first-iteration
  match); edited text below 1 now rejects with the existing
  InvalidNumber style, untouched out-of-range stored values
  still preserved, over-max still clamps. Residuals: mouse
  wheel typed 0.5 truncates to 0 (C# cast parity, left),
  out-of-range equivalent-spelling recognition differs
  edit3 vs edit1/2/4, whitespace-inside-quotes compile
  path variant, real Windows/macOS/desktop DOC-20;
  maintainer decisions, glyph/halftone oracle.

- Two more audit slices merged 2026-12-31 (merged head
  13db51d3, targeted green `-j1` flock on merged head:
  ui url_/row_accessible/placeholder_row 18/0; both
  fail-first): OPEN WEBSITE accepted literal `< > ^ |`
  and percent-encoded forbidden host punctuation
  (incl. encoded authority delimiters and fullwidth/
  small IDNA-mapped forms) that no browser can open,
  deferring failure to playback; the percent-decoded
  host is now judged against the forbidden set at
  save, while empty userinfo (browsers normalise it),
  underscore/brace/backtick hosts, IDN, IPv6, userinfo
  and untouched stored targets stay accepted. The
  command-row accessible description joined detail
  columns with a plain space, so values containing
  spaces collided into identical announcements and
  empty columns added stray spaces; non-empty columns
  now join with `"; "`, visual rendering unchanged.
  Residuals: bracketed hosts not validated as IP
  literals (`[hello]` saves), other IDNA-mapped forms
  uncovered, a value containing `"; "` can mimic a
  boundary, real AT/desktop DOC-20; maintainer
  decisions, glyph/halftone oracle.

- Two more audit slices merged 2026-12-31 (merged head
  0c29d770, targeted green `-j1` flock on merged head:
  engine save_lock 4/0, ui failure_log 6/0 and
  accessible 21/0 Xvfb; both fail-first): a pre-existing
  unwritable fallback-prompt.log (0000/0400 from an older
  build under extreme umask, or 0444 from a restore)
  dropped every failure record forever because the append
  open failed before any tightening ran; an owned,
  single-link regular log missing owner write now heals
  to exactly 0600 before append (0200 preserved,
  symlink/hard-link/non-regular/other-owned untouched),
  and a stale unreadable save lock is pinned as broken by
  directory write access, needing no heal. Find Image /
  IF Image Found preview state (template captured or not)
  was visual-only; the preview now announces
  captured/none-captured as an accessible image.
  Residuals: other-owned unwritable log unhealed by
  design, future-mtime save lock waits to deadline, two
  identically-named Capture buttons in image dialogs,
  Settings notes/launcher footer plain text, real AT and
  DOC-20; maintainer decisions, glyph/halftone oracle.

- Two more audit slices merged 2026-12-31 (merged head
  a7e14e88, targeted green `-j1` flock on merged head:
  ui accessible 22/0 Xvfb, ui url_requires_http 1/0;
  a11y fail-first): Find Image / IF Image Found each had
  two visible "Capture..." buttons (template image vs
  search region) announced identically, since DlgButton
  derived its accessible label from visible text with no
  override; DlgButton now takes an optional
  accessible-name and the two buttons announce "Capture
  image to search for..." / "Capture search region...",
  visuals unchanged. The bracketed-host residual above
  (`[hello]` saves) was already fixed by 12ca92d7 before
  this batch; `[hello]`, userinfo+port and
  `[999.999.999.999]` are now pinned by name in the
  reject list. Residuals: Settings notes/launcher
  footer plain text, generic sole Capture buttons (IF
  Pixel Color; Find Pixel / IF Pixel Found region),
  real AT and DOC-20; maintainer decisions,
  glyph/halftone oracle.

- Two more audit slices merged 2026-12-31 (merged head
  4823327c, targeted green `-j1` flock on merged head:
  engine copy_file_atomic non-regular-source 1/0, ui
  accessible 24/0 Xvfb; both fail-first): COPY FILE
  source (and in-place fallback ends) opened blindly,
  so a FIFO swapped in after the stat hung playback
  in open() beyond the stop flag and a device source
  streamed unbounded or truncated the destination;
  opens now judge the fd regular (O_NONBLOCK on unix)
  and refuse non-regular ends, destination bytes kept.
  IF Pixel Color / Find Pixel / IF Pixel Found sole
  "Capture..." buttons announced no target; they now
  carry descriptive accessible names (Settings notes /
  launcher footer residual was already fixed, pinned).
  Residuals: Windows named-pipe open unverified,
  source swapped to another regular file still copies
  it, real AT and DOC-20; maintainer decisions,
  glyph/halftone oracle.

- Two more audit slices merged 2027-01-01 (merged head
  53e00024, targeted green `-j1` flock on merged head:
  engine restore_token 3/0, ui strip live-region 1/0
  Xvfb): Wayland restore-token load judged the path by
  metadata then opened blocking, so a FIFO swapped in
  between parked first injection/recording capture
  forever with no stop poll; open is now O_NONBLOCK
  and the fd is judged regular/within cap before any
  byte is read (fail-first: red run hung in FIFO open).
  Playback status/count and record pause caption flipped
  silently for AT while focus sat in the target app;
  they are now polite live regions (pause button and
  progress deliberately non-live: double-announce /
  continuous tick). Residuals: settings save readability
  probe has a similar metadata-then-open shape
  (settings_store.rs), launcher ", playing" and main
  caption stay non-live, real AT and DOC-20; maintainer
  decisions, glyph/halftone oracle.

- Two more audit slices merged 2027-01-01 (merged head
  c4fd3c10, targeted green `-j1` flock on merged head:
  engine coordinate_prefix 1/0, ui chord_action 2/0 Xvfb;
  both fail-first): hand-edited lowercase/padded relative
  coordinate prefixes (`r10`, `c-5`, ` R10`) aborted the
  whole macro load; they now load and re-save canonical,
  canonical quirks unchanged. The main window's focused
  hotkey fallback compared stored VK/modifier mask exactly,
  so an alias-spelled chord (Print VK 42 for PrintScreen)
  shown bound in Settings was dead there when global
  registration had failed; it now compares effective
  chords like every other consumer. Residuals: 8
  pre-existing fuzz-fixture failures at base need separate
  triage, numpad-digit VK spellings in the fallback,
  DOC-20/decisions/glyph-halftone.

- Two more audit slices merged 2027-01-01 (merged head
  e22af6f6, targeted green `-j1` flock on merged head:
  engine fuzz_fixtures 21/0, ui chord_action 3/0 Xvfb;
  ui fail-first): the 8 pre-existing fuzz-fixture
  failures were stale pins predating intentional
  load-leniency slices (wheel case tolerance, FF0000
  hex colour tails, GOTO whole-tail label); pins
  refreshed with spot checks, no code bug, suite now
  21/0. Stored numpad hotkey chords (VK 96-111) were
  dead in the main window's focused fallback because
  a numpad press delivers the top-row character; the
  fallback now retries the numpad spelling after exact
  matches, so both-bound precedence is unchanged.
  Residuals: Separator VK 108 has no character
  spelling, DOC-20/decisions/glyph-halftone.

- Two more audit slices merged 2027-01-02 (merged head
  cb3a5af5, targeted green `-j1` flock on merged head:
  engine displayed_command_names 1/0, ui
  multiline_textbox_scrollbar 1/0 Xvfb serial; both
  fail-first): five commands display under a name that
  is not their `.mcr` keyword (`END IF`, `END REPEAT`,
  `OPEN URL`, `DIAL-UP/VPN`, `WAIT FOR WINDOW`), so a
  hand-authored line using the displayed name was
  silently dropped on load — losing an `END IF` breaks
  block structure — and a later save baked the loss in;
  displayed names now load as aliases and re-save
  canonical. The multiline editor scrollbar (RUN
  CSHARP code editor) jumped on thumb press, did not
  page on track press, and left drag unclamped past
  either end; thumb press now only starts the drag,
  track press pages with hold-to-repeat, drag clamps
  to `[0, max-scroll]`. Residuals: truncated
  `describe()` labels not aliased, scrollbar arrow
  buttons, real mouse behaviour DOC-20;
  decisions/glyph-halftone.
- Two more audit slices merged 2027-01-02 (merged head
  bc53e58d, targeted green `-j1` flock on merged head:
  engine describe_labels 1/0, ui scrollbar 6/0; both
  fail-first): the three truncated `describe()` labels
  (`IF CLIPBOARD`, `IF ITERATION`, `IF PIXEL COLOR`)
  were silently dropped when hand-authored in a `.mcr`;
  they now load as their `... EQUALS` file keywords and
  re-save canonical. The multiline editor scrollbar
  (RUN CSHARP code editor) had no arrow buttons, so
  pressing either end paged instead of stepping one
  line; it now has 17px Win32-style arrows with
  line-step, hold-to-repeat, greyed glyph while content
  fits, and thumb/track geometry between the arrows.
  Residuals: describe detail-column formats not loadable
  as field spellings, Welcome list arrows lack
  hold-to-repeat, command-list/launcher/combo repeat not
  cleared on pointer cancel, real mouse/AT/Wayland/
  Windows/macOS DOC-20; decisions/glyph-halftone.

- Two more audit slices merged 2027-01-02 (merged head
  9a5c1867, targeted green `-j1` flock on merged head:
  engine describe_detail 1/0, ui hold_to_repeat 2/0; both
  fail-first): MOUSE/KEYBOARD `describe()` detail columns
  are event-first, reverse of file lines; copying them
  into a `.mcr` aborted the whole load (MOUSE) or loaded
  as key 0/KeyUp (KEYBOARD). Displayed forms now load
  and re-save canonical. Scrollbar/spinner hold-to-repeat
  (command list, launcher, combo, NumericUpDown) cleared
  only on pointer-up, so pointer cancel kept scrolling/
  stepping with no button held; cancel now clears like
  the multiline editor bar already did. Residuals:
  Welcome arrows click-only (no hold-to-repeat), other
  describe detail forms (FIND/IF PIXEL hex-only, MOVE
  WINDOW, WAIT FOR USER), real DOC-20;
  decisions/glyph-halftone.

- Two more audit slices merged 2027-01-02 (merged head
  07660fcd, targeted green `-j1` flock on merged head:
  engine macos_resolve_bare_name 4/0, ui alt_menu_mode
  1/0 Xvfb; both fail-first): the macOS `OPEN FILE`
  bare-name case-folding scan collected every entry of
  every application folder unbounded, so a stuffed
  user-writable `~/Applications` stalled playback; it
  now shares a 16384-entry budget, over-budget folders
  skipped whole. Holding Alt and clicking/wheeling
  still entered menu mode on Alt release; intervening
  pointer/wheel input now cancels the pending toggle
  (bare Alt and F10 latch unchanged). Residuals:
  macOS production closure not compile-verified on
  this Linux VM, Alt release mid-press / wheel over
  open dropdown panel, focus-loss pending, DOC-20;
  decisions/glyph-halftone.

- Two more audit slices merged 2027-01-02 (merged head
  1da98ec2, targeted green `-j1` flock on merged head:
  engine trailing_blank_displayed_columns_load 1/0, ui
  caption_button_press_does_not_survive_deactivation 1/0
  Xvfb; both fail-first): copying a displayed row pads
  short describe() output with blank columns, and DELAY /
  MOVE WINDOW / IF PIXEL COLOR / FIND IMAGE / IF IMAGE
  copies with those trailing blanks aborted the whole
  load; padded forms now load with defaults and re-save
  canonical, malformed neighbours still error. Caption
  buttons (min/max/close) kept their press latch across
  Alt+Tab, so a stale release after returning fired
  without a fresh press; deactivation now cancels the
  latch in main/launcher windows. Residuals: text-field
  commands absorb trailing blanks into text (ambiguous),
  modal-dialog caption buttons not yet wired to a
  deactivation funnel, strip/palette stale release, real
  Alt+Tab DOC-20; maintainer decisions, glyph/halftone
  oracle.

- Two more audit slices merged 2027-01-02 (merged head
  3b3474a1, targeted green `-j1` flock on merged head:
  engine trailing_blank_displayed_columns 2/0, ui
  palette_rail_press_does_not_survive_deactivation 1/0
  Xvfb; both fail-first): text commands copied from a
  displayed row (TYPE TEXT, MESSAGE BOX, SET/IF
  CLIPBOARD, caption/wait commands, OPEN FILE, RUN
  CSHARP) absorbed the padding blank columns into their
  payload on load and baked them in on re-save; padded
  forms now load the shown value and re-save canonical,
  canonical text containing separators or trailing spaces
  preserved. Palette-rail buttons kept their press latch
  across Alt+Tab, so a stale release inserted a command
  without a fresh press; deactivation now cancels the
  latch. Residuals: raw last-field text commands (blank
  columns indistinguishable from value text), FIND PIXEL /
  IF PIXEL FOUND hex-only padded rows, stale integration
  test pins, modal-dialog caption funnel, strip
  stale-release on no-activate windows, toolbar/menu-strip
  latch sibling, HotkeyControl modifier-only transient,
  real Alt+Tab DOC-20; maintainer decisions,
  glyph/halftone oracle.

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
2. Clean `target/` if it has grown again; never clean while cargo is
   running, and run only one cargo process at a time.
3. Pick the highest-priority open item above: maintainer decision,
   then real-machine verification, then VM-fixable residuals.
4. Verify with the relevant crate tests plus a real binary/Xvfb smoke
   for UI changes; commit small, push frequently.
5. Update this file as items close; delete it when nothing remains.
