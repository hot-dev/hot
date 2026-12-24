# Install a Windows package and run it as a machine without the Visual C++
# runtime would, then uninstall it.
#
#   ./scripts/check-windows-installer.ps1 -Installer target/packages/hot_3.0.30_x86_64_installer.exe
#
# Needs administrator rights and is meant for a throwaway CI runner: it hides
# the runtime's DLLs in System32 while Hot runs, and puts them back after.
param(
    [Parameter(Mandatory)][string]$Installer
)
$ErrorActionPreference = 'Stop'

$system32 = Join-Path $env:SystemRoot 'System32'
$names = @('msvcp140.dll', 'msvcp140_1.dll', 'vcruntime140.dll', 'vcruntime140_1.dll')
$root = Join-Path ([System.IO.Path]::GetTempPath()) ('hot-installer-check-' + [guid]::NewGuid().ToString('N'))
$dir = Join-Path $root 'Hot Dev'
$output = Join-Path $root 'version.txt'
$path = $env:PATH
$hidden = @()
New-Item -ItemType Directory -Path $root | Out-Null

try {
    # NSIS requires /D to be last, without quotes around its value.
    $process = Start-Process -FilePath (Resolve-Path $Installer).Path -ArgumentList "/S /D=$dir" -Wait -PassThru
    if ($process.ExitCode -ne 0) {
        throw "$Installer exited with code $($process.ExitCode)."
    }

    # Every release build of the runtime, so a DLL Hot starts to need and the
    # installer lacks fails here too. The .NET Framework has its own copies.
    foreach ($file in Get-ChildItem $system32 -File | Where-Object { $_.Name -match '^(msvcp|vcruntime|concrt|vccorlib)140.*\.dll$' -and $_.Name -notmatch 'clr0400' }) {
        & takeown.exe /f $file.FullName | Out-Null
        & icacls.exe $file.FullName /grant "${env:USERNAME}:F" | Out-Null
        Rename-Item $file.FullName "$($file.Name).hidden"
        $hidden += $file.FullName
    }
    foreach ($name in $names) {
        if (Test-Path (Join-Path $system32 $name)) {
            throw "$name is still in System32, so this check would prove nothing."
        }
    }

    # Only Windows' own folders, so no other program's copy is found.
    $env:PATH = "$system32;$env:SystemRoot"
    $process = Start-Process -FilePath (Join-Path $dir 'hot.exe') -ArgumentList 'version' -Wait -PassThru -NoNewWindow -RedirectStandardOutput $output
    $env:PATH = $path
    if ($process.ExitCode -ne 0) {
        throw ('The installed hot.exe exited with code 0x{0:X8} without the system Visual C++ runtime (0xC0000135 is a missing DLL).' -f $process.ExitCode)
    }
    $version = (Get-Content $output -Raw).Trim()
    if (-not $version) {
        throw 'The installed hot.exe printed no version.'
    }

    # _? makes the uninstaller run in place, so -Wait covers all of its work.
    # It then cannot delete itself.
    Start-Process -FilePath (Join-Path $dir 'uninstall.exe') -ArgumentList "/S _?=$dir" -Wait
    $left = @(Get-ChildItem $dir -ErrorAction SilentlyContinue | Where-Object Name -ne 'uninstall.exe')
    if ($left) {
        throw "The uninstaller left $($left.Name -join ', ')."
    }
    Write-Host "$(Split-Path $Installer -Leaf): '$version' runs without the system Visual C++ runtime, and uninstalls."
}
finally {
    $env:PATH = $path
    foreach ($file in $hidden) {
        Rename-Item "$file.hidden" (Split-Path $file -Leaf)
    }
    Remove-Item -Path $root -Recurse -Force -ErrorAction SilentlyContinue
}
