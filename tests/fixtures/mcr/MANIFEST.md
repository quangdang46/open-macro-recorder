# .mcr fixture corpus

Fixtures for the OpenMacroRecorder `.mcr` text format, derived from the
analysis at `/Users/tranquangdang21/Projects/the reference notes`
(`reference/MacroRecorder/MacroRecorder/MacroCommand.cs` —
`CreateFromCommandString`, `ReadCommandsFromFile` — and the flat
`reference/MacroRecorder/MacroRecorder/*Command.cs` `ToString()`
writers). Older the reference design citations were historical; that tree was
removed 2026-11-29.

## Global format rules (apply to every file)

- One command per line. Lines are **not trimmed** before parsing; only
  `Trim() == ""` lines are skipped (`ReadCommandsFromFile`). Payload
  fields keep their padding; the command keyword tolerates case and
  padding variants (below).
- Field separator is the literal string `" : "` (space-colon-space).
- A trailing `" :"` (space-colon at end of line) is stripped before splitting.
- Optional delay prefix `"<int> : "` prepends a `DelayCommand` when the int
  is > 0, and the prefix is consumed **even when the int is 0 or negative**
  (command still parses, no delay emitted). If the remainder is exactly
  `DELAY` the line is consumed entirely (`"500 : DELAY"` == `"DELAY : 500"`,
  `"0 : DELAY"` produces nothing).
- Command names match up to ASCII case and padding (`mouse`, `MOUSE`,
  ` goto : top`, `ENDIF ` trailing space, `exit  loop`); the canonical
  spelling is what re-saves. Unknown names still parse to null.
- Bare keywords matched before field split: `BREAKPOINT`, `ENDIF`, `ELSE`,
  `ENDREPEAT`, `EXIT LOOP`, `CLEAR CLIPBOARD`, `PAUSE PLAYBACK`, `PASTE`,
  `WAIT FOR CURSOR`. `LABEL`/`COMMENT` are prefix matches using
  `Substring(8)`/`Substring(10)` — no separator required, and a bare `LABEL`
  or `COMMENT` throws (index out of range).
- Unescape order for text payloads (`MESSAGE BOX`, `TYPE TEXT`,
  `SET CLIPBOARD`, `IF MESSAGE`, `IF CLIPBOARD EQUALS`):
  `{#crlf#}` -> CRLF first, then ` :: ` -> ` : `. `RUN CSHARP` unescapes
  **only** `{#crlf#}`; ` :: ` survives literally. Window/process titles are
  symmetric `Replace(" : ", " :: ")` on write / `Replace(" :: ", " : ")` on
  read (not the full Unescape — `{#crlf#}` is not special there).
- Coordinate prefixes: `R` = relative to foreground window, `C` = relative
  to current mouse position, applied to X and assumed on Y (`Mouse`,
  `IF PIXEL COLOR EQUALS`). `IF PIXEL COLOR EQUALS` only recognises `R`,
  not `C` — `C10` fails `int.Parse`.
- `FIND PIXEL` / `IF PIXEL FOUND` rect field order on disk is
  `T : L : B : R` (parsed into `Rect(left, top, right, bottom)`).
- `FIND IMAGE` / `IF IMAGE` payload is base64 BMP; search region is
  `L;T;W;H` (semicolon separated, width/height not right/bottom).
- `MOVE WINDOW` rect fields are `L : T : W : H`; `StateCode` is the mapped
  value (file 0/1/2 maps to State normal/max/min via the property setter).
- Compiled-EXE files append a trailer line
  `abortkey=N;abortkeymod=N;pausekey=N;pausekeymod=N;hideplaybox=0|1;blockinput=0|1`
  after the last command; it parses to null (unknown command).

## Files

### `01-delays.mcr` — DELAY command and `<int> : ` delay prefix
- `DELAY : 500`, `DELAY : 0` (zero delay still a command).
- `DELAY : 250 : 1 : 100` randomize form (`randomize flag : ms`);
  `DELAY : 1000 : 0 : 0` flag 0 still requires the 4th field to parse.
- Delay prefixes: `100 : Mouse ...`, `250 : Keyboard ...` produce a
  `DelayCommand(100/250)` + the command. (Line 5 previously read
  `100 : MOUSE : ...` — the uppercase keyword matched nothing, so only
  the delay was emitted; fixed to `Mouse` for the intended coverage. The
  case-mismatch behaviour itself is probed by `MOUSE :` in
  `16-malformed-edge.mcr` and by `100 : NOT A REAL COMMAND` below.)
- `500 : DELAY` -> single `DelayCommand(500)`; `0 : DELAY` and `-5 : DELAY`
  -> **no commands at all** (prefix consumed, `DELAY` remainder skipped).
- `0 : TYPE TEXT : ...` -> no delay but command still parses (prefix strip
  is unconditional once `int.TryParse` succeeds).
- `100 : NOT A REAL COMMAND` -> `DelayCommand(100)` is still emitted even
  though the command itself is unknown (quirk: delay added before parse).
- `DELAY : 500 :` -> trailing `" :"` stripped, parses as `DELAY : 500`.

### `02-mouse.mcr` — `Mouse` command
- All `MouseEventCodes`: Left/Right/Middle ButtonDown/Up, `Move`, `Click`,
  `RightClick`, `Wheel` (+/- delta), `HorizontalWheel`.
- Coordinate prefixes `R` and `C` on both axes, negative coords.
- Optional trailing fields: `UseCurrentPositionIgnoreXY` (`... : 1 : 0`)
  and `RandomizeCoordinatesBy`.
- Truncated forms: `Mouse : 640 : 480 : Click` (3 fields after event name
  omitted) parses; `Mouse : 1 : 2 : Wheel : 4 : 0 : 0 : 7` has a spurious
  8th field which is ignored.
- `WheelDelta` (`array[4]`) is read ONLY when the event resolves to `Wheel`
  (`MacroCommand.cs:210-213` reference) — `HorizontalWheel : 2` parses but
  stores/serializes `0`, and a non-numeric delta on any other event is
  ignored. The `R`/`C` prefix is read from X only; when present, Y loses
  its first char blindly (`ys.Substring(1)`), so `Mouse : R10 : 20 : ...`
  parses Y as `0` while `Mouse : 10 : R20 : ...` is an `int.Parse` error.
- Event names go through `Enum.Parse`: numeric strings resolve to
  discriminants (`512` -> `Move`, `-1` -> `Click`, undefined values like
  `999` serialize back as the number); only unknown NAMES fall back to
  `LeftButtonDown`.

### `03-keyboard.mcr` — `Keyboard` command
- Key names across the `GetCodeByKey` table: letters, digits `D0`-`D9`,
  function keys `F1`-`F24` (incl. `F13`), numpad, modifiers, nav keys,
  punctuation operators (`Multiply`/`Divide`).
- Event names: `KeyPress`, `KeyDown`, `KeyUp`, `SystemKeyDown` (maps to
  KeyDown; anything else falls through to KeyUp).
- `KeyCode200` numeric fallback; `none` (code 0 round-trip); unknown key
  name -> code 0.

### `04-text-clipboard.mcr` — text/clipboard family
- `TYPE TEXT`, `TYPE DATE`, `TYPE ENVIRONMENT`.
- `SET CLIPBOARD` with prompt flag + prompt text, empty prompt text.
- `IF CLIPBOARD EQUALS` compare types: `0` Equals, `1` Contains,
  `2` GreaterThan, `3` Empty.
- `INCREMENT CLIPBOARD` positive/negative, `CLEAR CLIPBOARD`, `PASTE`,
  `WAIT FOR CURSOR`.
- `SET CLIPBOARD` parse runs the FULL unescape (`{#crlf#}` -> CRLF, then
  ` :: ` -> ` : `) but `ToString` writes the text raw — a payload whose
  unescaped text contains `" : "` (line 12) is NOT serialize-idempotent,
  exactly like the C# original.

### `05-messages.mcr` — `MESSAGE BOX` / `IF MESSAGE`
- Plain, `{#crlf#}` multiline and ` :: ` escaped-colon payloads.

### `06-files-urls.mcr` — files, URLs, shell, misc
- `OPEN WEBSITE`, `OPEN FILE` (empty args ` :  : 0`, args + admin flag).
- `IF FILE EXISTS` (incl. wildcard pattern), `DELETE FILE`, `COPY FILE`.
- `PLAY MACRO` (referenced files intentionally do not exist — parser
  fixture only; collection-level inlining with `#extN` suffixes is a
  separate concern).
- `RASCONNECT`, `SHUTDOWN : 1-4`.

### `07-windows-processes.mcr` — window/process family
- `WAIT FOR` (appear/disappear, timeout, regex flag) with ` :: `-escaped
  titles containing literal ` : `.
- `CLOSE WINDOW`, `SWITCH TO WINDOW`, `IF WINDOW EXISTS`,
  `IF WINDOW IN FOCUS`, `WAIT FOR PROCESS`, `IF PROCESS EXISTS`.
- `MOVE WINDOW` (`L:T:W:H` rect + StateCode 0/1/2).

### `08-wait-for-user.mcr` — `WAIT FOR USER`
- Hotkey wait (`anything=0`: key code + HotkeyModifiers bitmask parsed).
- Wait-for-anything (`anything=1`): key/modifier fields are present but
  **not parsed** (defaults kept).
- Timeout field (`PauseInMilliseconds`), including 0 = wait forever.

### `09-control-flow.mcr` — REPEAT/IF structure
- `REPEAT` full 7-field form (count, prompt flag, clipboard flag,
  prompt text, random flag, random upper limit) and minimal forms.
- Nested `REPEAT`, `IF ITERATION EQUALS` (equals + MOD variants),
  `ELSE`/`ENDIF`, `EXIT LOOP`, `ENDREPEAT`.
- Bare `BREAKPOINT`, `PAUSE PLAYBACK`.

### `10-labels-goto.mcr` — labels, comments, jumps
- `LABEL : name` / `COMMENT : text` prefix form, `GOTO : name` pairs
  (forward and backward).
- Prefix quirk: `LABEL`/`COMMENT` are `StartsWith`+`Substring` matches, so
  `LABEL:no_space` / `COMMENT:no_space` still parse (the char at the
  substring boundary is eaten — e.g. `LABEL :x` -> label `x`,
  `LABEL:x` -> label loses its first character). `GOTO` is **not** a
  prefix match, but its field separator tolerates hand-authored
  spellings: `GOTO:no_space` / `GOTO :no_space` load as a GOTO to
  `no_space` instead of parsing to null.
- `COMMENT` text is NOT unescaped (`{#crlf#}`/` :: ` stay literal).

### `11-pixel-screen.mcr` — pixel commands
- `FIND PIXEL` / `IF PIXEL FOUND`: color (decimal uint), foreground-only
  flag, search-in-rect flag, rect in `T:L:B:R` file order.
- `IF PIXEL COLOR EQUALS`: absolute and `R`-relative coords, NOT-equals.

### `12-image-screen.mcr` — image commands
- `FIND IMAGE` / `IF IMAGE` with a real base64-encoded 2x2 24bpp BMP
  (`Qk1G...`), foreground flag, similarity, `L;T;W;H` region and empty
  region (` : ` trailing empty field).

### `13-run-csharp.mcr` — `RUN CSHARP`
- `{#crlf#}` line breaks inside code.
- ` :: ` inside code/comments must survive unescape (only `{#crlf#}` is
  unescaped for this command).
- Single-line payload variant.

### `14-escapes.mcr` — escape edge cases
- `{#crlf#}`, ` :: `, both combined, repeated escapes, escape-only
  payloads (`TYPE TEXT : {#crlf#}`), whitespace/colon edge payloads.
- Trailing `" :"` strip interaction.
- `SET CLIPBOARD` lines 6 and 12 unescape to text containing `" : "`;
  `to_line` emits it raw, so those two lines do not round-trip
  (spec-faithful — see `04-text-clipboard.mcr`).

### `15-compiled-exe-trailer.mcr` — compiled EXE trailer
- Normal commands followed by the
  `abortkey=81;abortkeymod=2;pausekey=80;pausekeymod=2;hideplaybox=0;blockinput=1`
  trailer line (defaults: abort=Q/Ctrl, pause=P/Ctrl). Trailer must parse
  to null / be handled by the compiled-macro loader, not the command
  parser.

### `16-malformed-edge.mcr` — malformed / edge inputs
Expected outcomes per line (C# reference behaviour in brackets):

| Line(s) | Expected |
|---|---|
| empty, whitespace-only, tab-only lines | skipped |
| `BOGUS COMMAND : ...`, `UNKNOWNKEYWORD` | null (unknown) |
| `mouse :`, `MOUSE :` | **valid** — keyword case variant, canonical `Mouse` |
| leading space / tab before `Keyboard` | **valid** — keyword padding tolerated |
| `ENDIF :`, `ELSE :` | null — bare-keyword check runs **before** trailing-`" :"` strip, and `ENDIF`/`ELSE` have no `array[0]` case |
| `DELAY` (bare) | error — `array[1]` missing (`int.Parse`) |
| `LABEL`, `COMMENT`, `GOTO` bare | error — `Substring(8/10)` / `array[1]` out of range |
| `Mouse : 1 : 2 : Wheel` | error — wheel delta `array[4]` missing |
| `Mouse : 1 : 2 : BogusEvent : 0 : 0 : 0` | **valid** — unknown event name falls back to `LeftButtonDown` |
| `DELAY : abc`, `REPEAT : x ...`, `DELAY : 500 : 0`, `DELAY : 50 : 1` | error — `int.Parse` failures / missing `array[3]` |
| `FIND PIXEL : ... : 1 : 2 : 3` (7 fields) | error — rect needs `array[7]` |
| `IF PIXEL COLOR EQUALS : C10 : ...` | error — `C` prefix unsupported (only `R`), `int.Parse("C10")` throws |
| `IF PIXEL COLOR EQUALS : 10 : 20 : notanumber : 0` | error — colour `uint.Parse` |
| `WAIT FOR USER : 88 : 3 : 0` | **valid** — minimal 4-field form, hotkey parsed |
| `SET CLIPBOARD : text : 0` | **valid** — prompt flag only, empty prompt text |
| `100 : NOT A REAL COMMAND` | `DelayCommand(100)` only (delay emitted, command null) |
| `99999999999999999999 : DELAY` | null — prefix `int.TryParse` overflows so no strip; whole line unknown |

### `17-kitchen-sink.mcr` — combined macro
One file exercising ~40 command types: labels/comments, delays (plain +
prefix), mouse (Move/Click), keyboard chords, escaped TYPE TEXT/SET
CLIPBOARD/IF CLIPBOARD, MESSAGE BOX/IF MESSAGE, clipboard ops, OPEN
WEBSITE/FILE, window/process wait+exists+focus+move+close, pixel find/check,
REPEAT+IF ITERATION, GOTO loops, TYPE DATE/ENVIRONMENT, INCREMENT CLIPBOARD,
WAIT FOR USER, PAUSE PLAYBACK, BREAKPOINT, PLAY MACRO, SHUTDOWN.

### `18-recorded-sample.mcr` — typical recorded macro
Hand-written realistic recording (delays + mouse move/click + key
presses), plus the `DELAY : 20000 / COMMENT : compatibility / DELAY : 20000`
sequence.

### `19-verify-test.mcr` — real-world sample
Real-world sample originally copied from `a real-world sample macro`
(the only real `.mcr` found on disk; that tree was removed 2026-11-29 —
kept here as a corpus fixture).

### `20-edge-fields.mcr` — field-value edge cases (all valid)
Per-line expectations (24 lines -> 25 commands):

| Line | Expected |
|---|---|
| `Mouse : 1 : 2 : 512 : 0 : 0 : 0` | `Move` — numeric event name resolves to discriminant 512 |
| `Mouse : 3 : 4 : -1 : 0 : 0 : 0` | `Click` — discriminant -1 |
| `Mouse : 5 : 6 : 999 : 0 : 0 : 0` | `Other(999)` — undefined discriminant; `to_line` re-emits `999` |
| `Mouse : R10 : 20 : Click : 0 : 0 : 0` | `R` prefix read from X only; Y loses its first char blindly -> y = `0` (`ys.Substring(1)` on `"20"`) |
| ` 250 : DELAY : 10` (leading space) | `DelayCommand(250)` + `DelayCommand(10)` — the `<int> : ` prefix is found and `int.TryParse(" 250")` succeeds BEFORE any command-name matching, so leading whitespace does not block the prefix |
| `DELAY : -50` | negative delay parses fine (only the `<int> : ` PREFIX path requires `> 0` to emit) |
| `DELAY : 5 : 0 : 999` | randomize flag `0` still requires/parses `array[3]`; `to_line` drops the rand field because `randomize` is false |
| `WAIT FOR USER : x : y : 1 : 0` | `anything=1` -> key/modifier fields are present but NOT parsed (`x`/`y` would fail `int.Parse` otherwise); defaults 88/Alt+Ctrl kept |
| `WAIT FOR : t : appear` | minimal tail — missing `array[3]`/`array[4]` leave ms=0/regex=false inside the C# try |
| `WAIT FOR : t : appear : -5000 : 0` | `Math.Abs(-5000)` = 5000 stored |
| `REPEAT : 5 : 0 : 0 : p : 1` | 6 fields -> `array.Length > 6` guard fails, random flag/upper NOT read; `prompt_text` = `p` |
| `IF PIXEL COLOR EQUALS : R10 : 20 : 255 : 0` | `R` prefix: Y `"20"` -> `Substring(1)` -> `0`; relative_coordinates = true |
| `IF PIXEL COLOR EQUALS : 10 : 20 : 255 : 1` | absolute coords, not_equals = 1 |
| `OPEN FILE : app.exe` | only `array[1]` required; arguments default `""`, admin flag false |
| `SET CLIPBOARD : text` | prompt flag/prompt text optional; `prompt_text` keeps the constructor default |
| `IF CLIPBOARD EQUALS : x : 1` | `array[2]` present -> not_equals; missing `array[3]` leaves compare_type = Equals |
| `SHUTDOWN : 0` / `SHUTDOWN : 99` | raw `int.Parse` discriminant — out-of-range values parse and are inert at playback |
| `MOVE WINDOW : X : 0 : 9 : 0 : 0 : 100 : 100` | StateCode `9` -> `set_state_code` maps anything not 1/2 to Normal(0); rect `L:T:W:H` = 0:0:100:100 |
| `IF WINDOW EXISTS : a :: b : 1` | ` :: ` unescapes to caption `a : b`, regex = 1 — **non-idempotent**: `IfWindowExistsCommand.ToString` writes the caption RAW (no ` :: ` re-escape, unlike `IF WINDOW IN FOCUS`), so re-parse sees caption `a` + stray field `b`. See `NON_IDEMPOTENT_FIXTURES` in `corpus_roundtrip.rs`. |
| `GOTO : my label` | label with a space |
| `Keyboard : A : BogusEvent` | unknown event name -> `KeyUp` (only `KeyDown`/`SystemKeyDown`/`KeyPress` recognised) |
| `Keyboard : Back : KeyPress` | named key + KeyPress |
| `Keyboard : a : KeyPress` | lowercase `a` is not in `GetCodeByKey` -> code 0 -> `to_line` emits `none` (round-trips to 0) |

### `21-edge-errors.mcr` — lines that must abort the file parse
`DELAY : 1` parses, then the FIRST error aborts the whole-file parse at
line 2. Each line is also covered individually via `parse_commands` in
`malformed_lines_behave_per_manifest`:

| Line | Expected error |
|---|---|
| `FIND IMAGE : Qk1G : 0` | `Qk1G` is valid base64 (3 bytes `BM\x1A`) but not a decodable image — `FindImageCommand` ctor has no try/catch, `image::load_from_memory` fails -> ParseError |
| `IF IMAGE : Qk1G : 1` | same payload failure via `IfImageCommand::try_from_base64` |
| `Keyboard : SystemKeyUp` | only 2 fields — `array[2]` (event name) missing -> ParseError |
| `Mouse : 10 : R20 : Click : 0 : 0 : 0` | `R`/`C` prefix is read from X only; Y `R20` hits `int.Parse` -> ParseError |
| `500 : DELAY :` | `<int> : ` prefix consumed first, leaving remainder `DELAY :`; the trailing-`" :"` strip inside `CreateFromCommandString` reduces it to bare `DELAY` -> `array[1]` missing -> ParseError |


## Command-type coverage checklist

All 48 parser command types appear in valid serialized form:

`DELAY`, `Mouse`, `Keyboard`, `OPEN WEBSITE`, `TYPE TEXT`, `TYPE DATE`,
`TYPE ENVIRONMENT`, `SET CLIPBOARD`, `IF CLIPBOARD EQUALS`,
`INCREMENT CLIPBOARD`, `CLEAR CLIPBOARD`, `PASTE`, `WAIT FOR CURSOR`,
`MESSAGE BOX`, `IF MESSAGE`, `OPEN FILE`, `IF FILE EXISTS`, `DELETE FILE`,
`COPY FILE`, `PLAY MACRO`, `RASCONNECT`, `SHUTDOWN`, `WAIT FOR`,
`WAIT FOR PROCESS`, `WAIT FOR USER`, `CLOSE WINDOW`, `SWITCH TO WINDOW`,
`IF WINDOW EXISTS`, `IF WINDOW IN FOCUS`, `IF PROCESS EXISTS`, `MOVE WINDOW`,
`REPEAT`, `ENDREPEAT`, `EXIT LOOP`, `IF ITERATION EQUALS`, `ELSE`, `ENDIF`,
`BREAKPOINT`, `PAUSE PLAYBACK`, `LABEL`, `COMMENT`, `GOTO`, `FIND PIXEL`,
`IF PIXEL FOUND`, `IF PIXEL COLOR EQUALS`, `FIND IMAGE`, `IF IMAGE`,
`RUN CSHARP`.

## Fixtures 22-37 — per-command-family edge corpus (wave expansion)

61 fixtures added covering every command family's field edges, escapes,
flow nesting, and realistic macro flows. All parse cleanly and round-trip
through both serializers (verified by `corpus_roundtrip.rs`, whose valid
count is now derived from the directory rather than hardcoded).

| Series | Coverage |
|---|---|
| `22-wait-window-*` | `WAIT FOR` timeout tail (abs/overflow/non-numeric ms discards BOTH tail fields inside the C# try; `appear` is case-sensitive), caption escapes, `WAIT FOR PROCESS` name matching, `WAIT FOR CURSOR` bare-only quirk, `WAIT FOR USER` modifier matrix + `anything=1` skip-parse. Two null-producing lines document keyword quirks (`WAIT FOR CURSOR : 1`, `WAIT FOR WINDOW` is not an on-disk token). |
| `23-wait-for-*` | Additional WAIT FOR CURSOR/USER/WINDOW/PROCESS edge variants. |
| `24-if-pixel-*` | `IF PIXEL FOUND` / `IF PIXEL COLOR EQUALS` / `FIND PIXEL` rect (T:L:B:R), flags, `R`/`C` coord prefixes. |
| `25-if-image-*` | `IF IMAGE` / `FIND IMAGE` field edges and payload quirks (valid base64 BMP payloads). |
| `26-flow-nest-*` | `REPEAT`/`IF`/`GOTO`/`LABEL` nesting, random repeat, depth edges. |
| `27-type-formats-*` | `TYPE DATE` single-char standard + custom formats, `TYPE ENVIRONMENT` app/env modes and literal edges. |
| `28-keyboard-*` | `Keyboard` chords, event names, keycodes, named keys. |
| `29-mouse-*` | `Mouse` coords/events/recorded/wheel field edges. |
| `30-file-cmds-*` | `OPEN FILE`, `IF FILE EXISTS`, `DELETE FILE`, `COPY FILE`, `RUN CSHARP`. |
| `31-process-cmds-*` | `WAIT FOR PROCESS`, `IF PROCESS EXISTS` name/regex/wildcard edges. |
| `32-window-cmds-*` | `CLOSE WINDOW`, `SWITCH TO WINDOW`, `MOVE WINDOW`, `IF WINDOW *` families. |
| `33-playmacro-*` | `PLAY MACRO` basic/child/edge/parent nesting (plain `.mcr` pair). |
| `34-delay-prefix-*` | `<int> : ` prefix values, whitespace, quirks across command types. |
| `35-escapes-*` | `{#crlf#}` / ` :: ` escapes in text payloads, clipboard/C# payloads, window titles, and raw (non-unescaped) fields (`COMMENT`, `LABEL`, `GOTO`, `TYPE DATE`, `TYPE ENVIRONMENT`, `OPEN WEBSITE`, `DELETE FILE`, `COPY FILE`, `RASCONNECT`). |
| `36-field-edge-*` | Empty-middle, numeric, trailing, and value edge fields across commands. |
| `37-realworld-*` | Realistic end-to-end macro flows (daily report, file backup, game macro, login form, notepad note). |
| `38-case-keywords` | Keyword case sweep — lowercase/mixed-case keyword variants parse to the canonical commands (24 commands; only `wait for cursor : 1`, a bare keyword with fields, is skipped). |
| `39-label-comment-collisions` | `LABEL`/`COMMENT` `StartsWith` prefix collisions (`LABELS`/`LABELED`/`COMMENTED`/`COMMENTS`, missing-separator `LABEL:`), lowercase `label`/`comment` parsing as `LABEL`/`COMMENT`, and `GOTO:ok` loading via the hand-authored separator spelling. |
| `40-bare-keyword-suffixes` | Bare keywords with ` :` suffixes/colons parse to nothing (bare match precedes the `" :"` strip); valid bare and field forms alongside, including `TYPE TEXT:x` via the hand-authored separator spelling. |
| `41-repeat-minimal` | `REPEAT` short field forms — prompt/clipboard flags zero the count in the setters; `IF ITERATION EQUALS` mod-flag field. |
| `42-empty-middle-payloads` | `X :  : y` empty-middle fields store `""` across file/window/clipboard/flow commands (`SHUTDOWN` excluded — empty int field is a parse error). |
| `43-wait-for-user-flags` | `WAIT FOR USER` non-`"1"` `anything` values (`yes`/`true`/empty/`0`) fall through to key/modifier parsing; timeout `-1` is `Math.Abs`'d at parse. |
| `44-vpn-shutdown-cmds` | Isolated `RASCONNECT`/`SHUTDOWN` lines: VPN names with spaces and a raw ` :: ` field (RASCONNECT does NOT unescape — name arrives verbatim at `connect_vpn`), and `SHUTDOWN : 1/2/3` mapping to host codes 1/2/0 (file discriminant != `ShutdownSystem` code). |
| `45-utf8-bom` | UTF-8 BOM (`EF BB BF`) + `LABEL : bom` / `DELAY : 5`. Decoded via `read_text_csharp` (`File.OpenText` BOM sniff) in the corpus test helpers — `fs::read_to_string` would leave a U+FEFF that breaks the `LABEL` prefix match. |
| `46-utf16le-bom` | UTF-16LE with BOM (`FF FE`), CRLF newlines: `LABEL : utf16` / `DELAY : 7` / `TYPE TEXT : hi`. Not valid UTF-8 — requires the `read_text_csharp` decode path. |
| `47-lone-cr` | Old-Mac line endings: `LABEL : cr` / `DELAY : 3` / `COMMENT : old mac style` separated by lone `\r` only (`StreamReader.ReadLine` treats `\r` as a terminator; `csharp_lines` mirrors it). |
| `48-prefix-sign-edge` | `<int> : ` delay-prefix notation edges: `1e3 : DELAY` produces nothing (`int.TryParse` rejects scientific notation -> whole line unknown); `+5 : DELAY : 10` -> `DelayCommand(5)` + `DelayCommand(10)`; `-0 : DELAY : 10` -> `DelayCommand(10)` only (`-0` == 0, prefix consumed without emitting a delay). 3 commands total. |
| `49-utf16be-bom` | UTF-16BE with BOM (`FE FF`), CRLF: `LABEL : utf16be` / `DELAY : 7` / `TYPE TEXT : hi`. Exercises the big-endian `decode_utf16` arm of `decode_stream_reader`. 3 commands. |
| `50-utf32le-bom` | UTF-32LE with BOM (`FF FE 00 00`): `LABEL : utf32le` / `DELAY : 9` / `TYPE TEXT : hi`. Critical sniff-order case — the UTF-32LE BOM prefixes the UTF-16LE BOM, so UTF-32 must be checked first. 3 commands. |
| `51-utf32be-bom` | UTF-32BE with BOM (`00 00 FE FF`): `LABEL : utf32be` / `DELAY : 9` / `TYPE TEXT : hi`. 3 commands. |
| `52-utf16le-no-bom` | UTF-16LE bytes WITHOUT a BOM. `File.OpenText` does not sniff it -> UTF-8 lossy decode: NUL bytes are valid UTF-8, embedded `0x0D`/`0x0A` still split lines, every line is unknown -> `parse_commands` returns `Ok([])`. Special-cased as `EMPTY_OK_FIXTURES` in `corpus_roundtrip.rs` (cannot join the non-empty sweeps). |
| `53-invalid-utf8` | UTF-8 no BOM with invalid byte sequences ONLY inside string payloads (`TYPE TEXT : caf<0xC3> bad <0xFF><0xFE> seq`): lossy decode -> U+FFFD inside `Text`, still parses and round-trips stably. 3 commands. |
| `55-label-goto-colon-space` | LABEL/`" : "`/GOTO asymmetries + exact-length prefix boundaries: `LABEL : pair : name` keeps `" : "` in the name (unreachable — `GOTO : pair : name` addresses only `pair`); `LABEL1234` (len 9 -> Substring(8) = `"4"`) and `COMMENT123` (len 10 -> empty text) are valid; `GOTO : ` (one trailing space) -> empty label `""` (vs `GOTO :` which errors). 7 commands. |
| `56-trailing-colon-quirks` | Single `" :"` strip + `::` non-escape: `TYPE TEXT : hi ::` keeps literal `hi ::` (`::` lacks the surrounding spaces of `" :: "`); `SET CLIPBOARD : note ::` same; `MESSAGE BOX : a ::: b` fully literal; `LABEL : tail ::` keeps raw tail. 5 commands, round-trip stable. |
| `57-raw-fields-more` | Non-unescaped raw fields keep `::` literal: `PLAY MACRO` Filename, `OPEN FILE` Filename+Arguments, `REPEAT` PromptText, `SET CLIPBOARD` PromptText, `GOTO`/`LABEL` names. Note the C# setter quirks surface in `to_line`: `REPEAT : 2 : 1 : ...` emits `REPEAT : 0 : ...` (prompt flag setter zeroes the count) and `SET CLIPBOARD : t : 1 : ...` emits empty text (enabling `PromptForValue` clears `Text`) — both re-parse to the same signature. 8 commands. |
| `58-alt-keywords-null` | The reference binary's alternate display names are NOT parseable keywords: `END IF`, `END REPEAT`, `OPEN URL` (with and without fields) all yield null. Anchors `REPEAT`/`ENDREPEAT`/`DELAY` -> 3 commands. |
| `59-parse-error-edges` | ABORT fixture — 27 of its 29 lines independently produce `ParseError` (the bare `RUN CSHARP` name-only displayed row loads with empty code, and the `0xFF` hex-colour spelling loads as that colour) (missing `array[N]` outside try blocks, `uint.Parse`/`int.Parse` failures, `R`/`C`/double coordinate prefixes -> `int.Parse("")`/`int.Parse("C10")`, `Math.Abs(int.MinValue)` OverflowException in `WAIT FOR USER` outside try, i32 delay overflow, trailing `" : :"`/`" ::"` strip leftovers -> `int.Parse("100 :")`/`int.Parse("100 ::")`, embedded `KeyCode` -> `Substring(7)` misalignment). File aborts at line 1; per-line coverage in `mcr_parse.rs::parse_error_edge_lines_all_error`. |
| `60-nonidempotent-trailing-colon` | `TYPE TEXT : hi : :` -> single `" :"` strip leaves text `hi :`; `to_line` re-escapes `" : "` but cannot repair a trailing `" :"`, so it emits `TYPE TEXT : hi :` which re-parses (strip) to `hi` — genuinely non-idempotent, spec-faithful. In `NON_IDEMPOTENT_FIXTURES`; `unstable_payload_indices` flags it via the new `to_line().ends_with(" :")` check. 2 commands. |
| `61-wait-for-partial-tail` | Partial try-block tails: 4-field `WAIT FOR`/`WAIT FOR PROCESS` (`... : appear : 5000` with no regex field) keeps `ms=5000` — `array[3]` assigns before the missing `array[4]` throws inside the same try; bad-ms `notanint` discards BOTH fields (ms=0, regex=false); minimal 1-field caption forms for `CLOSE WINDOW`/`SWITCH TO WINDOW`/`IF WINDOW EXISTS`/`IF WINDOW IN FOCUS`/`IF PROCESS EXISTS` (regex try swallows missing `array[2]`). 8 commands. |

## Fixtures 70-83 — W4 adversarial fuzz corpus (audit/fixtures-proposals)

26 byte-exact fixtures materialized from `audit/fixtures-proposals/`
(proposals 70-83, the W4 `.mcr` fuzz battery). Nearly all are **ABORT**
fixtures — they abort `parse_commands` at their first bad line and are
covered by per-line/entry-point tests in `crates/engine/tests/fuzz_fixtures.rs`
(NOT the whole-corpus sweeps). Expectations that depend on .NET runtime
semantics (linguistic comparison, `Enum.Parse`, GDI+ decode leniency,
`StreamReader` sniffing, native-digit parsing) are VERIFY-pending — the
tests pin the PORT's actual behaviour, not reference-confirmed outcomes.

| Fixture | Quirk exercised | Category |
|---|---|---|
| `70-fuzz-culture-ignorable` | U+00AD soft hyphen / U+2060 / U+00A0 inside keyword, delay-prefix, separator and `KeyCode`/`R10` positions — ordinal vs linguistic `StartsWith`/`IndexOf`/`EndsWith`. Aborts line 9 (`int.Parse` on `\u{ad}R10`). | ABORT (VERIFY) |
| `71-fuzz-enumparse-events` | `Mouse` event-name battery: whitespace-padded names, numeric discriminants (`522`, `+522`, `0522`, `0x204`, `5.0`, `-1`, `-2`), case variants, comma lists, u64 overflow; each emitted with `: 0` tail and bare (bare `Wheel` exposes the `array[4]` read -> abort line 2). | ABORT (VERIFY) |
| `72-fuzz-image-payloads` | `FIND IMAGE`/`IF IMAGE` payload battery: real PNG/BMP/GIF/JPEG/TIFF/ICO decode + re-encode to canonical BMP; synthetic EMF/WMF headers; truncated/corrupt/invalid-base64/whitespace-only payloads; raw `\x0b` inside payload (only space/tab/CR/LF ignored). Aborts line 1 (field arity). | ABORT (VERIFY) |
| `73-fuzz-multiline-crlf` | CRLF file through BOTH entries: file entry yields 23 commands; `parse_multiline` passes raw `Split('\n')` segments (trailing `\r` kept, matching the reference `ReadCommandsFromMultilineString`) so payload fields keep their `\r`, but the keyword match treats it as padding and the 9 bare-keyword lines parse too -> 23 commands. | VALID (23 file / 23 multiline) |
| `74-fuzz-encoding-boms` | UTF-8 BOM + `DELAY`/`Mouse` -> 2 commands via `read_text_csharp`. | VALID (2 cmds) |
| `74-fuzz-encoding-boms-invalid-utf8.bin` | Invalid UTF-8 battery (overlong, surrogate-in-UTF-8, truncated, 5-byte, `F8`, `FF`, >U+10FFFF) -> 15 U+FFFD; aborts line 3 (`DELAY : 7<FFFD>`). `.bin` — not scanned by corpus sweeps; dedicated test only. | ABORT (VERIFY) |
| `74-fuzz-encoding-boms-lone-surrogate` | UTF-16LE BOM with lone surrogates -> U+FFFD at both ends; only `Mouse` survives -> 1 command. | VALID (1 cmd) |
| `74-fuzz-encoding-boms-ufeff-mid` | Mid-file UTF-8 BOM at a line start is stripped at decode (data-loss rescue) -> both `DELAY` lines parse -> 2 commands. | VALID (2 cmds) |
| `74-fuzz-encoding-boms-utf16-nul-first` | `FF FE 00 00` UTF-32LE-misdetected trap -> CJK garbage -> 0 commands. | EMPTY_OK |
| `74-fuzz-encoding-boms-utf16-odd-tail` | UTF-16LE BOM + odd trailing byte -> lone tail byte dropped at decode -> 2 commands. | VALID (2 cmds) |
| `74-fuzz-encoding-boms-utf16be-nobom` / `-utf16le-nobom` / `-utf32le-nobom` | UTF-16/32 bytes WITHOUT BOM -> `File.OpenText` does not sniff -> NUL-riddled UTF-8 -> every line unknown -> 0 commands. | EMPTY_OK x3 |
| `74-fuzz-encoding-boms-utf16be` / `-utf16le` / `-utf32be` / `-utf32le` | BOM'd UTF-16BE/LE + UTF-32BE/LE -> decode to `DELAY : 5`/`Mouse` -> 2 commands each. | VALID (2 cmds x4) |
| `75-fuzz-int-forms` | `int.Parse`/`uint.Parse`/`int.TryParse` forms: signs, whitespace, i32/u32 boundaries, double signs, fullwidth `５`/Arabic-Indic `٥` digits (VERIFY — .NET accepts native digits), embedded VT/FF, delay-prefix TryParse edges, `Math.Abs(int.MinValue)` split (swallowed in WAIT FOR/WTP, fatal in WAIT FOR USER). Aborts line 9 (`++5`). | ABORT (VERIFY) |
| `76-fuzz-field-counts` | Generated matrix: 37 field keywords x 0-8 empty-string fields + targeted tails (`DELAY : 5 : 1` len-3, REPEAT len-6/7, FIND PIXEL/IF PIXEL FOUND partial rects, WAIT FOR* swallowed tails, IF CLIPBOARD EQUALS sequential try, MOVE WINDOW len-7, region `L;T;W;H` parts). Per-line: 214 parse / 144 abort / 0 skip (bare FIND IMAGE / IF IMAGE / RUN CSHARP name-only rows load with empty payloads); file aborts line 1. | ABORT |
| `77-fuzz-coord-prefixes` | `R`/`C`/`RR`/`RC`/`r`/`R+5`/`R 5`/non-BMP X prefixes x Y variants; blind `ys.Substring(1)` (`R10 : 20` -> Y=0, `R10 : 5` -> `int.Parse("")`); `IF PIXEL COLOR EQUALS` lines all abort on hex `FF0000` (decimal `uint.Parse` — masks its coord matrix). 12 Mouse lines parse / 128 abort; file aborts line 1. | ABORT |
| `78-fuzz-separators` | Exact `" : "` separator battery: double/missing/tab/NBSP/fullwidth separators, `GOTO :` vs `GOTO : ` asymmetry, exotic-whitespace-only lines (NBSP/U+200B/U+2007/U+3000/U+0085/U+2028/U+2029), embedded NUL/VT/FF. Aborts line 8 (`GOTO :`). Paste entry (`parse_command_string_auto` on `line.trim()`) covered separately — trims leading space, no delay prefix, `GOTO : ` paste-aborts. | ABORT |
| `79-fuzz-escapes` | Per-family unescape battery: `{#crlf#}`/` :: ` in TYPE TEXT/SET CLIPBOARD/IF CLIPBOARD/IF MESSAGE vs title/csharp/raw LABEL/COMMENT/GOTO fields; malformed/case/nested escapes; `a  ::  b` non-match; LABEL-vs-GOTO `" : "` payload asymmetry. | VALID (33 cmds) |
| `80-fuzz-keywords` | Bare-keyword suffix matrix (`ENDIF `, `ENDIF :`, `ENDIF ::`, lowercase, `PASTEBOARD`, `EXIT LOOPHOLE`…) + `LABEL`/`COMMENT` `Substring(8)`/`(10)` offset boundary lengths (len<8/10 abort; `LABEL😀` non-BMP VERIFY) + delay-prefix+LABEL forms + bare field keywords. 36 parse / 15 skip / 14 abort (padded/lowercase bare keywords parse; colon/suffix forms still skip; bare FIND IMAGE / IF IMAGE / RUN CSHARP name-only rows load); file aborts line 26. | ABORT (VERIFY) |
| `81-fuzz-unknowns` | Unknown-line handling: Rust skip vs C# null->NRE whole-file divergence; `abortkey=Esc` trailer, empty `fields[0]`, CJK keyword, embedded NUL, over-long Mouse tail. 15 lines skip / 8 abort / 1 blank; file aborts line 11. | ABORT |
| `82-fuzz-huge` | Pathological sizes (~3.8MB, 100 008 lines): 10k-separator GOTO/Mouse, 1MB LABEL, 1MB FIND IMAGE base64 (aborts line 4 — decode fails before the 100k `DELAY : 1` tail), alternating delay prefixes, 50k non-BMP LABEL chars, 500KB TYPE TEXT. `parse_commands_lossy` keeps the first 3 commands. | ABORT |
| `83-fuzz-roundtrip` | `to_line`->parse identity battery: ` :: `/`{#crlf#}` escape round-trips, MOVE WINDOW `StateCode` swap (-1/3/99 -> 0), REPEAT setter ordering (prompt flag zeroes count), numeric mouse discriminants (999/-3 -> `Other(n)`, 526 -> HorizontalWheel), negative/wrapping rects (masked — `FF0000` hex color aborts first, line 22). | ABORT |

## Fixtures 84-85 — dedicated WAIT FOR window corpus (audit T7)

Two fixtures closing the thinnest canonical-command coverage gap
(`WAIT FOR` had only scattered lines across the `22-*` series). Both
parse cleanly, round-trip through both serializers, and are played to
completion in `playback_fixtures.rs` (scripted `window_exists` answers +
tick driver) with parse/serialize pins in `wait_for_window.rs`.

| Fixture | Coverage | Commands |
|---|---|---|
| `84-wait-for-window-match` | Caption/match forms: plain titles, regex titles (`.*notepad.*`, `^calc\.exe$`, `[A-Z].* - Document`), invalid-regex caption (`RegexThatNeverCompiles[` — C# `new Regex` catch -> `WindowExists` false), `Ext.Like` wildcard title (`*wild?card*`), ` :: ` title escapes (`My Doc :: Title`, `a :: b :: c` -> captions `My Doc : Title`, `a : b : c`), partial tail (`WAIT FOR : MissingTail : appear` -> ms=0, regex=false), `<int> : ` delay prefix. All waits finite-or-satisfied so playback completes under `window_exists=true`. | 13 |
| `85-wait-for-window-modes` | Appear/disappear modes + timeout parameter: `disappear : 0` (timeout-0 = infinite but satisfied), `appear : 5000` finite, case-quirk flags (`Appear`/`PRESENT`/`gone` — reference `array[2] == "appear"` is ordinal -> all parse as `disappear`), regex disappear, `Math.Abs`'d negative ms (`-250` -> 250), partial tails (`appear : 250` keeps ms, drops regex; bare `gone` -> disappear + defaults), delay prefix. Completes under `window_exists=false` + tick driver. | 11 |

## Fixtures 86-93 — W10 flag/extreme-value corpus (audit/w10-fixtures-gap.md)

Eight VALID fixtures closing the residual parameter-extreme gaps: every
boolean field in the parser is `== "1"` (or `== "appear"` /
sequential-try), so non-`"1"` discriminants must store `false` while
still consuming their field positionally. All parse cleanly and
round-trip through both serializers (auto-covered by the corpus sweeps;
command counts pinned in `corpus_roundtrip.rs`).

| Fixture | Coverage | Commands |
|---|---|---|
| `86-non1-flag-values` | One line per `== "1"` flag site with `"yes"`/`"2"`/`"-1"` discriminants: `DELAY` randomize, `REPEAT` prompt/clipboard/random flags, `SET CLIPBOARD` prompt flag, `IF CLIPBOARD EQUALS` not_equals+compare_type, `WAIT FOR USER` anything, `IF WINDOW EXISTS`/`IF WINDOW IN FOCUS`/`IF PROCESS EXISTS`/`CLOSE WINDOW`/`SWITCH TO WINDOW`/`MOVE WINDOW` regex flags, `IF ITERATION EQUALS` mod_flag, `Mouse` UseCurrentPositionIgnoreXY + RandomizeCoordinatesBy, `OPEN FILE` admin flag, `FIND PIXEL`/`IF PIXEL FOUND`/`IF PIXEL COLOR EQUALS` flags, `FIND IMAGE`/`IF IMAGE` position/fg flags, `WAIT FOR` regex tail. All store `false`; `to_line` re-emits canonical `0`/`1` so signatures are stable. | 25 |
| `87-clipboard-compare-type-oob` | `IF CLIPBOARD EQUALS` compare_type discriminants outside 0-3 (`9`, `-1`, `yes`, `01`, `2x`) all hit the `_ => Equals` arm; `contains` derives only from exact `"1"`; not_equals likewise. `t : yes : 1` pins non-`"1"` not_equals + real Contains. | 9 |
| `88-repeat-extremes-valid` | `REPEAT` extremes in a VALID file (previously `REPEAT : -3` existed only inside abort fixture 83, unreachable): negative `repeat_count` (`-5`, `-2147483648`), `0`, `i32::MAX`; random flag `1` with upper limits `-1`/`0`/`i32::MAX`/`5` (the random setter zeroes the count — `to_line` emits `REPEAT : 0 : ...`); prompt+clipboard flags both `1` with junk random flag `yes` + upper `-9`; `IF ITERATION EQUALS` at `-1`/`i32::MAX`. | 24 |
| `89-increment-delay-waituser-extremes` | `INCREMENT CLIPBOARD` positive `i32::MAX`/`-2147483647`; `DELAY` randomize flag `1` with negative rand_ms and i32-extreme ms (`-1 : 1 : 2147483647`, `-2147483648 : 1 : -2147483648`) plus non-`"1"` flag `yes`/`2` still consuming `array[3]`; `WAIT FOR USER` modifier bitmask walk — defined bits singly+combos (1/4/5/7/8/12) and undefined high bits (16/32/64/100/255/4096) stored verbatim as raw `HotkeyModifiers(int)`, key `0`, and i32-min modifier paired with key `-1`. | 21 |
| `90-image-similarity-region-edges` | `FIND IMAGE`/`IF IMAGE` similarity at `i32::MAX`/`i32::MIN`; `L;T;W;H` region edges that PARSE: 5-part region (`1;2;3;4;5` — `rect_wh` reads only parts 0-3, extra ignored), zero `0;0;0;0`, negative W/H (`-5;-5;-10;-20`), wrapping `2147483647;0;2147483647;0`. (Malformed part counts `1;2`, `1;;3;4`, `;1;2;3` ABORT — already covered per-line in `76-fuzz-field-counts.mcr`.) Inverted `T:L:B:R` pixel rects (`300:400:100:200` -> `Rect(400,300,200,100)`, left>right/top>bottom survives) in `FIND PIXEL`/`IF PIXEL FOUND`; `MOVE WINDOW` zero `W=0`/`H=0` rect and non-`"1"` regex flag in a valid file. | 12 |
| `91-run-csharp-degenerate` | `RUN CSHARP` degenerate payloads: empty (`RUN CSHARP : ` -> `csharp_code=""`), `{#crlf#}`-only (-> `"\r\n"`), ` :: `-only (stays literal — only `{#crlf#}` unescapes for this command), whitespace-only (`"   "`), mixed escapes, and `<int> : ` delay prefix on an empty payload. (A bare `RUN CSHARP` with no `" : "` separator is NOT skipped — the field matcher fires and `array[1]` is missing, aborting the file like bare `DELAY`; verified by the corpus sweep.) | 8 |
| `92-open-file-args-split` | `OPEN FILE` empty filename/args fields vs `42-empty-middle` (which used mid-fields), quoted/shell-metachar arguments, admin flag `"yes"`/`"1"`/`"0"`; `COPY FILE`/`DELETE FILE` empty endpoint fields; `OPEN WEBSITE` raw `::` in the URL (no unescape — `https://./?q=::r` arrives verbatim). | 9 |
| `93-if-window-flag-discriminants` | Remaining `== "1"` sites not in 86: `IF ITERATION EQUALS` mod_flag (`2`/`-1`/`01`), `IF WINDOW EXISTS`/`IF WINDOW IN FOCUS`/`IF PROCESS EXISTS` regex flags, `WAIT FOR`/`WAIT FOR PROCESS` regex tail + `Math.Abs`'d negative ms, `CLOSE WINDOW`/`SWITCH TO WINDOW`/`MOVE WINDOW` flags, `IF PIXEL FOUND` fg/rect flags — all non-`"1"` -> false. ` :: ` title escapes coexist with junk flag values on the escape-on-write commands (`CLOSE WINDOW`, `SWITCH TO WINDOW`, `MOVE WINDOW`, `IF PROCESS EXISTS`); `IF WINDOW EXISTS` deliberately gets a plain caption because its `to_line` writes the name RAW (non-idempotent — see `NON_IDEMPOTENT_FIXTURES`). | 13 |

Intentionally skipped from the audit's top-10: proposal 95
(`95-type-text-separator-payloads`) — its `SET CLIPBOARD`/`IF CLIPBOARD
EQUALS` payloads unescape ` :: ` to a literal `" : "` that `to_line`
emits raw, which would force the fixture into `NON_IDEMPOTENT_FIXTURES`
(a test-code list the bead asked to avoid touching); the `TYPE TEXT`/
`MESSAGE BOX`/`IF MESSAGE`/`LABEL`/`GOTO` escape asymmetries it targets
are already pinned by `35-escapes-*`, `56-trailing-colon-quirks`,
`79-fuzz-escapes` and `83-fuzz-roundtrip`. Audit proposals 89+93 were
merged into `89-increment-delay-waituser-extremes.mcr`.
