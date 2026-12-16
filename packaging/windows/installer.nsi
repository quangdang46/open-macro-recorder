; OpenMacroRecorder Windows installer (NSIS).
;
; Build it through scripts/package-windows.sh --installer, which
; stages the four executables first and passes every define below
; (version stamped from [workspace.package] in the root Cargo.toml,
; the single source of truth --version and About also report):
;
;   VERSION           display version, e.g. 1.2.3
;   VI_VERSION        four-part numeric form for VIProductVersion
;   STAGE_DIR         staging folder holding the exes + docs
;   OUT_FILE          installer .exe to write
;   ESTIMATED_SIZE_KB installed size for Add/Remove Programs
;   ICON_FILE         assets/recorder/app.ico
;
; makensis runs on Linux/macOS as well as Windows, so the installer
; can be assembled anywhere; actually installing, upgrading and
; uninstalling still needs a real Windows machine to verify, and
; the installer is unsigned (SmartScreen will warn) until a code
; signing certificate exists.
;
; Per-user install, deliberately: no administrator rights, matching
; the app itself (asInvoker manifest, settings and the .mcr
; association all live under the user profile / HKCU). Everything
; below writes HKCU only -- there is no per-machine mode.
; Upgrading is installing over the top: same default folder (or the
; previous custom folder, read back in .onInit), files overwritten,
; same uninstall registry key, user settings untouched.

Unicode True

!ifndef VERSION
  !error "VERSION not defined -- build via scripts/package-windows.sh --installer"
!endif
!ifndef VI_VERSION
  !error "VI_VERSION not defined -- build via scripts/package-windows.sh --installer"
!endif
!ifndef STAGE_DIR
  !error "STAGE_DIR not defined -- build via scripts/package-windows.sh --installer"
!endif
!ifndef OUT_FILE
  !error "OUT_FILE not defined -- build via scripts/package-windows.sh --installer"
!endif
!ifndef ESTIMATED_SIZE_KB
  !error "ESTIMATED_SIZE_KB not defined -- build via scripts/package-windows.sh --installer"
!endif
!ifndef ICON_FILE
  !error "ICON_FILE not defined -- build via scripts/package-windows.sh --installer"
!endif

!include "MUI2.nsh"
!include "LogicLib.nsh"
!include "x64.nsh"

Name "OpenMacroRecorder"
OutFile "${OUT_FILE}"
InstallDir "$LOCALAPPDATA\Programs\OpenMacroRecorder"
RequestExecutionLevel user
SetCompressor /SOLID lzma
ShowInstDetails show
ShowUninstDetails show

VIProductVersion "${VI_VERSION}"
VIAddVersionKey "ProductName" "OpenMacroRecorder"
VIAddVersionKey "CompanyName" "OpenMacroRecorder"
VIAddVersionKey "LegalCopyright" "Copyright (C) OpenMacroRecorder contributors"
VIAddVersionKey "FileDescription" "OpenMacroRecorder installer"
VIAddVersionKey "FileVersion" "${VI_VERSION}"
VIAddVersionKey "ProductVersion" "${VERSION}"

!define MUI_ICON "${ICON_FILE}"
!define MUI_UNICON "${ICON_FILE}"
!define MUI_ABORTWARNING
!define MUI_FINISHPAGE_RUN "$INSTDIR\openrecorder.exe"
!define MUI_FINISHPAGE_RUN_TEXT "Launch OpenMacroRecorder"

!insertmacro MUI_PAGE_WELCOME
!insertmacro MUI_PAGE_LICENSE "${STAGE_DIR}/LICENSE"
!insertmacro MUI_PAGE_COMPONENTS
!insertmacro MUI_PAGE_DIRECTORY
!insertmacro MUI_PAGE_INSTFILES
!insertmacro MUI_PAGE_FINISH

!insertmacro MUI_UNPAGE_CONFIRM
!insertmacro MUI_UNPAGE_INSTFILES

!insertmacro MUI_LANGUAGE "English"

Function .onInit
  SetShellVarContext current
  ; The shipped binaries are 64-bit; refuse a 32-bit Windows instead
  ; of installing exes that cannot start. SetRegView 64 so every
  ; HKCU write below lands in the same view the 64-bit app reads
  ; (this installer process itself is 32-bit).
  SetRegView 64
  ${IfNot} ${RunningX64}
    MessageBox MB_OK|MB_ICONSTOP \
      "OpenMacroRecorder requires 64-bit Windows." /SD IDOK
    Abort
  ${EndIf}
  ; Upgrade over a previous install in a custom folder: reuse its
  ; recorded location. An explicit /D= on the command line wins --
  ; it has already replaced $INSTDIR by the time .onInit runs, so
  ; only the untouched default is overridden here.
  ${If} $INSTDIR == "$LOCALAPPDATA\Programs\OpenMacroRecorder"
    ReadRegStr $0 HKCU \
      "Software\Microsoft\Windows\CurrentVersion\Uninstall\OpenMacroRecorder" \
      "InstallLocation"
    ${If} $0 != ""
      StrCpy $INSTDIR $0
    ${EndIf}
  ${EndIf}
FunctionEnd

Function un.onInit
  SetShellVarContext current
  SetRegView 64
FunctionEnd

Section "OpenMacroRecorder" SecMain
  SectionIn RO
  SetOutPath "$INSTDIR"
  ; Overwrite on upgrade; if the app is running and an exe is
  ; locked, NSIS surfaces its retry dialog rather than half-
  ; installing.
  SetOverwrite on
  ; The four exes must stay together: the recorder spawns the
  ; launcher sibling, and openrecorder-compile embeds the
  ; openrecorder-run sibling as its template.
  File "${STAGE_DIR}/openrecorder.exe"
  File "${STAGE_DIR}/openrecorder-launcher.exe"
  File "${STAGE_DIR}/openrecorder-compile.exe"
  File "${STAGE_DIR}/openrecorder-run.exe"
  File "${STAGE_DIR}/LICENSE"
  File "${STAGE_DIR}/NOTICE"
  File "${STAGE_DIR}/README.md"

  CreateDirectory "$SMPROGRAMS\OpenMacroRecorder"
  CreateShortCut "$SMPROGRAMS\OpenMacroRecorder\OpenMacroRecorder.lnk" \
    "$INSTDIR\openrecorder.exe" "" "$INSTDIR\openrecorder.exe" 0
  CreateShortCut "$SMPROGRAMS\OpenMacroRecorder\Uninstall OpenMacroRecorder.lnk" \
    "$INSTDIR\Uninstall.exe" "" "$INSTDIR\Uninstall.exe" 0

  WriteUninstaller "$INSTDIR\Uninstall.exe"

  ; Add/Remove Programs entry (per-user, so it shows for this user
  ; only). NoModify/NoRepair: there is no modify/repair mode.
  WriteRegStr HKCU \
    "Software\Microsoft\Windows\CurrentVersion\Uninstall\OpenMacroRecorder" \
    "DisplayName" "OpenMacroRecorder"
  WriteRegStr HKCU \
    "Software\Microsoft\Windows\CurrentVersion\Uninstall\OpenMacroRecorder" \
    "DisplayVersion" "${VERSION}"
  WriteRegStr HKCU \
    "Software\Microsoft\Windows\CurrentVersion\Uninstall\OpenMacroRecorder" \
    "Publisher" "OpenMacroRecorder"
  WriteRegStr HKCU \
    "Software\Microsoft\Windows\CurrentVersion\Uninstall\OpenMacroRecorder" \
    "DisplayIcon" "$INSTDIR\openrecorder.exe,0"
  WriteRegStr HKCU \
    "Software\Microsoft\Windows\CurrentVersion\Uninstall\OpenMacroRecorder" \
    "InstallLocation" "$INSTDIR"
  WriteRegStr HKCU \
    "Software\Microsoft\Windows\CurrentVersion\Uninstall\OpenMacroRecorder" \
    "UninstallString" '"$INSTDIR\Uninstall.exe"'
  WriteRegStr HKCU \
    "Software\Microsoft\Windows\CurrentVersion\Uninstall\OpenMacroRecorder" \
    "QuietUninstallString" '"$INSTDIR\Uninstall.exe" /S'
  WriteRegDWORD HKCU \
    "Software\Microsoft\Windows\CurrentVersion\Uninstall\OpenMacroRecorder" \
    "EstimatedSize" ${ESTIMATED_SIZE_KB}
  WriteRegDWORD HKCU \
    "Software\Microsoft\Windows\CurrentVersion\Uninstall\OpenMacroRecorder" \
    "NoModify" 1
  WriteRegDWORD HKCU \
    "Software\Microsoft\Windows\CurrentVersion\Uninstall\OpenMacroRecorder" \
    "NoRepair" 1

  ; .mcr association, same HKCU keys and prog id the app registers
  ; itself on launch (crates/app/src/file_assoc.rs), so double-
  ; clicking a macro works before first launch too. There is no
  ; opt-out checkbox: the app re-registers on launch regardless,
  ; so one would promise a choice it cannot keep. The exe path is
  ; quoted here so install folders containing spaces work.
  WriteRegStr HKCU "Software\Classes\.mcr" "" "OpenMacroRecorder"
  WriteRegStr HKCU "Software\Classes\OpenMacroRecorder" "" \
    "OpenMacroRecorder macro"
  WriteRegStr HKCU "Software\Classes\OpenMacroRecorder\DefaultIcon" "" \
    '"$INSTDIR\openrecorder.exe",0'
  WriteRegStr HKCU \
    "Software\Classes\OpenMacroRecorder\shell\open\command" "" \
    '"$INSTDIR\openrecorder.exe" "%1"'
  ; SHCNE_ASSOCCHANGED: tell Explorer the association changed.
  System::Call 'Shell32::SHChangeNotify(i 0x08000000, i 0, i 0, i 0)'
SectionEnd

Section /o "Desktop shortcut" SecDesktop
  CreateShortCut "$DESKTOP\OpenMacroRecorder.lnk" \
    "$INSTDIR\openrecorder.exe" "" "$INSTDIR\openrecorder.exe" 0
SectionEnd

!insertmacro MUI_FUNCTION_DESCRIPTION_BEGIN
  !insertmacro MUI_DESCRIPTION_TEXT ${SecMain} \
    "The recorder, launcher, compiler and runner, a Start Menu shortcut, and the .mcr file association. Installed for the current user only; no administrator rights needed."
  !insertmacro MUI_DESCRIPTION_TEXT ${SecDesktop} \
    "Also put an OpenMacroRecorder shortcut on the desktop."
!insertmacro MUI_FUNCTION_DESCRIPTION_END

Section "Uninstall"
  Delete "$INSTDIR\openrecorder.exe"
  Delete "$INSTDIR\openrecorder-launcher.exe"
  Delete "$INSTDIR\openrecorder-compile.exe"
  Delete "$INSTDIR\openrecorder-run.exe"
  Delete "$INSTDIR\LICENSE"
  Delete "$INSTDIR\NOTICE"
  Delete "$INSTDIR\README.md"
  Delete "$INSTDIR\Uninstall.exe"

  Delete "$SMPROGRAMS\OpenMacroRecorder\OpenMacroRecorder.lnk"
  Delete "$SMPROGRAMS\OpenMacroRecorder\Uninstall OpenMacroRecorder.lnk"
  RMDir "$SMPROGRAMS\OpenMacroRecorder"
  Delete "$DESKTOP\OpenMacroRecorder.lnk"

  DeleteRegKey HKCU \
    "Software\Microsoft\Windows\CurrentVersion\Uninstall\OpenMacroRecorder"
  ; Drop the association only while it still points at this prog
  ; id -- if another program has claimed .mcr since, its
  ; registration is not ours to delete. The prog id key itself is
  ; ours either way.
  ReadRegStr $0 HKCU "Software\Classes\.mcr" ""
  ${If} $0 == "OpenMacroRecorder"
    DeleteRegValue HKCU "Software\Classes\.mcr" ""
  ${EndIf}
  DeleteRegKey HKCU "Software\Classes\OpenMacroRecorder"
  System::Call 'Shell32::SHChangeNotify(i 0x08000000, i 0, i 0, i 0)'

  ; Non-recursive on purpose: anything the user kept in the install
  ; folder survives, as do their settings and macros under their
  ; profile (this uninstaller never touches those).
  RMDir "$INSTDIR"
SectionEnd
