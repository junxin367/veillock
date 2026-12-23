; VeilLock (帷幕锁) Windows 安装与覆盖升级脚本（NSIS 3 Unicode / Modern UI 2）
; 编译示例：
;   makensis /INPUTCHARSET UTF8 /DAPP_VERSION=0.2.0 /DAPP_VERSION_QUAD=0.2.0.0 ^
;     /DEXE_PATH=..\target\release\veillock.exe /DOUT_FILE=..\dist\VeilLock-Setup-0.2.0-x64.exe ^
;     installer\veillock.nsi

Unicode true

!ifndef APP_VERSION
  !define APP_VERSION "0.2.0"
!endif
!ifndef APP_VERSION_QUAD
  !define APP_VERSION_QUAD "${APP_VERSION}.0"
!endif
!ifndef EXE_PATH
  !define EXE_PATH "..\target\release\veillock.exe"
!endif
!ifndef OUT_FILE
  !define OUT_FILE "..\dist\VeilLock-Setup-${APP_VERSION}-x64.exe"
!endif

!define APP_NAME "VeilLock"
!define APP_DISPLAY_NAME "VeilLock（帷幕锁）"
!define APP_EXE "veillock.exe"
!define APP_PUBLISHER "junxin367"
!define APP_URL "https://github.com/junxin367/veillock"
!define UNINSTALL_REG_KEY "Software\Microsoft\Windows\CurrentVersion\Uninstall\${APP_NAME}"
!define STARTMENU_DIR "$SMPROGRAMS\${APP_NAME}"
!define AUTOSTART_TASK_NAME "VeilLock"

Name "${APP_DISPLAY_NAME} ${APP_VERSION}"
OutFile "${OUT_FILE}"
InstallDir "$PROGRAMFILES64\${APP_NAME}"
InstallDirRegKey HKLM "${UNINSTALL_REG_KEY}" "InstallLocation"
RequestExecutionLevel admin
SetCompressor /SOLID lzma
ShowInstDetails show
ShowUninstDetails show

VIProductVersion "${APP_VERSION_QUAD}"
VIAddVersionKey "ProductName" "${APP_NAME}"
VIAddVersionKey "FileDescription" "VeilLock Windows 隐私锁屏安装程序"
VIAddVersionKey "CompanyName" "${APP_PUBLISHER}"
VIAddVersionKey "FileVersion" "${APP_VERSION}"
VIAddVersionKey "ProductVersion" "${APP_VERSION}"
VIAddVersionKey "LegalCopyright" "Copyright (c) ${APP_PUBLISHER}"

!include "MUI2.nsh"
!include "x64.nsh"
!include "LogicLib.nsh"
!include "FileFunc.nsh"
!include "Sections.nsh"

Var PreviousVersion
Var IsUpgradeMode

; ---------- Modern UI 外观配置 ----------
!define MUI_ABORTWARNING
!define MUI_ICON "..\assets\app.ico"
!define MUI_UNICON "..\assets\app.ico"

!define MUI_WELCOMEPAGE_TITLE "欢迎安装 ${APP_DISPLAY_NAME} ${APP_VERSION}"
!define MUI_WELCOMEPAGE_TEXT "VeilLock 是一款轻量级 Windows 原生多屏隐私锁屏工具，离开电脑时以待机时钟遮蔽全部屏幕并拦截物理键鼠，同时保持 AI CUA 与远程桌面正常运行。$\r$\n$\r$\n若本机已安装旧版本，本安装程序会自动保留你的密码与配置并无缝覆盖升级。"

!define MUI_FINISHPAGE_RUN "$INSTDIR\${APP_EXE}"
!define MUI_FINISHPAGE_RUN_TEXT "立即启动 ${APP_NAME}"

!insertmacro MUI_PAGE_WELCOME
!insertmacro MUI_PAGE_COMPONENTS
!insertmacro MUI_PAGE_DIRECTORY
!insertmacro MUI_PAGE_INSTFILES
!insertmacro MUI_PAGE_FINISH

!insertmacro MUI_UNPAGE_CONFIRM
!insertmacro MUI_UNPAGE_INSTFILES

!insertmacro MUI_LANGUAGE "SimpChinese"
!insertmacro MUI_LANGUAGE "English"

; ---------- 辅助函数 ----------
Function StopRunningVeilLock
  DetailPrint "正在检查并关闭运行中的 VeilLock 进程..."
  nsExec::ExecToStack '"$SYSDIR\taskkill.exe" /IM ${APP_EXE} /T'
  Pop $0
  Pop $1
  ${If} $0 == 0
    Sleep 600
  ${EndIf}
  ; 兜底强制结束仍在托盘驻留的旧进程，释放可执行文件锁
  nsExec::ExecToStack '"$SYSDIR\taskkill.exe" /F /IM ${APP_EXE} /T'
  Pop $0
  Pop $1
  ${If} $0 == 0
    Sleep 400
  ${EndIf}
FunctionEnd

Function un.StopRunningVeilLock
  DetailPrint "正在关闭运行中的 VeilLock 进程..."
  nsExec::ExecToStack '"$SYSDIR\taskkill.exe" /IM ${APP_EXE} /T'
  Pop $0
  Pop $1
  ${If} $0 == 0
    Sleep 600
  ${EndIf}
  nsExec::ExecToStack '"$SYSDIR\taskkill.exe" /F /IM ${APP_EXE} /T'
  Pop $0
  Pop $1
  ${If} $0 == 0
    Sleep 400
  ${EndIf}
FunctionEnd

Function SyncAutostartTaskIfExists
  nsExec::ExecToStack '"$SYSDIR\schtasks.exe" /Query /TN "${AUTOSTART_TASK_NAME}"'
  Pop $0
  Pop $1
  ${If} $0 == 0
    DetailPrint "检测到已开启开机自动启动，正在同步指向最新安装路径..."
    nsExec::ExecToStack '"$SYSDIR\schtasks.exe" /Create /TN "${AUTOSTART_TASK_NAME}" /SC ONLOGON /RL HIGHEST /TR "\"$INSTDIR\${APP_EXE}\" --minimized" /F'
    Pop $0
    Pop $1
  ${EndIf}
FunctionEnd

Function .onInit
  SetRegView 64
  SetShellVarContext all

  ${IfNot} ${RunningX64}
    MessageBox MB_OK|MB_ICONSTOP "VeilLock 仅支持 64 位 Windows 10 / Windows 11 系统。"
    Abort
  ${EndIf}

  StrCpy $IsUpgradeMode "0"
  ${GetParameters} $0
  ClearErrors
  ${GetOptions} $0 "/UPGRADE" $1
  ${IfNot} ${Errors}
    StrCpy $IsUpgradeMode "1"
  ${EndIf}

  ReadRegStr $PreviousVersion HKLM "${UNINSTALL_REG_KEY}" "DisplayVersion"
  ReadRegStr $2 HKLM "${UNINSTALL_REG_KEY}" "InstallLocation"
  ${If} $2 != ""
    StrCpy $INSTDIR $2
  ${EndIf}

  ${If} $PreviousVersion != ""
  ${AndIfNot} ${Silent}
  ${AndIf} $IsUpgradeMode != "1"
    MessageBox MB_OKCANCEL|MB_ICONINFORMATION "检测到当前已安装 ${APP_NAME} v$PreviousVersion。$\r$\n$\r$\n继续安装将自动关闭旧进程、保留用户密码与全部配置，并覆盖升级至 v${APP_VERSION}。" IDOK +2
    Abort
  ${EndIf}

  ; 覆盖升级：组件页默认沿用已有安装的实际状态，不再每次重置为出厂默认
  ${If} $PreviousVersion != ""
    Call ApplyRememberedComponentChoices
  ${EndIf}
FunctionEnd

Function .onInstSuccess
  ${If} ${Silent}
  ${AndIf} $IsUpgradeMode == "1"
    Exec '"$INSTDIR\${APP_EXE}"'
  ${EndIf}
FunctionEnd

; ---------- 安装组件 ----------
Section "${APP_NAME} 核心程序（必选）" SecCore
  SectionIn RO
  SetRegView 64
  SetShellVarContext all

  Call StopRunningVeilLock

  ; 清理旧版遗留的 DWM ForceDisableModeChangeAnimation 注册表项，防止切屏丢弃保留帧引发 2~3s 黑屏
  DeleteRegValue HKLM "SOFTWARE\Microsoft\Windows\Dwm" "ForceDisableModeChangeAnimation"

  SetOutPath "$INSTDIR"
  File "/oname=${APP_EXE}" "${EXE_PATH}"

  ; 写入卸载程序
  WriteUninstaller "$INSTDIR\uninstall.exe"

  ; 创建开始菜单快捷方式
  CreateDirectory "${STARTMENU_DIR}"
  CreateShortcut "${STARTMENU_DIR}\${APP_NAME}.lnk" "$INSTDIR\${APP_EXE}" "" "$INSTDIR\${APP_EXE}" 0
  CreateShortcut "${STARTMENU_DIR}\卸载 ${APP_NAME}.lnk" "$INSTDIR\uninstall.exe" "" "$INSTDIR\uninstall.exe" 0

  ; 如果已有开机自启计划任务，同步更新为新安装目录
  Call SyncAutostartTaskIfExists

  ; 统计安装目录大小并写入 Windows「应用和功能」卸载信息
  ${GetSize} "$INSTDIR" "/S=0K" $0 $1 $2
  IntFmt $0 "0x%08X" $0

  WriteRegStr HKLM "${UNINSTALL_REG_KEY}" "DisplayName" "${APP_DISPLAY_NAME}"
  WriteRegStr HKLM "${UNINSTALL_REG_KEY}" "DisplayVersion" "${APP_VERSION}"
  WriteRegStr HKLM "${UNINSTALL_REG_KEY}" "Publisher" "${APP_PUBLISHER}"
  WriteRegStr HKLM "${UNINSTALL_REG_KEY}" "URLInfoAbout" "${APP_URL}"
  WriteRegStr HKLM "${UNINSTALL_REG_KEY}" "DisplayIcon" "$INSTDIR\${APP_EXE},0"
  WriteRegStr HKLM "${UNINSTALL_REG_KEY}" "InstallLocation" "$INSTDIR"
  WriteRegStr HKLM "${UNINSTALL_REG_KEY}" "UninstallString" '"$INSTDIR\uninstall.exe"'
  WriteRegStr HKLM "${UNINSTALL_REG_KEY}" "QuietUninstallString" '"$INSTDIR\uninstall.exe" /S'
  WriteRegDWORD HKLM "${UNINSTALL_REG_KEY}" "NoModify" 1
  WriteRegDWORD HKLM "${UNINSTALL_REG_KEY}" "NoRepair" 1
  WriteRegDWORD HKLM "${UNINSTALL_REG_KEY}" "EstimatedSize" "$0"
SectionEnd

Section "创建桌面快捷方式" SecDesktop
  SetShellVarContext all
  CreateShortcut "$DESKTOP\${APP_NAME}.lnk" "$INSTDIR\${APP_EXE}" "" "$INSTDIR\${APP_EXE}" 0
SectionEnd

Section "开机自动启动（免 UAC 静默驻留托盘）" SecAutostart
  DetailPrint "正在配置 Windows 任务计划程序开机自启..."
  nsExec::ExecToStack '"$SYSDIR\schtasks.exe" /Create /TN "${AUTOSTART_TASK_NAME}" /SC ONLOGON /RL HIGHEST /TR "\"$INSTDIR\${APP_EXE}\" --minimized" /F'
  Pop $0
  Pop $1
  ${If} $0 != 0
    DetailPrint "配置开机自启返回状态码 $0（后续可在 VeilLock 安全设置中开启）"
  ${EndIf}
SectionEnd

Section "虚拟屏扩展模式（自动安装 MttVDD 虚拟显示器驱动）" SecVirtualDisplay
  WriteRegDWORD HKLM "${UNINSTALL_REG_KEY}" "VirtualDisplayModeDefault" 1
  DetailPrint "正在启用虚拟屏扩展模式并自动检测/安装 MttVDD 虚拟显示器驱动..."
  SetShellVarContext current
  nsExec::ExecToLog '"$INSTDIR\${APP_EXE}" --setup-vdd --enable'
  Pop $0
  SetShellVarContext all
  ${If} $0 != 0
    DetailPrint "MttVDD 驱动在线部署暂未完成（状态码 $0），启动 VeilLock 后将在后台自动补装"
  ${EndIf}
SectionEnd

; 取消勾选即视为用户希望关闭：同步移除开机自启、桌面快捷方式或关闭虚拟屏扩展模式
Section "-ApplyUnselectedChoices"
  SetShellVarContext all
  SectionGetFlags ${SecAutostart} $0
  IntOp $0 $0 & ${SF_SELECTED}
  ${If} $0 == 0
    nsExec::ExecToStack '"$SYSDIR\schtasks.exe" /Query /TN "${AUTOSTART_TASK_NAME}"'
    Pop $0
    Pop $1
    ${If} $0 == 0
      DetailPrint "已取消开机自动启动，正在移除计划任务..."
      nsExec::ExecToStack '"$SYSDIR\schtasks.exe" /Delete /TN "${AUTOSTART_TASK_NAME}" /F'
      Pop $0
      Pop $1
    ${EndIf}
  ${EndIf}
  SectionGetFlags ${SecDesktop} $0
  IntOp $0 $0 & ${SF_SELECTED}
  ${If} $0 == 0
    Delete "$DESKTOP\${APP_NAME}.lnk"
  ${EndIf}
  SectionGetFlags ${SecVirtualDisplay} $0
  IntOp $0 $0 & ${SF_SELECTED}
  ${If} $0 == 0
    WriteRegDWORD HKLM "${UNINSTALL_REG_KEY}" "VirtualDisplayModeDefault" 0
    DetailPrint "已取消虚拟屏扩展模式，正在同步配置..."
    SetShellVarContext current
    nsExec::ExecToStack '"$INSTDIR\${APP_EXE}" --setup-vdd --disable'
    Pop $0
    Pop $1
    SetShellVarContext all
  ${EndIf}
SectionEnd

; 覆盖升级时沿用用户已有状态：仅当用户此前主动关闭了某项时才取消默认勾选
Function ApplyRememberedComponentChoices
  ${IfNot} ${FileExists} "$DESKTOP\${APP_NAME}.lnk"
    !insertmacro UnselectSection ${SecDesktop}
  ${EndIf}
  nsExec::ExecToStack '"$SYSDIR\schtasks.exe" /Query /TN "${AUTOSTART_TASK_NAME}"'
  Pop $0
  Pop $1
  ${If} $0 != 0
    !insertmacro UnselectSection ${SecAutostart}
  ${EndIf}
  ClearErrors
  ReadRegDWORD $0 HKLM "${UNINSTALL_REG_KEY}" "VirtualDisplayModeDefault"
  ${IfNot} ${Errors}
  ${AndIf} $0 == 0
    !insertmacro UnselectSection ${SecVirtualDisplay}
  ${EndIf}
  SetShellVarContext current
  ${If} ${FileExists} "$LOCALAPPDATA\${APP_NAME}\config.txt"
    ClearErrors
    FileOpen $1 "$LOCALAPPDATA\${APP_NAME}\config.txt" r
    ${IfNot} ${Errors}
      vdd_cfg_loop:
        FileRead $1 $2
        IfErrors vdd_cfg_done
        ${If} $2 == "virtual_display_mode_enabled=false$\r$\n"
        ${OrIf} $2 == "virtual_display_mode_enabled=false$\n"
        ${OrIf} $2 == "virtual_display_mode_enabled=false"
          !insertmacro UnselectSection ${SecVirtualDisplay}
          Goto vdd_cfg_done
        ${EndIf}
        ${If} $2 == "virtual_display_mode_enabled=true$\r$\n"
        ${OrIf} $2 == "virtual_display_mode_enabled=true$\n"
        ${OrIf} $2 == "virtual_display_mode_enabled=true"
          !insertmacro SelectSection ${SecVirtualDisplay}
          Goto vdd_cfg_done
        ${EndIf}
        Goto vdd_cfg_loop
      vdd_cfg_done:
      FileClose $1
    ${EndIf}
  ${EndIf}
  SetShellVarContext all
FunctionEnd

!insertmacro MUI_FUNCTION_DESCRIPTION_BEGIN
  !insertmacro MUI_DESCRIPTION_TEXT ${SecCore} "安装 VeilLock 主程序、开始菜单入口并注册系统卸载项（升级时自动保留密码与配置）。"
  !insertmacro MUI_DESCRIPTION_TEXT ${SecDesktop} "在桌面创建 VeilLock 快捷方式。"
  !insertmacro MUI_DESCRIPTION_TEXT ${SecAutostart} "默认开启：创建高权限登录计划任务，登录 Windows 后免 UAC 弹窗静默驻留系统托盘（如不使用可在设置中关闭）。"
  !insertmacro MUI_DESCRIPTION_TEXT ${SecVirtualDisplay} "默认开启：自动下载并部署开源 MttVDD 虚拟显示器驱动，锁屏时物理屏零系统弹层泄露且远程操控畅通（如不使用可在设置中随时关闭）。"
!insertmacro MUI_FUNCTION_DESCRIPTION_END

; ---------- 卸载逻辑 ----------
Function un.onInit
  SetRegView 64
  SetShellVarContext all
FunctionEnd

Section "Uninstall"
  SetRegView 64
  SetShellVarContext all

  Call un.StopRunningVeilLock

  ; 若存在虚拟屏扩展模式残留显示快照，卸载前先恢复原物理显示拓扑并清理旧版 DWM 注册表项
  DeleteRegValue HKLM "SOFTWARE\Microsoft\Windows\Dwm" "ForceDisableModeChangeAnimation"
  IfFileExists "$INSTDIR\${APP_EXE}" 0 skip_restore_display
    nsExec::ExecToStack '"$INSTDIR\${APP_EXE}" --restore-display'
    Pop $0
    Pop $1
  skip_restore_display:

  ; 清理开机自启任务计划
  DetailPrint "正在移除开机自启计划任务..."
  nsExec::ExecToStack '"$SYSDIR\schtasks.exe" /Delete /TN "${AUTOSTART_TASK_NAME}" /F'
  Pop $0
  Pop $1

  ; 若卸载前开启了 Win+L 接管且仍持有系统策略标记，按备份还原 DisableLockWorkstation
  StrCpy $0 "0"
  ClearErrors
  ReadRegDWORD $0 HKCU "Software\VeilLock" "WinLPolicyApplied"
  ${IfNot} ${Errors}
  ${AndIf} $0 == 1
    StrCpy $1 "0"
    ClearErrors
    ReadRegDWORD $1 HKCU "Software\VeilLock" "WinLPolicyPrevExisted"
    ${IfNot} ${Errors}
    ${AndIf} $1 == 1
      StrCpy $2 "0"
      ClearErrors
      ReadRegDWORD $2 HKCU "Software\VeilLock" "WinLPolicyPrevValue"
      ${IfNot} ${Errors}
        WriteRegDWORD HKCU "Software\Microsoft\Windows\CurrentVersion\Policies\System" "DisableLockWorkstation" $2
      ${Else}
        DeleteRegValue HKCU "Software\Microsoft\Windows\CurrentVersion\Policies\System" "DisableLockWorkstation"
      ${EndIf}
    ${Else}
      DeleteRegValue HKCU "Software\Microsoft\Windows\CurrentVersion\Policies\System" "DisableLockWorkstation"
    ${EndIf}
    DeleteRegValue HKCU "Software\VeilLock" "WinLPolicyApplied"
    DeleteRegValue HKCU "Software\VeilLock" "WinLPolicyPrevExisted"
    DeleteRegValue HKCU "Software\VeilLock" "WinLPolicyPrevValue"
    DeleteRegKey /ifempty HKCU "Software\VeilLock"
    System::Call 'user32::SendMessageTimeoutW(p 0xFFFF, i 0x001A, p 0, w "Policy", i 2, i 1000, *p .r3)'
  ${EndIf}

  ; 删除快捷方式与程序文件
  Delete "$DESKTOP\${APP_NAME}.lnk"
  Delete "${STARTMENU_DIR}\${APP_NAME}.lnk"
  Delete "${STARTMENU_DIR}\卸载 ${APP_NAME}.lnk"
  RMDir "${STARTMENU_DIR}"

  Delete "$INSTDIR\${APP_EXE}"
  Delete "$INSTDIR\uninstall.exe"
  RMDir "$INSTDIR"

  ; 清理注册表卸载项
  DeleteRegKey HKLM "${UNINSTALL_REG_KEY}"

  ; 非静默卸载时询问是否删除用户密码与配置目录（默认保留）
  ${IfNot} ${Silent}
    SetShellVarContext current
    IfFileExists "$LOCALAPPDATA\${APP_NAME}\config.txt" 0 skip_config_prompt
      MessageBox MB_YESNO|MB_ICONQUESTION|MB_DEFBUTTON2 "是否同时删除当前用户的 VeilLock 密码与偏好配置？$\r$\n($LOCALAPPDATA\${APP_NAME})$\r$\n$\r$\n选择「否」可保留密码，方便日后重新安装时直接沿用。" IDNO skip_config_prompt
      RMDir /r "$LOCALAPPDATA\${APP_NAME}"
    skip_config_prompt:
  ${EndIf}
SectionEnd
