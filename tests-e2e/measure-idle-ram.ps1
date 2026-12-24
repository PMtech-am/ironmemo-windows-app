# Measures the real idle Working Set of IronMemo Recorder: our process alone and the whole process tree
# (ironmemo-recorder.exe + its msedgewebview2.exe children). The app runs in its own Job Object with its data
# (IRONMEMO_DATA_DIR, WEBVIEW2_USER_DATA_FOLDER) inside a fresh -DataDir; it is stopped by its saved handle and, if
# descendants linger, by terminating that job only (tests-e2e/app-under-test.ps1). Never kills by image name.
# After the stop it reads the app's own log in -DataDir\logs and reports whether the audio engine came up.
#
# Three idle states:
#   mode=window  default: started normally, the main window is open (first start shows onboarding);
#   mode=tray    -TrayOnly: started with --autostart (how Windows starts it at login): tray only, no window;
#   mode=closed  -CloseWindow: started normally, then the window's close button is pressed (WM_CLOSE, as the user
#                does); the app destroys its webview and stays in the tray; measured after -SettleSeconds.
#
# Usage: powershell -NoProfile -ExecutionPolicy Bypass -File tests-e2e/measure-idle-ram.ps1 -Exe <path>
#          [-TrayOnly | -CloseWindow] [-WarmupSeconds 20] [-SettleSeconds 15] [-DataDir <dir>]
# Prints:  IDLE WS MEASURED mode=<m> own=<MB> MB tree=<MB> MB processes=<n> job=<n> window=<visible|hidden> engine=<ready|unavailable|unknown>
param(
    [Parameter(Mandatory = $true)][string]$Exe,
    [switch]$TrayOnly,
    [switch]$CloseWindow,
    [int]$WarmupSeconds = 20,
    [int]$SettleSeconds = 15,
    [string]$DataDir = 'D:\CLAUDE PROJECT\Temp\ironmemo-win\e2e-idle-data'
)
Set-StrictMode -Version 3.0
$ErrorActionPreference = 'Stop'
. (Join-Path $PSScriptRoot 'app-under-test.ps1')
$inv = [System.Globalization.CultureInfo]::InvariantCulture
$marker = '.ironmemo-test-data'
if ($TrayOnly -and $CloseWindow) { throw '-TrayOnly and -CloseWindow exclude each other' }
$mode = if ($TrayOnly) { 'tray' } elseif ($CloseWindow) { 'closed' } else { 'window' }

# A fresh data folder per run, so the settings, the WebView2 profile and the log come from this launch only.
$dataFull = [System.IO.Path]::GetFullPath($DataDir)
if (Test-Path -LiteralPath $dataFull) {
    if (-not (Test-Path -LiteralPath (Join-Path $dataFull $marker) -PathType Leaf) -and @(Get-ChildItem -LiteralPath $dataFull -Force).Count -gt 0) {
        throw "$dataFull is not empty and has no $marker marker; refusing to clear a folder this script did not create"
    }
    Remove-Item -LiteralPath $dataFull -Recurse -Force
}
New-Item -ItemType Directory -Force -Path $dataFull | Out-Null
Set-Content -LiteralPath (Join-Path $dataFull $marker) -Value 'created by tests-e2e/measure-idle-ram.ps1' -Encoding ASCII

$exePath = (Resolve-Path -LiteralPath $Exe).Path
$argLine = if ($TrayOnly) { '--autostart' } else { '' }
$job = Start-AppInJob -Exe $exePath -ArgLine $argLine -DataDir $dataFull
$measured = $null
try {
    Start-Sleep -Seconds $WarmupSeconds
    if ($job.HasExited) { throw "app exited during warm-up with code $($job.ExitCode)" }
    if ($CloseWindow) {
        $before = [IronMemoInstallTests.WindowTools]::CountVisible([uint32]$job.Id)
        $posted = [IronMemoInstallTests.WindowTools]::CloseVisible([uint32]$job.Id)
        Write-Output "  close button: $posted of $before visible window(s) asked to close (WM_CLOSE); settling $SettleSeconds s"
        if ($posted -lt 1) { throw 'no visible window to close' }
        Start-Sleep -Seconds $SettleSeconds
        if ($job.HasExited) { throw "the app exited after its window was closed (code $($job.ExitCode)); it must stay in the tray" }
        $left = [IronMemoInstallTests.WindowTools]::CountVisible([uint32]$job.Id)
        if ($left -gt 0) { throw "$left window(s) still visible after the close button" }
    }
    $tree = @(Get-AppTree -RootId $job.Id)
    if ($tree.Count -eq 0) { throw "pid $($job.Id) is not in the process list" }
    $own = 0.0
    $sum = 0.0
    $counted = 0
    foreach ($p in $tree) {
        $gp = Get-Process -Id ([int]$p.ProcessId) -ErrorAction SilentlyContinue
        if ($null -eq $gp) { continue }
        $counted++
        $sum += $gp.WorkingSet64
        if ([int]$p.ProcessId -eq $job.Id) { $own = $gp.WorkingSet64 }
        Write-Output ([string]::Format($inv, "  pid={0} name={1} ws={2:0.0} MB", $p.ProcessId, $p.Name, ($gp.WorkingSet64 / 1MB)))
    }
    $main = Get-Process -Id $job.Id -ErrorAction SilentlyContinue
    $window = if ($null -ne $main -and $main.MainWindowHandle -ne [IntPtr]::Zero) { 'visible' } else { 'hidden' }
    if ($own -le 0) { throw 'own Working Set could not be read' }
    $measured = [string]::Format($inv, "IDLE WS MEASURED mode={0} own={1:0.0} MB tree={2:0.0} MB processes={3} job={4} window={5}",
        $mode, ($own / 1MB), ($sum / 1MB), $counted, $job.ActiveProcesses, $window)
} finally {
    $note = Stop-AppJob $job
    Write-Output "  cleanup: $note"
}

$engine = 'unknown'
$logs = @(Get-ChildItem -LiteralPath (Join-Path $dataFull 'logs') -File -ErrorAction SilentlyContinue)
foreach ($log in $logs) {
    $text = Get-Content -LiteralPath $log.FullName -Raw -ErrorAction SilentlyContinue
    if ($null -eq $text) { continue }
    if ($text -match 'audio engine unavailable') { $engine = 'unavailable'; break }
    if ($text -match 'audio engine ready') { $engine = 'ready' }
}
Write-Output "  log files: $($logs.Count)"
Write-Output "$measured engine=$engine"
