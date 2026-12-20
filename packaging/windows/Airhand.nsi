Unicode true

!include "MUI2.nsh"
!include "LogicLib.nsh"
!include "x64.nsh"

!define PRODUCT_NAME "Airhand"
!define PRODUCT_PUBLISHER "Airhand"
!define PRODUCT_KEY "Software\Microsoft\Windows\CurrentVersion\Uninstall\AirhandPlico"

Name "${PRODUCT_NAME}"
OutFile "${OUTPUT_FILE}"
InstallDir "$PROGRAMFILES64\Airhand"
InstallDirRegKey HKLM "${PRODUCT_KEY}" "InstallLocation"
RequestExecutionLevel admin
SetCompressor /SOLID lzma
BrandingText "Airhand"
ShowInstDetails show
ShowUninstDetails show

VIProductVersion "${VERSION}.0"
VIAddVersionKey /LANG=2052 "ProductName" "Airhand"
VIAddVersionKey /LANG=2052 "ProductVersion" "${VERSION}"
VIAddVersionKey /LANG=2052 "FileVersion" "${VERSION}"
VIAddVersionKey /LANG=2052 "FileDescription" "Airhand remote desktop installer"
VIAddVersionKey /LANG=2052 "CompanyName" "Airhand"
VIAddVersionKey /LANG=2052 "LegalCopyright" "Copyright Airhand contributors"

!define MUI_ABORTWARNING
!define MUI_ICON "${AIRHAND_ICON}"
!define MUI_UNICON "${AIRHAND_ICON}"
!insertmacro MUI_PAGE_WELCOME
!insertmacro MUI_PAGE_DIRECTORY
!insertmacro MUI_PAGE_INSTFILES
!insertmacro MUI_PAGE_FINISH
!insertmacro MUI_UNPAGE_CONFIRM
!insertmacro MUI_UNPAGE_INSTFILES

!insertmacro MUI_LANGUAGE "SimpChinese"
!insertmacro MUI_LANGUAGE "English"

Function .onInit
  ${IfNot} ${RunningX64}
    MessageBox MB_ICONSTOP "Airhand 需要 64 位 Windows。$\r$\nAirhand requires 64-bit Windows."
    Abort
  ${EndIf}
  SetRegView 64
FunctionEnd

Function un.onInit
  SetRegView 64
FunctionEnd

Section "Airhand" SEC_MAIN
  SetShellVarContext all
  SetRegView 64

  ; Upgrade in place. The old executable stops the service and waits for every
  ; UI/agent process using that executable to leave before it is overwritten.
  ${If} ${FileExists} "$INSTDIR\Airhand.exe"
    DetailPrint "Stopping the existing Airhand service..."
    nsExec::ExecToLog '"$INSTDIR\Airhand.exe" --stop-service'
    Pop $0
    ${If} $0 != 0
      MessageBox MB_ICONSTOP "无法停止旧版 Airhand（错误 $0）。$\r$\nCouldn't stop the previous Airhand installation (error $0)."
      Abort
    ${EndIf}
  ${EndIf}

  SetOutPath "$INSTDIR"
  File /oname=Airhand-LICENSE.txt "${AIRHAND_LICENSE}"
  File "${GST_DIR}\*.dll"
  File /r "${GST_DIR}\gstreamer-1.0"
  File /r "${GST_DIR}\gst-licenses"
  File /oname=Airhand.exe "${AIRHAND_EXE}"

  DetailPrint "Installing the Airhand system service..."
  nsExec::ExecToLog '"$INSTDIR\Airhand.exe" --install'
  Pop $0
  ${If} $0 != 0
    MessageBox MB_ICONSTOP "无法安装 Airhand 系统服务（错误 $0）。$\r$\nCouldn't install the Airhand system service (error $0)."
    Abort
  ${EndIf}

  WriteUninstaller "$INSTDIR\Uninstall.exe"
  CreateDirectory "$SMPROGRAMS\Airhand"
  CreateShortcut "$SMPROGRAMS\Airhand\Airhand.lnk" "$INSTDIR\Airhand.exe"
  CreateShortcut "$SMPROGRAMS\Airhand\卸载 Airhand.lnk" "$INSTDIR\Uninstall.exe"

  WriteRegStr HKLM "${PRODUCT_KEY}" "DisplayName" "Airhand"
  WriteRegStr HKLM "${PRODUCT_KEY}" "DisplayVersion" "${VERSION}"
  WriteRegStr HKLM "${PRODUCT_KEY}" "Publisher" "${PRODUCT_PUBLISHER}"
  WriteRegStr HKLM "${PRODUCT_KEY}" "DisplayIcon" "$INSTDIR\Airhand.exe"
  WriteRegStr HKLM "${PRODUCT_KEY}" "InstallLocation" "$INSTDIR"
  WriteRegStr HKLM "${PRODUCT_KEY}" "UninstallString" '"$INSTDIR\Uninstall.exe"'
  WriteRegStr HKLM "${PRODUCT_KEY}" "QuietUninstallString" '"$INSTDIR\Uninstall.exe" /S'
  WriteRegDWORD HKLM "${PRODUCT_KEY}" "NoModify" 1
  WriteRegDWORD HKLM "${PRODUCT_KEY}" "NoRepair" 1
SectionEnd

Section "Uninstall"
  SetShellVarContext all
  SetRegView 64

  ${If} ${FileExists} "$INSTDIR\Airhand.exe"
    DetailPrint "Removing the Airhand system service..."
    nsExec::ExecToLog '"$INSTDIR\Airhand.exe" --uninstall'
    Pop $0
    ${If} $0 != 0
      ; Keep removal recoverable even if the application binary is damaged.
      nsExec::ExecToLog '"$SYSDIR\sc.exe" stop Airhand'
      Pop $1
      Sleep 2000
      nsExec::ExecToLog '"$SYSDIR\sc.exe" delete Airhand'
      Pop $1
      DeleteRegValue HKLM "Software\Microsoft\Windows\CurrentVersion\Run" "Airhand"
    ${EndIf}
  ${EndIf}

  Delete "$SMPROGRAMS\Airhand\Airhand.lnk"
  Delete "$SMPROGRAMS\Airhand\卸载 Airhand.lnk"
  RMDir "$SMPROGRAMS\Airhand"
  DeleteRegKey HKLM "${PRODUCT_KEY}"

  Delete "$INSTDIR\config.toml.tmp"
  Delete "$INSTDIR\config.toml"
  Delete "$INSTDIR\Airhand-LICENSE.txt"
  Delete "$INSTDIR\Airhand.exe"
  !include "${GST_CLEANUP}"
  RMDir /r "$INSTDIR\gstreamer-1.0"
  RMDir /r "$INSTDIR\gst-licenses"
  Delete "$INSTDIR\Uninstall.exe"
  RMDir "$INSTDIR"
SectionEnd
