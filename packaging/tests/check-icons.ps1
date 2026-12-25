<#
.SYNOPSIS
  Read-only: the app exe and the NSIS setup exe must show the IronMemo icon in Explorer (D82).
.DESCRIPTION
  For each file, extracts the shell icon Explorer shows (32x32) and counts IronMemo-blue pixels (brand-icon.ps1).
  Prints one line per file, then ICONS OK files=<n> (exit 0) when every file has at least $BrandIconMinBluePixels of
  them, otherwise ICONS FAILED bad=<n> (exit 1).
  -Files takes one or more paths; a single string may hold several paths separated by ';' (powershell -File passes a
  list as one string). Without -Files: target\release\ironmemo-recorder.exe and the newest
  target\release\bundle\nsis\*-setup.exe. The installed NSIS uninstaller is checked by silent-install-test.ps1.
  MSI and MSIX files always show the Windows Installer / App Installer icon in Explorer; the MSI product icon
  (ARPPRODUCTICON) and the MSIX logos are inside the packages.
.EXAMPLE
  powershell -NoProfile -ExecutionPolicy Bypass -File packaging/tests/check-icons.ps1 -Files "artifacts\ironmemo-recorder.exe;artifacts\IronMemo Recorder_0.1.0_x64-setup.exe"
#>
param([string[]] $Files)
$ErrorActionPreference = 'Stop'
. (Join-Path $PSScriptRoot 'brand-icon.ps1')

$list = @()
foreach ($f in @($Files)) { if ($f) { $list += @($f -split ';' | Where-Object { $_.Trim() } | ForEach-Object { $_.Trim() }) } }
if ($list.Count -eq 0) {
    $root = (Resolve-Path -LiteralPath (Join-Path $PSScriptRoot '..\..')).Path
    $list += Join-Path $root 'target\release\ironmemo-recorder.exe'
    $nsis = Join-Path $root 'target\release\bundle\nsis'
    $setup = Get-ChildItem -LiteralPath $nsis -Filter '*-setup.exe' -File -ErrorAction SilentlyContinue |
        Sort-Object LastWriteTime -Descending | Select-Object -First 1
    if (-not $setup) { Write-Output "ICONS FAILED bad=1 (no *-setup.exe in $nsis; build first)"; exit 1 }
    $list += $setup.FullName
}
$bad = 0
foreach ($f in $list) {
    try {
        $n = Get-BrandBluePixels -Path $f
        $verdict = if ($n -ge $BrandIconMinBluePixels) { 'IronMemo icon' } else { $bad++; 'NOT the IronMemo icon' }
        Write-Output ("{0}: {1} IronMemo-blue pixels of 1024 - {2}" -f [IO.Path]::GetFileName($f), $n, $verdict)
    } catch {
        $bad++
        Write-Output ("{0}: ERROR {1}" -f $f, $_.Exception.Message)
    }
}
if ($bad -eq 0) { Write-Output "ICONS OK files=$($list.Count)"; exit 0 }
Write-Output "ICONS FAILED bad=$bad"
exit 1
