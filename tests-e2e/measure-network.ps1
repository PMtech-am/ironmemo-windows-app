# Watches every TCP connection owned by IronMemo Recorder's process tree (our exe + WebView2 children) for
# -Seconds and checks them against an allowlist of host suffixes. Loopback is ignored. In local mode (not logged
# in) the expected result is zero remote connections. Stops only what it started (saved handle / saved PIDs).
#
# Usage: powershell -NoProfile -ExecutionPolicy Bypass -File tests-e2e/measure-network.ps1 -Exe <path> [-Seconds 60]
#        [-AllowHosts app.ironmemo.com,...]
# Prints:  NETWORK ALLOWLIST OK (remote=<n>, hosts=<list or none>)   or   FAIL: ... with the offending endpoints.
param(
    [Parameter(Mandatory = $true)][string]$Exe,
    [string]$ExeArgLine = '',
    [int]$Seconds = 60,
    [string[]]$AllowHosts = @(),
    [string]$DataDir = 'D:\CLAUDE PROJECT\Temp\ironmemo-win\e2e-network-data'
)
$ErrorActionPreference = 'Stop'

function Get-TreeIds([int]$RootId) {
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
    return ,@($all | Where-Object { $ids.Contains([int]$_.ProcessId) })
}

function Test-Loopback([string]$Addr) {
    return ($Addr -eq '127.0.0.1' -or $Addr -eq '::1' -or $Addr -like '127.*' -or $Addr -eq '0.0.0.0' -or $Addr -eq '::')
}

$exePath = (Resolve-Path -LiteralPath $Exe).Path
New-Item -ItemType Directory -Force -Path $DataDir | Out-Null
$psi = New-Object System.Diagnostics.ProcessStartInfo
$psi.FileName = $exePath
$psi.Arguments = $ExeArgLine
$psi.UseShellExecute = $false
$psi.EnvironmentVariables['IRONMEMO_DATA_DIR'] = $DataDir
$proc = [System.Diagnostics.Process]::Start($psi)

$seen = @{}
$treeSeen = @{}
try {
    for ($i = 0; $i -lt $Seconds; $i++) {
        Start-Sleep -Seconds 1
        if ($proc.HasExited) { break }
        $tree = Get-TreeIds $proc.Id
        foreach ($p in $tree) { $treeSeen[[int]$p.ProcessId] = $p }
        $ids = @($tree | ForEach-Object { [int]$_.ProcessId })
        $conns = @(Get-NetTCPConnection -ErrorAction SilentlyContinue | Where-Object { $ids -contains [int]$_.OwningProcess })
        foreach ($c in $conns) {
            if (Test-Loopback $c.RemoteAddress) { continue }
            if ($c.State -eq 'Listen' -or $c.State -eq 'Bound') { continue }
            $name = ($tree | Where-Object { [int]$_.ProcessId -eq [int]$c.OwningProcess } | Select-Object -First 1).Name
            $key = '{0}|{1}:{2}' -f $name, $c.RemoteAddress, $c.RemotePort
            if (-not $seen.ContainsKey($key)) { $seen[$key] = $c.State }
        }
    }
    $exited = $proc.HasExited
}
finally {
    if (-not $proc.HasExited) {
        $proc.Kill()
        [void]$proc.WaitForExit(10000)
    }
    Start-Sleep -Seconds 3
    foreach ($p in $treeSeen.Values) {
        if ([int]$p.ProcessId -eq $proc.Id) { continue }
        $still = Get-CimInstance Win32_Process -Filter ("ProcessId = {0}" -f $p.ProcessId) -ErrorAction SilentlyContinue
        if ($null -ne $still -and $still.Name -eq $p.Name -and $still.CreationDate -eq $p.CreationDate) {
            Stop-Process -Id $p.ProcessId -ErrorAction SilentlyContinue
        }
    }
}

if ($exited) {
    Write-Output "FAIL: the app exited before the observation window ended (code $($proc.ExitCode))"
    exit 1
}
$bad = @()
$hosts = @()
foreach ($key in $seen.Keys) {
    $parts = $key.Split('|')
    $endpoint = $parts[1]
    $ip = $endpoint.Substring(0, $endpoint.LastIndexOf(':'))
    $hostName = '?'
    try { $hostName = [System.Net.Dns]::GetHostEntry($ip).HostName } catch { $hostName = '?' }
    $allowed = $false
    foreach ($h in $AllowHosts) {
        if ($hostName -eq $h -or $hostName.EndsWith('.' + $h)) { $allowed = $true }
    }
    $line = '{0} -> {1} ({2}) state={3}' -f $parts[0], $endpoint, $hostName, $seen[$key]
    $hosts += $line
    if (-not $allowed) { $bad += $line }
}
$hosts | ForEach-Object { Write-Output "  $_" }
if ($bad.Count -gt 0) {
    Write-Output ("FAIL: {0} remote endpoint(s) outside the allowlist:" -f $bad.Count)
    $bad | ForEach-Object { Write-Output "  $_" }
    exit 1
}
$list = if ($hosts.Count -gt 0) { ($hosts -join '; ') } else { 'none' }
Write-Output ("NETWORK ALLOWLIST OK (remote={0}, hosts={1})" -f $hosts.Count, $list)
