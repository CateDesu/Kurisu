$ErrorActionPreference = 'Stop'
if ($env:GITHUB_ACTIONS -ne 'true' -or $env:RUNNER_ENVIRONMENT -ne 'github-hosted') {
    throw 'Installer proof runs only on a disposable GitHub hosted Windows runner'
}
$installer = @(Get-ChildItem native/target/release/bundle/Kurisu-Native_*-install.exe)
if ($installer.Count -ne 1) { throw 'Expected exactly one native installer' }
$vswhere = Join-Path ${env:ProgramFiles(x86)} 'Microsoft Visual Studio/Installer/vswhere.exe'
$dumpbin = & $vswhere -latest -products '*' -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -find 'VC\Tools\MSVC\**\bin\Hostx64\x64\dumpbin.exe' | Select-Object -First 1
if (-not $dumpbin) { throw 'MSVC dependency inspector is unavailable' }
$dependencies = & $dumpbin /dependents native/target/release/kurisu-native.exe
if ($LASTEXITCODE -ne 0) { throw 'Could not inspect native runtime dependencies' }
if ($dependencies -match '(?i)\b(?:vcruntime|msvcp|concrt)\d[^\s]*\.dll\b') {
    throw 'The native executable requires a separate Visual C++ runtime installation'
}
$installDirectory = Join-Path $env:RUNNER_TEMP 'Kurisu installer proof'
$profiles = @(
    (Join-Path $env:LOCALAPPDATA 'CateDesu/kurisu-native/data'),
    (Join-Path $env:APPDATA 'CateDesu/kurisu-native/data')
)
@'
import pathlib, sqlite3, sys
for value in sys.argv[1:]:
    root = pathlib.Path(value)
    root.mkdir(parents=True, exist_ok=False)
    db = sqlite3.connect(root / "kurisu.db")
    db.execute("PRAGMA journal_mode=WAL")
    db.execute("PRAGMA wal_autocheckpoint=0")
    db.execute("CREATE TABLE pending_change (account_id INTEGER, media_id INTEGER, progress INTEGER)")
    db.commit()
    db.execute("PRAGMA wal_checkpoint(TRUNCATE)")
    db.execute("INSERT INTO pending_change VALUES (42, 7, 3)")
    db.commit()
    saved = {path: path.read_bytes() for path in root.iterdir()}
    db.close()
    for path, content in saved.items():
        path.write_bytes(content)
    (root / ".kurisu-native-profile").write_text("kurisu-native-v1\n", encoding="utf-8")
'@ | python - @profiles
if ($LASTEXITCODE -ne 0) { throw 'Could not prepare disposable profile data' }
$profileFiles = @{}
foreach ($profile in $profiles) {
    foreach ($file in Get-ChildItem $profile -File) {
        $profileFiles[$file.FullName] = (Get-FileHash $file.FullName).Hash
    }
}
function Assert-RetainedProfiles {
    foreach ($path in $profileFiles.Keys) {
        if (-not (Test-Path $path) -or (Get-FileHash $path).Hash -ne $profileFiles[$path]) {
            throw "Installer changed retained profile file: $path"
        }
    }
}
$key = 'HKCU:\Software\CateDesu\Kurisu'
function Get-ProductDirectory {
    [Microsoft.Win32.Registry]::GetValue('HKEY_CURRENT_USER\Software\CateDesu\Kurisu', '', $null)
}
$collisionDirectory = Join-Path $env:RUNNER_TEMP 'Unrelated files'
New-Item -ItemType Directory -Path $collisionDirectory | Out-Null
foreach ($name in 'LICENSE', 'uninstall.exe', 'kurisu.exe', 'kurisu.ico', 'THIRD_PARTY_NOTICES.txt', '.kurisu-install.tmp\LICENSE') {
    $existing = Join-Path $collisionDirectory $name
    $parent = Split-Path -Parent $existing
    New-Item -ItemType Directory -Path $parent -Force | Out-Null
    Set-Content -LiteralPath $existing 'Preserve this file'
    $before = (Get-FileHash -LiteralPath $existing).Hash
    $failed = Start-Process -FilePath $installer[0].FullName -ArgumentList "/S /D=$collisionDirectory" -Wait -PassThru
    if ($failed.ExitCode -ne 1 -or (Get-ProductDirectory) -or
        (Get-FileHash -LiteralPath $existing).Hash -ne $before) {
        throw "Fresh installation failed to protect $name"
    }
    Remove-Item -LiteralPath $existing
    if ($parent -ne $collisionDirectory) { Remove-Item -LiteralPath $parent }
}
Remove-Item -LiteralPath $collisionDirectory
$initial = Start-Process -FilePath $installer[0].FullName -ArgumentList "/S /D=$installDirectory" -Wait -PassThru
if ($initial.ExitCode -ne 0) { throw "Native installer exited $($initial.ExitCode)" }
if ((Get-ProductDirectory) -ne $installDirectory) { throw 'Installation identity differs' }
if (-not (Test-Path (Join-Path $installDirectory 'kurisu.exe'))) { throw 'Executable missing' }
$shortcut = Join-Path ([Environment]::GetFolderPath('Programs')) 'Kurisu.lnk'
$shortcutBefore = (Get-FileHash -LiteralPath $shortcut).Hash
$uninstallSubKey = 'Software\Microsoft\Windows\CurrentVersion\Uninstall\Kurisu'
$uninstallKey = "HKCU:\$uninstallSubKey"
$registrationBefore = (Get-ItemProperty $uninstallKey | ConvertTo-Json -Compress)
$binaryBefore = (Get-FileHash (Join-Path $installDirectory 'kurisu.exe')).Hash
$uninstaller = Join-Path $installDirectory 'uninstall.exe'
$uninstallerBefore = (Get-FileHash $uninstaller).Hash
$savedUninstaller = Join-Path $env:RUNNER_TEMP 'kurisu-saved-uninstaller.exe'
Move-Item $uninstaller $savedUninstaller
$candidate = Join-Path $env:LOCALAPPDATA 'Programs/Kurisu Native'
New-Item -ItemType Directory -Path $candidate -Force | Out-Null
$candidateBinary = Join-Path $candidate 'kurisu-native.exe'
Set-Content $candidateBinary 'retained candidate executable'
$candidateBefore = (Get-FileHash $candidateBinary).Hash
$registry32 = [Microsoft.Win32.RegistryKey]::OpenBaseKey('CurrentUser', 'Registry32')
try {
    $candidateKey = $registry32.CreateSubKey('Software\Kurisu Native')
    try { $candidateKey.SetValue('InstallDir', $candidate) } finally { $candidateKey.Dispose() }
} finally { $registry32.Dispose() }
function Invoke-RejectedInstall {
    $failed = Start-Process -FilePath $installer[0].FullName -ArgumentList '/S' -Wait -PassThru
    if ($failed.ExitCode -eq 0) { throw 'Installer unexpectedly succeeded' }
}
function Assert-UnchangedInstall {
    param(
        [switch]$BinaryIsDirectory,
        [switch]$UninstallerIsDirectory
    )
    if ($BinaryIsDirectory) {
        if (-not (Test-Path (Join-Path $installDirectory 'kurisu.exe') -PathType Container)) {
            throw 'Rejected installation changed the obstruction'
        }
    } elseif ((Get-FileHash (Join-Path $installDirectory 'kurisu.exe')).Hash -ne $binaryBefore) {
        throw 'Rejected installation replaced the existing executable'
    }
    if ($UninstallerIsDirectory) {
        if (-not (Test-Path $uninstaller -PathType Container)) {
            throw 'Rejected installation changed the uninstaller obstruction'
        }
    } elseif ((Get-FileHash $uninstaller).Hash -ne $uninstallerBefore) {
        throw 'Rejected installation replaced the existing uninstaller'
    }
    if (Test-Path -LiteralPath (Join-Path $installDirectory '.kurisu-install.tmp')) {
        throw 'Rejected installation left staging files behind'
    }
    if ((Get-ProductDirectory) -ne $installDirectory -or
        (Get-ItemProperty $uninstallKey | ConvertTo-Json -Compress) -ne $registrationBefore) {
        throw 'Rejected installation changed registration'
    }
    if ((Get-FileHash -LiteralPath $shortcut).Hash -ne $shortcutBefore) {
        throw 'Rejected installation changed the Start menu shortcut'
    }
    if ((Get-FileHash $candidateBinary).Hash -ne $candidateBefore) {
        throw 'Rejected installation removed the candidate'
    }
    Assert-RetainedProfiles
}
function Assert-RejectedInstall {
    param(
        [switch]$BinaryIsDirectory,
        [switch]$UninstallerIsDirectory
    )
    Invoke-RejectedInstall
    Assert-UnchangedInstall @PSBoundParameters
}
function Invoke-WithUninstallWriteDenied {
    param(
        [scriptblock]$Check,
        [Security.AccessControl.RegistryRights]$DeniedRight = [Security.AccessControl.RegistryRights]::SetValue,
        [Microsoft.Win32.RegistryKey]$Base = [Microsoft.Win32.Registry]::CurrentUser,
        [string]$SubKey = $uninstallSubKey
    )
    $rights = [Security.AccessControl.RegistryRights]::ReadPermissions -bor
        [Security.AccessControl.RegistryRights]::ChangePermissions
    $registration = $Base.OpenSubKey(
        $SubKey, [Microsoft.Win32.RegistryKeyPermissionCheck]::ReadWriteSubTree, $rights
    )
    if ($null -eq $registration) { throw 'Uninstall registration is missing' }
    try {
        $section = [Security.AccessControl.AccessControlSections]::Access
        $acl = [Microsoft.Win32.RegistryAclExtensions]::GetAccessControl($registration, $section)
        $original = $acl.GetSecurityDescriptorBinaryForm()
        $acl.AddAccessRule([Security.AccessControl.RegistryAccessRule]::new(
            [Security.Principal.WindowsIdentity]::GetCurrent().User,
            $DeniedRight,
            [Security.AccessControl.AccessControlType]::Deny
        ))
        [Microsoft.Win32.RegistryAclExtensions]::SetAccessControl($registration, $acl)
        try { & $Check } finally {
            $acl.SetSecurityDescriptorBinaryForm($original, $section)
            [Microsoft.Win32.RegistryAclExtensions]::SetAccessControl($registration, $acl)
        }
    } finally { $registration.Dispose() }
}
New-Item -ItemType Directory -Path $uninstaller | Out-Null
Assert-RejectedInstall -UninstallerIsDirectory
Remove-Item $uninstaller
Copy-Item $savedUninstaller $uninstaller
$installedVersion = (Get-ItemProperty $uninstallKey).DisplayVersion
$parts = [int[]]($installedVersion.Split('.'))
if ($parts.Length -eq 3) { $parts += 0 }
for ($index = 3; $index -ge 0; $index--) {
    if ($parts[$index] -lt 65535) {
        $parts[$index]++
        try {
            Set-ItemProperty -LiteralPath $uninstallKey -Name DisplayVersion -Value ($parts -join '.')
            $registrationBefore = Get-ItemProperty $uninstallKey | ConvertTo-Json -Compress
            Assert-RejectedInstall
        } finally {
            Set-ItemProperty -LiteralPath $uninstallKey -Name DisplayVersion -Value $installedVersion
            $registrationBefore = Get-ItemProperty $uninstallKey | ConvertTo-Json -Compress
        }
        break
    }
}
$mutexName = 'Local\Kurisu-Installer-Lock'
$mutex = [Threading.Mutex]::new($true, $mutexName)
try { Assert-RejectedInstall } finally { $mutex.ReleaseMutex(); $mutex.Dispose() }
foreach ($sharing in 'Read', 'ReadWrite') {
    # ReadWrite allows the write probe but blocks replacement at the rename.
    $held = [IO.File]::Open($uninstaller, 'Open', 'Read', $sharing)
    try { Invoke-RejectedInstall } finally { $held.Dispose() }
    Assert-UnchangedInstall
}
$binary = Join-Path $installDirectory 'kurisu.exe'
$savedBinary = Join-Path $env:RUNNER_TEMP 'kurisu-retained.exe'
Move-Item $binary $savedBinary
New-Item -ItemType Directory $binary | Out-Null
Assert-RejectedInstall -BinaryIsDirectory
Remove-Item $binary
Move-Item $savedBinary $binary
$held = [IO.File]::Open($binary, 'Open', 'Read', 'Read')
try { Invoke-RejectedInstall } finally { $held.Dispose() }
Assert-UnchangedInstall
$held = [IO.File]::Open($binary, 'Open', 'ReadWrite', 'ReadWrite')
try { Invoke-RejectedInstall } finally { $held.Dispose() }
Assert-UnchangedInstall
$notices = Join-Path $installDirectory 'THIRD_PARTY_NOTICES.txt'
$savedNotices = Join-Path $env:RUNNER_TEMP 'kurisu-retained-notices.txt'
$hadNotices = Test-Path -LiteralPath $notices -PathType Leaf
if ($hadNotices) { Move-Item -LiteralPath $notices -Destination $savedNotices }
New-Item -ItemType Directory -Path $notices | Out-Null
try {
    Assert-RejectedInstall
    if (-not (Test-Path -LiteralPath $notices -PathType Container)) {
        throw 'Rejected installation changed the notices obstruction'
    }
} finally {
    if (Test-Path -LiteralPath $notices -PathType Container) { Remove-Item -LiteralPath $notices }
    if ($hadNotices) { Move-Item -LiteralPath $savedNotices -Destination $notices }
}
$stage = New-Item -ItemType Directory -Path (Join-Path $installDirectory '.kurisu-install.tmp')
$staleBackup = Join-Path $stage.FullName 'THIRD_PARTY_NOTICES.txt.bak'
Set-Content -LiteralPath $staleBackup 'Stale backup'
$held = [IO.File]::Open($staleBackup, 'Open', 'Read', 'ReadWrite')
try {
    Invoke-RejectedInstall
    if (Test-Path -LiteralPath (Join-Path $stage.FullName '.swapping')) {
        throw 'Installer reused a staging folder containing a locked backup'
    }
} finally {
    $held.Dispose()
    Remove-Item -LiteralPath $staleBackup
    Remove-Item -LiteralPath $stage.FullName
}
Assert-UnchangedInstall
$rollbackTarget = Join-Path $installDirectory 'LICENSE'
$seededLicense = -not (Test-Path -LiteralPath $rollbackTarget -PathType Leaf)
if ($seededLicense) { Set-Content -LiteralPath $rollbackTarget 'Retained license' }
$placedFile = Join-Path $installDirectory 'kurisu.ico'
$savedIcon = Join-Path $env:RUNNER_TEMP 'kurisu-retained.ico'
Move-Item -LiteralPath $placedFile -Destination $savedIcon
try {
    $licenseBefore = (Get-FileHash -LiteralPath $rollbackTarget).Hash
    $stage = New-Item -ItemType Directory -Path (Join-Path $installDirectory '.kurisu-install.tmp')
    Set-Content -LiteralPath (Join-Path $stage.FullName '.swapping') -Encoding Ascii -Value '[absent]', 'kurisu.ico=1'
    Set-Content -LiteralPath $placedFile 'Interrupted candidate'
    $backup = Join-Path $stage.FullName 'kurisu.exe.bak'
    Move-Item -LiteralPath $binary -Destination $backup
    Set-Content -LiteralPath $binary 'Interrupted executable'
    $uninstallerBackup = Join-Path $stage.FullName 'uninstall.exe.bak'
    Copy-Item -LiteralPath $savedUninstaller -Destination $uninstallerBackup
    Set-Content -LiteralPath $uninstaller 'Interrupted uninstaller'
    $held = [IO.File]::Open($binary, 'Open', 'Read', 'Read')
    try { Invoke-RejectedInstall } finally { $held.Dispose() }
    if ((Get-FileHash -LiteralPath $backup).Hash -ne $binaryBefore) {
        throw 'Failed recovery lost the original executable backup'
    }
    # Writes can open this handle's file, but renames require delete sharing.
    $held = [IO.File]::Open($rollbackTarget, 'Open', 'Read', 'ReadWrite')
    try {
        $probe = [IO.File]::Open($rollbackTarget, 'Open', 'Write', 'Read')
        $probe.Dispose()
        Invoke-RejectedInstall
    } finally { $held.Dispose() }
    if ((Get-FileHash -LiteralPath $rollbackTarget).Hash -ne $licenseBefore) {
        throw 'Rejected installation replaced the existing license'
    }
    if (Test-Path -LiteralPath $placedFile) {
        throw 'Interrupted installation retained a newly placed file after rollback'
    }
} finally {
    Move-Item -LiteralPath $savedIcon -Destination $placedFile -Force
    if ($seededLicense) { Remove-Item -LiteralPath $rollbackTarget }
}
Assert-UnchangedInstall
$product = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey('Software\CateDesu\Kurisu', $true)
try {
    $product.SetValue('', $installDirectory, [Microsoft.Win32.RegistryValueKind]::ExpandString)
    Invoke-WithUninstallWriteDenied {
        Assert-RejectedInstall
        if ($product.GetValueKind('') -ne [Microsoft.Win32.RegistryValueKind]::ExpandString) {
            throw 'Failed registration changed the registry value type'
        }
    }
} finally {
    $product.SetValue('', $installDirectory, [Microsoft.Win32.RegistryValueKind]::String)
    $product.Dispose()
}
$candidateUninstaller = Join-Path $candidate 'uninstall.exe'
Set-Content -LiteralPath $candidateUninstaller 'candidate uninstaller'
$candidateLicense = Join-Path $candidate 'LICENSE'
Set-Content -LiteralPath $candidateLicense 'candidate license'
$candidateNotices = Join-Path $candidate 'THIRD_PARTY_NOTICES.txt'
Set-Content -LiteralPath $candidateNotices 'candidate notices'
$candidateShortcut = Join-Path ([Environment]::GetFolderPath('Programs')) 'Kurisu Native.lnk'
$link = (New-Object -ComObject WScript.Shell).CreateShortcut($candidateShortcut)
$link.TargetPath = $candidateBinary
$link.Save()
$candidateShortcutBefore = (Get-FileHash -LiteralPath $candidateShortcut).Hash
$registry32 = [Microsoft.Win32.RegistryKey]::OpenBaseKey('CurrentUser', 'Registry32')
try {
    $candidateRegistration = $registry32.CreateSubKey("$uninstallSubKey Native")
    try {
        $candidateRegistration.SetValue('UninstallString', $candidateUninstaller)
    } finally { $candidateRegistration.Dispose() }
    function Assert-CandidateRetained([string]$reason, [string[]]$expectedFiles) {
        foreach ($path in 'Software\Kurisu Native', "$uninstallSubKey Native") {
            $retained = $registry32.OpenSubKey($path)
            if ($null -eq $retained) { throw "$reason removed $path" }
            $retained.Dispose()
        }
        foreach ($path in $expectedFiles) {
            if (-not (Test-Path -LiteralPath $path -PathType Leaf)) {
                throw "$reason removed $path"
            }
        }
        if ((Get-FileHash -LiteralPath $candidateShortcut).Hash -ne $candidateShortcutBefore) {
            throw "$reason changed the candidate shortcut"
        }
    }
    foreach ($blockedKey in "$uninstallSubKey Native", 'Software\Kurisu Native') {
        Invoke-WithUninstallWriteDenied -Base $registry32 -SubKey $blockedKey -DeniedRight Delete -Check {
            $process = Start-Process -FilePath $installer[0].FullName -ArgumentList '/S' -Wait -PassThru
            if ($process.ExitCode -ne 0) { throw 'Blocked candidate registration prevented the active upgrade' }
            Assert-CandidateRetained "Blocked deletion of $blockedKey" @(
                $candidateBinary, $candidateUninstaller, $candidateLicense, $candidateNotices, $candidateShortcut
            )
        }
    }
    $savedCandidate = Join-Path $env:RUNNER_TEMP 'kurisu-candidate-retained.exe'
    Move-Item -LiteralPath $candidateBinary -Destination $savedCandidate
    New-Item -ItemType Directory -Path $candidateBinary | Out-Null
    try {
        $process = Start-Process -FilePath $installer[0].FullName -ArgumentList '/S' -Wait -PassThru
        if ($process.ExitCode -ne 0) { throw 'Candidate cleanup prevented the active installation from updating' }
        Assert-CandidateRetained 'Blocked candidate binary cleanup' @($candidateUninstaller, $candidateLicense, $candidateNotices, $candidateShortcut)
        Assert-RetainedProfiles
    } finally {
        Remove-Item -LiteralPath $candidateBinary
        Move-Item -LiteralPath $savedCandidate -Destination $candidateBinary
    }
    $savedCandidateUninstaller = Join-Path $env:RUNNER_TEMP 'kurisu-candidate-uninstaller.exe'
    Move-Item -LiteralPath $candidateUninstaller -Destination $savedCandidateUninstaller
    New-Item -ItemType Directory -Path $candidateUninstaller | Out-Null
    try {
        $process = Start-Process -FilePath $installer[0].FullName -ArgumentList '/S' -Wait -PassThru
        if ($process.ExitCode -ne 0) { throw 'Obstructed candidate uninstaller prevented the active installation from updating' }
        Assert-CandidateRetained 'Obstructed candidate uninstaller cleanup' @($candidateBinary, $candidateLicense, $candidateNotices, $candidateShortcut)
    } finally {
        Remove-Item -LiteralPath $candidateUninstaller
        Move-Item -LiteralPath $savedCandidateUninstaller -Destination $candidateUninstaller
    }
    [IO.File]::SetAttributes($candidateBinary, [IO.FileAttributes]::ReadOnly)
    try {
        $process = Start-Process -FilePath $installer[0].FullName -ArgumentList '/S' -Wait -PassThru
        if ($process.ExitCode -ne 0) { throw 'Read-only candidate binary prevented the active installation from updating' }
        Assert-CandidateRetained 'Read-only candidate binary cleanup' @($candidateBinary, $candidateUninstaller, $candidateLicense, $candidateNotices, $candidateShortcut)
    } finally {
        [IO.File]::SetAttributes($candidateBinary, [IO.FileAttributes]::Normal)
    }
    foreach ($lock in @(@('Read', 'Read'), @('Read', 'None'), @('ReadWrite', 'ReadWrite'))) {
        $heldCandidateShortcut = [IO.File]::Open($candidateShortcut, 'Open', $lock[0], $lock[1])
        try {
            $process = Start-Process -FilePath $installer[0].FullName -ArgumentList '/S' -Wait -PassThru
            if ($process.ExitCode -ne 0) { throw 'Locked candidate shortcut prevented the active installation from updating' }
            foreach ($path in 'Software\Kurisu Native', "$uninstallSubKey Native") {
                $retained = $registry32.OpenSubKey($path)
                if ($null -eq $retained) { throw "Locked candidate shortcut ($($lock[0])/$($lock[1])) removed $path" }
                $retained.Dispose()
            }
            foreach ($path in $candidateBinary, $candidateUninstaller, $candidateLicense, $candidateNotices, $candidateShortcut) {
                if (-not (Test-Path -LiteralPath $path -PathType Leaf)) {
                    throw "Locked candidate shortcut ($($lock[0])/$($lock[1])) removed $path"
                }
            }
        } finally { $heldCandidateShortcut.Dispose() }
    }
} finally { $registry32.Dispose() }
$alternateDirectory = Join-Path $env:RUNNER_TEMP 'Alternate Kurisu'
$process = Start-Process -FilePath $installer[0].FullName -ArgumentList "/S /D=$alternateDirectory" -Wait -PassThru
if ($process.ExitCode -ne 0) { throw "Installer exited $($process.ExitCode)" }
if ((Get-ProductDirectory) -ne $installDirectory -or (Test-Path -LiteralPath $alternateDirectory)) {
    throw 'Upgrade with /D did not use the registered directory'
}
if (Test-Path -LiteralPath (Join-Path $installDirectory '.kurisu-install.tmp')) {
    throw 'Installer left staging files behind'
}
foreach ($path in $candidateBinary, $candidateUninstaller, $candidateLicense, $candidateNotices, $candidateShortcut) {
    if (Test-Path -LiteralPath $path) { throw "Verified upgrade left $path behind" }
}
$registry32 = [Microsoft.Win32.RegistryKey]::OpenBaseKey('CurrentUser', 'Registry32')
try {
    foreach ($path in 'Software\Kurisu Native', "$uninstallSubKey Native") {
        $remaining = $registry32.OpenSubKey($path)
        if ($null -ne $remaining) {
            $remaining.Dispose()
            throw "Verified upgrade left $path registered"
        }
    }
} finally { $registry32.Dispose() }
Assert-RetainedProfiles
$binary = Join-Path $installDirectory 'kurisu.exe'
@'
import re, subprocess, sys
result = subprocess.run([sys.argv[1], "--version"], check=True,
                        capture_output=True, encoding="utf-8", timeout=15)
name = re.fullmatch(r"Kurisu-Native_([0-9]+(?:\.[0-9]+){2,3})_x64-install\.exe", sys.argv[2])
if not name or result.stdout.strip() != f"kurisu-native {name[1]}":
    raise SystemExit("Installed executable version differs from the installer filename")
print(result.stdout.strip())
'@ | python - $binary ($installer[0].Name)
if ($LASTEXITCODE -ne 0) { throw 'Installed native version check failed' }
Add-Type @'
using System;
using System.Runtime.InteropServices;
public static class KurisuResources {
    [DllImport("kernel32", CharSet = CharSet.Unicode, SetLastError = true)]
    public static extern IntPtr LoadLibraryEx(string path, IntPtr file, uint flags);
    [DllImport("kernel32", CharSet = CharSet.Unicode)]
    public static extern IntPtr FindResource(IntPtr module, IntPtr name, IntPtr type);
    [DllImport("kernel32")]
    public static extern bool FreeLibrary(IntPtr module);
}
'@
$resources = [KurisuResources]::LoadLibraryEx($binary, [IntPtr]::Zero, 2)
if ($resources -eq [IntPtr]::Zero) { throw 'Could not load the executable resources' }
try {
    if ([KurisuResources]::FindResource($resources, [IntPtr]1, [IntPtr]14) -eq [IntPtr]::Zero) {
        throw 'The executable is missing the Kurisu window and shortcut icon'
    }
} finally {
    [KurisuResources]::FreeLibrary($resources) | Out-Null
}
$uninstallKey = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall\Kurisu'
$registration = Get-ItemProperty $uninstallKey
if ($registration.DisplayName -ne 'Kurisu' -or $registration.MainBinaryName -ne 'kurisu.exe') {
    throw 'Normal Kurisu installation identity was not retained'
}
if ((Get-FileHash -LiteralPath $shortcut).Hash -ne $shortcutBefore) {
    throw 'Upgrade changed the Start menu shortcut'
}
$link = (New-Object -ComObject WScript.Shell).CreateShortcut($shortcut)
if ($link.TargetPath -ne $binary) { throw 'Kurisu shortcut does not target the normal executable' }
$supportFiles = foreach ($name in 'LICENSE', 'THIRD_PARTY_NOTICES.txt', 'kurisu.ico') {
    $path = Join-Path $installDirectory $name
    if (-not (Test-Path -LiteralPath $path -PathType Leaf)) { throw "Missing $name" }
    $path
}
$uninstaller = Join-Path $installDirectory 'uninstall.exe'
if ($registration.UninstallString -ne ('"{0}"' -f $uninstaller)) {
    throw "Unexpected registered uninstall command: $($registration.UninstallString)"
}
$registeredUninstaller = $registration.UninstallString.Trim('"')
$registrationBefore = Get-ItemProperty $uninstallKey | ConvertTo-Json -Compress
$retainedFiles = @{}
foreach ($path in @($binary, $uninstaller, $shortcut) + @($supportFiles)) {
    $retainedFiles[$path] = (Get-FileHash $path).Hash
}
function Assert-RejectedUninstall {
    param([string]$Executable = $uninstaller, [switch]$Registered)
    $arguments = "/S _?=$installDirectory"
    $expectedStatus = 1
    if ($Registered) {
        # The stock launcher returns its own status. Start-Process -Wait also waits for its child.
        $Executable = $registeredUninstaller
        $arguments = '/S'
        $expectedStatus = 0
    }
    $failed = Start-Process -FilePath $Executable -ArgumentList $arguments -Wait -PassThru
    if ($failed.ExitCode -ne $expectedStatus) { throw "Expected uninstall status $expectedStatus, got $($failed.ExitCode)" }
    if ((Get-ProductDirectory) -ne $installDirectory -or
        (Get-ItemProperty $uninstallKey | ConvertTo-Json -Compress) -ne $registrationBefore) {
        throw 'Failed uninstall removed its retry registration'
    }
    foreach ($path in $retainedFiles.Keys) {
        if ((Get-FileHash $path).Hash -ne $retainedFiles[$path]) {
            throw "Failed uninstall changed $path"
        }
    }
    Assert-RetainedProfiles
}
$mutex = [Threading.Mutex]::new($true, $mutexName)
try {
    Assert-RejectedUninstall
    Assert-RejectedUninstall -Registered
} finally { $mutex.ReleaseMutex(); $mutex.Dispose() }
$held = [IO.File]::Open($binary, 'Open', 'Read', 'Read')
try {
    Assert-RejectedUninstall
    Assert-RejectedUninstall -Registered
} finally { $held.Dispose() }
$attributes = [IO.File]::GetAttributes($uninstaller)
try {
    [IO.File]::SetAttributes($uninstaller, $attributes -bor [IO.FileAttributes]::ReadOnly)
    Assert-RejectedUninstall -Registered
} finally { [IO.File]::SetAttributes($uninstaller, $attributes) }
$stagePath = Join-Path $installDirectory '.kurisu-install.tmp'
$copiedUninstaller = Join-Path $env:RUNNER_TEMP 'kurisu-copied-uninstaller.exe'
foreach ($mode in 'backup', 'absent') {
    if ($mode -eq 'absent') {
        $process = Start-Process -FilePath $installer[0].FullName -ArgumentList "/S /D=$installDirectory" -Wait -PassThru
        if ($process.ExitCode -ne 0) { throw "Installer exited $($process.ExitCode)" }
        $registrationBefore = Get-ItemProperty $uninstallKey | ConvertTo-Json -Compress
        foreach ($path in @($retainedFiles.Keys)) {
            $retainedFiles[$path] = (Get-FileHash $path).Hash
        }
    }
    New-Item -ItemType Directory -Path $stagePath | Out-Null
    $swapMarker = Join-Path $stagePath '.swapping'
    $binaryBackup = Join-Path $stagePath 'kurisu.exe.bak'
    $uninstallerBackup = Join-Path $stagePath 'uninstall.exe.bak'
    Copy-Item -LiteralPath $uninstaller -Destination $copiedUninstaller -Force
    Copy-Item -LiteralPath $binary -Destination $binaryBackup
    if ($mode -eq 'backup') {
        Copy-Item -LiteralPath $savedUninstaller -Destination $uninstallerBackup
        New-Item -ItemType File -Path $swapMarker | Out-Null
    } else {
        Set-Content -LiteralPath $swapMarker -Encoding Ascii -Value '[absent]', 'uninstall.exe=1'
    }
    $held = [IO.File]::Open($binary, 'Open', 'Read', 'Read')
    try {
        Assert-RejectedUninstall
        Assert-RejectedUninstall -Executable $copiedUninstaller
    } finally { $held.Dispose() }
    if (-not (Test-Path -LiteralPath $swapMarker) -or
        (Get-FileHash -LiteralPath $binaryBackup).Hash -ne $retainedFiles[$binary] -or
        ($mode -eq 'backup' -and (Get-FileHash -LiteralPath $uninstallerBackup).Hash -ne $uninstallerBefore)) {
        throw "Failed $mode recovery lost retry files"
    }
    $held = [IO.File]::Open($swapMarker, 'Open', 'Read', 'ReadWrite')
    try { Assert-RejectedUninstall } finally { $held.Dispose() }
    if ($mode -eq 'backup') {
        $held = [IO.File]::Open($uninstallerBackup, 'Open', 'Read', 'Read')
        try { Assert-RejectedUninstall } finally { $held.Dispose() }
        if (-not (Test-Path -LiteralPath $swapMarker)) { throw 'Locked backup lost its recovery marker' }
    } else {
        foreach ($name in 'LICENSE', 'uninstall.exe') {
            $held = [IO.File]::Open((Join-Path $installDirectory $name), 'Open', 'Read', 'Read')
            try {
                Assert-RejectedUninstall -Executable $copiedUninstaller
                Assert-RejectedUninstall -Registered
            } finally { $held.Dispose() }
        }
    }
    if ($mode -eq 'absent') {
        $alias = Join-Path $installDirectory 'kurisu-test-uninstall-link.exe'
        New-Item -ItemType HardLink -Path $alias -Target $uninstaller | Out-Null
        $held = [IO.File]::Open($uninstaller, 'Open', 'Read', 'Read')
        try {
            Assert-RejectedUninstall -Executable $alias
        } finally {
            $held.Dispose()
            Remove-Item -LiteralPath $alias
        }
    }
    $process = Start-Process -FilePath $registeredUninstaller -ArgumentList '/S' -Wait -PassThru
    if (Test-Path -LiteralPath $uninstaller) { throw 'Registered uninstall left its executable' }
    if ($process.ExitCode -ne 0) { throw "Uninstaller exited $($process.ExitCode) after $mode recovery" }
    if ((Test-Path $binary) -or (Test-Path $stagePath) -or (Test-Path $shortcut) -or
        (Test-Path $key) -or (Test-Path $uninstallKey)) {
        throw "Uninstaller left program files or registration after $mode recovery"
    }
    Assert-RetainedProfiles
}
$staleStage = New-Item -ItemType Directory -Path $stagePath -Force
$staleSwap = Join-Path $staleStage.FullName '.swapping'
New-Item -ItemType File -Path $staleSwap | Out-Null
$staleBackup = Join-Path $staleStage.FullName 'kurisu.exe.bak'
Set-Content -LiteralPath $staleBackup 'Retained older executable'
Copy-Item -LiteralPath $copiedUninstaller -Destination $uninstaller
$newUninstaller = Join-Path $alternateDirectory 'uninstall.exe'
$newBinary = Join-Path $alternateDirectory 'kurisu.exe'
function Write-InterruptedJournal {
    param([string]$StageDir)
    @'
import pathlib, struct, sys
missing = (-1, b"")
arp = [missing] * 10
arp[3] = (1, b"\0\0")  # Empty DisplayVersion.
arp[4] = (3, bytes.fromhex("ff001100"))  # Binary Publisher.
arp[8] = (4, struct.pack("<I", 7))  # NoModify.
with (pathlib.Path(sys.argv[1]) / ".registering").open("wb") as journal:
    for existed, values in [(1, arp), (0, [missing])]:
        journal.write(struct.pack("<I", existed))
        for kind, data in values:
            journal.write(struct.pack("<iI", kind, len(data)) + data)
'@ | python - $StageDir
    if ($LASTEXITCODE -ne 0) { throw 'Could not seed interrupted registration' }
}
New-Item -ItemType Directory -Path $shortcut | Out-Null
try {
    $failed = Start-Process -FilePath $installer[0].FullName -ArgumentList "/S /D=$alternateDirectory" -Wait -PassThru
    if ($failed.ExitCode -ne 1 -or (Test-Path $key) -or (Test-Path $uninstallKey) -or
        (Test-Path $newUninstaller) -or (Test-Path $newBinary) -or
        (Test-Path (Join-Path $alternateDirectory '.kurisu-install.tmp'))) {
        throw 'Failed shortcut creation left a new installation or registration behind'
    }
    if (-not (Test-Path -LiteralPath $shortcut -PathType Container)) {
        throw 'Failed registration removed the shortcut obstruction'
    }

    $interruptedStage = Join-Path $alternateDirectory '.kurisu-install.tmp'
    New-Item -ItemType Directory -Path $interruptedStage | Out-Null
    New-Item -ItemType File -Path (Join-Path $interruptedStage '.swapping') | Out-Null
    # The old ARP key disappeared. An unrelated value was added to the new product key.
    $product = [Microsoft.Win32.Registry]::CurrentUser.CreateSubKey('Software\CateDesu\Kurisu')
    try {
        $product.SetValue('', $alternateDirectory)
        $product.SetValue('Retain', 'unrelated')
    } finally { $product.Dispose() }
    Write-InterruptedJournal $interruptedStage
    Invoke-RejectedInstall
    $arp = Get-Item -LiteralPath $uninstallKey
    $product = Get-Item -LiteralPath $key
    try {
        if ((Test-Path -LiteralPath $interruptedStage) -or
            (Test-Path -LiteralPath $newBinary) -or (Test-Path -LiteralPath $newUninstaller) -or
            $arp.ValueCount -ne 3 -or
            $arp.GetValueKind('DisplayVersion') -ne 'String' -or $arp.GetValue('DisplayVersion') -cne '' -or
            $arp.GetValueKind('Publisher') -ne 'Binary' -or
            [Convert]::ToHexString($arp.GetValue('Publisher')) -cne 'FF001100' -or
            $arp.GetValueKind('NoModify') -ne 'DWord' -or $arp.GetValue('NoModify') -ne 7 -or
            $product.ValueCount -ne 1 -or $product.GetValue('Retain') -cne 'unrelated') {
            throw 'Resumed rollback changed previous registry values or lost unrelated data'
        }
    } finally {
        $arp.Dispose()
        $product.Dispose()
    }

    # Shortcut delete and ARP write failures must still restore later registry keys while keeping retry state.
    New-Item -ItemType Directory -Path $interruptedStage | Out-Null
    Set-Content -LiteralPath (Join-Path $interruptedStage '.swapping') -Encoding Ascii -Value '[registration]', 'shortcut=1'
    Write-InterruptedJournal $interruptedStage
    $product = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey('Software\CateDesu\Kurisu', $true)
    try { $product.SetValue('', $alternateDirectory) } finally { $product.Dispose() }
    $arp = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey($uninstallSubKey, $true)
    try { $arp.SetValue('DisplayName', 'Interrupted') } finally { $arp.Dispose() }
    Invoke-WithUninstallWriteDenied {
        $failed = Start-Process -FilePath $installer[0].FullName -ArgumentList "/S /D=$alternateDirectory" -Wait -PassThru
        if ($failed.ExitCode -ne 1 -or
            -not (Test-Path -LiteralPath (Join-Path $interruptedStage '.swapping'))) {
            throw 'Partial registration recovery did not retain its retry marker'
        }
        $product = Get-Item -LiteralPath $key
        try {
            if ($product.ValueCount -ne 1 -or $null -ne $product.GetValue('') -or
                $product.GetValue('Retain') -cne 'unrelated') {
                throw 'Shortcut or ARP write failure skipped restoring the product key'
            }
        } finally { $product.Dispose() }
    }
    Clear-Content -LiteralPath (Join-Path $interruptedStage '.swapping')
    $failed = Start-Process -FilePath $installer[0].FullName -ArgumentList "/S /D=$alternateDirectory" -Wait -PassThru
    if ($failed.ExitCode -ne 1) { throw 'Installer unexpectedly succeeded with shortcut obstruction' }
    $arp = Get-Item -LiteralPath $uninstallKey
    $product = Get-Item -LiteralPath $key
    try {
        if ((Test-Path -LiteralPath $interruptedStage) -or
            $arp.ValueCount -ne 3 -or $null -ne $arp.GetValue('DisplayName') -or
            $arp.GetValueKind('DisplayVersion') -ne 'String' -or $arp.GetValue('DisplayVersion') -cne '' -or
            $arp.GetValueKind('Publisher') -ne 'Binary' -or
            [Convert]::ToHexString($arp.GetValue('Publisher')) -cne 'FF001100' -or
            $arp.GetValueKind('NoModify') -ne 'DWord' -or $arp.GetValue('NoModify') -ne 7 -or
            $product.ValueCount -ne 1 -or $product.GetValue('Retain') -cne 'unrelated') {
            throw 'Follow-up recovery did not finish restoring the ARP key'
        }
    } finally {
        $arp.Dispose()
        $product.Dispose()
    }
    Remove-Item -LiteralPath $key, $uninstallKey
} finally {
    Remove-Item -LiteralPath $shortcut
}
# A locked shortcut file must still restore both registry keys and finish cleanup once released.
New-Item -ItemType Directory -Path $interruptedStage | Out-Null
Set-Content -LiteralPath (Join-Path $interruptedStage '.swapping') -Encoding Ascii -Value '[registration]', 'shortcut=1'
Write-InterruptedJournal $interruptedStage
$link = (New-Object -ComObject WScript.Shell).CreateShortcut($shortcut)
$link.TargetPath = $newBinary
$link.Save()
$product = [Microsoft.Win32.Registry]::CurrentUser.CreateSubKey('Software\CateDesu\Kurisu')
try {
    $product.SetValue('', $alternateDirectory)
    $product.SetValue('Retain', 'unrelated')
} finally { $product.Dispose() }
$arp = [Microsoft.Win32.Registry]::CurrentUser.CreateSubKey('Software\Microsoft\Windows\CurrentVersion\Uninstall\Kurisu')
try {
    $arp.SetValue('DisplayName', 'Interrupted')
    $arp.SetValue('DisplayVersion', '')
    $arp.SetValue('Publisher', [byte[]]@(0xff, 0x00, 0x11, 0x00), [Microsoft.Win32.RegistryValueKind]::Binary)
    $arp.SetValue('NoModify', 7, [Microsoft.Win32.RegistryValueKind]::DWord)
} finally { $arp.Dispose() }
try {
    foreach ($lock in @(@('Read', 'Read'), @('Read', 'None'), @('ReadWrite', 'ReadWrite'))) {
        $heldShortcut = [IO.File]::Open($shortcut, 'Open', $lock[0], $lock[1])
        try {
            $failed = Start-Process -FilePath $installer[0].FullName -ArgumentList "/S /D=$alternateDirectory" -Wait -PassThru
            if ($failed.ExitCode -ne 1 -or
                -not (Test-Path -LiteralPath (Join-Path $interruptedStage '.swapping')) -or
                -not (Test-Path -LiteralPath $shortcut -PathType Leaf)) {
                throw "Locked shortcut recovery ($($lock[0])/$($lock[1])) did not retain its retry marker"
            }
            $arp = Get-Item -LiteralPath $uninstallKey
            $product = Get-Item -LiteralPath $key
            try {
                if ($arp.ValueCount -ne 3 -or $null -ne $arp.GetValue('DisplayName') -or
                    $arp.GetValueKind('DisplayVersion') -ne 'String' -or $arp.GetValue('DisplayVersion') -cne '' -or
                    $arp.GetValueKind('Publisher') -ne 'Binary' -or
                    [Convert]::ToHexString($arp.GetValue('Publisher')) -cne 'FF001100' -or
                    $arp.GetValueKind('NoModify') -ne 'DWord' -or $arp.GetValue('NoModify') -ne 7 -or
                    $product.ValueCount -ne 1 -or $null -ne $product.GetValue('') -or
                    $product.GetValue('Retain') -cne 'unrelated') {
                    throw "Locked shortcut delete failure skipped restoring registry keys ($($lock[0])/$($lock[1]))"
                }
            } finally {
                $arp.Dispose()
                $product.Dispose()
            }
        } finally {
            $heldShortcut.Dispose()
        }
    }
    New-Item -ItemType Directory -Path $newBinary | Out-Null
    try {
        $failed = Start-Process -FilePath $installer[0].FullName -ArgumentList "/S /D=$alternateDirectory" -Wait -PassThru
        if ($failed.ExitCode -ne 1 -or
            (Test-Path -LiteralPath $shortcut) -or
            (Test-Path -LiteralPath (Join-Path $interruptedStage '.swapping'))) {
            throw 'Follow-up recovery did not remove the unlocked shortcut'
        }
    } finally {
        if (Test-Path -LiteralPath $newBinary -PathType Container) { Remove-Item -LiteralPath $newBinary }
    }
} finally {
    if (Test-Path -LiteralPath $shortcut) { Remove-Item -LiteralPath $shortcut }
    if (Test-Path -LiteralPath $interruptedStage) { Remove-Item -LiteralPath $interruptedStage -Recurse }
    if (Test-Path -LiteralPath $key) { Remove-Item -LiteralPath $key }
    if (Test-Path -LiteralPath $uninstallKey) { Remove-Item -LiteralPath $uninstallKey }
}
$process = Start-Process -FilePath $installer[0].FullName -ArgumentList "/S /D=$alternateDirectory" -Wait -PassThru
if ($process.ExitCode -ne 0 -or (Get-ProductDirectory) -ne $alternateDirectory) {
    throw 'Installer did not recover after registration failure'
}
$desktopShortcut = Join-Path ([Environment]::GetFolderPath('DesktopDirectory')) 'Kurisu.lnk'
$link = (New-Object -ComObject WScript.Shell).CreateShortcut($desktopShortcut)
$link.TargetPath = $newBinary
$link.Save()
$newFiles = @{}
foreach ($path in $newBinary, $newUninstaller, $shortcut, $desktopShortcut, $staleSwap, $staleBackup, $uninstaller) {
    $newFiles[$path] = (Get-FileHash -LiteralPath $path).Hash
}
$arp = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey('Software\Microsoft\Windows\CurrentVersion\Uninstall\Kurisu', $true)
try {
    $location = $arp.GetValue('InstallLocation')
    $command = $arp.GetValue('UninstallString')
    foreach ($mode in 'complete', 'conflicting', 'arp-only', 'command-only', 'no-location', 'product-owned-arp-no-location', 'arp-owned-product-no-location') {
        switch ($mode) {
            'conflicting' { Set-Item -LiteralPath $key -Value $installDirectory }
            'arp-only' { Remove-Item -LiteralPath $key }
            'command-only' { $arp.DeleteValue('InstallLocation') }
            'no-location' { $arp.DeleteValue('UninstallString') }
            'product-owned-arp-no-location' {
                $product = [Microsoft.Win32.Registry]::CurrentUser.CreateSubKey('Software\CateDesu\Kurisu')
                try { $product.SetValue('', $installDirectory) } finally { $product.Dispose() }
            }
            'arp-owned-product-no-location' {
                Remove-Item -LiteralPath $key
                $product = [Microsoft.Win32.Registry]::CurrentUser.CreateSubKey('Software\CateDesu\Kurisu')
                try { $product.SetValue('Retain', 'unrelated') } finally { $product.Dispose() }
                $arp.SetValue('InstallLocation', ('"{0}"' -f $installDirectory))
                $arp.SetValue('UninstallString', ('"{0}"' -f $uninstaller))
            }
        }
        $expectedProductExists = Test-Path $key
        $expectedDirectory = if ($expectedProductExists) { Get-ProductDirectory }
        $expectedProduct = if ($expectedProductExists) { Get-ItemProperty $key | ConvertTo-Json -Compress }
        $expectedRegistration = Get-ItemProperty $uninstallKey | ConvertTo-Json -Compress
        if ($mode -eq 'complete') {
            $launcher = Start-Process -FilePath $uninstaller -ArgumentList '/S' -Wait -PassThru
            if ($launcher.ExitCode -ne 0) { throw 'Stale uninstall launcher failed to start its child' }
        }
        $failed = Start-Process -FilePath $uninstaller -ArgumentList "/S _?=$installDirectory" -Wait -PassThru
        if ($failed.ExitCode -ne 1 -or
            (Get-ItemProperty $uninstallKey | ConvertTo-Json -Compress) -ne $expectedRegistration) {
            throw "Stale uninstall affected the $mode registration"
        }
        if ($expectedProductExists) {
            if (-not (Test-Path $key) -or
                (Get-ProductDirectory) -ne $expectedDirectory -or
                (Get-ItemProperty $key | ConvertTo-Json -Compress) -ne $expectedProduct) {
                throw "Stale uninstall affected the $mode product registration"
            }
        } elseif (Test-Path $key) {
            throw 'Stale uninstall recreated the product registration'
        }
        foreach ($path in $newFiles.Keys) {
            if ((Get-FileHash -LiteralPath $path).Hash -ne $newFiles[$path]) {
                throw "Stale uninstall changed $path"
            }
        }
    }
} finally {
    $arp.SetValue('InstallLocation', $location)
    $arp.SetValue('UninstallString', $command)
    $arp.Dispose()
    if (Test-Path $key) { Remove-Item -LiteralPath $key }
    $product = [Microsoft.Win32.Registry]::CurrentUser.CreateSubKey('Software\CateDesu\Kurisu')
    try { $product.SetValue('', $alternateDirectory) } finally { $product.Dispose() }
}
$link = (New-Object -ComObject WScript.Shell).CreateShortcut($shortcut)
$link.TargetPath = $binary
$link.Save()
$foreignShortcutHash = (Get-FileHash -LiteralPath $shortcut).Hash
$failed = Start-Process -FilePath $installer[0].FullName -ArgumentList "/S /D=$alternateDirectory" -Wait -PassThru
if ($failed.ExitCode -ne 1 -or $foreignShortcutHash -ne (Get-FileHash -LiteralPath $shortcut).Hash -or
    (Get-ProductDirectory) -ne $alternateDirectory -or (Get-FileHash -LiteralPath $newBinary).Hash -ne $newFiles[$newBinary]) {
    throw 'Installer adopted or changed the shortcut for another installation'
}
$process = Start-Process -FilePath $newUninstaller -ArgumentList '/S' -Wait -PassThru
if ($process.ExitCode -ne 0 -or (Test-Path $newBinary) -or (Test-Path $key) -or
    (Test-Path $uninstallKey) -or (Test-Path $desktopShortcut) -or
    $foreignShortcutHash -ne (Get-FileHash -LiteralPath $shortcut).Hash) {
    throw 'The newer installation could not be removed through its registered uninstaller'
}
Set-Content -LiteralPath $shortcut 'Unowned shortcut'
try {
    $process = Start-Process -FilePath $copiedUninstaller -ArgumentList "/S _?=$installDirectory" -Wait -PassThru
    if ($process.ExitCode -ne 0 -or (Test-Path $installDirectory)) {
        throw 'Unregistered uninstall failed to recover and remove its own program files'
    }
    if ((Get-Content -LiteralPath $shortcut) -ne 'Unowned shortcut') {
        throw 'Unregistered uninstall changed an unowned shortcut'
    }
} finally {
    if (Test-Path -LiteralPath $shortcut) { Remove-Item -LiteralPath $shortcut }
}
Assert-RetainedProfiles
$aliasTarget = Join-Path $env:RUNNER_TEMP 'Kurisu candidate alias'
$process = Start-Process -FilePath $installer[0].FullName -ArgumentList "/S /D=$aliasTarget" -Wait -PassThru
if ($process.ExitCode -ne 0) { throw "Alias fixture install exited $($process.ExitCode)" }
if (Test-Path -LiteralPath $candidate) { Remove-Item -LiteralPath $candidate }
New-Item -ItemType Junction -Path $candidate -Target $aliasTarget | Out-Null
try {
    $registry32 = [Microsoft.Win32.RegistryKey]::OpenBaseKey('CurrentUser', 'Registry32')
    try {
        $candidateKey = $registry32.CreateSubKey('Software\Kurisu Native')
        try { $candidateKey.SetValue('InstallDir', $candidate) } finally { $candidateKey.Dispose() }
    } finally { $registry32.Dispose() }
    $process = Start-Process -FilePath $installer[0].FullName -ArgumentList '/S' -Wait -PassThru
    if ($process.ExitCode -ne 0) { throw "Alias fixture upgrade exited $($process.ExitCode)" }
    $registry32 = [Microsoft.Win32.RegistryKey]::OpenBaseKey('CurrentUser', 'Registry32')
    try {
        $remaining = $registry32.OpenSubKey('Software\Kurisu Native')
        if ($null -ne $remaining) {
            $remaining.Dispose()
            throw 'Alias upgrade skipped candidate cleanup'
        }
    } finally { $registry32.Dispose() }
    foreach ($name in 'kurisu.exe', 'uninstall.exe', 'LICENSE', 'THIRD_PARTY_NOTICES.txt') {
        if (-not (Test-Path -LiteralPath (Join-Path $aliasTarget $name) -PathType Leaf)) {
            throw "Candidate cleanup removed $name from the active installation"
        }
    }
} finally {
    Remove-Item -LiteralPath $candidate
}
$aliasUninstaller = Join-Path $aliasTarget 'uninstall.exe'
Copy-Item -LiteralPath $aliasUninstaller -Destination $copiedUninstaller -Force
$aliasArguments = "/S _?=$aliasTarget"
function Get-RetryUninstaller {
    $command = (Get-ItemProperty -LiteralPath $uninstallKey).UninstallString
    if ($command -ne ('"{0}"' -f $aliasUninstaller) -or
        -not (Test-Path -LiteralPath $aliasUninstaller -PathType Leaf)) {
        throw 'The registered uninstall command cannot retry this installation'
    }
    $command.Trim('"')
}
foreach ($lock in @(@('Read', 'Read'), @('Read', 'None'), @('ReadWrite', 'ReadWrite'))) {
    $held = [IO.File]::Open($shortcut, 'Open', $lock[0], $lock[1])
    try {
        $failed = Start-Process -FilePath $copiedUninstaller -ArgumentList $aliasArguments -Wait -PassThru
        if ($failed.ExitCode -ne 1 -or -not (Test-Path -LiteralPath $shortcut -PathType Leaf) -or
            -not (Test-Path -LiteralPath (Join-Path $aliasTarget 'kurisu.exe') -PathType Leaf)) {
            throw "Locked uninstall shortcut ($($lock[0])/$($lock[1])) was removed, deleted kurisu.exe, or its failure went unreported"
        }
        Get-RetryUninstaller | Out-Null
    } finally { $held.Dispose() }
}
Invoke-WithUninstallWriteDenied -DeniedRight Delete -Check {
    $failed = Start-Process -FilePath $copiedUninstaller -ArgumentList $aliasArguments -Wait -PassThru
    if ($failed.ExitCode -ne 1) { throw 'Blocked uninstall registration did not report failure' }
}
$process = Start-Process -FilePath (Get-RetryUninstaller) -ArgumentList '/S' -Wait -PassThru
if ($process.ExitCode -ne 0 -or (Test-Path $aliasUninstaller) -or (Test-Path $uninstallKey) -or
    (Test-Path $key) -or (Test-Path $shortcut)) {
    throw 'Retry could not remove the aliased installation and registrations'
}
Assert-RetainedProfiles
Write-Output 'Native installer, upgrade, rollback, uninstall ownership and retained profile checks passed'
