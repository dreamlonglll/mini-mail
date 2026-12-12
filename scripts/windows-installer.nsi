; mini-mail Windows x64 NSIS 安装脚本（无管理员权限要求，按当前用户安装）
!include "MUI2.nsh"

!ifndef APP_VERSION
  !define APP_VERSION "0.1.0"
!endif
!ifndef EXE_PATH
  !define EXE_PATH "..\target\release\mini-mail.exe"
!endif
!ifndef OUT_FILE
  !define OUT_FILE "..\dist\mini-mail-${APP_VERSION}-windows-x64-setup.exe"
!endif

Name "mini-mail ${APP_VERSION}"
OutFile "${OUT_FILE}"
Unicode True
InstallDir "$LOCALAPPDATA\Programs\mini-mail"
InstallDirRegKey HKCU "Software\mini-mail" "InstallDir"
RequestExecutionLevel user
SetCompressor /SOLID lzma

!insertmacro MUI_PAGE_WELCOME
!insertmacro MUI_PAGE_DIRECTORY
!insertmacro MUI_PAGE_INSTFILES
!insertmacro MUI_PAGE_FINISH

!insertmacro MUI_UNPAGE_CONFIRM
!insertmacro MUI_UNPAGE_INSTFILES

!insertmacro MUI_LANGUAGE "SimpChinese"

Section "mini-mail" SecMain
  SetOutPath "$INSTDIR"
  File "/oname=mini-mail.exe" "${EXE_PATH}"

  WriteRegStr HKCU "Software\mini-mail" "InstallDir" "$INSTDIR"
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\mini-mail" "DisplayName" "mini-mail"
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\mini-mail" "DisplayVersion" "${APP_VERSION}"
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\mini-mail" "UninstallString" '"$INSTDIR\Uninstall.exe"'
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\mini-mail" "InstallLocation" "$INSTDIR"
  WriteRegDWORD HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\mini-mail" "NoModify" 1
  WriteRegDWORD HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\mini-mail" "NoRepair" 1

  CreateDirectory "$SMPROGRAMS\mini-mail"
  CreateShortcut "$SMPROGRAMS\mini-mail\mini-mail.lnk" "$INSTDIR\mini-mail.exe"
  CreateShortcut "$DESKTOP\mini-mail.lnk" "$INSTDIR\mini-mail.exe"

  WriteUninstaller "$INSTDIR\Uninstall.exe"
SectionEnd

Section "Uninstall"
  Delete "$DESKTOP\mini-mail.lnk"
  Delete "$SMPROGRAMS\mini-mail\mini-mail.lnk"
  RMDir "$SMPROGRAMS\mini-mail"
  Delete "$INSTDIR\mini-mail.exe"
  Delete "$INSTDIR\Uninstall.exe"
  RMDir "$INSTDIR"

  DeleteRegValue HKCU "Software\Microsoft\Windows\CurrentVersion\Run" "mini-mail"
  DeleteRegKey HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\mini-mail"
  DeleteRegKey HKCU "Software\mini-mail"
SectionEnd
