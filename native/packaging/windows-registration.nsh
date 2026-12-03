Var RegFile
Var RegPath
Var RegKey
Var RegKeyBlocked
Var RegValue
Var RegHeader
Var RegData
Var RegCurrent
Var RegFailed

!define REG_EMPTY -1
!define REG_DATA_LIMIT 65536

!macro ProductRegistration Action
  !insertmacro ${Action} "" Str "$INSTDIR"
!macroend

!macro UninstallRegistration Action
  !insertmacro ${Action} "" Str "Kurisu"
  !insertmacro ${Action} "MainBinaryName" Str "kurisu.exe"
  !insertmacro ${Action} "DisplayName" Str "Kurisu"
  !insertmacro ${Action} "DisplayVersion" Str "${VERSION}"
  !insertmacro ${Action} "Publisher" Str "CateDesu"
  !insertmacro ${Action} "InstallLocation" Str '$\"$INSTDIR$\"'
  !insertmacro ${Action} "DisplayIcon" Str '$\"$INSTDIR\kurisu.ico$\"'
  !insertmacro ${Action} "UninstallString" Str '$\"$INSTDIR\uninstall.exe$\"'
  !insertmacro ${Action} "NoModify" DWORD 1
  !insertmacro ${Action} "NoRepair" DWORD 1
!macroend

!macro RegistrationReader Prefix
Function ${Prefix}OpenRegistrationKey
  StrCpy $RegKey 0
  System::Call 'advapi32::RegOpenKeyExW(p 0x80000001, w "$RegPath", i 0, i 0x101, *p .s) i .r0'
  Pop $RegKey
  ${If} $0 != 0
    StrCpy $RegKey 0
    ${If} $0 != 2
      StrCpy $RegFailed 1
    ${EndIf}
  ${EndIf}
FunctionEnd

Function ${Prefix}CloseRegistrationKey
  ${If} $RegKey != 0
    System::Call 'advapi32::RegCloseKey(p $RegKey)'
    StrCpy $RegKey 0
  ${EndIf}
FunctionEnd

Function ${Prefix}ReadRegistrationKeyCounts
  System::Call 'advapi32::RegQueryInfoKeyW(p $RegKey, p 0, p 0, p 0, *i .r1, p 0, p 0, *i .r2, p 0, p 0, p 0, p 0) i .r0'
  ${If} $0 != 0
    StrCpy $RegFailed 1
  ${EndIf}
FunctionEnd

Function ${Prefix}ReadRegistrationValue
  StrCpy $0 2
  ${If} $RegKey != 0
    System::Call '*$RegHeader(i ${REG_DATA_LIMIT})'
    System::Call 'advapi32::RegQueryValueExW(p $RegKey, w "$RegValue", p 0, *i .r1, p $RegData, p $RegHeader) i .r0'
    System::Call '*$RegHeader(i .r2)'
  ${EndIf}
  ${If} $0 == 2
    StrCpy $1 ${REG_EMPTY}
    StrCpy $2 0
  ${ElseIf} $0 != 0
    StrCpy $RegFailed 1
  ${EndIf}
FunctionEnd
!macroend
!insertmacro RegistrationReader ""
!insertmacro RegistrationReader "un."

!macro ShortcutOwnership Prefix
Function ${Prefix}SplitPath
  ; Split normalized path in $2 into parent with trailing backslash in $2 and filename in $3.
  StrLen $4 $2
  StrCpy $3 ""
  loop:
    ${If} $4 <= 0
      StrCpy $2 ""
      Return
    ${EndIf}
    IntOp $4 $4 - 1
    StrCpy $5 $2 1 $4
    ${If} $5 == '\'
      IntOp $4 $4 + 1
      StrCpy $3 $2 "" $4
      StrCpy $2 $2 $4
      Return
    ${EndIf}
    Goto loop
FunctionEnd

Function ${Prefix}IsOwnedShortcut
  ; $0 is the shortcut path and $1 is the expected executable path.
  ; Returns $0 = 1 owned, 0 absent or readable non-matching file, -1 unreadable or COM failure.
  System::Call 'kernel32::GetFileAttributesW(w r0) i .r2 ?e'
  Pop $3
  ${If} $2 == -1
    ${If} $3 == 2
    ${OrIf} $3 == 3
      StrCpy $0 0
    ${Else}
      StrCpy $0 -1
    ${EndIf}
    Return
  ${EndIf}
  IntOp $2 $2 & 0x410
  ${If} $2 != 0
    StrCpy $0 0
    Return
  ${EndIf}
  ; Hold a writer-denying read handle across IPersistFile::Load with FILE_SHARE_READ | FILE_SHARE_DELETE.
  System::Call 'kernel32::CreateFileW(w r0, i 0x80000000, i 5, p 0, i 3, i 0, p 0) p .r8 ?e'
  Pop $3
  ${If} $8 == -1
    ${If} $3 == 2
    ${OrIf} $3 == 3
      StrCpy $0 0
    ${Else}
      StrCpy $0 -1
    ${EndIf}
    Return
  ${EndIf}
  StrCpy $6 ""
  StrCpy $9 0
  System::Call 'ole32::CoInitializeEx(p 0, i 2) i .r7'
  ${If} $7 >= 0
    System::Call 'ole32::CoCreateInstance(g "{00021401-0000-0000-C000-000000000046}", p 0, i 1, g "{000214F9-0000-0000-C000-000000000046}", *p .r3) i .r2'
    ${If} $2 == 0
      System::Call '$3->0(g "{0000010B-0000-0000-C000-000000000046}", *p .r4) i .r2'
      ${If} $2 == 0
        System::Call '$4->5(w r0, i 0) i .r2'
        ${If} $2 == 0
          System::Call '$3->3(w .r6, i ${NSIS_MAX_STRLEN}, p 0, i 4) i .r2'
          ${If} $2 != 0
            StrCpy $6 ""
          ${EndIf}
        ${ElseIf} $2 = 0x80030020
        ${OrIf} $2 = 0x80030021
        ${OrIf} $2 = 0x80030005
        ${OrIf} $2 = 0x80070005
        ${OrIf} $2 = 0x80070020
        ${OrIf} $2 = 0x80070021
          StrCpy $9 1
        ${EndIf}
        System::Call '$4->2()'
      ${Else}
        StrCpy $9 1
      ${EndIf}
      System::Call '$3->2()'
    ${Else}
      StrCpy $9 1
    ${EndIf}
    System::Call 'ole32::CoUninitialize()'
  ${Else}
    StrCpy $9 1
  ${EndIf}
  System::Call 'kernel32::CloseHandle(p r8)'
  ${If} $9 != 0
    StrCpy $0 -1
    Return
  ${EndIf}
  StrCpy $0 0
  ${If} $6 != ""
    System::Call 'kernel32::ExpandEnvironmentStringsW(w r6, w .r6, i ${NSIS_MAX_STRLEN}) i .r2'
    StrCpy $3 $6 2
    StrCpy $4 $6 2 1
    ${If} $2 == 0
    ${OrIf} $2 > ${NSIS_MAX_STRLEN}
      Return
    ${EndIf}
    ${If} $3 != '\\'
    ${AndIf} $4 != ':\'
      Return
    ${EndIf}
    System::Call 'kernel32::GetFullPathNameW(w r6, i ${NSIS_MAX_STRLEN}, w .r6, p 0) i .r2'
    System::Call 'kernel32::GetFullPathNameW(w r1, i ${NSIS_MAX_STRLEN}, w .r1, p 0) i .r3'
    ${If} $2 == 0
    ${OrIf} $2 >= ${NSIS_MAX_STRLEN}
    ${OrIf} $3 == 0
    ${OrIf} $3 >= ${NSIS_MAX_STRLEN}
      Return
    ${EndIf}
    ${If} $6 == $1
      StrCpy $0 1
    ${Else}
      System::Call 'kernel32::GetShortPathNameW(w r6, w .r2, i ${NSIS_MAX_STRLEN}) i .r4'
      System::Call 'kernel32::GetShortPathNameW(w r1, w .r3, i ${NSIS_MAX_STRLEN}) i .r5'
      ${If} $4 > 0
      ${AndIf} $4 < ${NSIS_MAX_STRLEN}
      ${AndIf} $5 > 0
      ${AndIf} $5 < ${NSIS_MAX_STRLEN}
        ${If} $2 == $3
          StrCpy $0 1
        ${EndIf}
      ${Else}
        ; Uninstall and rollback remove kurisu.exe first so compare existing parent directories.
        StrCpy $2 $6
        Call ${Prefix}SplitPath
        StrCpy $6 $2
        StrCpy $7 $3
        StrCpy $2 $1
        Call ${Prefix}SplitPath
        StrCpy $1 $2
        ${If} $6 != ""
        ${AndIf} $1 != ""
        ${AndIf} $7 != ""
        ${AndIf} $7 == $3
          System::Call 'kernel32::GetShortPathNameW(w r6, w .r2, i ${NSIS_MAX_STRLEN}) i .r4'
          System::Call 'kernel32::GetShortPathNameW(w r1, w .r3, i ${NSIS_MAX_STRLEN}) i .r5'
          ${If} $4 > 0
          ${AndIf} $4 < ${NSIS_MAX_STRLEN}
          ${AndIf} $5 > 0
          ${AndIf} $5 < ${NSIS_MAX_STRLEN}
          ${AndIf} $2 == $3
            StrCpy $0 1
          ${EndIf}
        ${EndIf}
      ${EndIf}
    ${EndIf}
  ${EndIf}
FunctionEnd
!macroend
!insertmacro ShortcutOwnership ""
!insertmacro ShortcutOwnership "un."

!macro SnapshotValue Name Kind Value
  ${If} $RegFailed == 0
    StrCpy $RegValue "${Name}"
    Call SnapshotRegistrationValue
  ${EndIf}
!macroend

; Record the registry type and original bytes, including absent values.
Function SnapshotRegistrationValue
  Call ReadRegistrationValue
  ${If} $RegFailed != 0
    Return
  ${EndIf}
  System::Call '*$RegHeader(i r1, i r2)'
  System::Call 'kernel32::WriteFile(p $RegFile, p $RegHeader, i 8, *i .r3, p 0) i .r0'
  ${If} $0 == 0
  ${OrIf} $3 != 8
    StrCpy $RegFailed 1
    Return
  ${EndIf}
  ${If} $2 != 0
    System::Call 'kernel32::WriteFile(p $RegFile, p $RegData, i r2, *i .r3, p 0) i .r0'
    ${If} $0 == 0
    ${OrIf} $3 != $2
      StrCpy $RegFailed 1
    ${EndIf}
  ${EndIf}
FunctionEnd

!macro SnapshotRegistrationKey Path Values
  ${If} $RegFailed == 0
    StrCpy $RegPath "${Path}"
    Call OpenRegistrationKey
    ${If} $RegFailed == 0
      StrCpy $0 0
      ${If} $RegKey != 0
        StrCpy $0 1
      ${EndIf}
      System::Call '*$RegHeader(i r0)'
      System::Call 'kernel32::WriteFile(p $RegFile, p $RegHeader, i 4, *i .r3, p 0) i .r0'
      ${If} $0 == 0
      ${OrIf} $3 != 4
        StrCpy $RegFailed 1
      ${EndIf}
      !insertmacro ${Values} SnapshotValue
    ${EndIf}
    Call CloseRegistrationKey
  ${EndIf}
!macroend

Function SnapshotRegistration
  StrCpy $RegFailed 0
  ClearErrors
  FileOpen $RegFile "$INSTDIR\.kurisu-install.tmp\.registration" w
  ${If} ${Errors}
    StrCpy $RegFailed 1
    Return
  ${EndIf}
  System::Alloc 8
  Pop $RegHeader
  System::Alloc ${REG_DATA_LIMIT}
  Pop $RegData
  ${If} $RegHeader == 0
  ${OrIf} $RegData == 0
    StrCpy $RegFailed 1
  ${EndIf}
  !insertmacro SnapshotRegistrationKey "${UNINSTKEY}" UninstallRegistration
  !insertmacro SnapshotRegistrationKey "${PRODUCTKEY}" ProductRegistration
  System::Call 'kernel32::FlushFileBuffers(p $RegFile) i .r0'
  ${If} $0 == 0
    StrCpy $RegFailed 1
  ${EndIf}
  System::Free $RegData
  System::Free $RegHeader
  FileClose $RegFile
FunctionEnd

!macro RestoreValue Prefix Name
  ${If} $RegFailed == 0
    StrCpy $RegValue "${Name}"
    Call ${Prefix}RestoreRegistrationValue
  ${EndIf}
!macroend
!macro RestoreInstallerValue Name Kind Value
  !insertmacro RestoreValue "" "${Name}"
!macroend
!macro RestoreUninstallerValue Name Kind Value
  !insertmacro RestoreValue "un." "${Name}"
!macroend

!macro RestoreRegistrationKey Prefix Path Values Action
  ${If} $RegFailed == 0
    StrCpy $RegPath "${Path}"
    StrCpy $RegKeyBlocked 0
    System::Call 'kernel32::ReadFile(p $RegFile, p $RegHeader, i 4, *i .r3, p 0) i .r0'
    ${If} $0 == 0
    ${OrIf} $3 != 4
      StrCpy $RegFailed 1
    ${Else}
      System::Call '*$RegHeader(i .r9)'
      Call ${Prefix}OpenRegistrationKey
      ${If} $RegFailed != 0
        StrCpy $RegFailed 0
        StrCpy $RestoreFailed 1
        StrCpy $RegKeyBlocked 1
      ${ElseIf} $9 == 1
      ${AndIf} $RegKey == 0
        System::Call 'advapi32::RegCreateKeyExW(p 0x80000001, w "$RegPath", i 0, p 0, i 0, i 0x101, p 0, *p .s, p 0) i .r0'
        Pop $RegKey
        ${If} $0 != 0
          StrCpy $RegKey 0
          StrCpy $RestoreFailed 1
          StrCpy $RegKeyBlocked 1
        ${EndIf}
      ${EndIf}
      !insertmacro ${Values} ${Action}
      ${If} $RegKey != 0
      ${AndIf} $9 == 0
      ${AndIf} $RegFailed == 0
      ${AndIf} $RegKeyBlocked == 0
        Call ${Prefix}ReadRegistrationKeyCounts
        ${If} $RegFailed != 0
          StrCpy $RegFailed 0
          StrCpy $RestoreFailed 1
        ${ElseIf} $1 == 0
        ${AndIf} $2 == 0
          Call ${Prefix}CloseRegistrationKey
          ClearErrors
          DeleteRegKey /ifempty HKCU "${Path}"
          ${If} ${Errors}
            StrCpy $RestoreFailed 1
          ${EndIf}
        ${EndIf}
      ${EndIf}
      Call ${Prefix}CloseRegistrationKey
    ${EndIf}
  ${EndIf}
!macroend

!macro RegistrationRecovery Prefix Action
Function ${Prefix}RestoreRegistrationValue
  System::Call 'kernel32::ReadFile(p $RegFile, p $RegHeader, i 8, *i .r3, p 0) i .r0'
  ${If} $0 == 0
  ${OrIf} $3 != 8
    StrCpy $RegFailed 1
    Return
  ${EndIf}
  System::Call '*$RegHeader(i .r4, i .r5)'
  ${If} $5 < 0
  ${OrIf} $5 > ${REG_DATA_LIMIT}
    StrCpy $RegFailed 1
    Return
  ${EndIf}
  ${If} $5 != 0
    System::Call 'kernel32::ReadFile(p $RegFile, p $RegCurrent, i r5, *i .r3, p 0) i .r0'
    ${If} $0 == 0
    ${OrIf} $3 != $5
      StrCpy $RegFailed 1
      Return
    ${EndIf}
  ${EndIf}
  ${If} $RegKeyBlocked != 0
    Return
  ${EndIf}
  Call ${Prefix}ReadRegistrationValue
  ${If} $RegFailed != 0
    StrCpy $RegFailed 0
    StrCpy $RestoreFailed 1
    Return
  ${EndIf}
  ; The key that refused the first write may still be read only.
  ${If} $4 == $1
  ${AndIf} $5 == $2
    System::Call 'ntdll::RtlCompareMemory(p $RegCurrent, p $RegData, p r5) p .r0'
    ${If} $0 == $5
      Return
    ${EndIf}
  ${EndIf}
  System::Call 'advapi32::RegOpenKeyExW(p 0x80000001, w "$RegPath", i 0, i 0x102, *p .r3) i .r0'
  ${If} $0 == 0
    ${If} $4 == ${REG_EMPTY}
      System::Call 'advapi32::RegDeleteValueW(p r3, w "$RegValue") i .r0'
    ${Else}
      System::Call 'advapi32::RegSetValueExW(p r3, w "$RegValue", i 0, i r4, p $RegCurrent, i r5) i .r0'
    ${EndIf}
    System::Call 'advapi32::RegCloseKey(p r3)'
  ${EndIf}
  ${If} $0 != 0
    StrCpy $RestoreFailed 1
  ${EndIf}
FunctionEnd

Function ${Prefix}RestoreRegistration
  ${IfNot} ${FileExists} "$INSTDIR\.kurisu-install.tmp\.registering"
    Return
  ${EndIf}
  ClearErrors
  FileOpen $RegFile "$INSTDIR\.kurisu-install.tmp\.registering" r
  ${If} ${Errors}
    StrCpy $RestoreFailed 1
    Return
  ${EndIf}
  StrCpy $RegFailed 0
  System::Alloc 8
  Pop $RegHeader
  System::Alloc ${REG_DATA_LIMIT}
  Pop $RegData
  System::Alloc ${REG_DATA_LIMIT}
  Pop $RegCurrent
  ${If} $RegHeader == 0
  ${OrIf} $RegData == 0
  ${OrIf} $RegCurrent == 0
    StrCpy $RegFailed 1
  ${EndIf}
  ReadINIStr $0 "$INSTDIR\.kurisu-install.tmp\.swapping" "registration" "shortcut"
  ${If} $0 == 1
    StrCpy $0 "$SMPROGRAMS\Kurisu.lnk"
    StrCpy $1 "$INSTDIR\kurisu.exe"
    Call ${Prefix}IsOwnedShortcut
    ${If} $0 == -1
      StrCpy $RestoreFailed 1
    ${ElseIf} $0 == 1
      ClearErrors
      Delete "$SMPROGRAMS\Kurisu.lnk"
      ${If} ${Errors}
      ${OrIf} ${FileExists} "$SMPROGRAMS\Kurisu.lnk"
        StrCpy $RestoreFailed 1
      ${EndIf}
    ${EndIf}
  ${EndIf}
  !insertmacro RestoreRegistrationKey "${Prefix}" "${UNINSTKEY}" UninstallRegistration ${Action}
  !insertmacro RestoreRegistrationKey "${Prefix}" "${PRODUCTKEY}" ProductRegistration ${Action}
  System::Call 'advapi32::RegFlushKey(p 0x80000001) i .r0'
  ${If} $0 != 0
  ${OrIf} $RegFailed != 0
    StrCpy $RestoreFailed 1
  ${EndIf}
  System::Free $RegCurrent
  System::Free $RegData
  System::Free $RegHeader
  FileClose $RegFile
FunctionEnd
!macroend
!insertmacro RegistrationRecovery "" RestoreInstallerValue
!insertmacro RegistrationRecovery "un." RestoreUninstallerValue

!macro WriteRegistrationValue Name Kind Value
  ClearErrors
  WriteReg${Kind} HKCU "$RegPath" "${Name}" "${Value}"
  ${If} ${Errors}
    Call RollbackStagedSwap
  ${EndIf}
  ReadReg${Kind} $0 HKCU "$RegPath" "${Name}"
  ${If} ${Errors}
    Call RollbackStagedSwap
  ${EndIf}
  StrCmpS $0 "${Value}" +2
  Call RollbackStagedSwap
!macroend

Function RegisterInstallation
  System::Call 'kernel32::MoveFileExW(w "$INSTDIR\.kurisu-install.tmp\.registration", w "$INSTDIR\.kurisu-install.tmp\.registering", i 8) i .r0'
  ${If} $0 == 0
    Call RollbackStagedSwap
  ${EndIf}
  StrCpy $RegPath "${PRODUCTKEY}"
  !insertmacro ProductRegistration WriteRegistrationValue
  StrCpy $RegPath "${UNINSTKEY}"
  !insertmacro UninstallRegistration WriteRegistrationValue
  System::Call 'advapi32::RegFlushKey(p 0x80000001) i .r0'
  ${If} $0 != 0
    Call RollbackStagedSwap
  ${EndIf}

  System::Call 'kernel32::GetFileAttributesW(w "$SMPROGRAMS\Kurisu.lnk") i .r0 ?e'
  Pop $1
  ${If} $0 == -1
    ${If} $1 != 2
    ${AndIf} $1 != 3
      Call RollbackStagedSwap
    ${EndIf}
    ClearErrors
    WriteINIStr "$INSTDIR\.kurisu-install.tmp\.swapping" "registration" "shortcut" "1"
    ${If} ${Errors}
      Call RollbackStagedSwap
    ${EndIf}
    CreateShortcut "$SMPROGRAMS\Kurisu.lnk" "$INSTDIR\kurisu.exe" "" "$INSTDIR\kurisu.ico"
    ${If} ${Errors}
      Call RollbackStagedSwap
    ${EndIf}
  ${Else}
    StrCpy $0 "$SMPROGRAMS\Kurisu.lnk"
    StrCpy $1 "$INSTDIR\kurisu.exe"
    Call IsOwnedShortcut
    ${If} $0 != 1
      StrCpy $SwapFailure "verify the Start menu shortcut at $SMPROGRAMS\Kurisu.lnk"
      Call RollbackStagedSwap
    ${EndIf}
  ${EndIf}
FunctionEnd
