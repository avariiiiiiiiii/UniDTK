; UniDTK — Standalone NSIS installer (zero Tauri).
; Built by `udtk build` via `makensis.exe` from `toolchain\windows`.
; Installs per-machine into `C:\Program Files\UniDTK` and delegates PATH and
; Task Scheduler registration to `udtk.exe` via `hooks.nsh`.

Unicode true
SetCompressor /SOLID lzma
SetCompressorDictSize 64
RequestExecutionLevel admin

!ifndef REPO_ROOT
  !define REPO_ROOT "..\.."
!endif
!ifndef PRODUCT_VERSION
  !define PRODUCT_VERSION "0.1.0"
!endif
!ifndef OUT_FILE
  !define OUT_FILE "${REPO_ROOT}\target\windows\release\bundle\nsis\UniDTK_${PRODUCT_VERSION}_x64-setup.exe"
!endif

!define PRODUCT_NAME "UniDTK"
!define UNINST_KEY "Software\Microsoft\Windows\CurrentVersion\Uninstall\UniDTK"

Name "${PRODUCT_NAME}"
OutFile "${OUT_FILE}"
InstallDir "$PROGRAMFILES64\UniDTK"
InstallDirRegKey HKLM "${UNINST_KEY}" "InstallLocation"
ShowInstDetails show
ShowUnInstDetails show

!include "MUI2.nsh"
!include "x64.nsh"
!include "FileFunc.nsh"
!include "hooks.nsh"

!define MUI_ICON "${REPO_ROOT}\assets\app-icons\icon.ico"
!define MUI_UNICON "${REPO_ROOT}\assets\app-icons\icon.ico"

!insertmacro MUI_PAGE_DIRECTORY
!insertmacro MUI_PAGE_INSTFILES
!insertmacro MUI_UNPAGE_CONFIRM
!insertmacro MUI_UNPAGE_INSTFILES
!insertmacro MUI_LANGUAGE "English"

Function .onInit
  SetRegView 64
  SetShellVarContext all
FunctionEnd

Function un.onInit
  SetRegView 64
  SetShellVarContext all
FunctionEnd

Section "Install"
  SetOutPath "$INSTDIR"

  ; Stop running UniDTK processes and prune stale staged folders before copying.
  !insertmacro NSIS_HOOK_PREINSTALL

  ; Core native binaries and runtime DLLs.
  File "${REPO_ROOT}\target\windows\release\unidtk.exe"
  File "${REPO_ROOT}\target\windows\release\unidtk-desktop.exe"
  File "${REPO_ROOT}\target\windows\release\unidtk-tg-worker.exe"
  File "${REPO_ROOT}\target\windows\release\udtk.exe"
  File "${REPO_ROOT}\target\windows\release\vpn-helper.exe"
  File "/oname=unidtk-vpn-core.exe" "${REPO_ROOT}\opt\singbox\sing-box.exe"
  File "${REPO_ROOT}\opt\singbox\wintun.dll"
  File "${REPO_ROOT}\opt\tdlib-native\win32-x64\tdjson.dll"
  File "${REPO_ROOT}\opt\tdlib-native\win32-x64\libcrypto-3-x64.dll"
  File "${REPO_ROOT}\opt\tdlib-native\win32-x64\libssl-3-x64.dll"
  File "${REPO_ROOT}\opt\tdlib-native\win32-x64\z.dll"
  File "${REPO_ROOT}\assets\app-icons\icon.ico"

  ; Task Scheduler XML templates.
  SetOutPath "$INSTDIR\scheduler-tasks"
  File "${REPO_ROOT}\scheduler-tasks\*.xml"

  ; Module metadata/icons for all native widgets.
  SetOutPath "$INSTDIR\modules\clock"
  File "${REPO_ROOT}\modules\clock\metadata.json"
  File "${REPO_ROOT}\modules\clock\icon.svg"

  SetOutPath "$INSTDIR\modules\glyph-bar"
  File "${REPO_ROOT}\modules\glyph-bar\metadata.json"
  File "${REPO_ROOT}\modules\glyph-bar\icon.svg"

  SetOutPath "$INSTDIR\modules\micrographics"
  File "${REPO_ROOT}\modules\micrographics\metadata.json"
  File "${REPO_ROOT}\modules\micrographics\icon.svg"

  SetOutPath "$INSTDIR\modules\mp3-player"
  File "${REPO_ROOT}\modules\mp3-player\metadata.json"
  File "${REPO_ROOT}\modules\mp3-player\icon.svg"

  SetOutPath "$INSTDIR\modules\vpn"
  File "${REPO_ROOT}\modules\vpn\metadata.json"
  File "${REPO_ROOT}\modules\vpn\icon.svg"

  SetOutPath "$INSTDIR\modules\telegram"
  File "${REPO_ROOT}\modules\telegram\metadata.json"
  File "${REPO_ROOT}\modules\telegram\icon.svg"

  SetOutPath "$INSTDIR\modules\explorer"
  File "${REPO_ROOT}\modules\explorer\metadata.json"
  File "${REPO_ROOT}\modules\explorer\icon.svg"

  ; Project book (`udtk doc`).
  SetOutPath "$INSTDIR\book"
  File "${REPO_ROOT}\README.md"
  File "${REPO_ROOT}\AGENTS.md"
  SetOutPath "$INSTDIR\book\docs"
  File "${REPO_ROOT}\docs\SUMMARY.md"
  File "${REPO_ROOT}\docs\status.md"
  SetOutPath "$INSTDIR\book\docs\book"
  File /r "${REPO_ROOT}\docs\book\*.*"
  SetOutPath "$INSTDIR\book\docs\reference"
  File /r "${REPO_ROOT}\docs\reference\*.*"
  SetOutPath "$INSTDIR\book\docs\udtk"
  File /r "${REPO_ROOT}\docs\udtk\*.*"
  SetOutPath "$INSTDIR\book\docs\modules"
  File /r "${REPO_ROOT}\docs\modules\*.*"
  SetOutPath "$INSTDIR\book\docs\dev"
  File /r "${REPO_ROOT}\docs\dev\*.*"

  ; Uninstaller, Start Menu shortcut, and Add/Remove Programs metadata.
  SetOutPath "$INSTDIR"
  WriteUninstaller "$INSTDIR\uninstall.exe"
  CreateShortCut "$SMPROGRAMS\UniDTK.lnk" "$INSTDIR\unidtk.exe" "" "$INSTDIR\icon.ico" 0

  WriteRegStr HKLM "${UNINST_KEY}" "DisplayName" "${PRODUCT_NAME}"
  WriteRegStr HKLM "${UNINST_KEY}" "DisplayVersion" "${PRODUCT_VERSION}"
  WriteRegStr HKLM "${UNINST_KEY}" "Publisher" "UniDTK"
  WriteRegStr HKLM "${UNINST_KEY}" "InstallLocation" "$INSTDIR"
  WriteRegStr HKLM "${UNINST_KEY}" "UninstallString" '"$INSTDIR\uninstall.exe"'
  WriteRegStr HKLM "${UNINST_KEY}" "DisplayIcon" "$INSTDIR\icon.ico"
  WriteRegDWORD HKLM "${UNINST_KEY}" "NoModify" 1
  WriteRegDWORD HKLM "${UNINST_KEY}" "NoRepair" 1

  ; Ensure User PATH and register Windows scheduled tasks.
  !insertmacro NSIS_HOOK_POSTINSTALL

  ; Silent OTA upgrade passes `/RELAUNCH`: restart UniDTK unelevated via its
  ; registered logon task (falls back to direct launch if Task Scheduler denies).
  ${GetParameters} $R0
  ClearErrors
  ${GetOptions} $R0 "/RELAUNCH" $R1
  IfErrors uni_no_relaunch
    nsExec::ExecToStack 'schtasks /run /tn UniDTK'
    Pop $0
    Pop $1
  uni_no_relaunch:
SectionEnd

Section "Uninstall"
  !insertmacro NSIS_HOOK_PREUNINSTALL

  IfFileExists "$INSTDIR\udtk.exe" 0 uni_uninst_clean
    nsExec::ExecToStack '"$INSTDIR\udtk.exe" stop'
    Pop $0
    Pop $1
  uni_uninst_clean:

  Delete "$SMPROGRAMS\UniDTK.lnk"
  Delete "$INSTDIR\unidtk.exe"
  Delete "$INSTDIR\unidtk-desktop.exe"
  Delete "$INSTDIR\unidtk-tg-worker.exe"
  Delete "$INSTDIR\udtk.exe"
  Delete "$INSTDIR\vpn-helper.exe"
  Delete "$INSTDIR\unidtk-vpn-core.exe"
  Delete "$INSTDIR\unidtk-xray-core.exe"
  Delete "$INSTDIR\LICENSE.xray"
  Delete "$INSTDIR\wintun.dll"
  Delete "$INSTDIR\libmpv-2.dll"
  Delete "$INSTDIR\onnxruntime.dll"
  Delete "$INSTDIR\tdjson.dll"
  Delete "$INSTDIR\libcrypto-3-x64.dll"
  Delete "$INSTDIR\libssl-3-x64.dll"
  Delete "$INSTDIR\z.dll"
  Delete "$INSTDIR\ciadpi.exe"
  Delete "$INSTDIR\icon.ico"
  Delete "$INSTDIR\uninstall.exe"

  RMDir /r "$INSTDIR\modules"
  RMDir /r "$INSTDIR\fonts"
  RMDir /r "$INSTDIR\scheduler-tasks"
  RMDir /r "$INSTDIR\book"
  RMDir "$INSTDIR"

  DeleteRegKey HKLM "${UNINST_KEY}"
SectionEnd
