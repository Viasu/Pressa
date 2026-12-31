; Pressa Windows Installer (per-user NSIS 3.x script - no UAC required)
Unicode True
!include "MUI2.nsh"
!include "LogicLib.nsh"
!include "FileFunc.nsh"

!ifndef APP_VERSION
  !define APP_VERSION "0.1.0"
!endif
!ifndef OUT_FILE
  !define OUT_FILE "..\target\release\Pressa-v${APP_VERSION}-windows-x64-setup.exe"
!endif
!ifndef BIN_DIR
  !define BIN_DIR "..\target\release"
!endif

!define APP_NAME "Pressa"
!define APP_DISPLAY "Pressa"
!define APP_EXE "pinezip.exe"
!define UNINSTALL_REG "Software\Microsoft\Windows\CurrentVersion\Uninstall\PineZip"

Name "${APP_DISPLAY} ${APP_VERSION}"
OutFile "${OUT_FILE}"
InstallDir "$LOCALAPPDATA\Programs\PineZip"
InstallDirRegKey HKCU "${UNINSTALL_REG}" "InstallLocation"
RequestExecutionLevel user
SetCompressor /SOLID lzma

!define MUI_ICON "..\modern\PineZip.ico"
!define MUI_UNICON "..\modern\PineZip.ico"
!define MUI_ABORTWARNING
!define MUI_FINISHPAGE_RUN "$INSTDIR\${APP_EXE}"
!define MUI_FINISHPAGE_RUN_TEXT "Launch ${APP_DISPLAY}"

!insertmacro MUI_PAGE_WELCOME
!insertmacro MUI_PAGE_COMPONENTS
!insertmacro MUI_PAGE_DIRECTORY
!insertmacro MUI_PAGE_INSTFILES
!insertmacro MUI_PAGE_FINISH

!insertmacro MUI_UNPAGE_CONFIRM
!insertmacro MUI_UNPAGE_INSTFILES

!insertmacro MUI_LANGUAGE "English"

Section "!${APP_NAME} (Core Application)" SecCore
  SectionIn RO

  SetOutPath "$INSTDIR"
  File "${BIN_DIR}\pinezip.exe"
  File "${BIN_DIR}\bz.exe"
  File "${BIN_DIR}\pinezip-reader.exe"
  File "${BIN_DIR}\pinezip-sfx.exe"

!if /FileExists "${BIN_DIR}\PineZipShell.dll"
  ; Explorer may still keep the previous shell DLL mapped; rename before replacing.
  IfFileExists "$INSTDIR\PineZipShell.dll" 0 +3
    Delete "$INSTDIR\PineZipShell.dll.old"
    Rename "$INSTDIR\PineZipShell.dll" "$INSTDIR\PineZipShell.dll.old"
  File "${BIN_DIR}\PineZipShell.dll"
!endif
  File "..\README.md"

  ; Remove only known legacy PineZip shortcuts after payload install.
  Delete "$SMPROGRAMS\PineZip\PineZip.lnk"
  Delete "$SMPROGRAMS\PineZip\松果压缩 PineZip.lnk"
  Delete "$SMPROGRAMS\PineZip\Uninstall PineZip.lnk"
  RMDir "$SMPROGRAMS\PineZip"

  CreateDirectory "$SMPROGRAMS\${APP_NAME}"
  Delete "$SMPROGRAMS\${APP_NAME}\${APP_NAME}.lnk"
  CreateShortCut "$SMPROGRAMS\${APP_NAME}\${APP_NAME}.lnk" "$INSTDIR\${APP_EXE}" "" "$INSTDIR\${APP_EXE}" 0
  CreateShortCut "$SMPROGRAMS\${APP_NAME}\Uninstall ${APP_NAME}.lnk" "$INSTDIR\Uninstall.exe"

  System::Call 'shell32::SHChangeNotify(i 0x08000000, i 0, p 0, p 0)'
  nsExec::ExecToLog 'ie4uinit.exe -show'

  WriteUninstaller "$INSTDIR\Uninstall.exe"
  WriteRegStr HKCU "${UNINSTALL_REG}" "DisplayName" "${APP_DISPLAY}"
  WriteRegStr HKCU "${UNINSTALL_REG}" "DisplayVersion" "${APP_VERSION}"
  WriteRegStr HKCU "${UNINSTALL_REG}" "Publisher" "Pressa"
  WriteRegStr HKCU "${UNINSTALL_REG}" "DisplayIcon" "$INSTDIR\${APP_EXE},0"
  WriteRegStr HKCU "${UNINSTALL_REG}" "InstallLocation" "$INSTDIR"
  WriteRegStr HKCU "${UNINSTALL_REG}" "UninstallString" '"$INSTDIR\Uninstall.exe"'
  WriteRegDWORD HKCU "${UNINSTALL_REG}" "NoModify" 1
  WriteRegDWORD HKCU "${UNINSTALL_REG}" "NoRepair" 1

  ${GetSize} "$INSTDIR" "/S=0K" $0 $1 $2
  IntFmt $0 "0x%08X" $0
  WriteRegDWORD HKCU "${UNINSTALL_REG}" "EstimatedSize" "$0"
SectionEnd

Section "Classic Explorer Context Menu" SecContext
  nsExec::ExecToLog '"$INSTDIR\bz.exe" shell install'
  System::Call 'shell32::SHChangeNotify(i 0x08000000, i 0, p 0, p 0)'
SectionEnd

LangString DESC_SecCore ${LANG_ENGLISH} "Installs Pressa Desktop, CLI, isolated reader, and self-extractor template."
LangString DESC_SecContext ${LANG_ENGLISH} "Registers the per-user classic Explorer context menu and Open With integration."

!insertmacro MUI_FUNCTION_DESCRIPTION_BEGIN
  !insertmacro MUI_DESCRIPTION_TEXT ${SecCore} $(DESC_SecCore)
  !insertmacro MUI_DESCRIPTION_TEXT ${SecContext} $(DESC_SecContext)
!insertmacro MUI_FUNCTION_DESCRIPTION_END

Section "Uninstall"
  nsExec::ExecToLog '"$INSTDIR\bz.exe" shell uninstall'
  System::Call 'shell32::SHChangeNotify(i 0x08000000, i 0, p 0, p 0)'

  Delete "$SMPROGRAMS\${APP_NAME}\${APP_NAME}.lnk"
  Delete "$SMPROGRAMS\${APP_NAME}\Uninstall ${APP_NAME}.lnk"
  RMDir "$SMPROGRAMS\${APP_NAME}"
  Delete "$SMPROGRAMS\PineZip\PineZip.lnk"
  Delete "$SMPROGRAMS\PineZip\松果压缩 PineZip.lnk"
  Delete "$SMPROGRAMS\PineZip\Uninstall PineZip.lnk"
  RMDir "$SMPROGRAMS\PineZip"

  Delete "$INSTDIR\pinezip.exe"
  Delete "$INSTDIR\bz.exe"
  Delete "$INSTDIR\pinezip-reader.exe"
  Delete "$INSTDIR\pinezip-sfx.exe"
  Delete /REBOOTOK "$INSTDIR\PineZipShell.dll"
  Delete /REBOOTOK "$INSTDIR\PineZipShell.dll.old"
  Delete "$INSTDIR\README.md"
  Delete "$INSTDIR\Uninstall.exe"
  RMDir "$INSTDIR"

  DeleteRegKey HKCU "${UNINSTALL_REG}"
SectionEnd
