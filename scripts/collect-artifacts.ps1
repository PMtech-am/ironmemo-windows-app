<#
.SYNOPSIS
  Copies the delivered build artifacts into <repo>\artifacts (gitignored) and prints one markdown table row per file
  (name, bytes, SHA256, what it is, build time) for docs/08-build-report.md.

.DESCRIPTION
  Every `npm run tauri build` rewrites target\release\bundle with new timestamps and hashes, and the gate runs rebuild
  it several times. The copies in artifacts\ are the delivered set: run this after the last build (NSIS + MSI from one
  `tauri build`, the MSIX built from the same exe by packaging/msix/build-msix.ps1), paste the rows into docs/08, and
  scripts/gates/verify-artifact-hashes.mjs then proves the report and the folder match byte for byte.
  The folder is cleared only when it carries this script's marker file (or is empty).

.EXAMPLE
  powershell -NoProfile -ExecutionPolicy Bypass -File scripts/collect-artifacts.ps1
#>
param(
    [string]$MsixDir = 'D:\CLAUDE PROJECT\Temp\ironmemo-win\msix-out',
    [string]$OutDir = ''
)
Set-StrictMode -Version 3.0
$ErrorActionPreference = 'Stop'
$repo = (Resolve-Path -LiteralPath (Join-Path $PSScriptRoot '..')).Path
if (-not $OutDir) { $OutDir = Join-Path $repo 'artifacts' }
$marker = '.ironmemo-artifacts'

function Get-Newest([string]$Dir, [string]$Filter) {
    if (-not (Test-Path -LiteralPath $Dir)) { return $null }
    return Get-ChildItem -LiteralPath $Dir -Filter $Filter -File | Sort-Object LastWriteTime -Descending | Select-Object -First 1
}

$items = @(
    @{ File = (Get-Newest (Join-Path $repo 'target\release\bundle\nsis') '*-setup.exe'); What = 'NSIS installer, per-user (`/S` silent)' },
    @{ File = (Get-Newest (Join-Path $repo 'target\release\bundle\msi') '*.msi'); What = 'MSI, per-machine (`msiexec /i ... /quiet`, needs an elevated shell)' },
    @{ File = (Get-Newest $MsixDir '*.msix'); What = 'test MSIX, self-signed (Publisher CN=Oxford Construction LLC TEST)' },
    @{ File = (Get-Newest $MsixDir '*.cer'); What = 'public certificate of the test MSIX (no private key)' },
    @{ File = (Get-Item -LiteralPath (Join-Path $repo 'target\release\ironmemo-recorder.exe') -ErrorAction SilentlyContinue); What = 'the application binary inside the installers (listed for its size)' }
)
foreach ($it in $items) { if ($null -eq $it.File) { throw "missing artifact: $($it.What); build first" } }

if (Test-Path -LiteralPath $OutDir) {
    if (-not (Test-Path -LiteralPath (Join-Path $OutDir $marker) -PathType Leaf) -and @(Get-ChildItem -LiteralPath $OutDir -Force).Count -gt 0) {
        throw "$OutDir is not empty and has no $marker marker; refusing to clear a folder this script did not create"
    }
    Remove-Item -LiteralPath $OutDir -Recurse -Force
}
New-Item -ItemType Directory -Path $OutDir | Out-Null
Set-Content -LiteralPath (Join-Path $OutDir $marker) -Value 'created by scripts/collect-artifacts.ps1' -Encoding ASCII

Write-Output '| File | Bytes | SHA256 | What it is | Built |'
Write-Output '|---|---|---|---|---|'
foreach ($it in $items) {
    Copy-Item -LiteralPath $it.File.FullName -Destination $OutDir
    $copy = Join-Path $OutDir $it.File.Name
    $hash = (Get-FileHash -LiteralPath $copy -Algorithm SHA256).Hash
    $len = (Get-Item -LiteralPath $copy).Length
    Write-Output ('| `{0}` | {1} | `{2}` | {3} | {4} |' -f $it.File.Name, $len, $hash, $it.What, $it.File.LastWriteTime.ToString('yyyy-MM-dd HH:mm'))
}
