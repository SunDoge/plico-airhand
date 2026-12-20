Unicode true

!include "MUI2.nsh"
!include "LogicLib.nsh"
!include "x64.nsh"

!define PRODUCT_NAME "PlicoAirhand"
!define PRODUCT_PUBLISHER "${PRODUCT_NAME}"
!define PRODUCT_KEY "Software\Microsoft\Windows\CurrentVersion\Uninstall\${PRODUCT_NAME}"

Name "${PRODUCT_NAME}"
OutFile "${OUTPUT_FILE}"
RequestExecutionLevel user
!include "FileFunc.nsh"
!include "nsDialogs.nsh"
Var Elevated
SetCompressor /SOLID lzma
BrandingText "${PRODUCT_NAME}"
ShowInstDetails show
ShowUninstDetails show

VIProductVersion "${VERSION}.0"
VIAddVersionKey /LANG=2052 "ProductName" "${PRODUCT_NAME}"
VIAddVersionKey /LANG=2052 "ProductVersion" "${VERSION}"
VIAddVersionKey /LANG=2052 "FileVersion" "${VERSION}"
VIAddVersionKey /LANG=2052 "FileDescription" "${PRODUCT_NAME} remote desktop installer"
VIAddVersionKey /LANG=2052 "CompanyName" "${PRODUCT_NAME}"
VIAddVersionKey /LANG=2052 "LegalCopyright" "Copyright Airhand contributors"

!define MUI_ABORTWARNING
!define MUI_ICON "${AIRHAND_ICON}"
!define MUI_UNICON "${AIRHAND_ICON}"
!define MUI_PAGE_CUSTOMFUNCTION_PRE SkipElevated
!insertmacro MUI_PAGE_WELCOME
Page custom ScopePage ScopeLeave
!insertmacro MUI_PAGE_INSTFILES
!insertmacro MUI_PAGE_FINISH
!insertmacro MUI_UNPAGE_CONFIRM
!insertmacro MUI_UNPAGE_INSTFILES

!insertmacro MUI_LANGUAGE "SimpChinese"
!insertmacro MUI_LANGUAGE "English"

LangString ScopeTitle ${LANG_SIMPCHINESE} "选择安装范围"
LangString ScopeTitle ${LANG_ENGLISH} "Choose installation scope"
LangString ScopePrompt ${LANG_SIMPCHINESE} "谁可以使用 PlicoAirhand？"
LangString ScopePrompt ${LANG_ENGLISH} "Who can use PlicoAirhand?"
LangString JustMe ${LANG_SIMPCHINESE} "仅为我安装（无需管理员权限）"
LangString JustMe ${LANG_ENGLISH} "Install just for me (no administrator rights required)"
LangString UserDetail ${LANG_SIMPCHINESE} "登录后可被远程控制，无法控制锁屏、登录界面和 UAC 弹窗。"
LangString UserDetail ${LANG_ENGLISH} "Remote access after sign-in only. No control of the lock screen, sign-in screen or UAC prompts."
LangString Everyone ${LANG_SIMPCHINESE} "为所有用户安装（需要管理员权限）"
LangString Everyone ${LANG_ENGLISH} "Install for all users (administrator rights required)"
LangString MachineDetail ${LANG_SIMPCHINESE} "安装系统服务，支持登录前远程访问，也能控制锁屏和 UAC 弹窗。"
LangString MachineDetail ${LANG_ENGLISH} "Install a system service for remote access before sign-in, including the lock screen and UAC prompts."
LangString Upgrade ${LANG_SIMPCHINESE} "升级将沿用已有安装范围。要切换范围，请先卸载旧版。"
LangString Upgrade ${LANG_ENGLISH} "Upgrades keep the existing scope. Uninstall first to change it."
LangString ElevationFailed ${LANG_SIMPCHINESE} "未获得管理员权限，无法为所有用户安装或卸载。"
LangString ElevationFailed ${LANG_ENGLISH} "Administrator rights are required to install or uninstall for all users."

Var AllUsers
Var Existing
Var MachineRadio
Var UserRadio

Function .onInit
  ${IfNot} ${RunningX64}
    MessageBox MB_ICONSTOP "PlicoAirhand requires 64-bit Windows." /SD IDOK
    Abort
  ${EndIf}
  SetRegView 64
  StrCpy $AllUsers 0
  ReadRegStr $0 HKLM "${PRODUCT_KEY}" "InstallLocation"
  ReadRegStr $1 HKCU "${PRODUCT_KEY}" "InstallLocation"
  ${If} $0 != ""
    StrCpy $AllUsers 1
    StrCpy $Existing $0
  ${ElseIf} $1 != ""
    StrCpy $Existing $1
  ${EndIf}
  ${GetParameters} $0
  ${GetOptions} $0 "/AllUsers" $1
  ${IfNot} ${Errors}
    ${If} $Existing != ""
    ${AndIf} $AllUsers == 0
      MessageBox MB_ICONSTOP "$(Upgrade)" /SD IDOK
      Abort
    ${EndIf}
    StrCpy $AllUsers 1
    UserInfo::GetAccountType
    Pop $0
    ${If} $0 != "Admin"
      MessageBox MB_ICONSTOP "$(ElevationFailed)" /SD IDOK
      Abort
    ${EndIf}
    StrCpy $Elevated 1
  ${EndIf}
FunctionEnd

Function SkipElevated
  ${If} $Elevated == 1
    Abort
  ${EndIf}
FunctionEnd

Function ScopePage
  Call SkipElevated
  !insertmacro MUI_HEADER_TEXT "$(ScopeTitle)" "$(ScopePrompt)"
  nsDialogs::Create 1018
  Pop $0
  ${NSD_CreateFirstRadioButton} 0 0 100% 14u "$(JustMe)"
  Pop $UserRadio
  ${NSD_CreateLabel} 12u 16u 95% 34u "$(UserDetail)$\r$\n$LOCALAPPDATA\Programs\${PRODUCT_NAME}"
  Pop $0
  ${NSD_CreateAdditionalRadioButton} 0 56u 100% 14u "$(Everyone)"
  Pop $MachineRadio
  ${NSD_CreateLabel} 12u 72u 95% 34u "$(MachineDetail)$\r$\n$PROGRAMFILES64\${PRODUCT_NAME}"
  Pop $0
  ${If} $AllUsers == 1
    ${NSD_Check} $MachineRadio
  ${Else}
    ${NSD_Check} $UserRadio
  ${EndIf}
  ${If} $Existing != ""
    EnableWindow $UserRadio 0
    EnableWindow $MachineRadio 0
    ${NSD_CreateLabel} 0 112u 100% 25u "$(Upgrade)"
    Pop $0
  ${EndIf}
  nsDialogs::Show
FunctionEnd

Function ScopeLeave
  ${NSD_GetState} $MachineRadio $AllUsers
  ${If} $AllUsers == 1
    UserInfo::GetAccountType
    Pop $0
    ${If} $0 != "Admin"
      ClearErrors
      ExecShellWait "runas" "$EXEPATH" "/AllUsers" SW_SHOWNORMAL $0
      ${If} ${Errors}
        MessageBox MB_ICONEXCLAMATION "$(ElevationFailed)"
        Abort
      ${EndIf}
      SetErrorLevel $0
      Quit
    ${EndIf}
  ${EndIf}
FunctionEnd

Function un.onInit
  SetRegView 64
  ReadRegStr $0 HKLM "${PRODUCT_KEY}" "InstallLocation"
  ${If} $0 == $INSTDIR
    SetShellVarContext all
    UserInfo::GetAccountType
    Pop $0
    ${If} $0 != "Admin"
      StrCpy $0 ""
      ${If} ${Silent}
        StrCpy $0 "/S"
      ${EndIf}
      ClearErrors
      ExecShellWait "runas" "$INSTDIR\Uninstall.exe" "$0" SW_SHOWNORMAL $1
      ${If} ${Errors}
        MessageBox MB_ICONSTOP "$(ElevationFailed)" /SD IDOK
        Abort
      ${EndIf}
      SetErrorLevel $1
      Quit
    ${EndIf}
  ${Else}
    ReadRegStr $0 HKCU "${PRODUCT_KEY}" "InstallLocation"
    ${If} $0 != $INSTDIR
      Abort
    ${EndIf}
    SetShellVarContext current
  ${EndIf}
FunctionEnd

Section "${PRODUCT_NAME}" SEC_MAIN
  SetRegView 64

  ; Do not run a SYSTEM service from a user-writable directory.
  ${If} $AllUsers == 1
    UserInfo::GetAccountType
    Pop $0
    ${If} $0 != "Admin"
      MessageBox MB_ICONSTOP "$(ElevationFailed)" /SD IDOK
      Abort
    ${EndIf}
    SetShellVarContext all
    StrCpy $INSTDIR "$PROGRAMFILES64\${PRODUCT_NAME}"
  ${Else}
    SetShellVarContext current
    StrCpy $INSTDIR "$LOCALAPPDATA\Programs\${PRODUCT_NAME}"
  ${EndIf}
  ${If} $Existing != ""
  ${AndIf} $Existing != $INSTDIR
    MessageBox MB_ICONSTOP "$(Upgrade)" /SD IDOK
    Abort
  ${EndIf}

  ; Older builds shared Airhand's directory. Never adopt or overwrite it.
  ${If} ${FileExists} "$INSTDIR\Airhand.exe"
    MessageBox MB_ICONSTOP "此目录已安装 Airhand，请选择其他目录。$\r$\nAirhand is installed here. Choose another directory." /SD IDOK
    Abort
  ${EndIf}

  ; Upgrade in place. The old executable stops the service and waits for every
  ; UI/agent process using that executable to leave before it is overwritten.
  ${If} ${FileExists} "$INSTDIR\${PRODUCT_NAME}.exe"
    DetailPrint "Stopping ${PRODUCT_NAME}..."
    nsExec::ExecToLog '"$INSTDIR\${PRODUCT_NAME}.exe" --stop'
    Pop $0
    ${If} $0 != 0
      MessageBox MB_ICONSTOP "无法停止旧版 ${PRODUCT_NAME}（错误 $0）。$\r$\nCouldn't stop the previous ${PRODUCT_NAME} installation (error $0)."
      Abort
    ${EndIf}
  ${EndIf}

  SetOutPath "$INSTDIR"
  File /oname=Airhand-LICENSE.txt "${AIRHAND_LICENSE}"
  File "${GST_DIR}\*.dll"
  File /r "${GST_DIR}\gstreamer-1.0"
  File /r "${GST_DIR}\gst-licenses"
  File /oname=${PRODUCT_NAME}.exe "${AIRHAND_EXE}"

  ${If} $AllUsers == 1
    nsExec::ExecToLog '"$INSTDIR\${PRODUCT_NAME}.exe" --install'
  ${Else}
    nsExec::ExecToLog '"$INSTDIR\${PRODUCT_NAME}.exe" --install-user'
  ${EndIf}
  Pop $0
  ${If} $0 != 0
    MessageBox MB_ICONSTOP "无法安装 ${PRODUCT_NAME}（错误 $0）。$\r$\nCouldn't install ${PRODUCT_NAME} (error $0)."
    Abort
  ${EndIf}

  WriteUninstaller "$INSTDIR\Uninstall.exe"
  CreateDirectory "$SMPROGRAMS\${PRODUCT_NAME}"
  CreateShortcut "$SMPROGRAMS\${PRODUCT_NAME}\${PRODUCT_NAME}.lnk" "$INSTDIR\${PRODUCT_NAME}.exe"
  CreateShortcut "$SMPROGRAMS\${PRODUCT_NAME}\卸载 ${PRODUCT_NAME}.lnk" "$INSTDIR\Uninstall.exe"

  WriteRegStr SHCTX "${PRODUCT_KEY}" "DisplayName" "${PRODUCT_NAME}"
  WriteRegStr SHCTX "${PRODUCT_KEY}" "DisplayVersion" "${VERSION}"
  WriteRegStr SHCTX "${PRODUCT_KEY}" "Publisher" "${PRODUCT_PUBLISHER}"
  WriteRegStr SHCTX "${PRODUCT_KEY}" "DisplayIcon" "$INSTDIR\${PRODUCT_NAME}.exe"
  WriteRegStr SHCTX "${PRODUCT_KEY}" "InstallLocation" "$INSTDIR"
  WriteRegStr SHCTX "${PRODUCT_KEY}" "UninstallString" '"$INSTDIR\Uninstall.exe"'
  WriteRegStr SHCTX "${PRODUCT_KEY}" "QuietUninstallString" '"$INSTDIR\Uninstall.exe" /S'
  WriteRegDWORD SHCTX "${PRODUCT_KEY}" "NoModify" 1
  WriteRegDWORD SHCTX "${PRODUCT_KEY}" "NoRepair" 1
SectionEnd

Section "Uninstall"
  SetRegView 64

  ${If} ${FileExists} "$INSTDIR\${PRODUCT_NAME}.exe"
    DetailPrint "Removing ${PRODUCT_NAME}..."
    nsExec::ExecToLog '"$INSTDIR\${PRODUCT_NAME}.exe" --uninstall'
    Pop $0
    ${If} $0 != 0
      MessageBox MB_ICONSTOP "卸载失败（错误 $0）。$\r$\nUninstall failed (error $0)." /SD IDOK
      Abort
    ${EndIf}
  ${EndIf}

  Delete "$SMPROGRAMS\${PRODUCT_NAME}\${PRODUCT_NAME}.lnk"
  Delete "$SMPROGRAMS\${PRODUCT_NAME}\卸载 ${PRODUCT_NAME}.lnk"
  RMDir "$SMPROGRAMS\${PRODUCT_NAME}"
  DeleteRegKey SHCTX "${PRODUCT_KEY}"

  Delete "$INSTDIR\config.toml.tmp"
  Delete "$INSTDIR\config.toml"
  Delete "$INSTDIR\Airhand-LICENSE.txt"
  Delete "$INSTDIR\${PRODUCT_NAME}.exe"
  !include "${GST_CLEANUP}"
  RMDir /r "$INSTDIR\gstreamer-1.0"
  RMDir /r "$INSTDIR\gst-licenses"
  Delete "$INSTDIR\Uninstall.exe"
  RMDir "$INSTDIR"
SectionEnd
