Unicode true
Name "Managed credential cleanup smoke"
OutFile "managed-credential-cleanup-smoke.exe"
RequestExecutionLevel user

!include "LogicLib.nsh"
!include "MUI2.nsh"
!define MAINBINARYNAME "the-small-pos"
!include "..\..\src-tauri\nsis-hooks.nsh"

Var DeleteAppDataCheckboxState
Var UpdateMode
Var PassiveMode

; warns_before_data_removal_and_defaults_to_keep
!insertmacro NSIS_HOOK_PREFINISHPAGE
!if "${MUI_CUSTOMFUNCTION_UNGUIINIT}" != "un.settings.uninstall.unsentSales"
  !error "Show the unsent sales before the first removal choice"
!endif
!insertmacro MUI_PAGE_INSTFILES
!insertmacro MUI_UNPAGE_CONFIRM
!insertmacro MUI_UNPAGE_INSTFILES
!insertmacro MUI_LANGUAGE "English"

Function un.onInit
  StrCpy $DeleteAppDataCheckboxState 0
  StrCpy $UpdateMode 0
  StrCpy $PassiveMode 0
FunctionEnd

Section
  WriteUninstaller "$TEMP\managed-credential-cleanup-smoke-uninstall.exe"
SectionEnd

Section "Uninstall"
  ${If} $DeleteAppDataCheckboxState <> 0
    Abort "Expected to keep app data by default"
  ${EndIf}
  ; Exercise the existing explicit-removal branch as well.
  StrCpy $DeleteAppDataCheckboxState 1
  !insertmacro NSIS_HOOK_POSTUNINSTALL
SectionEnd
