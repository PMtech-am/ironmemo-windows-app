# Measures the real idle Working Set of IronMemo Recorder: our process alone and the whole process tree
# (ironmemo-recorder.exe + its msedgewebview2.exe children). Stops only the processes it started (saved handle,
# then saved PIDs of its own tree after a name + start-time check). Never kills by image name.
#
# Usage: powershell -NoProfile -ExecutionPolicy Bypass -File tests-e2e/measure-idle-ram.ps1 -Exe <path> [-WarmupSeconds 20]
# Prints:  IDLE WS MEASURED own=<MB> MB tree=<MB> MB processes=<n> window=<visible|hidden>
param(
    [Parameter(Mandatory = $true)][string]$Exe,
    [string]$ExeArgLine = '',
    [int]$WarmupSeconds = 20,
    [string]$DataDir = 'D:\CLAUDE PROJECT\Temp\ironmemo-win\e2e-idle-data'
)
$ErrorActionPreference = 'Stop'
$inv = [System.Globalization.CultureInfo]::InvariantCulture

function Get-Tree([int]$RootId) {
    $all = @(Get-CimInstance Win32_Process | Select-Object ProcessId, ParentProcessId, Name, CreationDate)
    $ids = New-Object System.Collections.Generic.List[int]
    $ids.Add($RootId)
    $grew = $true
    while ($grew) {
        $grew = $false
        foreach ($p in $all) {
            if ($ids.Contains([int]$p.ParentProcessId) -and -not $ids.Contains([int]$p.ProcessId)) {
                $ids.Add([int]$p.ProcessId)
                $grew = $true
            }
        }
    }
    return @($all | Where-Object { $ids.Contains([int]$_.ProcessId) })
}

$exePath = (Resolve-Path -LiteralPath $Exe).Path
New-Item -ItemType Directory -Force -Path $DataDir | Out-Null

$psi = New-Object System.Diagnostics.ProcessStartInfo
$psi.FileName = $exePath
$psi.Arguments = $ExeArgLine
$psi.UseShellExecute = $false
$psi.EnvironmentVariables['IRONMEMO_DATA_DIR'] = $DataDir
$proc = [System.Diagnostics.Process]::Start($psi)
$treeSeen = @()
try {
    Start-Sleep -Seconds $WarmupSeconds
    if ($proc.HasExited) { throw "app exited during warm-up with code $($proc.ExitCode)" }
    $tree = @(Get-Tree $proc.Id)
    $treeSeen = $tree
    $own = 0.0
    $sum = 0.0
    foreach ($p in $tree) {
        $gp = Get-Process -Id $p.ProcessId -ErrorAction SilentlyContinue
        if ($null -eq $gp) { continue }
        $mb = [math]::Round($gp.WorkingSet64 / 1MB, 1)
        $sum += $gp.WorkingSet64
        if ($p.ProcessId -eq $proc.Id) { $own = $gp.WorkingSet64 }
        Write-Output ([string]::Format($inv, "  pid={0} name={1} ws={2:0.0} MB", $p.ProcessId, $p.Name, $mb))
    }
    $proc.Refresh()
    $window = if ($proc.MainWindowHandle -ne [IntPtr]::Zero) { 'visible' } else { 'hidden' }
    if ($own -le 0) { throw 'own Working Set could not be read' }
    Write-Output ([string]::Format($inv, "IDLE WS MEASURED own={0:0.0} MB tree={1:0.0} MB processes={2} window={3}",
        ($own / 1MB), ($sum / 1MB), $tree.Count, $window))
}
finally {
    if (-not $proc.HasExited) {
        $proc.Kill()
        [void]$proc.WaitForExit(10000)
    }
    Start-Sleep -Seconds 3
    foreach ($p in $treeSeen) {
        if ($p.ProcessId -eq $proc.Id) { continue }
        $still = Get-CimInstance Win32_Process -Filter ("ProcessId = {0}" -f $p.ProcessId) -ErrorAction SilentlyContinue
        if ($null -ne $still -and $still.Name -eq $p.Name -and $still.CreationDate -eq $p.CreationDate) {
            Stop-Process -Id $p.ProcessId -ErrorAction SilentlyContinue
        }
    }
}
