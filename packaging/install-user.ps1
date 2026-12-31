#Requires -Version 5.1
<#
Per-user Pressa install/upgrade/uninstall script (no UAC required).
Stages all binaries before replacing installed files and restores them if replacement fails.
#>
[CmdletBinding()]
param(
    [Parameter(Position = 0)]
    [ValidateSet('install', 'uninstall')]
    [string]$Action = 'install',
    [string]$SourceDir = '',
    [string]$InstallDir = '',
    [switch]$RegisterClassicMenu,
    [switch]$SelfTest
)

$ErrorActionPreference = 'Stop'
$ScriptDir = if ($PSScriptRoot) { $PSScriptRoot } else { Split-Path -Parent $MyInvocation.MyCommand.Path }
if (-not $SourceDir) { $SourceDir = Join-Path $ScriptDir '..\target\release' }
if (-not $InstallDir) { $InstallDir = Join-Path $env:LOCALAPPDATA 'Programs\PineZip' }
$UninstallKey = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall\PineZip'
$CoreFiles = 'pinezip.exe', 'bz.exe', 'pinezip-reader.exe', 'pinezip-sfx.exe'
$StartMenuDir = Join-Path $env:APPDATA 'Microsoft\Windows\Start Menu\Programs\Pressa'
$LegacyStartMenuDir = Join-Path $env:APPDATA 'Microsoft\Windows\Start Menu\Programs\PineZip'

function Remove-PressaShortcuts {
    param([switch]$LegacyOnly)

    # Remove only known product shortcuts; leave unrelated files alone.
    foreach ($name in @('松果压缩 PineZip.lnk', 'PineZip.lnk', 'Uninstall PineZip.lnk')) {
        $link = Join-Path $LegacyStartMenuDir $name
        if (Test-Path -LiteralPath $link -PathType Leaf) {
            Remove-Item -LiteralPath $link -Force -ErrorAction SilentlyContinue
        }
    }
    if ((Test-Path -LiteralPath $LegacyStartMenuDir -PathType Container) -and -not (Get-ChildItem -LiteralPath $LegacyStartMenuDir -Force)) {
        Remove-Item -LiteralPath $LegacyStartMenuDir -ErrorAction SilentlyContinue
    }
    if (-not $LegacyOnly) {
        foreach ($name in @('Pressa.lnk', 'Uninstall Pressa.lnk')) {
            $link = Join-Path $StartMenuDir $name
            if (Test-Path -LiteralPath $link -PathType Leaf) {
                Remove-Item -LiteralPath $link -Force -ErrorAction SilentlyContinue
            }
        }
        if ((Test-Path -LiteralPath $StartMenuDir -PathType Container) -and -not (Get-ChildItem -LiteralPath $StartMenuDir -Force)) {
            Remove-Item -LiteralPath $StartMenuDir -ErrorAction SilentlyContinue
        }
    }
}

function Notify-ShellAssocChanged {
    if (-not ('PineZip.ShellNotify' -as [type])) {
        Add-Type -TypeDefinition @"
using System;
using System.Runtime.InteropServices;
namespace PineZip {
    public static class ShellNotify {
        [DllImport("shell32.dll")]
        public static extern void SHChangeNotify(int wEventId, uint uFlags, IntPtr dwItem1, IntPtr dwItem2);
    }
}
"@
    }
    [PineZip.ShellNotify]::SHChangeNotify(0x08000000, 0, [IntPtr]::Zero, [IntPtr]::Zero)
}

function Install-Payload {
    param([string]$Source, [string]$Destination)

    $names = $CoreFiles
    foreach ($name in $names) {
        $path = Join-Path $Source $name
        if (-not (Test-Path -LiteralPath $path -PathType Leaf)) {
            throw "Missing required binary: $path"
        }
    }
    if (Test-Path -LiteralPath (Join-Path $Source 'PineZipShell.dll') -PathType Leaf) {
        $names += 'PineZipShell.dll'
    }

    $null = [IO.Directory]::CreateDirectory($Destination)
    $lock = [IO.FileStream]::new(
        (Join-Path $Destination '.pinezip-install.lock'), [IO.FileMode]::OpenOrCreate,
        [IO.FileAccess]::ReadWrite, [IO.FileShare]::None, 1, [IO.FileOptions]::DeleteOnClose
    )
    $stage = Join-Path $Destination ('.pinezip-install-' + [guid]::NewGuid().ToString('N'))
    $changes = @()
    $keepBackups = $false
    try {
        $null = [IO.Directory]::CreateDirectory($stage)
        foreach ($name in $names) {
            [IO.File]::Copy((Join-Path $Source $name), (Join-Path $stage $name))
        }

        foreach ($name in $names) {
            $dest = Join-Path $Destination $name
            $change = @{ Destination = $dest; Backup = $null; Installed = $false }
            $changes += $change
            if ([IO.File]::Exists($dest)) {
                $backup = Join-Path $stage "$name.old"
                # Renaming also works with mapped DLLs that allow delete sharing.
                [IO.File]::Move($dest, $backup)
                $change.Backup = $backup
            }
            [IO.File]::Move((Join-Path $stage $name), $dest)
            $change.Installed = $true
        }
    } catch {
        $failure = $_
        $restoreErrors = @()
        for ($i = $changes.Count - 1; $i -ge 0; $i--) {
            $change = $changes[$i]
            try {
                if ($change.Installed) { [IO.File]::Delete($change.Destination) }
                if ($change.Backup) { [IO.File]::Move($change.Backup, $change.Destination) }
            } catch {
                $restoreErrors += "$($change.Destination): $_"
            }
        }
        if ($restoreErrors.Count) {
            $keepBackups = $true
            throw "Installation failed: $failure. Rollback failed for $($restoreErrors -join '; '). Recovery files: $stage"
        }
        throw $failure
    } finally {
        try {
            if ([IO.Directory]::Exists($stage)) {
                foreach ($name in $names) {
                    [IO.File]::Delete((Join-Path $stage $name))
                    if (-not $keepBackups) { [IO.File]::Delete((Join-Path $stage "$name.old")) }
                }
                if (-not $keepBackups) { [IO.Directory]::Delete($stage) }
            }
        } catch {
            Write-Warning "Could not clean installation staging files: $stage. $_"
        } finally {
            $lock.Dispose()
        }
    }
}

if ($SelfTest) {
    $temp = Join-Path ([System.IO.Path]::GetTempPath()) ("pinezip-locktest-" + [guid]::NewGuid().ToString('N'))
    New-Item -ItemType Directory -Path $temp | Out-Null
    $lockStream = $null
    try {
        $src = Join-Path $temp 'source'
        $dst = Join-Path $temp 'installed'
        $null = [IO.Directory]::CreateDirectory($src)
        $null = [IO.Directory]::CreateDirectory($dst)
        $files = $CoreFiles + 'PineZipShell.dll'
        foreach ($name in $files) {
            [IO.File]::WriteAllText((Join-Path $src $name), "new-$name")
            [IO.File]::WriteAllText((Join-Path $dst $name), "old-$name")
        }

        $sfx = Join-Path $src 'pinezip-sfx.exe'
        [IO.File]::Delete($sfx)
        $missingRejected = $false
        try { Install-Payload -Source $src -Destination $dst } catch {
            if ($_ -notlike '*Missing required binary*pinezip-sfx.exe*') { throw }
            $missingRejected = $true
        }
        if (-not $missingRejected) { throw 'Missing SFX template was accepted' }
        [IO.File]::WriteAllText($sfx, 'new-pinezip-sfx.exe')
        foreach ($name in $files) {
            if ([IO.File]::ReadAllText((Join-Path $dst $name)) -ne "old-$name") {
                throw "Preflight modified $name"
            }
        }

        $dll = Join-Path $dst 'PineZipShell.dll'
        $lockStream = [IO.File]::Open($dll, 'Open', 'Read', 'Read')
        $lockedRejected = $false
        try { Install-Payload -Source $src -Destination $dst } catch { $lockedRejected = $true }
        if (-not $lockedRejected) { throw 'Locked DLL without delete sharing was replaced' }
        foreach ($name in $files) {
            if ([IO.File]::ReadAllText((Join-Path $dst $name)) -ne "old-$name") {
                throw "Rollback did not restore $name"
            }
        }
        $lockStream.Dispose()

        # Simulate Explorer holding the loaded DLL open (read + delete/rename allowed, overwrite blocked).
        $lockStream = [System.IO.File]::Open(
            $dll,
            [System.IO.FileMode]::Open,
            [System.IO.FileAccess]::Read,
            ([System.IO.FileShare]::Read -bor [System.IO.FileShare]::Delete)
        )

        Install-Payload -Source $src -Destination $dst
        foreach ($name in $files) {
            if ([IO.File]::ReadAllText((Join-Path $dst $name)) -ne "new-$name") {
                throw "Expected upgraded bytes for $name"
            }
        }
        Write-Output 'SelfTest OK: missing SFX preflight, locked DLL rollback, and mapped DLL upgrade'
    } finally {
        if ($lockStream) { $lockStream.Dispose() }
        if (Test-Path -LiteralPath $temp) { Remove-Item -LiteralPath $temp -Recurse -Force -ErrorAction SilentlyContinue }
    }
    return
}

if ($Action -eq 'uninstall') {
    $bz = Join-Path $InstallDir 'bz.exe'
    if (Test-Path -LiteralPath $bz) {
        try { & $bz shell uninstall | Out-Null } catch {}
    }
    Remove-PressaShortcuts
    if (Test-Path -LiteralPath $UninstallKey) {
        Remove-Item -LiteralPath $UninstallKey -Recurse -Force -ErrorAction SilentlyContinue
    }
    foreach ($name in ($CoreFiles + 'PineZipShell.dll' + 'PineZipShell.dll.old')) {
        $p = Join-Path $InstallDir $name
        if (Test-Path -LiteralPath $p) {
            Remove-Item -LiteralPath $p -Force -ErrorAction SilentlyContinue
        }
    }
    if ((Test-Path -LiteralPath $InstallDir) -and -not (Get-ChildItem -LiteralPath $InstallDir -Force)) {
        Remove-Item -LiteralPath $InstallDir -Force -ErrorAction SilentlyContinue
    }
    Notify-ShellAssocChanged
    Write-Output "Pressa uninstalled from $InstallDir"
    return
}

$src = (Get-Item -LiteralPath $SourceDir).FullName
$InstallDir = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($InstallDir)
Install-Payload -Source $src -Destination $InstallDir

if ($RegisterClassicMenu) {
    & (Join-Path $InstallDir 'bz.exe') shell install
}

New-Item -ItemType Directory -Path $StartMenuDir -Force | Out-Null
$wsh = New-Object -ComObject WScript.Shell
$lnk = $wsh.CreateShortcut((Join-Path $StartMenuDir 'Pressa.lnk'))
$lnk.TargetPath = Join-Path $InstallDir 'pinezip.exe'
$lnk.WorkingDirectory = $InstallDir
$lnk.IconLocation = (Join-Path $InstallDir 'pinezip.exe') + ',0'
$lnk.Save()
Remove-PressaShortcuts -LegacyOnly

New-Item -Path $UninstallKey -Force | Out-Null
Set-ItemProperty -Path $UninstallKey -Name 'DisplayName' -Value 'Pressa'
Set-ItemProperty -Path $UninstallKey -Name 'DisplayVersion' -Value '0.1.0'
Set-ItemProperty -Path $UninstallKey -Name 'Publisher' -Value 'Pressa'
Set-ItemProperty -Path $UninstallKey -Name 'InstallLocation' -Value $InstallDir
Set-ItemProperty -Path $UninstallKey -Name 'DisplayIcon' -Value ((Join-Path $InstallDir 'pinezip.exe') + ',0')
Set-ItemProperty -Path $UninstallKey -Name 'UninstallString' -Value ("powershell.exe -NoProfile -ExecutionPolicy Bypass -File `"" + $PSCommandPath + "`" uninstall -InstallDir `"$InstallDir`"")
Set-ItemProperty -Path $UninstallKey -Name 'NoModify' -Value 1 -Type DWord
Set-ItemProperty -Path $UninstallKey -Name 'NoRepair' -Value 1 -Type DWord

Notify-ShellAssocChanged
Write-Output "Pressa installed to $InstallDir"
