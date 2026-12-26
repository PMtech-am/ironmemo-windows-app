<#
.SYNOPSIS
  MSI test without elevation: Windows Installer administrative extraction (msiexec /a) of the built MSI, then a
  launch of the extracted ironmemo-recorder.exe, stop by handle, cleanup of this test's own folder.

.DESCRIPTION
  The Tauri MSI is per-machine (WiX InstallScope="perMachine", Program Files), so a real "msiexec /i ... /quiet"
  needs an elevated shell, which this test does not have and does not request. What it proves without elevation:
  1. the package opens in Windows Installer and its Property table names the product (ProductName, ProductVersion,
     Manufacturer, UpgradeCode, ALLUSERS);
  2. "msiexec /a <msi> /qn TARGETDIR=<dir>" (an administrative image: no registration, no shortcuts, no services)
     runs the package's AdminExecuteSequence and unpacks the payload, exit code 0, verbose log kept;
  3. the payload contains exactly one ironmemo-recorder.exe whose file version matches ProductVersion;
  4. that exe starts with IRONMEMO_DATA_DIR and WEBVIEW2_USER_DATA_FOLDER pointed into the test folder, inside its
     own Job Object, stays alive for -AliveSeconds (default 10, TEST.md section 6) and is stopped by its handle;
     its descendants leave with the job (only processes this test started are ever terminated). It starts in the
     explicit test mode: IRONMEMO_TEST_MODE=1 and the marker file <WorkDir>\data\.ironmemo-test-data, created before
     the start. A release build takes IRONMEMO_DATA_DIR only with both (founder answer 35 A); without them the
     extracted app would use the real profile. The three variables are restored right after the start.
  The work folder carries a marker file; an existing folder without the marker is never deleted. With -Keep the
  folder stays for inspection. Prints MSI EXTRACT LAUNCH OK ... and exits 0 only when every step passed; otherwise
  MSI EXTRACT LAUNCH FAILED with the reasons and exits 1.
  The elevated install/uninstall ("msiexec /i <msi> /quiet", "msiexec /x <msi> /quiet") stays a manual step.

.EXAMPLE
  powershell -NoProfile -ExecutionPolicy Bypass -File tests-e2e/install/msi-extract-launch.ps1
#>
[CmdletBinding()]
param(
    [string]$Msi = '',
    [string]$WorkDir = 'D:\CLAUDE PROJECT\Temp\ironmemo-win\msi-extract',
    [int]$AliveSeconds = 10,
    [int]$TimeoutSeconds = 300,
    [switch]$Keep
)

Set-StrictMode -Version 3.0
$ErrorActionPreference = 'Stop'

function Write-Step([string]$Text) { Write-Host "[msi-extract] $Text" }

Add-Type -Path (Join-Path $PSScriptRoot 'InstallTestNative.cs')
. (Join-Path $PSScriptRoot 'msi-common.ps1')

$ExeName = 'ironmemo-recorder.exe'
$Marker = '.ironmemo-msi-extract'
# The data folder's marker: a release build takes IRONMEMO_DATA_DIR only with it and IRONMEMO_TEST_MODE=1.
$TestDataMarker = '.ironmemo-test-data'
$failures = New-Object System.Collections.Generic.List[string]
$proc = $null
$summary = ''
# Values of the variables the launch sets, as they were before it (restored right after the start).
$savedEnv = @{}
$workFull = [System.IO.Path]::GetFullPath($WorkDir)
# Tauri creates the app's default data folder %LOCALAPPDATA%\<identifier> at every start even when IRONMEMO_DATA_DIR
# and WEBVIEW2_USER_DATA_FOLDER point elsewhere; it stays empty. Removed afterwards only if it was absent before and
# is still empty.
$defaultDataDir = Join-Path $env:LOCALAPPDATA ((Get-Content -LiteralPath (Join-Path $PSScriptRoot '..\..\src-tauri\tauri.conf.json') -Raw -Encoding UTF8 | ConvertFrom-Json).identifier)
$defaultDataDirExisted = Test-Path -LiteralPath $defaultDataDir

function Remove-WorkDir {
    if (-not (Test-Path -LiteralPath $workFull)) { return }
    if (-not (Test-Path -LiteralPath (Join-Path $workFull $Marker) -PathType Leaf)) {
        throw "$workFull exists without the $Marker marker; refusing to delete a folder this test did not create"
    }
    for ($i = 1; $i -le 10; $i++) {
        try { Remove-Item -LiteralPath $workFull -Recurse -Force; return }
        catch { if ($i -eq 10) { throw } ; Start-Sleep -Milliseconds 500 }
    }
}

try {
    # 0. Inputs.
    $others = [IronMemoInstallTests.InstanceGuard]::Describe([System.IO.Path]::GetFileNameWithoutExtension($ExeName))
    if ($others) { throw "a copy of the app is already running ($others): its single-instance guard would make the extracted copy exit at once; close it and rerun" }
    $repoRoot = [System.IO.Path]::GetFullPath((Join-Path $PSScriptRoot '..\..'))
    if (-not $Msi) { $Msi = Find-NewestMsi $repoRoot }
    $msiFull = [System.IO.Path]::GetFullPath($Msi)
    if (-not (Test-Path -LiteralPath $msiFull -PathType Leaf)) { throw "MSI $msiFull does not exist" }
    $msiItem = Get-Item -LiteralPath $msiFull
    Write-Step "msi         : $msiFull ($($msiItem.Length) bytes)"

    # 1. Property table.
    $props = Get-MsiProperties $msiFull @('ProductName', 'ProductVersion', 'Manufacturer', 'ProductCode', 'UpgradeCode', 'ALLUSERS')
    foreach ($k in @('ProductName', 'ProductVersion', 'Manufacturer', 'UpgradeCode', 'ALLUSERS')) {
        $v = if ($props.ContainsKey($k)) { $props[$k] } else { '(not set)' }
        Write-Step ("property    : {0} = {1}" -f $k, $v)
    }
    foreach ($k in @('ProductName', 'ProductVersion', 'UpgradeCode')) {
        if (-not $props.ContainsKey($k) -or -not $props[$k]) { $failures.Add("the MSI Property table lacks $k") }
    }
    $productVersion = if ($props.ContainsKey('ProductVersion')) { [string]$props['ProductVersion'] } else { '' }
    $scope = if ($props.ContainsKey('ALLUSERS') -and $props['ALLUSERS'] -eq '1') { 'perMachine' } else { 'perUser-or-dual' }

    # 2. Fresh work folder with a marker.
    Remove-WorkDir
    New-Item -ItemType Directory -Force -Path $workFull | Out-Null
    Set-Content -LiteralPath (Join-Path $workFull $Marker) -Value 'created by tests-e2e/install/msi-extract-launch.ps1' -Encoding ASCII
    $image = Join-Path $workFull 'image'
    $dataDir = Join-Path $workFull 'data'
    $log = Join-Path $workFull 'admin-install.log'
    New-Item -ItemType Directory -Force -Path $image, $dataDir | Out-Null
    Set-Content -LiteralPath (Join-Path $dataDir $TestDataMarker) -Value 'IronMemo test data folder (tests-e2e/install/msi-extract-launch.ps1): a release build uses it only with IRONMEMO_TEST_MODE=1' -Encoding ASCII

    # 3. Administrative image.
    $msiexec = Join-Path $env:SystemRoot 'System32\msiexec.exe'
    $arguments = "/a `"$msiFull`" /qn TARGETDIR=`"$image`" /l*v `"$log`""
    Write-Step "running     : msiexec $arguments"
    $admin = [IronMemoInstallTests.JobProcess]::Start($msiexec, $arguments, $workFull)
    try {
        if (-not $admin.WaitForExit($TimeoutSeconds * 1000)) {
            $admin.TerminateJob()
            throw "msiexec /a did not finish within $TimeoutSeconds s (terminated its job)"
        }
        $adminExit = $admin.ExitCode
    } finally {
        $admin.Dispose()
    }
    Write-Step "msiexec /a  : exit $adminExit (log $log)"
    if ($adminExit -ne 0) {
        $tail = @()
        if (Test-Path -LiteralPath $log) {
            $tail = @(Get-Content -LiteralPath $log -ErrorAction SilentlyContinue |
                Where-Object { $_ -match 'Return value 3|Error \d+|error code|failed' } | Select-Object -Last 8)
        }
        throw ("msiexec /a exited with $adminExit" + $(if ($tail.Count) { ': ' + ($tail -join ' | ') } else { '' }))
    }

    # 4. The payload.
    $exes = @(Get-ChildItem -LiteralPath $image -Recurse -Filter $ExeName -File)
    if ($exes.Count -ne 1) { throw "expected exactly one $ExeName in the administrative image, found $($exes.Count)" }
    $exe = $exes[0].FullName
    $info = [System.Diagnostics.FileVersionInfo]::GetVersionInfo($exe)
    $fileVersion = '{0}.{1}.{2}' -f $info.FileMajorPart, $info.FileMinorPart, $info.FileBuildPart
    $payloadFiles = @(Get-ChildItem -LiteralPath $image -Recurse -File | Where-Object { $_.Extension -ne '.msi' })
    Write-Step "payload     : $($payloadFiles.Count) file(s); $($exe.Substring($image.Length + 1)) $($exes[0].Length) bytes, file version $fileVersion, product '$($info.ProductName)'"
    if ($productVersion -and -not $productVersion.StartsWith($fileVersion)) {
        $failures.Add("exe file version $fileVersion does not match MSI ProductVersion $productVersion")
    }
    $signature = Get-AuthenticodeSignature -LiteralPath $exe
    Write-Step "signature   : $($signature.Status) (local builds are unsigned; CI signs when its certificate secrets are set)"

    # 5. Launch from the image, data kept inside the work folder, in the explicit test mode (IRONMEMO_TEST_MODE=1 and
    #    the marker written in step 2): otherwise the release build ignores IRONMEMO_DATA_DIR (founder answer 35 A).
    $testMarker = Join-Path $dataDir $TestDataMarker
    if (-not (Test-Path -LiteralPath $testMarker -PathType Leaf)) { throw "$testMarker is not a file: the extracted release build would ignore IRONMEMO_DATA_DIR and use the real profile" }
    $appEnv = [ordered]@{ IRONMEMO_DATA_DIR = $dataDir; WEBVIEW2_USER_DATA_FOLDER = (Join-Path $dataDir 'webview2'); IRONMEMO_TEST_MODE = '1' }
    foreach ($name in $appEnv.Keys) { $savedEnv[$name] = [Environment]::GetEnvironmentVariable($name, 'Process'); [Environment]::SetEnvironmentVariable($name, $appEnv[$name], 'Process') }
    try {
        $proc = [IronMemoInstallTests.JobProcess]::Start($exe, '', (Split-Path -Parent $exe))
    } finally {
        foreach ($name in $appEnv.Keys) { [Environment]::SetEnvironmentVariable($name, $savedEnv[$name], 'Process') }
    }
    $appPid = $proc.Id
    Write-Step "launched    : pid $appPid with IRONMEMO_DATA_DIR=$dataDir in the test mode (IRONMEMO_TEST_MODE=1, $testMarker)"
    if ($proc.WaitForExit($AliveSeconds * 1000)) {
        throw "the extracted app exited within $AliveSeconds s (exit code $($proc.ExitCode))"
    }
    $jobProcesses = $proc.ActiveProcesses
    Write-Step "alive       : still running after $AliveSeconds s; $jobProcesses process(es) in its job"

    # 6. Stop by handle; descendants leave with the job.
    $proc.Kill()
    if (-not $proc.WaitForExit(10000)) { $failures.Add("pid $appPid did not exit within 10 s after TerminateProcess") }
    if (-not $proc.WaitForJobEmpty(20000)) {
        Write-Step 'lingering   : descendants still in the job after 20 s, terminating the job (only this test''s processes)'
        $proc.TerminateJob()
        if (-not $proc.WaitForJobEmpty(10000)) { $failures.Add('the job still has processes after TerminateJobObject') }
    }
    $summary = "version=$productVersion scope=$scope exe=$($exe.Substring($image.Length + 1)) alive=${AliveSeconds}s processes=$jobProcesses"
} catch {
    $failures.Add($_.Exception.Message)
} finally {
    if ($null -ne $proc) {
        try {
            if (-not $proc.HasExited) { $proc.Kill(); [void]$proc.WaitForExit(10000) }
            if (-not $proc.WaitForJobEmpty(15000)) { $proc.TerminateJob(); [void]$proc.WaitForJobEmpty(10000) }
        } catch { $failures.Add("stopping the app: $($_.Exception.Message)") }
        $proc.Dispose()
    }
    # The launch restores the variables right after the start; again here in case it failed half-way.
    foreach ($name in @($savedEnv.Keys)) { [Environment]::SetEnvironmentVariable($name, $savedEnv[$name], 'Process') }
    if (-not $defaultDataDirExisted -and (Test-Path -LiteralPath $defaultDataDir)) {
        $files = @(Get-ChildItem -LiteralPath $defaultDataDir -Recurse -Force -File -ErrorAction SilentlyContinue).Count
        if ($files -eq 0) {
            Remove-Item -LiteralPath $defaultDataDir -Recurse -Force -ErrorAction SilentlyContinue
            if (Test-Path -LiteralPath $defaultDataDir) { Write-Step "WARNING: could not remove the empty $defaultDataDir" }
            else { Write-Step "cleanup     : removed the empty $defaultDataDir that the app created" }
        } else {
            Write-Step "WARNING: the app created $defaultDataDir with $files file(s) despite IRONMEMO_DATA_DIR; left in place"
        }
    }
    if (-not $Keep) {
        try { Remove-WorkDir; Write-Step "cleanup     : removed $workFull" } catch { $failures.Add("cleanup: $($_.Exception.Message)") }
    } else {
        Write-Step "kept        : $workFull"
    }
}

if ($failures.Count -eq 0) {
    Write-Host "MSI EXTRACT LAUNCH OK $summary"
    exit 0
}
Write-Host 'MSI EXTRACT LAUNCH FAILED'
foreach ($f in $failures) { Write-Host "  - $f" }
exit 1
