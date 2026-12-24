# One-command toolchain diagnosis for IronMemo Recorder (Windows).
# Usage: powershell -NoProfile -ExecutionPolicy Bypass -File scripts\diagnose-toolchain.ps1
# Prints one line per tool: NAME | STATUS | VERSION | WHERE. Reads only versions and paths; never secrets.
$ErrorActionPreference = 'SilentlyContinue'
$rows = New-Object System.Collections.Generic.List[object]
function Add-Row($name, $status, $version, $where) { $rows.Add([pscustomobject]@{ Tool = $name; Status = $status; Version = $version; Where = $where }) }
function Probe($name, $cmd, $verArgs, [scriptblock]$parse) {
  $c = Get-Command $cmd -ErrorAction SilentlyContinue
  if (-not $c) { Add-Row $name 'MISSING' '-' '-'; return }
  $out = (& $c.Source @verArgs 2>&1 | Out-String).Trim()
  $v = if ($parse) { & $parse $out } else { ($out -split "`n")[0].Trim() }
  Add-Row $name 'OK' $v $c.Source
}
$cargoBin = Join-Path $env:USERPROFILE '.cargo\bin'
if (Test-Path $cargoBin) { $env:PATH = "$cargoBin;$env:PATH" }

# Windows build (process loopback needs 20348+ officially)
$cv = Get-ItemProperty 'HKLM:\SOFTWARE\Microsoft\Windows NT\CurrentVersion'
$build = [int]$cv.CurrentBuildNumber
Add-Row 'Windows build' ($(if ($build -ge 20348) { 'OK' } else { 'FALLBACK' })) "$($cv.ProductName) build $build.$($cv.UBR)" 'process loopback official min 20348'
$dm = Get-ItemProperty 'HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\AppModelUnlock'
Add-Row 'Developer Mode' ($(if ($dm.AllowDevelopmentWithoutDevLicense -eq 1) { 'ON' } else { 'OFF' })) '-' 'needed only for loose MSIX registration'

Probe 'rustc' 'rustc' @('--version') $null
Probe 'cargo' 'cargo' @('--version') $null
Probe 'rustup default' 'rustup' @('default') $null
$repo = Split-Path -Parent $PSScriptRoot
$npmTauri = Join-Path $repo 'node_modules/.bin/tauri.cmd'
if (Get-Command cargo-tauri -ErrorAction SilentlyContinue) { Probe 'tauri-cli' 'cargo-tauri' @('--version') $null }
elseif (Test-Path $npmTauri) { $tv = ((& $npmTauri --version) 2>&1 | Out-String).Trim(); Add-Row 'tauri-cli' 'OK (npm)' $tv $npmTauri }
else { Add-Row 'tauri-cli' 'MISSING' '-' 'npm install in the repo root (devDependency @tauri-apps/cli)' }
Probe 'node' 'node' @('--version') $null
Probe 'npm' 'npm' @('--version') $null
Probe 'pnpm' 'pnpm' @('--version') $null
Probe 'git' 'git' @('--version') $null
Probe 'gh (GitHub CLI)' 'gh' @('--version') $null
Probe 'python' 'python' @('--version') $null
Probe 'vcpkg' 'vcpkg' @('version') $null

# MSVC via vswhere
$vswhere = Join-Path ${env:ProgramFiles(x86)} 'Microsoft Visual Studio\Installer\vswhere.exe'
$vs = if (Test-Path $vswhere) { & $vswhere -latest -products * -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath } else { $null }
if ($vs) {
  $msvc = Get-ChildItem (Join-Path $vs 'VC\Tools\MSVC') -Directory | Sort-Object Name -Descending | Select-Object -First 1
  $cl = Join-Path $msvc.FullName 'bin\Hostx64\x64\cl.exe'
  Add-Row 'MSVC cl.exe' ($(if (Test-Path $cl) { 'OK' } else { 'MISSING' })) $msvc.Name $cl
  $vsCmake = Join-Path $vs 'Common7\IDE\CommonExtensions\Microsoft\CMake\CMake\bin\cmake.exe'
  if (Test-Path $vsCmake) { $cv2 = ((& $vsCmake --version) | Select-Object -First 1); Add-Row 'CMake (VS bundled)' ($(if ($cv2 -match 'version 4\.') { 'RISK 4.x' } else { 'OK' })) $cv2 $vsCmake }
} else { Add-Row 'MSVC cl.exe' 'MISSING' '-' 'install VS Build Tools (C++ workload)' }
$pc = Get-Command cmake -ErrorAction SilentlyContinue
if ($pc) { $v = ((& $pc.Source --version) | Select-Object -First 1); Add-Row 'CMake (PATH)' ($(if ($v -match 'version 4\.') { 'RISK 4.x (set CMAKE_POLICY_VERSION_MINIMUM=3.5)' } else { 'OK' })) $v $pc.Source } else { Add-Row 'CMake (PATH)' 'not on PATH' '-' 'only the fallback opus crate needs it' }

# Windows SDK tools
$kits = Join-Path ${env:ProgramFiles(x86)} 'Windows Kits\10\bin'
$sdk = Get-ChildItem $kits -Directory | Where-Object { $_.Name -match '^10\.' -and (Test-Path (Join-Path $_.FullName 'x64\makeappx.exe')) } | Sort-Object Name -Descending | Select-Object -First 1
if ($sdk) {
  Add-Row 'makeappx.exe' 'OK' $sdk.Name (Join-Path $sdk.FullName 'x64\makeappx.exe')
  Add-Row 'signtool.exe' ($(if (Test-Path (Join-Path $sdk.FullName 'x64\signtool.exe')) { 'OK' } else { 'MISSING' })) $sdk.Name (Join-Path $sdk.FullName 'x64\signtool.exe')
} else { Add-Row 'makeappx.exe' 'MISSING' '-' 'install Windows SDK' }

# WebView2 Evergreen runtime
$wv = Get-ItemProperty 'HKLM:\SOFTWARE\WOW6432Node\Microsoft\EdgeUpdate\Clients\{F3017226-FE2A-4295-8BDF-00C3A9A7E4C5}'
if (-not $wv) { $wv = Get-ItemProperty 'HKCU:\Software\Microsoft\EdgeUpdate\Clients\{F3017226-FE2A-4295-8BDF-00C3A9A7E4C5}' }
Add-Row 'WebView2 runtime' ($(if ($wv.pv) { 'OK' } else { 'MISSING' })) ($(if ($wv.pv) { $wv.pv } else { '-' })) 'EdgeUpdate client key'

# Tauri bundler caches (NSIS / WiX are downloaded by the bundler on first build)
$tauriCache = Join-Path $env:LOCALAPPDATA 'tauri'
Add-Row 'Tauri bundler cache' ($(if (Test-Path $tauriCache) { 'PRESENT' } else { 'EMPTY (first build downloads NSIS/WiX)' })) '-' $tauriCache

$rows | Format-Table -AutoSize | Out-String -Width 220
$missing = @($rows | Where-Object { $_.Status -eq 'MISSING' } | ForEach-Object { $_.Tool })
"DIAGNOSIS DONE: $($rows.Count) checks, missing: $(if ($missing.Count) { $missing -join ', ' } else { 'none' })"
