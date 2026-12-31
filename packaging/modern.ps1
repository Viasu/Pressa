#Requires -Version 5.1
# Register a loose sparse package for the current Windows 11 developer account.
[CmdletBinding()]
param(
    [Parameter(Position=0)]
    [ValidateSet('status','install','uninstall','verify')]
    [string]$Action = 'status',
    [string]$BinDir
)

$ErrorActionPreference = 'Stop'
if (!$BinDir) { $BinDir = Join-Path $PSScriptRoot '..\target\debug' }
$manifest = Get-Item -LiteralPath (Join-Path $PSScriptRoot 'modern\AppxManifest.xml')
[xml]$xml = Get-Content -Raw -LiteralPath $manifest.FullName
$identity = $xml.Package.Identity
$clsid = [Guid]$xml.Package.Applications.Application.Extensions.Extension[0].ComServer.SurrogateServer.Class.Id
function Get-PineZipPackage {
    $found = @(Get-AppxPackage -Name $identity.Name)
    if ($found.Count -gt 1 -or ($found.Count -eq 1 -and $found[0].Publisher -ne $identity.Publisher)) {
        throw 'Package identity conflict. No changes made.'
    }
    if ($found.Count) { $found[0] }
}
function Confirm-PineZipLocation($pkg) {
    if ($pkg.InstallLocation.TrimEnd('\') -ne $manifest.DirectoryName.TrimEnd('\') -or !$pkg.IsDevelopmentMode) {
        throw 'The existing package is not this checkout. Use its installer to remove it.'
    }
}
function Remove-PineZipPackage($pkg) {
    Confirm-PineZipLocation $pkg
    Remove-AppxPackage -Package $pkg.PackageFullName
    if (Get-PineZipPackage) { throw 'The package is still present after removal.' }
}
function Test-PineZipCommand {
    # Ask COM for the actual IExplorerCommand interface in a surrogate process.
    if (!('PineZip.ModernProbe' -as [type])) {
        Add-Type -TypeDefinition @"
using System;
using System.Runtime.InteropServices;
namespace PineZip {
    [ComImport, Guid("a08ce4d0-fa25-44ab-b57c-c7b1c323e0b9"), InterfaceType(ComInterfaceType.InterfaceIsIUnknown)]
    interface IExplorerCommand {
        void GetTitle(IntPtr items, out IntPtr text);
        void GetIcon(IntPtr items, out IntPtr text);
        void GetToolTip(IntPtr items, out IntPtr text);
        void GetCanonicalName(out Guid name);
        void GetState(IntPtr items, int slow, out uint state);
        void Invoke(IntPtr items, IntPtr context);
        void GetFlags(out uint flags);
    }
    public static class ModernProbe {
        [DllImport("ole32.dll")]
        private static extern int CoCreateInstance(ref Guid clsid, IntPtr outer, uint context,
                                                   ref Guid iid, out IntPtr obj);
        public static void Verify(Guid clsid) {
            var iid = new Guid("a08ce4d0-fa25-44ab-b57c-c7b1c323e0b9");
            IntPtr obj;
            int hr = CoCreateInstance(ref clsid, IntPtr.Zero, 4, ref iid, out obj);
            Marshal.ThrowExceptionForHR(hr);
            if (obj == IntPtr.Zero) throw new InvalidOperationException("No IExplorerCommand returned");
            try {
                var command = (IExplorerCommand)Marshal.GetObjectForIUnknown(obj);
                try {
                    Guid name;
                    uint flags;
                    command.GetCanonicalName(out name);
                    command.GetFlags(out flags);
                    if (name != clsid || (flags & 1) == 0)
                        throw new InvalidOperationException("Unexpected shell command identity or missing submenu");
                } finally { Marshal.ReleaseComObject(command); }
            } finally { Marshal.Release(obj); }
        }
    }
}
"@
    }
    [PineZip.ModernProbe]::Verify($clsid)
}

$existing = Get-PineZipPackage
if ($Action -eq 'status') {
    [pscustomobject]@{
        Installed = [bool]$existing
        Package = $existing.PackageFullName
        Location = $existing.InstallLocation
        Status = $existing.Status
        Clsid = $clsid
    }
    return
}
if ($Action -eq 'uninstall') {
    if ($existing) { Remove-PineZipPackage $existing }
    Write-Output 'PineZip.Explorer absent'
    return
}
if ($existing) { throw 'PineZip.Explorer is already registered. No changes made.' }
if (![Environment]::Is64BitProcess -or [Environment]::OSVersion.Version.Build -lt 22000) {
    throw 'Use 64-bit PowerShell on Windows 11.'
}
$bin = (Get-Item -LiteralPath $BinDir).FullName
foreach ($name in 'pinezip.exe','PineZipShell.dll') {
    if (!(Test-Path -LiteralPath (Join-Path $bin $name) -PathType Leaf)) { throw "Missing $bin\$name" }
}
$registered = $false
$verified = $false
try {
    Add-AppxPackage -Register -Path $manifest.FullName -ExternalLocation $bin
    $registered = $true
    $pkg = Get-PineZipPackage
    if (!$pkg) { throw 'Package registration could not be verified.' }
    Confirm-PineZipLocation $pkg
    if ($pkg.Status -ne 'Ok') { throw "Package status: $($pkg.Status)" }
    Write-Output "Registered $($pkg.PackageFullName) with $bin"
    $installed = Get-AppxPackageManifest -Package $pkg.PackageFullName
    $menus = $installed.Package.Applications.Application.Extensions.Extension |
        Where-Object Category -eq 'windows.fileExplorerContextMenus'
    foreach ($kind in '*','Directory') {
        $items = @($menus.FileExplorerContextMenus.ItemType | Where-Object Type -eq $kind)
        if ($items.Count -ne 1 -or [Guid]$items[0].Verb.Clsid -ne $clsid) {
            throw "Unexpected menu registration for $kind"
        }
    }
    Test-PineZipCommand
    Write-Output "Verified file and directory verbs, COM identity and submenu flag for $clsid"
    $verified = $true
} finally {
    if ($registered -and (!$verified -or $Action -eq 'verify')) {
        $pkg = Get-PineZipPackage
        if ($pkg) { Remove-PineZipPackage $pkg }
        Write-Output 'PineZip.Explorer removed'
    }
}
