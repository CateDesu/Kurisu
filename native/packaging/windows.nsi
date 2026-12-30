Unicode true
RequestExecutionLevel user
SetCompressor /SOLID lzma
!include "MUI2.nsh"
!include "x64.nsh"
!include "FileFunc.nsh"
!include "WordFunc.nsh"

!ifndef VERSION
  !error "Build with native/build.py --installer"
!endif

!define UNINSTKEY "Software\Microsoft\Windows\CurrentVersion\Uninstall\Kurisu"
!define PRODUCTKEY "Software\CateDesu\Kurisu"
!define CANDIDATEKEY "Software\Microsoft\Windows\CurrentVersion\Uninstall\Kurisu Native"
!define MUI_ICON "kurisu.ico"
!define MUI_UNICON "kurisu.ico"
Name "Kurisu"
OutFile "${OUTPUT}"
InstallDir "$LOCALAPPDATA\Kurisu"
InstallDirRegKey HKCU "${PRODUCTKEY}" ""
VIProductVersion "${WINDOWS_VERSION}"
VIAddVersionKey /LANG=1033 "ProductName" "Kurisu"
VIAddVersionKey /LANG=1033 "ProductVersion" "${VERSION}"
VIAddVersionKey /LANG=1033 "FileVersion" "${VERSION}"
VIAddVersionKey /LANG=1033 "FileDescription" "Kurisu installer"
VIAddVersionKey /LANG=1033 "LegalCopyright" "CateDesu"

Var CandidateDir
Var RegisteredDir
Var MoveFlags
Var StopAttempts
Var InstallerMutex
Var RestoreFailed
Var SwapFailure
Var OwnsRegistration
Var KeyOwned
Var BackedUpExe
Var PlacedExe
Var BackedUpUninstaller
Var PlacedUninstaller
Var BackedUpLicense
Var PlacedLicense
Var BackedUpNotices
Var PlacedNotices
Var BackedUpIcon
Var PlacedIcon

!insertmacro MUI_PAGE_WELCOME
!insertmacro MUI_PAGE_LICENSE "..\..\LICENSE"
!insertmacro MUI_PAGE_INSTFILES
!define MUI_FINISHPAGE_RUN "$INSTDIR\kurisu.exe"
!define MUI_FINISHPAGE_RUN_FUNCTION LaunchKurisu
!insertmacro MUI_PAGE_FINISH
!insertmacro MUI_UNPAGE_CONFIRM
!insertmacro MUI_UNPAGE_INSTFILES
!insertmacro MUI_LANGUAGE "English"

Function LaunchKurisu
  System::Call 'kernel32::GetEnvironmentVariableW(w "KURISU_UPDATE_DATA_DIR", w .r0, i ${NSIS_MAX_STRLEN}) i .r1 ?e'
  Pop $2
  ${If} $1 == 0
  ${AndIf} $2 == 203
    Exec '"$INSTDIR\kurisu.exe"'
    Return
  ${EndIf}
  System::Call 'kernel32::SetEnvironmentVariableW(w "KURISU_UPDATE_DATA_DIR", p 0)'
  StrLen $2 '"$INSTDIR\kurisu.exe" --data-dir ""'
  IntOp $2 $2 + $1
  ${If} $1 == 0
  ${OrIf} $2 >= ${NSIS_MAX_STRLEN}
    MessageBox MB_OK|MB_ICONEXCLAMATION "The update finished, but Kurisu could not reopen this profile. Start Kurisu with your original --data-dir path." /SD IDOK
    Return
  ${EndIf}
  Exec '"$INSTDIR\kurisu.exe" --data-dir "$0"'
FunctionEnd

; NSIS runs as x86, so PROCESSENTRY32W has a 36-byte header.
!macro ProcessGuard Prefix
Function ${Prefix}EnsureStopped
  StrCpy $StopAttempts 0
  retry:
  StrCpy $5 1
  System::Call 'kernel32::CreateToolhelp32Snapshot(i 2, i 0) p .r0'
  StrCmp $0 -1 done
  System::Alloc 556
  Pop $1
  StrCmp $1 0 close
  System::Call '*$1(i 556)'
  System::Call 'kernel32::Process32FirstW(p r0, p r1) i .r2'
  StrCmp $2 0 free
  loop:
    IntOp $3 $1 + 36
    System::Call '*$3(&w260 .r4)'
    StrCmp $4 "kurisu.exe" free
    StrCmp $4 "kurisu-native.exe" free
    System::Call 'kernel32::Process32NextW(p r0, p r1) i .r2 ?e'
    Pop $6
    StrCmp $2 0 finished loop
  finished:
    ${If} $6 == 18
      StrCpy $5 0
    ${EndIf}
  free:
    System::Free $1
  close:
    System::Call 'kernel32::CloseHandle(p r0)'
  done:
  ${If} $5 <> 0
    IntOp $StopAttempts $StopAttempts + 1
    ${If} $StopAttempts < 20
      Sleep 500
      Goto retry
    ${EndIf}
    MessageBox MB_RETRYCANCEL|MB_ICONEXCLAMATION "Quit Kurisu and Kurisu Native, including their tray processes, then retry. No program or profile has been removed." /SD IDCANCEL IDRETRY retry
    Call ${Prefix}CloseInstallerMutex
    Abort
  ${EndIf}
FunctionEnd
!macroend
!insertmacro ProcessGuard ""
!insertmacro ProcessGuard "un."

Function .onInit
  ${IfNot} ${RunningX64}
    MessageBox MB_OK|MB_ICONSTOP "Kurisu requires 64-bit Windows."
    Abort
  ${EndIf}
  SetShellVarContext current
  SetRegView 64
  ReadRegStr $0 HKLM "${UNINSTKEY}" "UninstallString"
  ${If} $0 != ""
    MessageBox MB_OK|MB_ICONSTOP "An all-users Kurisu installation exists. Keep it and contact the maintainer before installing this per-user release."
    Abort
  ${EndIf}
  SetRegView 32
  ReadRegStr $0 HKLM "${UNINSTKEY}" "UninstallString"
  ${If} $0 != ""
    MessageBox MB_OK|MB_ICONSTOP "An all-users Kurisu installation exists. Keep it and contact the maintainer before installing this per-user release."
    Abort
  ${EndIf}
  SetRegView 64
FunctionEnd

!macro FailWithMessage Prefix Message
  Call ${Prefix}CloseInstallerMutex
  MessageBox MB_OK|MB_ICONSTOP "${Message}" /SD IDOK
  Call ${Prefix}FailInstall
!macroend

!macro MutexGuard Prefix
Function ${Prefix}AcquireInstallerMutex
  System::Call 'kernel32::CreateMutexW(p 0, i 0, w "Local\Kurisu-Installer-Lock") p .r0 ?e'
  Pop $1
  StrCpy $InstallerMutex $0
  ${If} $0 == 0
  ${OrIf} $1 == 183
    !insertmacro FailWithMessage "${Prefix}" "Kurisu could not lock the installation. Close other Kurisu installers and try again. The program and its registration have not been replaced."
  ${EndIf}
FunctionEnd

Function ${Prefix}CloseInstallerMutex
  ${If} $InstallerMutex != ""
  ${AndIf} $InstallerMutex != 0
    System::Call 'kernel32::CloseHandle(p $InstallerMutex)'
    StrCpy $InstallerMutex 0
  ${EndIf}
FunctionEnd

Function ${Prefix}FailInstall
  Call ${Prefix}CloseInstallerMutex
  SetErrorLevel 1
  Quit
FunctionEnd
!macroend
!insertmacro MutexGuard ""
!insertmacro MutexGuard "un."

!include "windows-registration.nsh"

!macro RecoverBackup Name
  ${If} ${FileExists} "$INSTDIR\.kurisu-install.tmp\${Name}.bak"
    System::Call 'kernel32::MoveFileExW(w "$INSTDIR\.kurisu-install.tmp\${Name}.bak", w "$INSTDIR\${Name}", i 1) i .r0'
    ${If} $0 == 0
      StrCpy $RestoreFailed 1
    ${EndIf}
  ${Else}
    ReadINIStr $1 "$INSTDIR\.kurisu-install.tmp\.swapping" "absent" "${Name}"
    ${If} $1 == 1
    ${AndIfNot} ${FileExists} "$INSTDIR\.kurisu-install.tmp\${Name}"
    ${AndIf} ${FileExists} "$INSTDIR\${Name}"
      ClearErrors
      Delete "$INSTDIR\${Name}"
      ${If} ${Errors}
        StrCpy $RestoreFailed 1
      ${EndIf}
    ${EndIf}
  ${EndIf}
!macroend

!macro SwapRecovery Prefix RetryAction
Function ${Prefix}RemoveSwapMarker
  StrCpy $2 0
  retry:
  Delete "$INSTDIR\.kurisu-install.tmp\.swapping"
  ${If} ${FileExists} "$INSTDIR\.kurisu-install.tmp\.swapping"
    IntOp $2 $2 + 1
    ${If} $2 < 10
      Sleep 100
      Goto retry
    ${EndIf}
  ${EndIf}
FunctionEnd

Function ${Prefix}RecoverInterruptedSwap
  ${IfNot} ${FileExists} "$INSTDIR\.kurisu-install.tmp\.swapping"
    Return
  ${EndIf}
  StrCpy $RestoreFailed 0
  !insertmacro RecoverBackup "kurisu.exe"
  !if "${Prefix}" == "un."
    ; Keep the registered uninstaller usable until uninstall succeeds.
    ${IfNot} ${FileExists} "$INSTDIR\uninstall.exe"
      !insertmacro RecoverBackup "uninstall.exe"
    ${ElseIf} ${FileExists} "$INSTDIR\.kurisu-install.tmp\uninstall.exe.bak"
      ; Retain the swap marker if the backup cannot be removed.
      System::Call 'kernel32::CreateFileW(w "$INSTDIR\.kurisu-install.tmp\uninstall.exe.bak", i 0x10000, i 7, p 0, i 3, i 0, p 0) p .r0'
      ${If} $0 == -1
        StrCpy $RestoreFailed 1
      ${Else}
        System::Call 'kernel32::CloseHandle(p r0)'
      ${EndIf}
    ${EndIf}
  !else
    !insertmacro RecoverBackup "uninstall.exe"
  !endif
  !insertmacro RecoverBackup "LICENSE"
  !insertmacro RecoverBackup "THIRD_PARTY_NOTICES.txt"
  !insertmacro RecoverBackup "kurisu.ico"
  ${If} $RestoreFailed == 0
    Call ${Prefix}RestoreRegistration
  ${EndIf}
  ${If} $RestoreFailed == 0
    Call ${Prefix}RemoveSwapMarker
  ${EndIf}
  ${If} ${FileExists} "$INSTDIR\.kurisu-install.tmp\.swapping"
    !insertmacro FailWithMessage "${Prefix}" "Kurisu could not restore its previous installation. Recovery files are in $INSTDIR\.kurisu-install.tmp. Check folder and registry permissions and ${RetryAction}."
  ${EndIf}
FunctionEnd
!macroend
!insertmacro SwapRecovery "" "run the installer again"
!insertmacro SwapRecovery "un." "retry uninstalling"

!macro CleanStagingDir Prefix
  ${If} ${FileExists} "$INSTDIR\.kurisu-install.tmp"
  ${AndIfNot} ${FileExists} "$INSTDIR\.kurisu-install.tmp\.swapping"
    ClearErrors
    Delete "$INSTDIR\.kurisu-install.tmp\kurisu.exe"
    Delete "$INSTDIR\.kurisu-install.tmp\uninstall.exe"
    Delete "$INSTDIR\.kurisu-install.tmp\LICENSE"
    Delete "$INSTDIR\.kurisu-install.tmp\THIRD_PARTY_NOTICES.txt"
    Delete "$INSTDIR\.kurisu-install.tmp\kurisu.ico"
    Delete "$INSTDIR\.kurisu-install.tmp\kurisu.exe.bak"
    Delete "$INSTDIR\.kurisu-install.tmp\uninstall.exe.bak"
    Delete "$INSTDIR\.kurisu-install.tmp\LICENSE.bak"
    Delete "$INSTDIR\.kurisu-install.tmp\THIRD_PARTY_NOTICES.txt.bak"
    Delete "$INSTDIR\.kurisu-install.tmp\kurisu.ico.bak"
    Delete "$INSTDIR\.kurisu-install.tmp\.owner"
    Delete "$INSTDIR\.kurisu-install.tmp\.registration"
    Delete "$INSTDIR\.kurisu-install.tmp\.registering"
    !if "${Prefix}" == "un."
      ${If} ${Errors}
        !insertmacro FailWithMessage "un." "Kurisu could not remove its staged files. Close programs using $INSTDIR\.kurisu-install.tmp and retry uninstalling."
      ${EndIf}
    !endif
    RMDir "$INSTDIR\.kurisu-install.tmp"
  ${EndIf}
!macroend

!macro CheckStagedFile
  ${If} ${Errors}
    SetOutPath "$INSTDIR"
    !insertmacro CleanStagingDir ""
    !insertmacro FailWithMessage "" "Kurisu could not install a required program file. Close programs using the installation folder and check its permissions, then run the installer again. The program and its registration have not been replaced."
  ${EndIf}
!macroend

!macro RollbackSingleFile Name BackedUpVar PlacedVar
  ${If} ${BackedUpVar} == 1
    System::Call 'kernel32::MoveFileExW(w "$INSTDIR\.kurisu-install.tmp\${Name}.bak", w "$INSTDIR\${Name}", i 1) i .r0'
    ${If} $0 == 0
      StrCpy $RestoreFailed 1
    ${EndIf}
  ${ElseIf} ${PlacedVar} == 1
    ClearErrors
    Delete "$INSTDIR\${Name}"
    ${If} ${Errors}
      StrCpy $RestoreFailed 1
    ${EndIf}
  ${EndIf}
!macroend

Function RollbackStagedSwap
  !insertmacro RollbackSingleFile "kurisu.ico" $BackedUpIcon $PlacedIcon
  !insertmacro RollbackSingleFile "THIRD_PARTY_NOTICES.txt" $BackedUpNotices $PlacedNotices
  !insertmacro RollbackSingleFile "LICENSE" $BackedUpLicense $PlacedLicense
  ${If} $PlacedUninstaller == 1
    !insertmacro RollbackSingleFile "uninstall.exe" $BackedUpUninstaller $PlacedUninstaller
  ${EndIf}
  ${If} $PlacedExe == 1
    !insertmacro RollbackSingleFile "kurisu.exe" $BackedUpExe $PlacedExe
  ${EndIf}
  ${If} $RestoreFailed == 0
    Call RestoreRegistration
  ${EndIf}
  ${If} $RestoreFailed == 0
    Call RemoveSwapMarker
    ${IfNot} ${FileExists} "$INSTDIR\.kurisu-install.tmp\.swapping"
      !insertmacro CleanStagingDir ""
      !insertmacro FailWithMessage "" "Kurisu could not $SwapFailure. Its previous files and registration have been restored. Check folder and registry permissions, then run the installer again."
    ${EndIf}
  ${EndIf}
  !insertmacro FailWithMessage "" "Kurisu could not finish restoring its previous installation. Recovery files are in $INSTDIR\.kurisu-install.tmp. Check folder and registry permissions, then run the installer again."
FunctionEnd

!macro RecordAbsentFile Name
  ClearErrors
  WriteINIStr "$INSTDIR\.kurisu-install.tmp\.swapping" "absent" "${Name}" "1"
  ${If} ${Errors}
    Call RollbackStagedSwap
  ${EndIf}
!macroend

!macro PlaceStagedFile Name PlacedVar
  System::Call 'kernel32::MoveFileExW(w "$INSTDIR\.kurisu-install.tmp\${Name}", w "$INSTDIR\${Name}", i $MoveFlags) i .r0'
  ${If} $0 == 0
    Call RollbackStagedSwap
  ${EndIf}
  StrCpy ${PlacedVar} 1
!macroend

!macro SwapStagedFile Name BackedUpVar PlacedVar
  ${If} $RegisteredDir != ""
  ${AndIf} ${FileExists} "$INSTDIR\${Name}"
    System::Call 'kernel32::MoveFileExW(w "$INSTDIR\${Name}", w "$INSTDIR\.kurisu-install.tmp\${Name}.bak", i 1) i .r0'
    ${If} $0 == 0
      Call RollbackStagedSwap
    ${EndIf}
    StrCpy ${BackedUpVar} 1
  ${Else}
    !insertmacro RecordAbsentFile "${Name}"
  ${EndIf}
  !insertmacro PlaceStagedFile "${Name}" ${PlacedVar}
!macroend

!macro CopySwapBackup Name BackedUpVar
  ${If} $RegisteredDir != ""
  ${AndIf} ${FileExists} "$INSTDIR\${Name}"
    System::Call 'kernel32::CopyFileW(w "$INSTDIR\${Name}", w "$INSTDIR\.kurisu-install.tmp\${Name}.bak", i 1) i .r0'
    ${If} $0 == 0
      !insertmacro CleanStagingDir ""
      !insertmacro FailWithMessage "" "Kurisu could not back up ${Name}. Close programs using this installation and check the folder permissions, then retry."
    ${EndIf}
    StrCpy ${BackedUpVar} 1
  ${EndIf}
!macroend

!macro DirectoryIdentity Path Result
  StrCpy ${Result} ""
  System::Call 'kernel32::CreateFileW(w "${Path}", i 0, i 7, p 0, i 3, i 0x02000000, p 0) p .r0'
  ${If} $0 != -1
    System::Alloc 24
    Pop $1
    System::Call 'kernel32::GetFileInformationByHandleEx(p r0, i 18, p r1, i 24) i .r2'
    ${If} $2 != 0
      System::Call '*$1(l .r2, l .r3, l .r4)'
      ${If} $3 != 0
      ${OrIf} $4 != 0
        ${If} $3 != -1
        ${OrIf} $4 != -1
          StrCpy ${Result} "$2/$3/$4"
        ${EndIf}
      ${EndIf}
    ${EndIf}
    System::Free $1
    System::Call 'kernel32::CloseHandle(p r0)'
  ${EndIf}
!macroend

!macro CheckWritableTarget Path Message
  System::Call 'kernel32::CreateFileW(w "${Path}", i 0x40000000, i 1, p 0, i 3, i 0x80, p 0) p .r0 ?e'
  Pop $1
  ${If} $0 == -1
    ${If} $1 <> 2
      !insertmacro FailWithMessage "" "${Message}"
    ${EndIf}
  ${Else}
    System::Call 'kernel32::CloseHandle(p r0)'
  ${EndIf}
!macroend

!macro CheckCandidateRemovableFile Path Name
  System::Call 'kernel32::GetFileAttributesW(w "${Path}") i .r0 ?e'
  Pop $1
  ${If} $0 != -1
    IntOp $0 $0 & 0x11
    ${If} $0 != 0
      DetailPrint "Could not remove the previous Kurisu Native ${Name}. Its registration was kept."
      Goto candidate_cleanup_done
    ${EndIf}
  ${ElseIf} $1 != 2
  ${AndIf} $1 != 3
    DetailPrint "Could not remove the previous Kurisu Native ${Name}. Its registration was kept."
    Goto candidate_cleanup_done
  ${EndIf}
  System::Call 'kernel32::CreateFileW(w "${Path}", i 0x10000, i 7, p 0, i 3, i 0, p 0) p .r0 ?e'
  Pop $1
  ${If} $0 != -1
    System::Call 'kernel32::CloseHandle(p r0)'
  ${ElseIf} $1 != 2
  ${AndIf} $1 != 3
    DetailPrint "Could not remove the previous Kurisu Native ${Name}. Its registration was kept."
    Goto candidate_cleanup_done
  ${EndIf}
!macroend

!macro RemoveCandidateFile Path Name
  System::Call 'kernel32::DeleteFileW(w "${Path}") i .r0 ?e'
  Pop $1
  ${If} $0 == 0
  ${AndIf} $1 != 2
  ${AndIf} $1 != 3
    DetailPrint "Could not remove the previous Kurisu Native ${Name}. Its registration was kept."
    Goto candidate_cleanup_done
  ${EndIf}
!macroend

!macro CheckFreshTarget Name
  System::Call 'kernel32::GetFileAttributesW(w "$INSTDIR\${Name}") i .r0 ?e'
  Pop $1
  ${If} $0 != -1
  ${OrIf} $1 != 2
    !insertmacro FailWithMessage "" "Kurisu cannot replace an existing ${Name} in an unregistered folder. Choose a different installation folder."
  ${EndIf}
!macroend

Function CheckInstallDestination
  ${If} $RegisteredDir == ""
  ${AndIf} ${FileExists} "$INSTDIR\.kurisu-install.tmp"
    ReadINIStr $0 "$INSTDIR\.kurisu-install.tmp\.owner" "Kurisu" "stage"
    ${If} $0 != 1
      ; Earlier releases wrote the registration journal before beginning a swap.
      ${IfNot} ${FileExists} "$INSTDIR\.kurisu-install.tmp\.swapping"
        Goto unknown_stage
      ${EndIf}
      ${IfNot} ${FileExists} "$INSTDIR\.kurisu-install.tmp\.registration"
      ${AndIfNot} ${FileExists} "$INSTDIR\.kurisu-install.tmp\.registering"
        Goto unknown_stage
      ${EndIf}
    ${EndIf}
  ${EndIf}
  Call RecoverInterruptedSwap
  ReadRegStr $RegisteredDir HKCU "${PRODUCTKEY}" ""
  StrCpy $MoveFlags 9
  ${If} $RegisteredDir == ""
    ; Never replace a file that appeared after the initial check.
    StrCpy $MoveFlags 8
    !insertmacro CheckFreshTarget "kurisu.exe"
    !insertmacro CheckFreshTarget "uninstall.exe"
    !insertmacro CheckFreshTarget "LICENSE"
    !insertmacro CheckFreshTarget "THIRD_PARTY_NOTICES.txt"
    !insertmacro CheckFreshTarget "kurisu.ico"
  ${ElseIf} $RegisteredDir != $INSTDIR
    !insertmacro FailWithMessage "" "Kurisu restored a different installation folder. Run the installer again."
  ${EndIf}
  Return
  unknown_stage:
    !insertmacro FailWithMessage "" "Kurisu could not verify the existing staging folder. Choose a different installation folder."
FunctionEnd

; WordFunc treats leading zeros as significant. Normalize numeric components first.
Function NormalizeVersion
  StrCpy $1 ""
  StrCpy $2 0
  StrCpy $3 0
  StrCpy $4 $0 1
  StrCmp $4 "v" 0 +2
  StrCpy $0 $0 "" 1
  next_digit:
    StrCpy $4 $0 1
    StrCpy $0 $0 "" 1
    ${If} $4 == "."
    ${OrIf} $4 == ""
      StrCmp $3 0 invalid
      StrCpy $1 "$1$2"
      StrCmp $4 "" done
      StrCpy $1 "$1."
      StrCpy $2 0
      StrCpy $3 0
    ${Else}
      IntOp $5 $4 + 0
      StrCmp $5 $4 0 invalid
      IntOp $2 $2 * 10
      IntOp $2 $2 + $5
      IntCmp $2 65535 +1 +1 invalid
      StrCpy $3 1
    ${EndIf}
    Goto next_digit
  invalid:
    StrCpy $1 ""
  done:
FunctionEnd

Function CheckInstalledVersion
  ReadRegStr $0 HKCU "${UNINSTKEY}" "DisplayVersion"
  Call NormalizeVersion
  ${If} $1 != ""
    StrCpy $6 $1
    StrCpy $0 "${VERSION}"
    Call NormalizeVersion
    ${VersionCompare} "$6" "$1" $0
    ${If} $0 == 1
      !insertmacro FailWithMessage "" "A newer version of Kurisu is already installed. Use the installed version or download a newer installer."
    ${EndIf}
  ${EndIf}
FunctionEnd

!macro CheckCandidateKey Path
  System::Call 'advapi32::RegOpenKeyExW(p 0x80000001, w "${Path}", i 0, i 0x10209, *p .r1) i .r0'
  ${If} $0 == 0
    System::Call 'advapi32::RegCloseKey(p r1)'
  ${ElseIf} $0 != 2
    Goto candidate_key_blocked
  ${EndIf}
!macroend

!macro RemoveCandidateKey Path
  System::Call 'advapi32::RegDeleteKeyExW(p 0x80000001, w "${Path}", i 0x200, i 0) i .r0'
  ${If} $0 != 0
  ${AndIf} $0 != 2
    Goto candidate_key_blocked
  ${EndIf}
!macroend

Section "Kurisu"
  Call EnsureStopped
  Call AcquireInstallerMutex
  ReadRegStr $RegisteredDir HKCU "${PRODUCTKEY}" ""
  ${If} $RegisteredDir != ""
    StrCpy $INSTDIR $RegisteredDir
  ${EndIf}
  ClearErrors
  SetOutPath "$INSTDIR"
  ${If} ${Errors}
    !insertmacro FailWithMessage "" "Kurisu could not prepare its installation folder. Close programs using the installation folder and check its permissions, then run the installer again. The program and its registration have not been replaced."
  ${EndIf}
  Call CheckInstallDestination
  Call CheckInstalledVersion
  !insertmacro CheckWritableTarget "$INSTDIR\uninstall.exe" "Kurisu could not create its uninstaller. Close programs using this installation and check the folder permissions, then retry. The program and its registration have not been replaced."
  !insertmacro CheckWritableTarget "$INSTDIR\kurisu.exe" "Kurisu could not install a required program file. Close programs using the installation folder and check its permissions, then run the installer again. The program and its registration have not been replaced."
  !insertmacro CheckWritableTarget "$INSTDIR\LICENSE" "Kurisu could not install a required program file. Close programs using the installation folder and check its permissions, then run the installer again. The program and its registration have not been replaced."
  !insertmacro CheckWritableTarget "$INSTDIR\THIRD_PARTY_NOTICES.txt" "Kurisu could not install a required program file. Close programs using the installation folder and check its permissions, then run the installer again. The program and its registration have not been replaced."
  !insertmacro CheckWritableTarget "$INSTDIR\kurisu.ico" "Kurisu could not install a required program file. Close programs using the installation folder and check its permissions, then run the installer again. The program and its registration have not been replaced."
  !insertmacro CleanStagingDir ""
  ${If} ${FileExists} "$INSTDIR\.kurisu-install.tmp"
    !insertmacro FailWithMessage "" "Kurisu could not clear its staging folder. Close programs using $INSTDIR\.kurisu-install.tmp and retry."
  ${EndIf}
  ClearErrors
  SetOutPath "$INSTDIR\.kurisu-install.tmp"
  ${If} ${Errors}
    !insertmacro FailWithMessage "" "Kurisu could not prepare its installation folder. Close programs using the installation folder and check its permissions, then run the installer again. The program and its registration have not been replaced."
  ${EndIf}
  ClearErrors
  WriteINIStr "$INSTDIR\.kurisu-install.tmp\.owner" "Kurisu" "stage" "1"
  !insertmacro CheckStagedFile
  ClearErrors
  File /oname=kurisu.exe "${BINARY}"
  !insertmacro CheckStagedFile
  ClearErrors
  File "..\..\LICENSE"
  !insertmacro CheckStagedFile
  ClearErrors
  File /oname=THIRD_PARTY_NOTICES.txt "${NOTICES}"
  !insertmacro CheckStagedFile
  ClearErrors
  File /oname=kurisu.ico "kurisu.ico"
  !insertmacro CheckStagedFile
  ClearErrors
  WriteUninstaller "$INSTDIR\.kurisu-install.tmp\uninstall.exe"
  ${If} ${Errors}
    SetOutPath "$INSTDIR"
    !insertmacro CleanStagingDir ""
    !insertmacro FailWithMessage "" "Kurisu could not create its uninstaller. Close programs using this installation and check the folder permissions, then retry. The program and its registration have not been replaced."
  ${EndIf}
  SetOutPath "$INSTDIR"
  Call SnapshotRegistration
  ${If} $RegFailed != 0
    !insertmacro CleanStagingDir ""
    !insertmacro FailWithMessage "" "Kurisu could not back up its registration. Check folder and registry permissions, then run the installer again."
  ${EndIf}
  StrCpy $SwapFailure "replace its installed files"
  StrCpy $RestoreFailed 0
  StrCpy $BackedUpExe 0
  StrCpy $PlacedExe 0
  StrCpy $BackedUpUninstaller 0
  StrCpy $PlacedUninstaller 0
  StrCpy $BackedUpLicense 0
  StrCpy $PlacedLicense 0
  StrCpy $BackedUpNotices 0
  StrCpy $PlacedNotices 0
  StrCpy $BackedUpIcon 0
  StrCpy $PlacedIcon 0
  ; Finish backups before the marker makes them eligible for recovery.
  !insertmacro CopySwapBackup "kurisu.exe" $BackedUpExe
  !insertmacro CopySwapBackup "uninstall.exe" $BackedUpUninstaller
  ClearErrors
  FileOpen $0 "$INSTDIR\.kurisu-install.tmp\.swapping" w
  ${If} ${Errors}
    !insertmacro CleanStagingDir ""
    !insertmacro FailWithMessage "" "Kurisu could not prepare its installation folder. Close programs using the installation folder and check its permissions, then run the installer again. The program and its registration have not been replaced."
  ${EndIf}
  FileClose $0
  ${If} $BackedUpExe == 0
    !insertmacro RecordAbsentFile "kurisu.exe"
  ${EndIf}
  !insertmacro PlaceStagedFile "kurisu.exe" $PlacedExe
  ${If} $BackedUpUninstaller == 0
    !insertmacro RecordAbsentFile "uninstall.exe"
  ${EndIf}
  !insertmacro PlaceStagedFile "uninstall.exe" $PlacedUninstaller
  !insertmacro SwapStagedFile "LICENSE" $BackedUpLicense $PlacedLicense
  !insertmacro SwapStagedFile "THIRD_PARTY_NOTICES.txt" $BackedUpNotices $PlacedNotices
  !insertmacro SwapStagedFile "kurisu.ico" $BackedUpIcon $PlacedIcon
  StrCpy $SwapFailure "register the installation"
  Call RegisterInstallation
  StrCpy $SwapFailure "commit the installation"
  ; The marker keeps files and registration recoverable until both are ready.
  Call RemoveSwapMarker
  ${If} ${FileExists} "$INSTDIR\.kurisu-install.tmp\.swapping"
    Call RollbackStagedSwap
  ${EndIf}
  !insertmacro CleanStagingDir ""
  SetRegView 32
  ReadRegStr $CandidateDir HKCU "Software\Kurisu Native" "InstallDir"
  SetRegView 64
  ${If} $CandidateDir == "$LOCALAPPDATA\Programs\Kurisu Native"
    StrCpy $0 "$SMPROGRAMS\Kurisu Native.lnk"
    StrCpy $1 "$CandidateDir\kurisu-native.exe"
    Call IsOwnedShortcut
    StrCpy $7 $0
    ${If} $7 == -1
      DetailPrint "Could not read the previous Kurisu Native shortcut. Its registration was kept."
      Goto candidate_cleanup_done
    ${EndIf}
    !insertmacro DirectoryIdentity "$CandidateDir" $5
    ${If} $5 == ""
      System::Call 'kernel32::GetFileAttributesW(w "$CandidateDir") i .r0 ?e'
      Pop $1
      ${If} $0 != -1
        Goto candidate_identity_unavailable
      ${EndIf}
      ${If} $1 != 2
      ${AndIf} $1 != 3
        Goto candidate_identity_unavailable
      ${EndIf}
    ${Else}
      !insertmacro DirectoryIdentity "$INSTDIR" $6
      ${If} $6 == ""
        Goto candidate_identity_unavailable
      ${EndIf}
    ${EndIf}
    ${If} $7 == 1
      !insertmacro CheckCandidateRemovableFile "$SMPROGRAMS\Kurisu Native.lnk" "shortcut"
    ${EndIf}
    ${If} $5 != ""
    ${AndIf} $5 != $6
      !insertmacro CheckCandidateRemovableFile "$CandidateDir\kurisu-native.exe" "executable"
      !insertmacro CheckCandidateRemovableFile "$CandidateDir\uninstall.exe" "uninstaller"
      !insertmacro CheckCandidateRemovableFile "$CandidateDir\LICENSE" "license"
      !insertmacro CheckCandidateRemovableFile "$CandidateDir\THIRD_PARTY_NOTICES.txt" "notices"
    ${EndIf}
    !insertmacro CheckCandidateKey "Software\Kurisu Native"
    !insertmacro CheckCandidateKey "${CANDIDATEKEY}"
    ; Keep InstallDir until every cleanup step succeeds so upgrades can retry.
    !insertmacro RemoveCandidateKey "${CANDIDATEKEY}"
    ${If} $7 == 1
      !insertmacro RemoveCandidateFile "$SMPROGRAMS\Kurisu Native.lnk" "shortcut"
    ${EndIf}
    ${If} $5 != ""
    ${AndIf} $5 != $6
      !insertmacro RemoveCandidateFile "$CandidateDir\LICENSE" "license"
      !insertmacro RemoveCandidateFile "$CandidateDir\THIRD_PARTY_NOTICES.txt" "notices"
      !insertmacro RemoveCandidateFile "$CandidateDir\kurisu-native.exe" "executable"
      !insertmacro RemoveCandidateFile "$CandidateDir\uninstall.exe" "uninstaller"
      RMDir "$CandidateDir"
    ${EndIf}
    !insertmacro RemoveCandidateKey "Software\Kurisu Native"
  ${EndIf}
  Goto candidate_cleanup_done
  candidate_key_blocked:
  DetailPrint "Could not remove the previous Kurisu Native registration. A later install can retry cleanup."
  Goto candidate_cleanup_done
  candidate_identity_unavailable:
  DetailPrint "Could not verify the previous Kurisu Native installation. Its registration was kept."
  candidate_cleanup_done:
  Call CloseInstallerMutex
SectionEnd

Function un.onInit
  SetShellVarContext current
  SetRegView 64
FunctionEnd

!macro CheckRegisteredPath Name Suffix
  ${If} $RegKey != 0
    ClearErrors
    ReadRegStr $0 HKCU "$RegPath" "${Name}"
    ${If} ${Errors}
      System::Call 'advapi32::RegQueryValueExW(p $RegKey, w "${Name}", p 0, p 0, p 0, p 0) i .r0'
      ${If} $0 != 2
        StrCpy $RegFailed 1
      ${EndIf}
    ${ElseIf} $0 != ""
      StrCpy $1 $0 1
      StrCpy $2 $0 1 -1
      ${If} $1 == '$\"'
      ${AndIf} $2 == '$\"'
        StrCpy $0 $0 -1 1
      ${EndIf}
      StrCpy $0 "$0${Suffix}"
      Call un.RequireRegisteredPath
      StrCpy $KeyOwned 1
      StrCpy $OwnsRegistration 1
    ${EndIf}
  ${EndIf}
!macroend

Function un.RequireRegisteredPath
  GetFullPathName $0 "$0"
  GetFullPathName $1 "$INSTDIR\uninstall.exe"
  ${If} $0 != ""
  ${AndIf} $0 == $1
    Return
  ${EndIf}
  GetFullPathName /SHORT $0 "$0"
  GetFullPathName /SHORT $1 "$1"
  ${If} $0 == ""
  ${OrIf} $0 != $1
    !insertmacro FailWithMessage "un." "This uninstaller belongs to a different directory. Run the uninstaller from the currently registered Kurisu installation."
  ${EndIf}
FunctionEnd

Function un.FinishRegistrationCheck
  ${If} $RegKey != 0
  ${AndIf} $KeyOwned == 0
    Call un.ReadRegistrationKeyCounts
    ${If} $1 != 0
    ${OrIf} $2 != 0
      ; A populated key with no location cannot establish ownership.
      StrCpy $RegFailed 1
    ${EndIf}
  ${EndIf}
  Call un.CloseRegistrationKey
FunctionEnd

Function un.CheckRegistrationOwner
  StrCpy $OwnsRegistration 0
  StrCpy $RegFailed 0
  StrCpy $KeyOwned 0
  StrCpy $RegPath "${PRODUCTKEY}"
  Call un.OpenRegistrationKey
  !insertmacro CheckRegisteredPath "" "\uninstall.exe"
  Call un.FinishRegistrationCheck
  StrCpy $KeyOwned 0
  StrCpy $RegPath "${UNINSTKEY}"
  Call un.OpenRegistrationKey
  !insertmacro CheckRegisteredPath "InstallLocation" "\uninstall.exe"
  !insertmacro CheckRegisteredPath "UninstallString" ""
  Call un.FinishRegistrationCheck
  ${If} $RegFailed != 0
    !insertmacro FailWithMessage "un." "Kurisu could not verify its uninstall registration. Check registry permissions and retry uninstalling."
  ${EndIf}
FunctionEnd

!macro CheckRemovablePath Path AttrMessage LockMessage
  System::Call 'kernel32::GetFileAttributesW(w "${Path}") i .r0 ?e'
  Pop $1
  ${If} $0 != -1
    IntOp $0 $0 & 0x11
    ${If} $0 != 0
      !insertmacro FailWithMessage "un." "${AttrMessage}"
    ${EndIf}
  ${ElseIf} $1 != 2
  ${AndIf} $1 != 3
    !insertmacro FailWithMessage "un." "${LockMessage}"
  ${EndIf}
  System::Call 'kernel32::CreateFileW(w "${Path}", i 0x10000, i 7, p 0, i 3, i 0, p 0) p .r0 ?e'
  Pop $1
  ${If} $0 != -1
    System::Call 'kernel32::CloseHandle(p r0)'
  ${ElseIf} $1 != 2
  ${AndIf} $1 != 3
    !insertmacro FailWithMessage "un." "${LockMessage}"
  ${EndIf}
!macroend

!macro CheckRemovableFile Name
  !insertmacro CheckRemovablePath "$INSTDIR\${Name}" "Kurisu could not remove $INSTDIR\${Name}. Check its file attributes and retry uninstalling." "Kurisu could not remove $INSTDIR\${Name}. Close programs using the installation folder and retry uninstalling."
!macroend

!macro CheckRemovableShortcut Path
  StrCpy $0 "${Path}"
  StrCpy $1 "$INSTDIR\kurisu.exe"
  Call un.IsOwnedShortcut
  ${If} $0 == -1
    !insertmacro FailWithMessage "un." "Kurisu could not verify ${Path}. Close programs using the shortcut and retry uninstalling."
  ${ElseIf} $0 == 1
    !insertmacro CheckRemovablePath "${Path}" "Kurisu could not remove ${Path}. Check its file attributes and retry uninstalling." "Kurisu could not remove ${Path}. Close programs using the shortcut and retry uninstalling."
  ${EndIf}
!macroend

!macro RemoveUninstallFile Path
  System::Call 'kernel32::DeleteFileW(w "${Path}")'
  System::Call 'kernel32::GetFileAttributesW(w "${Path}") i .r0 ?e'
  Pop $1
  ${If} $0 != -1
    StrCpy $1 0
  ${EndIf}
  ${If} $1 != 2
  ${AndIf} $1 != 3
    !insertmacro FailWithMessage "un." "Kurisu could not remove ${Path}. Close programs using the file and retry uninstalling."
  ${EndIf}
!macroend

!macro RemoveOwnedShortcut Path
  StrCpy $0 "${Path}"
  StrCpy $1 "$INSTDIR\kurisu.exe"
  Call un.IsOwnedShortcut
  ${If} $0 == -1
    !insertmacro FailWithMessage "un." "Kurisu could not verify ${Path}. Close programs using the shortcut and retry uninstalling."
  ${ElseIf} $0 == 1
    !insertmacro RemoveUninstallFile "${Path}"
  ${EndIf}
!macroend

!macro CheckRemovableKey Path
  System::Call 'advapi32::RegOpenKeyExW(p 0x80000001, w "${Path}", i 0, i 0x10109, *p .r1) i .r0'
  ${If} $0 == 0
    System::Call 'advapi32::RegCloseKey(p r1)'
  ${ElseIf} $0 != 2
    !insertmacro FailWithMessage "un." "Kurisu could not remove its uninstall registration. Check registry permissions and retry uninstalling."
  ${EndIf}
!macroend

!macro RemoveUninstallKey Path
  DeleteRegKey HKCU "${Path}"
  StrCpy $RegPath "${Path}"
  StrCpy $RegFailed 0
  Call un.OpenRegistrationKey
  ${If} $RegKey != 0
    StrCpy $RegFailed 1
  ${EndIf}
  Call un.CloseRegistrationKey
  ${If} $RegFailed != 0
    System::Call 'kernel32::GetModuleFileNameW(p 0, w .r1, i ${NSIS_MAX_STRLEN}) i .r0'
    ${If} $0 > 0
    ${AndIf} $0 < ${NSIS_MAX_STRLEN}
      System::Call 'kernel32::CopyFileW(w r1, w "$INSTDIR\uninstall.exe", i 1)'
    ${EndIf}
    !insertmacro FailWithMessage "un." "Kurisu could not remove its uninstall registration. Check registry permissions and retry uninstalling."
  ${EndIf}
!macroend

Section "Uninstall"
  Call un.AcquireInstallerMutex
  Call un.CheckRegistrationOwner
  Call un.EnsureStopped
  Call un.RecoverInterruptedSwap
  Call un.CheckRegistrationOwner
  !insertmacro CleanStagingDir "un."
  !insertmacro CheckRemovableFile "kurisu.exe"
  !insertmacro CheckRemovableFile "kurisu.ico"
  !insertmacro CheckRemovableFile "LICENSE"
  !insertmacro CheckRemovableFile "THIRD_PARTY_NOTICES.txt"
  !insertmacro CheckRemovableFile "uninstall.exe"
  ${If} $OwnsRegistration == 1
    !insertmacro CheckRemovableShortcut "$SMPROGRAMS\Kurisu.lnk"
    !insertmacro CheckRemovableShortcut "$DESKTOP\Kurisu.lnk"
    !insertmacro CheckRemovableKey "${PRODUCTKEY}"
    !insertmacro CheckRemovableKey "${UNINSTKEY}"
  ${EndIf}
  ClearErrors
  Delete "$INSTDIR\kurisu.exe"
  ${If} ${Errors}
    !insertmacro FailWithMessage "un." "Kurisu could not remove its executable. Close programs using the installation folder and check its permissions, then retry uninstalling. The uninstall entry and shortcuts have been kept."
  ${EndIf}
  Delete "$INSTDIR\kurisu.ico"
  Delete "$INSTDIR\LICENSE"
  Delete "$INSTDIR\THIRD_PARTY_NOTICES.txt"
  ${If} ${Errors}
    !insertmacro FailWithMessage "un." "Kurisu could not remove all program files. Close programs using the installation folder and retry uninstalling."
  ${EndIf}
  ${If} $OwnsRegistration == 1
    !insertmacro RemoveOwnedShortcut "$SMPROGRAMS\Kurisu.lnk"
    !insertmacro RemoveOwnedShortcut "$DESKTOP\Kurisu.lnk"
  ${EndIf}
  !insertmacro RemoveUninstallFile "$INSTDIR\uninstall.exe"
  ${If} $OwnsRegistration == 1
    !insertmacro RemoveUninstallKey "${PRODUCTKEY}"
    !insertmacro RemoveUninstallKey "${UNINSTKEY}"
  ${EndIf}
  RMDir "$INSTDIR"
  Call un.CloseInstallerMutex
SectionEnd
