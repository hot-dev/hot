# Copy the Visual C++ runtime DLLs hot.exe needs beside it, for the installers.
#
#   ./scripts/stage-windows-cpp-runtime.ps1 -Destination staging/x86_64
#
# Windows does not include this runtime, and without it hot.exe exits with
# 0xC0000135 (DLL not found). The ONNX Runtime library Hot links is C++ and
# needs msvcp140; Rust itself needs vcruntime140. The copies come from Visual
# Studio's redistributable folder on this machine, which Microsoft provides
# for shipping beside an application.
param(
    [Parameter(Mandatory)][string]$Destination
)
$ErrorActionPreference = 'Stop'

# installer.nsi names the same files.
$names = @('msvcp140.dll', 'msvcp140_1.dll', 'vcruntime140.dll', 'vcruntime140_1.dll')

$vswhere = Join-Path ${env:ProgramFiles(x86)} 'Microsoft Visual Studio\Installer\vswhere.exe'
$newest = & $vswhere -latest -products * -find 'VC\Redist\MSVC\*\x64\Microsoft.VC*.CRT\msvcp140.dll' |
    Sort-Object { (Get-Item $_).VersionInfo.FileVersionRaw } |
    Select-Object -Last 1
if (-not $newest) {
    throw 'Visual Studio on this machine has no x64 Visual C++ redistributable files.'
}

$source = Split-Path $newest -Parent
foreach ($name in $names) {
    $file = Join-Path $source $name
    $signature = Get-AuthenticodeSignature $file
    if ($signature.Status -ne 'Valid' -or $signature.SignerCertificate.Subject -notmatch 'O=Microsoft Corporation') {
        throw "$file is not signed by Microsoft ($($signature.Status))."
    }
    Copy-Item $file $Destination
    Write-Host "$name $((Get-Item $file).VersionInfo.FileVersionRaw)"
}
