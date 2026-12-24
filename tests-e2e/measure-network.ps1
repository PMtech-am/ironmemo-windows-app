# Watches every TCP connection owned by IronMemo Recorder's process tree (our exe + WebView2 children) for
# -Seconds and checks each remote endpoint against an allowlist of host suffixes. A connection is allowed when its
# reverse-DNS name ends with an allowed suffix or its address is one the allowed hosts resolve to (CDN-hosted names
# rarely have a matching PTR record). Loopback is ignored; UDP sockets of the tree are reported (their peers are not
# visible). In local mode (not signed in) the expected result is zero remote connections. The app runs in its own
# Job Object with its data in a fresh -DataDir (cleared per run, so WebView2 starts with a first-run profile, the
# busiest case for its own background traffic) and is stopped only through that job (tests-e2e/app-under-test.ps1).
# Sockets are sampled in a loop with a 250 ms pause (a sample itself takes a few hundred ms, about 2 samples per
# second on the test PC; the process tree is refreshed every 2 s). A connection that opens and closes between two
# samples can be missed, so the output states how many samples were taken.
#
# Usage: powershell -NoProfile -ExecutionPolicy Bypass -File tests-e2e/measure-network.ps1 -Exe <path> [-Seconds 60]
#          [-ExeArgLine "..."] [-AllowHosts app.ironmemo.com,ironmemo.com] [-DataDir <dir>]
# Prints:  NETWORK ALLOWLIST OK (remote=<n>, udp=<n>, samples=<n>, seconds=<n>, hosts=<list or none>)
#          or FAIL: ... with the endpoints.
param(
    [Parameter(Mandatory = $true)][string]$Exe,
    [string]$ExeArgLine = '',
    [int]$Seconds = 60,
    [string[]]$AllowHosts = @(),
    [string]$DataDir = 'D:\CLAUDE PROJECT\Temp\ironmemo-win\e2e-network-data'
)
Set-StrictMode -Version 3.0
$ErrorActionPreference = 'Stop'
. (Join-Path $PSScriptRoot 'app-under-test.ps1')

function Test-Loopback([string]$Addr) {
    return ($Addr -eq '::1' -or $Addr -like '127.*' -or $Addr -eq '0.0.0.0' -or $Addr -eq '::' -or $Addr -like '::ffff:127.*')
}

function Resolve-Allowed([string[]]$Hosts) {
    $ips = @{}
    foreach ($h in $Hosts) {
        try { foreach ($a in [System.Net.Dns]::GetHostAddresses($h)) { $ips[$a.ToString()] = $h } } catch { }
    }
    return $ips
}

$exePath = (Resolve-Path -LiteralPath $Exe).Path
$marker = '.ironmemo-test-data'
$dataFull = [System.IO.Path]::GetFullPath($DataDir)
if (Test-Path -LiteralPath $dataFull) {
    if (-not (Test-Path -LiteralPath (Join-Path $dataFull $marker) -PathType Leaf) -and @(Get-ChildItem -LiteralPath $dataFull -Force).Count -gt 0) {
        throw "$dataFull is not empty and has no $marker marker; refusing to clear a folder this script did not create"
    }
    Remove-Item -LiteralPath $dataFull -Recurse -Force
}
New-Item -ItemType Directory -Force -Path $dataFull | Out-Null
Set-Content -LiteralPath (Join-Path $dataFull $marker) -Value 'created by tests-e2e/measure-network.ps1' -Encoding ASCII

$allowedIps = Resolve-Allowed $AllowHosts
$seen = @{}
$udp = @{}
$exited = $false
$exitCode = $null
$samples = 0
$job = Start-AppInJob -Exe $exePath -ArgLine $ExeArgLine -DataDir $dataFull
try {
    $watch = [System.Diagnostics.Stopwatch]::StartNew()
    $names = @{}
    $treeAt = -1000000
    while ($watch.Elapsed.TotalSeconds -lt $Seconds) {
        Start-Sleep -Milliseconds 250
        if ($job.HasExited) { $exited = $true; $exitCode = $job.ExitCode; break }
        if ($watch.ElapsedMilliseconds - $treeAt -ge 2000) {
            $names = @{}
            foreach ($p in @(Get-AppTree -RootId $job.Id)) { $names[[int]$p.ProcessId] = [string]$p.Name }
            $treeAt = $watch.ElapsedMilliseconds
        }
        $samples++
        foreach ($c in @(Get-NetTCPConnection -ErrorAction SilentlyContinue | Where-Object { $names.ContainsKey([int]$_.OwningProcess) })) {
            if (Test-Loopback $c.RemoteAddress) { continue }
            if ($c.State -eq 'Listen' -or $c.State -eq 'Bound') { continue }
            $key = '{0}|{1}|{2}' -f $names[[int]$c.OwningProcess], $c.RemoteAddress, $c.RemotePort
            if (-not $seen.ContainsKey($key)) { $seen[$key] = [string]$c.State }
        }
        foreach ($u in @(Get-NetUDPEndpoint -ErrorAction SilentlyContinue | Where-Object { $names.ContainsKey([int]$_.OwningProcess) })) {
            if (Test-Loopback $u.LocalAddress) { continue }
            $udp['{0}|{1}:{2}' -f $names[[int]$u.OwningProcess], $u.LocalAddress, $u.LocalPort] = $true
        }
    }
    # The allowed names may rotate addresses while the app runs: resolve them again at the end.
    foreach ($kv in (Resolve-Allowed $AllowHosts).GetEnumerator()) { $allowedIps[$kv.Key] = $kv.Value }
} finally {
    $note = Stop-AppJob $job
    Write-Output "  cleanup: $note"
    Write-Output "  cleanup: $(Remove-DefaultDataDirIfCreated)"
}

if ($exited) {
    Write-Output "FAIL: the app exited before the observation window ended (code $exitCode)"
    exit 1
}
$bad = @()
$lines = @()
foreach ($key in $seen.Keys) {
    $process, $ip, $port = $key.Split('|')
    $hostName = '?'
    try { $hostName = [System.Net.Dns]::GetHostEntry($ip).HostName } catch { $hostName = '?' }
    $allowed = $allowedIps.ContainsKey($ip)
    foreach ($h in $AllowHosts) {
        if ($hostName -eq $h -or $hostName.EndsWith('.' + $h)) { $allowed = $true }
    }
    $line = '{0} -> {1}:{2} ({3}) state={4}{5}' -f $process, $ip, $port, $hostName, $seen[$key], $(if ($allowedIps.ContainsKey($ip)) { " = $($allowedIps[$ip])" } else { '' })
    $lines += $line
    if (-not $allowed) { $bad += $line }
}
$lines | ForEach-Object { Write-Output "  tcp: $_" }
$udp.Keys | ForEach-Object { Write-Output "  udp socket: $_" }
if ($bad.Count -gt 0) {
    Write-Output ("FAIL: {0} remote endpoint(s) outside the allowlist:" -f $bad.Count)
    $bad | ForEach-Object { Write-Output "  $_" }
    exit 1
}
$list = if ($lines.Count -gt 0) { ($lines -join '; ') } else { 'none' }
Write-Output ("NETWORK ALLOWLIST OK (remote={0}, udp={1}, samples={2}, seconds={3}, hosts={4})" -f $lines.Count, $udp.Count, $samples, $Seconds, $list)
