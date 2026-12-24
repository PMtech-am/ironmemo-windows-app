# Measures the real idle Working Set of IronMemo Recorder: our process alone and the whole process tree
# (ironmemo-recorder.exe + its msedgewebview2.exe children). The app runs in its own Job Object with its data
# (IRONMEMO_DATA_DIR, WEBVIEW2_USER_DATA_FOLDER) inside -DataDir; it is stopped by its saved handle and, if
# descendants linger, by terminating that job only (tests-e2e/app-under-test.ps1). Never kills by image name.
#
# Usage: powershell -NoProfile -ExecutionPolicy Bypass -File tests-e2e/measure-idle-ram.ps1 -Exe <path>
#          [-ExeArgLine "--autostart"] [-WarmupSeconds 20] [-DataDir <dir>]
#        "--autostart" starts to the tray without the main window (how Windows starts it at login).
# Prints:  IDLE WS MEASURED own=<MB> MB tree=<MB> MB processes=<n> job=<n> window=<visible|hidden>
param(
    [Parameter(Mandatory = $true)][string]$Exe,
    [string]$ExeArgLine = '',
    [int]$WarmupSeconds = 20,
    [string]$DataDir = 'D:\CLAUDE PROJECT\Temp\ironmemo-win\e2e-idle-data'
)
Set-StrictMode -Version 3.0
$ErrorActionPreference = 'Stop'
. (Join-Path $PSScriptRoot 'app-under-test.ps1')
$inv = [System.Globalization.CultureInfo]::InvariantCulture

$exePath = (Resolve-Path -LiteralPath $Exe).Path
$job = Start-AppInJob -Exe $exePath -ArgLine $ExeArgLine -DataDir $DataDir
$result = $null
try {
    Start-Sleep -Seconds $WarmupSeconds
    if ($job.HasExited) { throw "app exited during warm-up with code $($job.ExitCode)" }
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
    $result = [string]::Format($inv, "IDLE WS MEASURED own={0:0.0} MB tree={1:0.0} MB processes={2} job={3} window={4}",
        ($own / 1MB), ($sum / 1MB), $counted, $job.ActiveProcesses, $window)
} finally {
    $note = Stop-AppJob $job
    Write-Output "  cleanup: $note"
}
Write-Output $result
