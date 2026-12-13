; Mini-Mail Windows x64 NSIS 安装器（release.yml 的 Windows 线与本地 package-windows.ps1 共用）。
; 注意：本文件必须保留 UTF-8 BOM（EF BB BF），否则 NSIS 3 的 makensis 在未传 /INPUTCHARSET UTF8 时
; 会按编译机系统 ANSI 代码页解析脚本，导致自定义中文 LangString 乱码。
;
; 参考 mini-term 的安装器工程设计，并针对 mini-mail 托盘常驻特性适配：
; - 用户级安装（RequestExecutionLevel user，无 UAC），默认目录 $LOCALAPPDATA\Mini-Mail，
;   通过 InstallDirRegKey 读回既有 InstallLocation，支持原地升级。
; - 升级走「先卸载旧版、再铺新文件」：.onInit 识别旧版并告知用户，在安装页先优雅关闭运行中实例、
;   调用旧卸载器（带 /S /UPGRADE _?=$OldInstallDir），再部署新文件。用户邮件库与加密凭据位于
;   Roaming AppData（%APPDATA%\mini-mail），卸载器永不触碰。
; - 精准清场（CloseRunning）：仅关闭安装目录（及旧安装目录）下运行的 mini-mail.exe，绝不误杀
;   target\debug 下的开发实例或便携副本。由于 mini-mail 支持最小化到托盘，先尝试 `--quit`
;   通知单实例优雅落盘退出与 CloseMainWindow，等待最多 5 秒后再兜底强杀。
; - 桌面快捷方式可选（SecDesktop）：全新安装默认勾选；升级时依据旧桌面快捷方式是否在场沿用选择。
; - 真卸载（非 /UPGRADE）移除开机自启注册表项与在线更新缓存目录（%LOCALAPPDATA%\mini-mail\updates）；
;   升级（/UPGRADE）保留开机自启（且若更改了安装目录则同步更新启动命令路径）并保留更新缓存
;   （新安装器可能正从 updates 目录运行）。
; - 在线更新静默重启：带 `/S /LAUNCH` 时，安装成功后在 `.onInstSuccess` 自动拉起新版 mini-mail.exe。
;
; 编译期必须通过 /D 传入（路径均为绝对路径）：
;   VERSION      完整语义版本（如 0.1.0、0.2.0-beta.1，写入注册表 DisplayVersion）
;   VERSION_NUM  纯数字四段（如 0.1.0.0，VIProductVersion 只接受四段数字）
;   SOURCE_DIR   构建产物目录（含 mini-mail.exe）
;   ICON_FILE    安装器图标（resources\icon.ico）
;   OUT_FILE     输出 setup.exe 路径

Unicode true
!include "MUI2.nsh"
!include "FileFunc.nsh"
!include "LogicLib.nsh"
!include "Sections.nsh"
!include "x64.nsh"

!ifndef VERSION
  !error "makensis 需要 /DVERSION=<semver>"
!endif
!ifndef VERSION_NUM
  !error "makensis 需要 /DVERSION_NUM=<x.y.z.w>"
!endif
!ifndef SOURCE_DIR
  !error "makensis 需要 /DSOURCE_DIR=<target\release 绝对路径>"
!endif
!ifndef ICON_FILE
  !error "makensis 需要 /DICON_FILE=<icon.ico 绝对路径>"
!endif
!ifndef OUT_FILE
  !error "makensis 需要 /DOUT_FILE=<setup.exe 输出路径>"
!endif

!define PRODUCT_NAME "Mini-Mail"
!define EXE_NAME "mini-mail.exe"
!define UNINST_KEY "Software\Microsoft\Windows\CurrentVersion\Uninstall\${PRODUCT_NAME}"
; 兼容早期草稿脚本写过的旧卸载键，避免本地测试装过旧版后在「已安装的应用」留下双条目。
!define LEGACY_UNINST_KEY "Software\Microsoft\Windows\CurrentVersion\Uninstall\mini-mail"
!define RUN_KEY "Software\Microsoft\Windows\CurrentVersion\Run"
!define RUN_VALUE "mini-mail"
; 在线更新缓存目录（Local AppData，与 crates/mini-mail/src/updater.rs 同源；邮件数据在 Roaming 下不碰）。
!define UPDATES_DIR "$LOCALAPPDATA\mini-mail\updates"

Var OldUninstaller
Var OldInstallDir
Var OldVersion
Var UninstStatus
Var KillDirs
Var IsUpgrade

Name "${PRODUCT_NAME}"
OutFile "${OUT_FILE}"
RequestExecutionLevel user
InstallDir "$LOCALAPPDATA\${PRODUCT_NAME}"
InstallDirRegKey HKCU "${UNINST_KEY}" "InstallLocation"
SetCompressor /SOLID lzma
ManifestDPIAware true

VIProductVersion "${VERSION_NUM}"
VIAddVersionKey /LANG=1033 "ProductName" "${PRODUCT_NAME}"
VIAddVersionKey /LANG=1033 "ProductVersion" "${VERSION}"
VIAddVersionKey /LANG=1033 "FileVersion" "${VERSION_NUM}"
VIAddVersionKey /LANG=1033 "FileDescription" "${PRODUCT_NAME} Installer"
VIAddVersionKey /LANG=1033 "LegalCopyright" "mini-mail"

!define MUI_ICON "${ICON_FILE}"
!define MUI_UNICON "${ICON_FILE}"
!define MUI_ABORTWARNING

!insertmacro MUI_PAGE_COMPONENTS
!insertmacro MUI_PAGE_DIRECTORY
!insertmacro MUI_PAGE_INSTFILES
!define MUI_FINISHPAGE_RUN "$INSTDIR\${EXE_NAME}"
!insertmacro MUI_PAGE_FINISH
!insertmacro MUI_UNPAGE_CONFIRM
!insertmacro MUI_UNPAGE_INSTFILES

!insertmacro MUI_LANGUAGE "English"
!insertmacro MUI_LANGUAGE "SimpChinese"

LangString MSG_OLD_FOUND ${LANG_ENGLISH} "${PRODUCT_NAME} $OldVersion is already installed in:$\r$\n$OldInstallDir$\r$\n$\r$\nIt will be uninstalled first, then ${VERSION} will be installed. Your mail database and credentials (under AppData) are kept.$\r$\n$\r$\nClick OK to continue, or Cancel to quit."
LangString MSG_OLD_FOUND ${LANG_SIMPCHINESE} "检测到已安装 ${PRODUCT_NAME} $OldVersion，位置：$\r$\n$OldInstallDir$\r$\n$\r$\n将先卸载旧版本，再安装 ${VERSION}。你的邮件数据与凭据（在 AppData 下）不会被删除。$\r$\n$\r$\n点「确定」继续，点「取消」退出安装。"
LangString MSG_UNINST_RUN ${LANG_ENGLISH} "Uninstalling ${PRODUCT_NAME} $OldVersion from $OldInstallDir ..."
LangString MSG_UNINST_RUN ${LANG_SIMPCHINESE} "正在卸载旧版 ${PRODUCT_NAME} $OldVersion（$OldInstallDir）..."
LangString MSG_UNINST_FAIL ${LANG_ENGLISH} "The old version was not fully removed (uninstaller exit code: $UninstStatus).$\r$\n$\r$\nInstall ${VERSION} anyway (overwriting the existing files)?"
LangString MSG_UNINST_FAIL ${LANG_SIMPCHINESE} "旧版本没有卸载干净（卸载器退出码：$UninstStatus）。$\r$\n$\r$\n仍要继续安装 ${VERSION} 吗（直接覆盖现有文件）？"

LangString SEC_MAIN_NAME ${LANG_ENGLISH} "${PRODUCT_NAME} (required)"
LangString SEC_MAIN_NAME ${LANG_SIMPCHINESE} "${PRODUCT_NAME} 主程序（必装）"
LangString SEC_MAIN_DESC ${LANG_ENGLISH} "The application and the Start Menu shortcut."
LangString SEC_MAIN_DESC ${LANG_SIMPCHINESE} "主程序与开始菜单快捷方式。"
LangString SEC_DESKTOP_NAME ${LANG_ENGLISH} "Desktop shortcut"
LangString SEC_DESKTOP_NAME ${LANG_SIMPCHINESE} "桌面快捷方式"
LangString SEC_DESKTOP_DESC ${LANG_ENGLISH} "Create a ${PRODUCT_NAME} shortcut on the desktop."
LangString SEC_DESKTOP_DESC ${LANG_SIMPCHINESE} "在桌面上创建 ${PRODUCT_NAME} 快捷方式。"

LangString MSG_APP_RUNNING ${LANG_ENGLISH} "${PRODUCT_NAME} is running from the installation folder (including in the system tray) and must be closed to continue.$\r$\n$\r$\nClick Retry to let Setup close it gracefully (forced after 5 seconds if still running), or close it yourself first and click Retry.$\r$\n$\r$\nClick Cancel to quit Setup."
LangString MSG_APP_RUNNING ${LANG_SIMPCHINESE} "安装目录中的 ${PRODUCT_NAME} 正在运行（可能最小化在系统托盘中），继续安装需要先关闭它。$\r$\n$\r$\n点「重试」由安装器关闭它：先通知其优雅退出，5 秒后仍未退出则强制结束。也可以先自己退出再点「重试」。$\r$\n$\r$\n点「取消」退出安装。"
LangString MSG_APP_RUNNING_UNINST ${LANG_ENGLISH} "${PRODUCT_NAME} is running and must be closed before it can be uninstalled.$\r$\n$\r$\nClick Retry to let the uninstaller close it gracefully (forced after 5 seconds if still running), or close it yourself first and click Retry.$\r$\n$\r$\nClick Cancel to quit."
LangString MSG_APP_RUNNING_UNINST ${LANG_SIMPCHINESE} "${PRODUCT_NAME} 正在运行，卸载前需要先关闭它。$\r$\n$\r$\n点「重试」由卸载程序关闭它：先通知其优雅退出，5 秒后仍未退出则强制结束。也可以先自己退出再点「重试」。$\r$\n$\r$\n点「取消」退出卸载。"
LangString MSG_CLOSING_RUNNING ${LANG_ENGLISH} "Closing ${PRODUCT_NAME} running from $KillDirs ..."
LangString MSG_CLOSING_RUNNING ${LANG_SIMPCHINESE} "正在关闭 $KillDirs 下运行的 ${PRODUCT_NAME} ..."
LangString MSG_CLOSE_UNAVAILABLE ${LANG_ENGLISH} "Could not check for running programs (PowerShell returned: $1). If a file is reported in use, close ${PRODUCT_NAME} and retry."
LangString MSG_CLOSE_UNAVAILABLE ${LANG_SIMPCHINESE} "没能检查运行中的程序（PowerShell 返回：$1）。如提示文件被占用，请先关闭 ${PRODUCT_NAME} 再重试。"
LangString MSG_REMOVE_UPDATES ${LANG_ENGLISH} "Removing cached update packages (${UPDATES_DIR}) ..."
LangString MSG_REMOVE_UPDATES ${LANG_SIMPCHINESE} "正在清理在线更新缓存（${UPDATES_DIR}）..."

; ── 关闭安装目录下运行中的 mini-mail 实例 ─────────────────────────────
; 通过环境变量传入目录列表与模式，避免命令行路径转义问题；整条命令保持在 1024 字符以内。
; close 模式先对命中的 exe 发 `--quit`（经单实例通道通知后台托盘优雅刷盘退出）及 CloseMainWindow，
; 最多等待 5 秒，仍未退出则强杀并 Wait-Process 确保释放文件锁。
!define CLOSE_PS_1 "$$d=@($$env:MM_KILL_DIRS -split '\|' | ?{$$_} | %{$$_.TrimEnd('\')+'\'});"
!define CLOSE_PS_2 "$$m=@(Get-Process -Name 'mini-mail' -EA 0 | ?{$$p=$$_.Path;if(!$$p){$$p=(Get-CimInstance Win32_Process -Filter ('ProcessId='+$$_.Id) -EA 0).ExecutablePath};$$h=0;foreach($$x in $$d){if($$p -and $$p.StartsWith($$x,'OrdinalIgnoreCase')){$$h=1}};$$h});"
!define CLOSE_PS_3 "if($$env:MM_KILL_MODE -eq 'probe'){exit $$m.Count};"
!define CLOSE_PS_4 "foreach($$q in $$m){try{if($$q.Path){Start-Process -FilePath $$q.Path -ArgumentList '--quit' -WindowStyle Hidden -EA 0};[void]$$q.CloseMainWindow()}catch{}};"
!define CLOSE_PS_5 "$$t=[DateTime]::Now.AddSeconds(5);while([DateTime]::Now -lt $$t -and @($$m | ?{!$$_.HasExited}).Count){Start-Sleep -m 200};$$k=@($$m | ?{!$$_.HasExited});$$k | Stop-Process -Force -EA 0;$$k | Wait-Process -Timeout 5 -EA 0;exit 0"

!macro RUN_CLOSE_PS OUT
  ${If} ${RunningX64}
    ${DisableX64FSRedirection}
  ${EndIf}
  nsExec::Exec /TIMEOUT=60000 `"$SYSDIR\WindowsPowerShell\v1.0\powershell.exe" -NoProfile -NonInteractive -Command "${CLOSE_PS_1}${CLOSE_PS_2}${CLOSE_PS_3}${CLOSE_PS_4}${CLOSE_PS_5}"`
  Pop ${OUT}
  ${If} ${RunningX64}
    ${EnableX64FSRedirection}
  ${EndIf}
!macroend

!macro DEFINE_CLOSE_RUNNING UN MSG
Function ${UN}CloseRunning
  Push $0
  Push $1
  StrCpy $0 $KillDirs
  System::Call 'Kernel32::SetEnvironmentVariable(t "MM_KILL_DIRS", t r0)'
  ${IfNot} ${Silent}
    System::Call 'Kernel32::SetEnvironmentVariable(t "MM_KILL_MODE", t "probe")'
    !insertmacro RUN_CLOSE_PS $1
    ${If} $1 > 0
      MessageBox MB_RETRYCANCEL|MB_ICONEXCLAMATION "$(${MSG})" /SD IDRETRY IDRETRY +2
        Abort
    ${EndIf}
  ${EndIf}
  DetailPrint "$(MSG_CLOSING_RUNNING)"
  System::Call 'Kernel32::SetEnvironmentVariable(t "MM_KILL_MODE", t "close")'
  !insertmacro RUN_CLOSE_PS $1
  ${If} $1 != "0"
    DetailPrint "$(MSG_CLOSE_UNAVAILABLE)"
  ${EndIf}
  Pop $1
  Pop $0
FunctionEnd
!macroend
!insertmacro DEFINE_CLOSE_RUNNING "" MSG_APP_RUNNING
!insertmacro DEFINE_CLOSE_RUNNING "un." MSG_APP_RUNNING_UNINST

!macro UNINSTALL_OLD
  ${If} $OldUninstaller != ""
    DetailPrint "$(MSG_UNINST_RUN)"
    ClearErrors
    ExecWait '"$OldUninstaller" /S /UPGRADE _?=$OldInstallDir' $UninstStatus
    ${If} ${Errors}
      StrCpy $UninstStatus "-1"
    ${EndIf}
    Delete "$OldUninstaller"
    RMDir "$OldInstallDir"
    ${If} $UninstStatus != "0"
      MessageBox MB_YESNO|MB_ICONEXCLAMATION "$(MSG_UNINST_FAIL)" /SD IDYES IDYES +2
        Abort
    ${EndIf}
  ${EndIf}
!macroend

Section "$(SEC_MAIN_NAME)" SecMain
  SectionIn RO

  StrCpy $KillDirs "$INSTDIR"
  ${If} $OldInstallDir != ""
  ${AndIf} $OldInstallDir != "$INSTDIR"
    StrCpy $KillDirs "$INSTDIR|$OldInstallDir"
  ${EndIf}
  Call CloseRunning
  !insertmacro UNINSTALL_OLD

  SetOutPath "$INSTDIR"
  File "${SOURCE_DIR}\${EXE_NAME}"

  WriteUninstaller "$INSTDIR\uninstall.exe"
  CreateShortcut "$SMPROGRAMS\${PRODUCT_NAME}.lnk" "$INSTDIR\${EXE_NAME}"

  ; 清理可能残留的旧卸载键
  DeleteRegKey HKCU "${LEGACY_UNINST_KEY}"
  DeleteRegKey HKCU "Software\mini-mail"

  ; 如果用户开启了开机自启，升级后同步把启动项路径指向当前安装目录
  ReadRegStr $0 HKCU "${RUN_KEY}" "${RUN_VALUE}"
  ${If} $0 != ""
    WriteRegStr HKCU "${RUN_KEY}" "${RUN_VALUE}" '"$INSTDIR\${EXE_NAME}" --background'
  ${EndIf}

  WriteRegStr HKCU "${UNINST_KEY}" "DisplayName" "${PRODUCT_NAME}"
  WriteRegStr HKCU "${UNINST_KEY}" "DisplayVersion" "${VERSION}"
  WriteRegStr HKCU "${UNINST_KEY}" "DisplayIcon" "$INSTDIR\${EXE_NAME}"
  WriteRegStr HKCU "${UNINST_KEY}" "Publisher" "mini-mail"
  WriteRegStr HKCU "${UNINST_KEY}" "InstallLocation" "$INSTDIR"
  WriteRegStr HKCU "${UNINST_KEY}" "UninstallString" '"$INSTDIR\uninstall.exe"'
  WriteRegDWORD HKCU "${UNINST_KEY}" "NoModify" 1
  WriteRegDWORD HKCU "${UNINST_KEY}" "NoRepair" 1
  ${GetSize} "$INSTDIR" "/S=0K" $0 $1 $2
  IntFmt $0 "0x%08X" $0
  WriteRegDWORD HKCU "${UNINST_KEY}" "EstimatedSize" $0
SectionEnd

Section "$(SEC_DESKTOP_NAME)" SecDesktop
  CreateShortcut "$DESKTOP\${PRODUCT_NAME}.lnk" "$INSTDIR\${EXE_NAME}"
SectionEnd

!insertmacro MUI_FUNCTION_DESCRIPTION_BEGIN
  !insertmacro MUI_DESCRIPTION_TEXT ${SecMain} "$(SEC_MAIN_DESC)"
  !insertmacro MUI_DESCRIPTION_TEXT ${SecDesktop} "$(SEC_DESKTOP_DESC)"
!insertmacro MUI_FUNCTION_DESCRIPTION_END

Function .onInit
  StrCpy $3 "${UNINST_KEY}"
  ReadRegStr $0 HKCU "$3" "UninstallString"
  ${If} $0 == ""
    StrCpy $3 "${LEGACY_UNINST_KEY}"
    ReadRegStr $0 HKCU "$3" "UninstallString"
  ${EndIf}
  ${If} $0 == ""
    Return
  ${EndIf}

  ; 剥离外层引号，取出裸路径喂给 ExecWait
  StrCpy $1 $0 1
  StrCpy $2 $0 "" -1
  ${If} $1 == '"'
  ${AndIf} $2 == '"'
    StrCpy $0 $0 -1 1
  ${EndIf}
  ${IfNot} ${FileExists} "$0"
    Return
  ${EndIf}

  StrCpy $OldUninstaller "$0"
  ${GetParent} "$0" $OldInstallDir
  ${If} $OldInstallDir == ""
    ReadRegStr $OldInstallDir HKCU "$3" "InstallLocation"
  ${EndIf}
  ReadRegStr $OldVersion HKCU "$3" "DisplayVersion"
  ${If} $OldVersion == ""
    StrCpy $OldVersion "?"
  ${EndIf}

  ${IfNot} ${Silent}
    MessageBox MB_OKCANCEL|MB_ICONINFORMATION "$(MSG_OLD_FOUND)" /SD IDOK IDOK +2
      Abort
  ${EndIf}

  ; 升级时沿用上次是否创建桌面快捷方式的选择
  ${IfNot} ${FileExists} "$DESKTOP\${PRODUCT_NAME}.lnk"
  ${AndIfNot} ${FileExists} "$DESKTOP\mini-mail.lnk"
    !insertmacro UnselectSection ${SecDesktop}
  ${EndIf}
FunctionEnd

; 静默在线更新（/S /LAUNCH）：安装成功后自动拉起新版主程序。
Function .onInstSuccess
  ${If} ${Silent}
    ${GetParameters} $0
    ClearErrors
    ${GetOptions} $0 "/LAUNCH" $1
    ${IfNot} ${Errors}
      ${If} ${FileExists} "$INSTDIR\${EXE_NAME}"
        SetOutPath "$INSTDIR"
        Exec '"$INSTDIR\${EXE_NAME}"'
      ${EndIf}
    ${EndIf}
  ${EndIf}
FunctionEnd

Section "Uninstall"
  ${un.GetParameters} $0
  ClearErrors
  ${un.GetOptions} $0 "/UPGRADE" $1
  ${If} ${Errors}
    StrCpy $IsUpgrade "0"
  ${Else}
    StrCpy $IsUpgrade "1"
  ${EndIf}

  StrCpy $KillDirs "$INSTDIR"
  Call un.CloseRunning

  Delete "$INSTDIR\${EXE_NAME}"
  Delete "$INSTDIR\uninstall.exe"
  Delete "$INSTDIR\Uninstall.exe"
  RMDir "$INSTDIR"

  Delete "$SMPROGRAMS\${PRODUCT_NAME}.lnk"
  Delete "$SMPROGRAMS\mini-mail\mini-mail.lnk"
  RMDir "$SMPROGRAMS\mini-mail"
  Delete "$DESKTOP\${PRODUCT_NAME}.lnk"
  Delete "$DESKTOP\mini-mail.lnk"
  DeleteRegKey HKCU "${UNINST_KEY}"
  DeleteRegKey HKCU "${LEGACY_UNINST_KEY}"
  DeleteRegKey HKCU "Software\mini-mail"

  ; 真卸载才清除开机自启与在线更新缓存；升级保留（新安装器可能正从 UPDATES_DIR 运行）。
  ; 邮件数据库与加密凭据在 Roaming AppData 下，无论升级还是卸载均不删除。
  ${If} $IsUpgrade == "0"
    DeleteRegValue HKCU "${RUN_KEY}" "${RUN_VALUE}"
    DetailPrint "$(MSG_REMOVE_UPDATES)"
    RMDir /r "${UPDATES_DIR}"
    RMDir "$LOCALAPPDATA\mini-mail"
  ${EndIf}
SectionEnd
