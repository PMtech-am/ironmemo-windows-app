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
# The main window is found by its exact title (-MainTitle): the app also owns helper windows (single-instance
# listener, event-loop target) that carry WS_VISIBLE at 14x14 px and must never get WM_CLOSE. tray=present means
# the tray icon's window still exists when the numbers are taken.
#
# The main window is a WebView2 window. Creating one took 6-8 s on this PC as a rule and up to 33 s now and then, the
# same for the build before the review round (2026-12-25, 24 opens and reopens of both builds; decision D124): when it
# is not up at the end of the warm-up, the script waits up to -WindowWaitSeconds more before it measures or presses the
# close button, and it gives the reopened window the same time. A window that never comes still fails the run
# (window=hidden in mode window, an error in mode closed, reopen=failed).
#
# Usage: powershell -NoProfile -ExecutionPolicy Bypass -File tests-e2e/measure-idle-ram.ps1 -Exe <path>
#          [-TrayOnly | -CloseWindow] [-WarmupSeconds 30] [-SettleSeconds 15] [-WindowWaitSeconds 60]
#          [-DataDir <dir>] [-MainTitle <title>]
# Prints:  IDLE WS MEASURED mode=<m> own=<MB> MB tree=<MB> MB private_own=<MB> MB private_tree=<MB> MB processes=<n>
#          job=<n> tray=<present|missing> [reopen=<ok|failed>, mode closed only] window=<visible|hidden>
#          engine=<ready|unavailable|unknown>
# (Working Set = RAM pages resident now; Private Bytes = memory committed for the process alone, TEST.md section 5;
#  the 30 s idle default follows TEST.md section 5.)
param(
    [Parameter(Mandatory = $true)][string]$Exe,
    [switch]$TrayOnly,
    [switch]$CloseWindow,
    [int]$WarmupSeconds = 30,
    [int]$SettleSeconds = 15,
    [int]$WindowWaitSeconds = 60,
    [string]$DataDir = 'D:\CLAUDE PROJECT\Temp\ironmemo-win\e2e-idle-data',
    [string]$MainTitle = 'IronMemo Recorder'
)
Set-StrictMode -Version 3.0
$ErrorActionPreference = 'Stop'
. (Join-Path $PSScriptRoot 'app-under-test.ps1')
$inv = [System.Globalization.CultureInfo]::InvariantCulture

function Wait-MainWindow {
    # Seconds until the main window (-MainTitle) of the app under test is visible: about 0 when it is visible now,
    # -1 when it is not visible within -Seconds or the app has exited.
    param([Parameter(Mandatory = $true)]$Job, [Parameter(Mandatory = $true)][int]$Seconds)
    $start = Get-Date
    while ($true) {
        if ($Job.HasExited) { return -1 }
        if ([IronMemoInstallTests.WindowTools]::CountVisibleTitled([uint32]$Job.Id, $MainTitle) -gt 0) { return ((Get-Date) - $start).TotalSeconds }
        if (((Get-Date) - $start).TotalSeconds -ge $Seconds) { return -1 }
        Start-Sleep -Milliseconds 250
    }
}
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
    if (-not $TrayOnly) {
        $late = Wait-MainWindow -Job $job -Seconds $WindowWaitSeconds
        if ($late -lt 0) { Write-Output "  main window: not visible $WindowWaitSeconds s after the warm-up" }
        elseif ($late -ge 0.5) { Write-Output ([string]::Format($inv, "  main window: up {0:0.0} s after the warm-up", $late)) }
    }
    if ($CloseWindow) {
        $before = [IronMemoInstallTests.WindowTools]::CountVisibleTitled([uint32]$job.Id, $MainTitle)
        $posted = [IronMemoInstallTests.WindowTools]::CloseVisibleTitled([uint32]$job.Id, $MainTitle)
        Write-Output "  close button: WM_CLOSE posted to $posted of $before visible '$MainTitle' window(s); settling $SettleSeconds s"
        if ($posted -lt 1) { throw 'no visible window to close' }
        Start-Sleep -Seconds $SettleSeconds
        if ($job.HasExited) { throw "the app exited after its window was closed (code $($job.ExitCode)); it must stay in the tray" }
        $left = [IronMemoInstallTests.WindowTools]::CountVisibleTitled([uint32]$job.Id, $MainTitle)
        if ($left -gt 0) { throw "$left window(s) still visible after the close button" }
    }
    $tree = @(Get-AppTree -RootId $job.Id)
    if ($tree.Count -eq 0) { throw "pid $($job.Id) is not in the process list" }
    $own = 0.0
    $sum = 0.0
    $ownPrivate = 0.0
    $sumPrivate = 0.0
    $counted = 0
    foreach ($p in $tree) {
        $gp = Get-Process -Id ([int]$p.ProcessId) -ErrorAction SilentlyContinue
        if ($null -eq $gp) { continue }
        $counted++
        $sum += $gp.WorkingSet64
        $sumPrivate += $gp.PrivateMemorySize64
        if ([int]$p.ProcessId -eq $job.Id) { $own = $gp.WorkingSet64; $ownPrivate = $gp.PrivateMemorySize64 }
        Write-Output ([string]::Format($inv, "  pid={0} name={1} ws={2:0.0} MB private={3:0.0} MB", $p.ProcessId, $p.Name, ($gp.WorkingSet64 / 1MB), ($gp.PrivateMemorySize64 / 1MB)))
    }
    $window = if ([IronMemoInstallTests.WindowTools]::CountVisibleTitled([uint32]$job.Id, $MainTitle) -gt 0) { 'visible' } else { 'hidden' }
    $windows = @([IronMemoInstallTests.WindowTools]::Describe([uint32]$job.Id))
    $windows | ForEach-Object { Write-Output "  window: $_" }
    $tray = if (@($windows | Where-Object { $_ -match "class='tray_icon_app'" }).Count -gt 0) { 'present' } else { 'missing' }
    if ($own -le 0) { throw 'own Working Set could not be read' }
    $jobActive = $job.ActiveProcesses
    $reopen = ''
    if ($CloseWindow) {
        # Lifecycle check, after the numbers are taken: a second launch (a second click on the shortcut) must hand
        # over to this copy and exit, and the main window must come back with a new webview.
        $second = Start-AppInJob -Exe $exePath -DataDir $dataFull -SecondInstance
        $handedOver = $second.WaitForExit(15000)
        $secondCode = if ($handedOver) { $second.ExitCode } else { 'running' }
        $secondNote = Stop-AppJob $second
        $backAfter = Wait-MainWindow -Job $job -Seconds $WindowWaitSeconds
        $back = $backAfter -ge 0 -and -not $job.HasExited
        $backNote = if ($back) { [string]::Format($inv, " after {0:0.0} s", $backAfter) } else { " within $WindowWaitSeconds s" }
        Write-Output "  reopen: second launch exited=$handedOver (code $secondCode; $secondNote); main window back=$back$backNote"
        $reopen = if ($handedOver -and $back) { ' reopen=ok' } else { ' reopen=failed' }
    }
    $measured = [string]::Format($inv, "IDLE WS MEASURED mode={0} own={1:0.0} MB tree={2:0.0} MB private_own={3:0.0} MB private_tree={4:0.0} MB processes={5} job={6} tray={7}{8} window={9}",
        $mode, ($own / 1MB), ($sum / 1MB), ($ownPrivate / 1MB), ($sumPrivate / 1MB), $counted, $jobActive, $tray, $reopen, $window)
} finally {
    $note = Stop-AppJob $job
    Write-Output "  cleanup: $note"
    Write-Output "  cleanup: $(Remove-DefaultDataDirIfCreated)"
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
