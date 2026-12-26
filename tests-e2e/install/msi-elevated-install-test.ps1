<#
.SYNOPSIS
  Elevated MSI test (run by the founder from an elevated PowerShell): msiexec /i <msi> /quiet, launch of the
  installed exe from Program Files, stop by handle, msiexec /x /quiet, and a check that the product is gone.

.DESCRIPTION
  The Tauri MSI is per-machine (InstallScope="perMachine"), so this needs an elevated shell; it aborts WITHOUT
  changing anything when the shell is not elevated or when any IronMemo Recorder MSI (same UpgradeCode) is already
  installed (it never touches an installation it did not make).
  1. Reads ProductName/ProductVersion/ProductCode/UpgradeCode from the MSI.
  2. msiexec /i "<msi>" /quiet /norestart /l*v <log> in a Job Object; exit code 0 (3010 = success, reboot needed).
  3. Checks the product is registered (RelatedProducts of the UpgradeCode) and finds the exe through the installed
     product's InstallLocation (fallback %ProgramFiles%\<ProductName>); file version must match ProductVersion.
  4. Launches that exe with IRONMEMO_DATA_DIR and WEBVIEW2_USER_DATA_FOLDER inside -WorkDir, in its own Job Object;
     it must stay alive for -AliveSeconds (default 10, TEST.md section 6); stops it by its handle (then its job).
     The launch is in the explicit test mode: IRONMEMO_TEST_MODE=1 and the marker file
     <WorkDir>\data\.ironmemo-test-data, created before the start. A release build takes IRONMEMO_DATA_DIR only with
     both (founder answer 35 A); without them the installed app would use the real profile of the account running
     the test. The three variables are restored right after the start.
  5. msiexec /x <ProductCode> /quiet /norestart /l*v <log>; exit code 0/3010; the product must no longer be
     registered and the exe must be gone. The uninstall also runs when a check after the install failed.
  Prints MSI ELEVATED INSTALL OK ... and exits 0 only when every step passed; otherwise MSI ELEVATED INSTALL
  FAILED / ABORTED with the reasons and exits 1. Logs stay in -WorkDir.

.EXAMPLE
  (elevated PowerShell) powershell -NoProfile -ExecutionPolicy Bypass -File tests-e2e\install\msi-elevated-install-test.ps1
#>
[CmdletBinding()]
param(
    [string]$Msi = '',
    [string]$WorkDir = 'D:\CLAUDE PROJECT\Temp\ironmemo-win\msi-elevated',
    [int]$AliveSeconds = 10,
    [int]$TimeoutSeconds = 600
)

Set-StrictMode -Version 3.0
$ErrorActionPreference = 'Stop'

function Write-Step([string]$Text) { Write-Host "[msi-elevated] $Text" }

function Format-Failure($ErrorRecord) {
    # The exception text may be localized and arrive garbled through cmd.exe; the error id and the line are ASCII.
    $where = $ErrorRecord.InvocationInfo
    $file = if ($where -and $where.ScriptName) { Split-Path -Leaf $where.ScriptName } else { '?' }
    $line = if ($where) { $where.ScriptLineNumber } else { 0 }
    $id = [string]$ErrorRecord.FullyQualifiedErrorId
    if ($id -eq $ErrorRecord.Exception.Message) { $id = 'throw' }
    return ('{0} [{1} at {2}:{3}]' -f $ErrorRecord.Exception.Message, $id, $file, $line)
}

Add-Type -Path (Join-Path $PSScriptRoot 'InstallTestNative.cs')
. (Join-Path $PSScriptRoot 'msi-common.ps1')

$ExeName = 'ironmemo-recorder.exe'
$failures = New-Object System.Collections.Generic.List[string]
$aborted = $false
$installed = $false
$productCode = $null
$exe = $null
$summary = ''
# Values of the variables the launch sets, as they were before it (restored right after the start).
$savedEnv = @{}

function Invoke-Msiexec([string]$Arguments, [string]$Label) {
    $msiexec = Join-Path $env:SystemRoot 'System32\msiexec.exe'
    Write-Step "running     : msiexec $Arguments"
    $p = [IronMemoInstallTests.JobProcess]::Start($msiexec, $Arguments, $WorkDir)
    try {
        if (-not $p.WaitForExit($TimeoutSeconds * 1000)) {
            $p.TerminateJob()
            throw "$Label did not finish within $TimeoutSeconds s (terminated its job)"
        }
        $code = $p.ExitCode
    } finally {
        $p.Dispose()
    }
    Write-Step "$Label exit $code"
    if ($code -ne 0 -and $code -ne 3010) { throw "$Label exited with $code (see the log in $WorkDir)" }
}

try {
    # 0. Preconditions; nothing is changed when they fail.
    $principal = New-Object Security.Principal.WindowsPrincipal([Security.Principal.WindowsIdentity]::GetCurrent())
    if (-not $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
        $aborted = $true
        throw 'this shell is not elevated: the per-machine MSI needs "Run as administrator"'
    }
    $repoRoot = [System.IO.Path]::GetFullPath((Join-Path $PSScriptRoot '..\..'))
    if (-not $Msi) { $Msi = Find-NewestMsi $repoRoot }
    $msiFull = [System.IO.Path]::GetFullPath($Msi)
    if (-not (Test-Path -LiteralPath $msiFull -PathType Leaf)) { $aborted = $true; throw "MSI $msiFull does not exist" }
    $props = Get-MsiProperties $msiFull @('ProductName', 'ProductVersion', 'ProductCode', 'UpgradeCode')
    foreach ($k in @('ProductName', 'ProductVersion', 'ProductCode', 'UpgradeCode')) {
        if (-not $props.ContainsKey($k) -or -not $props[$k]) { $aborted = $true; throw "the MSI Property table lacks $k" }
    }
    $productCode = [string]$props['ProductCode']
    $upgradeCode = [string]$props['UpgradeCode']
    $version = [string]$props['ProductVersion']
    Write-Step "msi         : $msiFull ($($props['ProductName']) $version, ProductCode $productCode)"
    $existing = @(Get-RelatedProducts $upgradeCode)
    if ($existing.Count -gt 0) {
        $aborted = $true
        throw "an IronMemo Recorder MSI is already installed ($($existing -join ', ')); this test does not touch it"
    }
    $others = [IronMemoInstallTests.InstanceGuard]::Describe('ironmemo-recorder')
    if ($others) {
        $aborted = $true
        throw "a copy of the app is already running ($others): its single-instance guard would make the installed copy exit at once; close it and rerun"
    }
    New-Item -ItemType Directory -Force -Path $WorkDir | Out-Null

    # 1. Silent install.
    Invoke-Msiexec "/i `"$msiFull`" /quiet /norestart /l*v `"$(Join-Path $WorkDir 'install.log')`"" 'msiexec /i'
    $installed = $true
    $registered = @(Get-RelatedProducts $upgradeCode)
    if ($registered -notcontains $productCode) { throw "after the install the product $productCode is not registered" }
    $location = Get-InstalledProductInfo $productCode 'InstallLocation'
    if (-not $location) { $location = Join-Path $env:ProgramFiles ([string]$props['ProductName']) }
    $exe = Join-Path $location $ExeName
    if (-not (Test-Path -LiteralPath $exe -PathType Leaf)) { throw "the installed exe $exe does not exist" }
    $info = [System.Diagnostics.FileVersionInfo]::GetVersionInfo($exe)
    $fileVersion = '{0}.{1}.{2}' -f $info.FileMajorPart, $info.FileMinorPart, $info.FileBuildPart
    Write-Step "installed   : $exe (file version $fileVersion)"
    if (-not $version.StartsWith($fileVersion)) { $failures.Add("installed exe version $fileVersion does not match ProductVersion $version") }

    # 2. Launch the installed app with its data inside the work folder, in the explicit test mode: the release build
    #    takes IRONMEMO_DATA_DIR only with IRONMEMO_TEST_MODE=1 and the marker file .ironmemo-test-data already in that
    #    folder (founder answer 35 A).
    $dataDir = Join-Path $WorkDir 'data'
    New-Item -ItemType Directory -Force -Path $dataDir | Out-Null
    $testMarker = Join-Path $dataDir '.ironmemo-test-data'
    if (-not (Test-Path -LiteralPath $testMarker)) {
        Set-Content -LiteralPath $testMarker -Value 'IronMemo test data folder (tests-e2e/install/msi-elevated-install-test.ps1): a release build uses it only with IRONMEMO_TEST_MODE=1' -Encoding ASCII
    }
    if (-not (Test-Path -LiteralPath $testMarker -PathType Leaf)) { throw "$testMarker is not a file: the installed release build would ignore IRONMEMO_DATA_DIR and use the real profile" }
    $appEnv = [ordered]@{ IRONMEMO_DATA_DIR = $dataDir; WEBVIEW2_USER_DATA_FOLDER = (Join-Path $dataDir 'webview2'); IRONMEMO_TEST_MODE = '1' }
    foreach ($name in $appEnv.Keys) { $savedEnv[$name] = [Environment]::GetEnvironmentVariable($name, 'Process'); [Environment]::SetEnvironmentVariable($name, $appEnv[$name], 'Process') }
    try {
        $app = [IronMemoInstallTests.JobProcess]::Start($exe, '', $location)
    } finally {
        foreach ($name in $appEnv.Keys) { [Environment]::SetEnvironmentVariable($name, $savedEnv[$name], 'Process') }
    }
    Write-Step "launched    : pid $($app.Id) with IRONMEMO_DATA_DIR=$dataDir in the test mode (IRONMEMO_TEST_MODE=1, $testMarker)"
    try {
        if ($app.WaitForExit($AliveSeconds * 1000)) { throw "the installed app exited within $AliveSeconds s (exit code $($app.ExitCode))" }
        $processes = $app.ActiveProcesses
        Write-Step "alive       : pid $($app.Id) still running after $AliveSeconds s; $processes process(es) in its job"
        $app.Kill()
        [void]$app.WaitForExit(10000)
        if (-not $app.WaitForJobEmpty(20000)) { $app.TerminateJob(); [void]$app.WaitForJobEmpty(10000) }
    } finally {
        if (-not $app.HasExited) { $app.Kill() }
        $app.Dispose()
    }
    $summary = "version=$version installdir=$location alive=${AliveSeconds}s processes=$processes"
} catch {
    $failures.Add((Format-Failure $_))
} finally {
    # The launch restores the variables right after the start; again here in case it failed half-way.
    foreach ($name in @($savedEnv.Keys)) { [Environment]::SetEnvironmentVariable($name, $savedEnv[$name], 'Process') }
    # 3. Silent uninstall of what this run installed.
    if ($installed) {
        try {
            Invoke-Msiexec "/x $productCode /quiet /norestart /l*v `"$(Join-Path $WorkDir 'uninstall.log')`"" 'msiexec /x'
            if (@(Get-RelatedProducts $upgradeCode) -contains $productCode) { $failures.Add("the product $productCode is still registered after msiexec /x") }
            if ($exe -and (Test-Path -LiteralPath $exe)) { $failures.Add("$exe still exists after msiexec /x") }
            else { Write-Step 'removed     : product unregistered, exe gone' }
        } catch {
            $failures.Add("uninstall: $(Format-Failure $_)")
        }
    }
}

if ($failures.Count -eq 0) {
    Write-Host "MSI ELEVATED INSTALL OK $summary"
    exit 0
}
Write-Host $(if ($aborted -and -not $installed) { 'MSI ELEVATED INSTALL ABORTED' } else { 'MSI ELEVATED INSTALL FAILED' })
foreach ($f in $failures) { Write-Host "  - $f" }
exit 1
