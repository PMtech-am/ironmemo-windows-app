# Watches every TCP connection owned by IronMemo Recorder's process tree (our exe + WebView2 children) for -Seconds
# and classifies each remote endpoint (Get-ConnectionClass; -SelfTest runs the same code on synthetic records):
#   allowed    its reverse-DNS name ends with an -AllowHosts suffix, or its address is one the allowed hosts resolve
#              to (CDN-hosted names rarely have a matching PTR record);
#   tolerated  traffic the WebView2 runtime itself sends to Microsoft, accepted by the founder (answer 29 A of
#              2026-12-26, QUESTIONS.md question 29; docs/it-edr-allowlist.md section 4): an outgoing TCP 443
#              connection to a range of $script:Tolerated, owned by the WebView2 browser process, i.e. the
#              msedgewebview2.exe whose parent is the app's exe. Listed separately; it does not fail the run;
#   outside    everything else, including a tolerated range reached by the app's own exe, by another msedgewebview2.exe
#              process of the tree (renderer, GPU, utility) or on another port: it fails the run.
# Loopback is ignored; UDP sockets of the tree are reported (their peers are not visible), and so are listening
# sockets on non-loopback addresses. In local mode (not signed in) the expected result is zero remote connections
# apart from tolerated ones. The app runs in its own Job Object with its data in a fresh -DataDir (cleared per run, so
# WebView2 starts with a first-run profile, the busiest case for its own background traffic) and is stopped only
# through that job (tests-e2e/app-under-test.ps1). Sockets are sampled in a loop with a 250 ms pause (a sample itself
# takes a few hundred ms, about 2 samples per second on the test PC; the process tree is refreshed every 2 s). A
# connection that opens and closes between two samples can be missed, so the output states how many samples were taken.
#
# The tolerated list is as narrow as the measurements allow (docs/07-test-report.md section 7; raw logs in
# D:\CLAUDE PROJECT\Temp\ironmemo-win\):
#   52.96.0.0/14, TCP 443, WebView2 browser process only. On 2026-12-24 between 17:37 and 19:04 the runtime opened it
#     in 9 of 13 runs of this test (root run 7 and the search that followed; none in the 12 runs from 19:10 on).
#     8 distinct addresses were logged: 52.96.122.82, 52.96.165.50, 52.96.165.146, 52.96.173.226, 52.96.184.2,
#     52.96.186.162, 52.96.189.18, 52.97.109.146 (rerun-1.4.1-G5.log, netlog-run-1.log, attribution-run-2..4.log,
#     modules-run-1..2.log, flags-run-sso.log). The 6 runs that recorded the owner all name the WebView2 browser
#     process (parent ironmemo-recorder.exe; attribution runs 2-4 checked it against the Job Object's own process
#     list), which opened the connections right after loading the runtime's Microsoft account components (oneauth.dll,
#     Web Account Manager); Chromium's own network log (the NetLog run) saw none of them. The logged addresses span
#     52.96-52.97; the unit tolerated is the block Microsoft publishes for the service, not the sample: Microsoft 365
#     endpoint list, worldwide instance, entry ID 1 "Exchange Online" (read 2026-12-25). The rest of that entry
#     (40.96.0.0/13, the IPv6 blocks, ...) and the neighbouring Exchange Online block 52.100.0.0/14 were never seen and
#     are not tolerated.
#   Not tolerated on purpose: the two Microsoft addresses WebView2 reached before decision D21 (network-explore-150s.log:
#     150.171.27.11 = edge.microsoft.com, the component updater, and 52.123.247.81). The D21 switches
#     (main_window::WEBVIEW2_BROWSER_ARGS) turn that traffic off and the IT note says so; like any address outside the
#     lists they fail the run, and these two get a hint that D21 regressed.
#
# Usage: powershell -NoProfile -ExecutionPolicy Bypass -File tests-e2e/measure-network.ps1 -Exe <path> [-Seconds 60]
#          [-ExeArgLine "..."] [-AllowHosts app.ironmemo.com,ironmemo.com] [-DataDir <dir>]
#        powershell -NoProfile -ExecutionPolicy Bypass -File tests-e2e/measure-network.ps1 -SelfTest
# Prints:  NETWORK ALLOWLIST OK (remote=<n>, udp=<n>, samples=<n>, seconds=<n>, tolerated=<n>, hosts=<list or none>)
#          (remote counts the allowed and the tolerated endpoints; hosts lists the allowed ones), or FAIL: ... with the
#          endpoints. -SelfTest classifies built-in synthetic connection records without starting the app or touching
#          the network and prints NETWORK SELFTEST OK (cases=<n>, tolerated=<t>, failed_as_required=<f>), or
#          NETWORK SELFTEST FAILED and exits 1. The measurement runs the same self-test first and does not start the
#          app when it fails.
[CmdletBinding(DefaultParameterSetName = 'Measure')]
param(
    [Parameter(Mandatory = $true, ParameterSetName = 'Measure')][string]$Exe,
    [Parameter(ParameterSetName = 'Measure')][string]$ExeArgLine = '',
    [Parameter(ParameterSetName = 'Measure')][int]$Seconds = 60,
    [Parameter(ParameterSetName = 'Measure')][string[]]$AllowHosts = @(),
    [Parameter(ParameterSetName = 'Measure')][string]$DataDir = 'D:\CLAUDE PROJECT\Temp\ironmemo-win\e2e-network-data',
    [Parameter(ParameterSetName = 'SelfTest')][switch]$SelfTest
)
Set-StrictMode -Version 3.0
$ErrorActionPreference = 'Stop'

$script:WebView2Name = 'msedgewebview2.exe'

# The tolerated list (see the header for where each range comes from). Port is the remote TCP port.
$script:Tolerated = @(
    [pscustomobject]@{
        Cidr  = '52.96.0.0/14'
        Port  = 443
        Label = 'Exchange Online block of the Microsoft 365 endpoint list (entry ID 1); founder answer 29 A'
    }
)

# Microsoft addresses WebView2 reached before decision D21. Not tolerated: they only sharpen the failure message.
$script:KnownNotTolerated = @(
    [pscustomobject]@{
        Cidr = '150.171.27.11/32'
        Hint = 'edge.microsoft.com, the WebView2 component updater, reached before D21: D21 regressed, check main_window::WEBVIEW2_BROWSER_ARGS'
    },
    [pscustomobject]@{
        Cidr = '52.123.247.81/32'
        Hint = 'Microsoft address WebView2 reached before D21: D21 regressed, check main_window::WEBVIEW2_BROWSER_ARGS'
    }
)

function ConvertTo-PlainIp {
    # Parses an address as Get-NetTCPConnection prints it; an IPv4-mapped IPv6 address becomes plain IPv4.
    # Returns $null when the text is not an IP address.
    param([string]$Text)
    $ip = $null
    if ([string]::IsNullOrEmpty($Text) -or -not [System.Net.IPAddress]::TryParse($Text, [ref]$ip)) { return $null }
    if ($ip.AddressFamily -eq [System.Net.Sockets.AddressFamily]::InterNetworkV6 -and $ip.IsIPv4MappedToIPv6) { $ip = $ip.MapToIPv4() }
    return $ip
}

function Test-IpInCidr {
    # True when the address lies in the block "<network>/<prefix bits>" of the same address family.
    param([System.Net.IPAddress]$Ip, [string]$Cidr)
    $slash = $Cidr.IndexOf('/')
    $network = [System.Net.IPAddress]::Parse($Cidr.Substring(0, $slash))
    $bits = [int]$Cidr.Substring($slash + 1)
    if ($null -eq $Ip -or $network.AddressFamily -ne $Ip.AddressFamily) { return $false }
    $a = $Ip.GetAddressBytes()
    $b = $network.GetAddressBytes()
    for ($i = 0; $i -lt $a.Length -and $bits -gt 0; $i++) {
        $take = [Math]::Min(8, $bits)
        $mask = (0xFF -shl (8 - $take)) -band 0xFF
        if (($a[$i] -band $mask) -ne ($b[$i] -band $mask)) { return $false }
        $bits -= $take
    }
    return $true
}

function Test-Unroutable {
    # Loopback (127.0.0.0/8, ::1) and the unspecified address (0.0.0.0, ::) that listening and bound sockets report as
    # their peer: never an external connection.
    param([System.Net.IPAddress]$Ip)
    return ([System.Net.IPAddress]::IsLoopback($Ip) -or $Ip.Equals([System.Net.IPAddress]::Any) -or $Ip.Equals([System.Net.IPAddress]::IPv6Any))
}

function New-ConnectionRecord {
    # The first sighting of one endpoint: owner process (name, pid, parent pid), the app's root pid, the peer and state.
    param([string]$Name, [int]$OwnerId, [int]$ParentId, [int]$RootId, [string]$RemoteAddress, [int]$RemotePort,
        [int]$LocalPort, [string]$State, [string]$HostName = '?')
    return [pscustomobject]@{
        Name = $Name; OwnerId = $OwnerId; ParentId = $ParentId; RootId = $RootId; RemoteAddress = $RemoteAddress
        RemotePort = $RemotePort; LocalPort = $LocalPort; State = $State; HostName = $HostName
    }
}

function Get-OwnerRole {
    # 'app' (the exe the test started), 'webview2-browser' (msedgewebview2.exe started directly by the app: the WebView2
    # browser process), 'webview2-child' (the runtime's renderer, GPU and utility processes) or 'other'.
    param($Record)
    if ($Record.OwnerId -eq $Record.RootId) { return 'app' }
    if ($Record.Name -eq $script:WebView2Name) {
        if ($Record.ParentId -eq $Record.RootId) { return 'webview2-browser' }
        return 'webview2-child'
    }
    return 'other'
}

function Get-RoleText {
    param($Record)
    switch (Get-OwnerRole $Record) {
        'app' { return 'the app' }
        'webview2-browser' { return 'WebView2 browser process' }
        'webview2-child' { return ('WebView2 child process of pid {0}' -f $Record.ParentId) }
        default { return ('child of pid {0}' -f $Record.ParentId) }
    }
}

function Format-HostPort {
    # "address:port", with an IPv6 address in brackets so the port stays readable.
    param([string]$Address, $Port)
    if ($Address.Contains(':')) { return ('[{0}]:{1}' -f $Address, $Port) }
    return ('{0}:{1}' -f $Address, $Port)
}

function Format-Endpoint {
    param($Record)
    return ('{0} (pid {1}, {2}) -> {3} ({4}) state={5}' -f $Record.Name, $Record.OwnerId, (Get-RoleText $Record),
        (Format-HostPort $Record.RemoteAddress $Record.RemotePort), $Record.HostName, $Record.State)
}

function New-Class {
    param([string]$Class, [string]$Reason)
    return [pscustomobject]@{ Class = $Class; Reason = $Reason }
}

function Get-ConnectionClass {
    # Classifies one TCP connection of the app's process tree: 'ignored' (loopback or unspecified peer), 'allowed'
    # (-AllowHosts), 'tolerated' (founder answer 29 A) or 'fail', each with a reason for the log.
    param(
        [Parameter(Mandatory = $true)]$Record,
        [hashtable]$AllowedIps = @{},
        [string[]]$AllowHosts = @(),
        [hashtable]$ListenPorts = @{}
    )
    $ip = ConvertTo-PlainIp $Record.RemoteAddress
    if ($null -eq $ip) { return (New-Class 'fail' ("peer '{0}' is not an IP address" -f $Record.RemoteAddress)) }
    if (Test-Unroutable $ip) { return (New-Class 'ignored' 'loopback or unspecified peer') }
    foreach ($candidate in @([string]$Record.RemoteAddress, $ip.ToString())) {
        if ($AllowedIps.ContainsKey($candidate)) { return (New-Class 'allowed' ('address of {0}' -f $AllowedIps[$candidate])) }
    }
    $hostName = [string]$Record.HostName
    foreach ($h in $AllowHosts) {
        if ([string]::IsNullOrWhiteSpace($h) -or [string]::IsNullOrEmpty($hostName) -or $hostName -eq '?') { continue }
        if ($hostName -eq $h -or $hostName.EndsWith('.' + $h, [StringComparison]::OrdinalIgnoreCase)) {
            return (New-Class 'allowed' ('reverse name under {0}' -f $h))
        }
    }
    foreach ($t in $script:Tolerated) {
        if (-not (Test-IpInCidr $ip $t.Cidr)) { continue }
        if ((Get-OwnerRole $Record) -ne 'webview2-browser') {
            return (New-Class 'fail' ('{0} is tolerated only for the WebView2 browser process ({1} started by the app); this owner is {2}' -f
                    $t.Cidr, $script:WebView2Name, (Get-RoleText $Record)))
        }
        if ([int]$Record.RemotePort -ne [int]$t.Port) {
            return (New-Class 'fail' ('{0} is tolerated on TCP {1} only, not on port {2}' -f $t.Cidr, $t.Port, $Record.RemotePort))
        }
        if ($Record.State -eq 'SynReceived' -or $ListenPorts.ContainsKey([int]$Record.LocalPort)) {
            return (New-Class 'fail' ('{0} is tolerated for outgoing connections only; this one is incoming (state {1}, local port {2})' -f
                    $t.Cidr, $Record.State, $Record.LocalPort))
        }
        return (New-Class 'tolerated' ('{0} = {1}' -f $t.Cidr, $t.Label))
    }
    $hint = ''
    foreach ($k in $script:KnownNotTolerated) {
        if (Test-IpInCidr $ip $k.Cidr) { $hint = '; ' + $k.Hint }
    }
    return (New-Class 'fail' ('outside the allowlist and the tolerated list' + $hint))
}

function Add-TcpSample {
    # Folds one socket sample (rows shaped like Get-NetTCPConnection output) into the run's state. Rows of processes
    # outside the app's tree, bound sockets and loopback or unspecified peers are skipped; listening ports are
    # remembered (a connection to one of them is incoming); each endpoint (owner pid, peer address, peer port) keeps its
    # first sighting.
    param(
        [object[]]$Rows = @(),
        [hashtable]$Procs = @{},
        [int]$RootId,
        [System.Collections.Specialized.OrderedDictionary]$Records,
        [hashtable]$ListenPorts
    )
    foreach ($row in $Rows) {
        $owner = [int]$row.OwningProcess
        if (-not $Procs.ContainsKey($owner)) { continue }
        $p = $Procs[$owner]
        $state = [string]$row.State
        if ($state -eq 'Listen') {
            $local = ConvertTo-PlainIp ([string]$row.LocalAddress)
            $scope = if ($null -ne $local -and [System.Net.IPAddress]::IsLoopback($local)) { ' (loopback)' } else { '' }
            $ListenPorts[[int]$row.LocalPort] = '{0} (pid {1}) {2}{3}' -f $p.Name, $owner, (Format-HostPort ([string]$row.LocalAddress) $row.LocalPort), $scope
            continue
        }
        if ($state -eq 'Bound') { continue }
        $ip = ConvertTo-PlainIp ([string]$row.RemoteAddress)
        if ($null -ne $ip -and (Test-Unroutable $ip)) { continue }
        $key = '{0}|{1}|{2}' -f $owner, $row.RemoteAddress, $row.RemotePort
        if ($Records.Contains($key)) { continue }
        $Records[$key] = New-ConnectionRecord -Name $p.Name -OwnerId $owner -ParentId $p.ParentId -RootId $RootId `
            -RemoteAddress ([string]$row.RemoteAddress) -RemotePort ([int]$row.RemotePort) -LocalPort ([int]$row.LocalPort) -State $state
    }
}

function Get-NetworkVerdict {
    # Classifies the first sighting of every endpoint the run saw. Pure apart from -ResolveHost (reverse DNS in the
    # measurement, a fixed answer in -SelfTest).
    param(
        [object[]]$Records = @(),
        [hashtable]$AllowedIps = @{},
        [string[]]$AllowHosts = @(),
        [hashtable]$ListenPorts = @{},
        [Parameter(Mandatory = $true)][scriptblock]$ResolveHost
    )
    $allowed = New-Object System.Collections.Generic.List[string]
    $tolerated = New-Object System.Collections.Generic.List[string]
    $failed = New-Object System.Collections.Generic.List[string]
    foreach ($r in $Records) {
        $ip = ConvertTo-PlainIp $r.RemoteAddress
        if ($null -ne $ip -and (Test-Unroutable $ip)) { continue }
        $lookup = if ($null -ne $ip) { $ip.ToString() } else { [string]$r.RemoteAddress }
        $r.HostName = [string](& $ResolveHost $lookup)
        $c = Get-ConnectionClass -Record $r -AllowedIps $AllowedIps -AllowHosts $AllowHosts -ListenPorts $ListenPorts
        $line = '{0} [{1}]' -f (Format-Endpoint $r), $c.Reason
        if ($c.Class -eq 'allowed') { $allowed.Add($line) }
        elseif ($c.Class -eq 'tolerated') { $tolerated.Add($line) }
        elseif ($c.Class -ne 'ignored') { $failed.Add($line) }
    }
    return [pscustomobject]@{
        Remote    = $allowed.Count + $tolerated.Count + $failed.Count
        Allowed   = $allowed.ToArray()
        Tolerated = $tolerated.ToArray()
        Failed    = $failed.ToArray()
    }
}

function Get-Opt {
    param([hashtable]$Table, [string]$Key, $Default)
    if ($Table.ContainsKey($Key)) { return $Table[$Key] }
    return $Default
}

function New-TcpRow {
    # A synthetic socket row with the property names of Get-NetTCPConnection output.
    param([int]$Owner, [string]$Remote, [int]$RemotePort, [int]$LocalPort, [string]$State, [string]$LocalAddress = '192.0.2.10')
    return [pscustomobject]@{
        OwningProcess = $Owner; RemoteAddress = $Remote; RemotePort = $RemotePort; LocalAddress = $LocalAddress
        LocalPort = $LocalPort; State = $State
    }
}

function Invoke-ClassificationSelfTest {
    # Built-in synthetic connection records through the classifier and through the measurement's sample and verdict
    # path: no app, no DNS, no sockets. Returns Ok, Cases, Summary and Lines (one per case, then the summary).
    $root = 1000
    $app = @{ Name = 'ironmemo-recorder.exe'; OwnerId = $root; ParentId = 900 }
    $browser = @{ Name = $script:WebView2Name; OwnerId = 1100; ParentId = $root }
    $utility = @{ Name = $script:WebView2Name; OwnerId = 1200; ParentId = 1100 }
    $allowIps = @{ '198.51.100.7' = 'app.ironmemo.com' }
    $cases = @(
        @{ Id = 'T1'; Expect = 'tolerated'; Owner = $browser; Remote = '52.96.184.2'; Port = 443; State = 'SynSent'
            What = 'browser process -> 52.96.184.2:443, as logged in attribution run 2 (2026-12-24 18:32)' },
        @{ Id = 'T2'; Expect = 'tolerated'; Owner = $browser; Remote = '52.97.109.146'; Port = 443
            What = 'browser process -> 52.97.109.146:443, as logged in the rerun of root run 7 (2026-12-24 18:10)' },
        @{ Id = 'T3'; Expect = 'tolerated'; Owner = $browser; Remote = '52.99.255.254'; Port = 443
            What = 'browser process -> the last host address of the published block 52.96.0.0/14' },
        @{ Id = 'T4'; Expect = 'tolerated'; Owner = $browser; Remote = '::ffff:52.96.165.50'; Port = 443
            What = 'browser process -> 52.96.165.50:443 (netlog run) written as an IPv4-mapped IPv6 address' },
        @{ Id = 'F1'; Expect = 'fail'; Why = 'browser process'; Owner = $app; Remote = '52.96.184.2'; Port = 443
            What = 'negative control: the same Microsoft address from the app exe' },
        @{ Id = 'F2'; Expect = 'fail'; Why = 'D21'; Owner = $browser; Remote = '150.171.27.11'; Port = 443; State = 'SynSent'
            What = 'negative control: another address from WebView2 (edge.microsoft.com, reached before D21)' },
        @{ Id = 'F3'; Expect = 'fail'; Why = 'D21'; Owner = $browser; Remote = '52.123.247.81'; Port = 443
            What = 'negative control: the second Microsoft address WebView2 reached before D21' },
        @{ Id = 'F4'; Expect = 'fail'; Why = 'browser process'; Owner = $utility; Remote = '52.96.184.2'; Port = 443
            What = 'negative control: the same address from a WebView2 process that is not the browser process' },
        @{ Id = 'F5'; Expect = 'fail'; Why = 'TCP 443'; Owner = $browser; Remote = '52.96.184.2'; Port = 80
            What = 'negative control: the tolerated block on port 80' },
        @{ Id = 'F6'; Expect = 'fail'; Why = 'outside'; Owner = $browser; Remote = '52.100.0.1'; Port = 443
            What = 'negative control: the first address after the block (52.100.0.0/14, another Exchange Online block, never seen)' },
        @{ Id = 'F7'; Expect = 'fail'; Why = 'outside'; Owner = $browser; Remote = '52.95.255.255'; Port = 443
            What = 'negative control: the last address before the block' },
        @{ Id = 'F8'; Expect = 'fail'; Why = 'outside'; Owner = $browser; Remote = '2603:1046:c00::1'; Port = 443
            What = 'negative control: an IPv6 block of the same Microsoft entry (2603:1046::/36), never seen' },
        @{ Id = 'F9'; Expect = 'fail'; Why = 'incoming'; Owner = $browser; Remote = '52.96.184.2'; Port = 443; State = 'SynReceived'
            What = 'negative control: an incoming connection from the block (state SynReceived)' },
        @{ Id = 'F10'; Expect = 'fail'; Why = 'incoming'; Owner = $browser; Remote = '52.96.184.2'; Port = 443; LocalPort = 7000
            ListenPorts = @{ 7000 = $true }; What = 'negative control: an established connection to a port the tree listens on' },
        @{ Id = 'F11'; Expect = 'fail'; Why = 'outside'; Owner = $app; Remote = '203.0.113.10'; Port = 443; HostName = 'evilapp.ironmemo.com'
            AllowHosts = @('app.ironmemo.com'); What = 'negative control: a reverse name that merely ends with the allowed text' },
        @{ Id = 'A1'; Expect = 'allowed'; Owner = $app; Remote = '198.51.100.7'; Port = 443; AllowedIps = $allowIps
            AllowHosts = @('app.ironmemo.com'); What = 'the app exe -> an address the allowed host resolves to' },
        @{ Id = 'A2'; Expect = 'allowed'; Owner = $app; Remote = '203.0.113.9'; Port = 443; HostName = 'edge-1.app.ironmemo.com'
            AllowHosts = @('app.ironmemo.com'); What = 'the app exe -> an address whose reverse name is under the allowed host' },
        @{ Id = 'L1'; Expect = 'ignored'; Owner = $app; Remote = '127.0.0.1'; Port = 1430; What = 'loopback from the app exe' },
        @{ Id = 'L2'; Expect = 'ignored'; Owner = $browser; Remote = '::ffff:127.0.0.1'; Port = 9222
            What = 'loopback from WebView2, IPv4-mapped' },
        @{ Id = 'L3'; Expect = 'ignored'; Owner = $browser; Remote = '::1'; Port = 9222; What = 'IPv6 loopback from WebView2' }
    )
    $results = New-Object System.Collections.Generic.List[object]
    foreach ($case in $cases) {
        $o = $case.Owner
        $record = New-ConnectionRecord -Name $o.Name -OwnerId $o.OwnerId -ParentId $o.ParentId -RootId $root -RemoteAddress $case.Remote `
            -RemotePort $case.Port -LocalPort (Get-Opt $case 'LocalPort' 50000) -State (Get-Opt $case 'State' 'Established') `
            -HostName (Get-Opt $case 'HostName' '?')
        $got = Get-ConnectionClass -Record $record -AllowedIps (Get-Opt $case 'AllowedIps' @{}) -AllowHosts (Get-Opt $case 'AllowHosts' @()) `
            -ListenPorts (Get-Opt $case 'ListenPorts' @{})
        $why = [string](Get-Opt $case 'Why' '')
        $ok = ($got.Class -eq $case.Expect) -and ($why -eq '' -or $got.Reason.Contains($why))
        $results.Add([pscustomobject]@{ Id = $case.Id; Expect = $case.Expect; Ok = $ok
                Text = ('{0} expected {1}, got {2}: {3} [{4}]' -f $case.Id, $case.Expect, $got.Class, $case.What, $got.Reason) })
    }

    # The measurement's own path: two samples folded by Add-TcpSample, then Get-NetworkVerdict (DNS replaced).
    $procs = @{
        1000 = [pscustomobject]@{ Name = 'ironmemo-recorder.exe'; ParentId = 900 }
        1100 = [pscustomobject]@{ Name = $script:WebView2Name; ParentId = 1000 }
        1200 = [pscustomobject]@{ Name = $script:WebView2Name; ParentId = 1100 }
    }
    $noDns = { param([string]$Address) '?' }
    $sample1 = @(
        (New-TcpRow -Owner 1100 -Remote '52.96.184.2' -RemotePort 443 -LocalPort 50001 -State 'SynSent'),
        (New-TcpRow -Owner 1000 -Remote '127.0.0.1' -RemotePort 1430 -LocalPort 50002 -State 'Established'),
        (New-TcpRow -Owner 1100 -Remote '0.0.0.0' -RemotePort 0 -LocalPort 7000 -State 'Listen' -LocalAddress '127.0.0.1'),
        (New-TcpRow -Owner 1200 -Remote '0.0.0.0' -RemotePort 0 -LocalPort 50003 -State 'Bound'),
        (New-TcpRow -Owner 4242 -Remote '52.96.184.2' -RemotePort 443 -LocalPort 50004 -State 'Established')
    )
    $sample2 = @(
        (New-TcpRow -Owner 1100 -Remote '52.96.184.2' -RemotePort 443 -LocalPort 50001 -State 'Established'),
        (New-TcpRow -Owner 1000 -Remote '198.51.100.7' -RemotePort 443 -LocalPort 50005 -State 'Established')
    )
    $records = [ordered]@{}
    $listen = @{}
    Add-TcpSample -Rows $sample1 -Procs $procs -RootId $root -Records $records -ListenPorts $listen
    Add-TcpSample -Rows $sample2 -Procs $procs -RootId $root -Records $records -ListenPorts $listen
    $v = Get-NetworkVerdict -Records @($records.Values) -AllowedIps $allowIps -AllowHosts @('app.ironmemo.com') -ListenPorts $listen `
        -ResolveHost $noDns
    $ok = ($records.Count -eq 2 -and $listen.ContainsKey(7000) -and $v.Remote -eq 2 -and $v.Tolerated.Count -eq 1 -and
        $v.Allowed.Count -eq 1 -and $v.Failed.Count -eq 0)
    $results.Add([pscustomobject]@{ Id = 'S1'; Expect = 'tolerated'; Ok = $ok
            Text = (('S1 expected a passing run with 1 tolerated and 1 allowed endpoint, got endpoints={0}, remote={1}, ' +
                    'tolerated={2}, allowed={3}, failed={4}: two samples through the measurement path (first sighting kept, ' +
                    'tree filter, loopback, listening and bound sockets)') -f
                $records.Count, $v.Remote, $v.Tolerated.Count, $v.Allowed.Count, $v.Failed.Count) })

    $records = [ordered]@{}
    $listen = @{}
    $sample3 = @(
        (New-TcpRow -Owner 1100 -Remote '52.96.122.82' -RemotePort 443 -LocalPort 50011 -State 'Established'),
        (New-TcpRow -Owner 1000 -Remote '52.96.122.82' -RemotePort 443 -LocalPort 50012 -State 'Established')
    )
    Add-TcpSample -Rows $sample3 -Procs $procs -RootId $root -Records $records -ListenPorts $listen
    $v = Get-NetworkVerdict -Records @($records.Values) -ListenPorts $listen -ResolveHost $noDns
    $ok = ($v.Failed.Count -eq 1 -and $v.Failed[0].StartsWith('ironmemo-recorder.exe ') -and $v.Tolerated.Count -eq 1)
    $results.Add([pscustomobject]@{ Id = 'S2'; Expect = 'fail'; Ok = $ok
            Text = ('S2 expected a failing run (the app exe line fails, the browser process line is tolerated), got tolerated={0}, failed={1}: {2}' -f
                $v.Tolerated.Count, $v.Failed.Count, ($v.Failed -join ' | ')) })

    $lines = New-Object System.Collections.Generic.List[string]
    foreach ($r in $results) { $lines.Add(('  {0} {1}' -f $(if ($r.Ok) { 'ok   ' } else { 'WRONG' }), $r.Text)) }
    $wrong = @($results | Where-Object { -not $_.Ok })
    $tolerated = @($results | Where-Object { $_.Ok -and $_.Expect -eq 'tolerated' }).Count
    $failedAsRequired = @($results | Where-Object { $_.Ok -and $_.Expect -eq 'fail' }).Count
    if ($wrong.Count -eq 0) {
        $summary = 'NETWORK SELFTEST OK (cases={0}, tolerated={1}, failed_as_required={2})' -f $results.Count, $tolerated, $failedAsRequired
    } else {
        $summary = 'NETWORK SELFTEST FAILED ({0} of {1} cases classified wrongly: {2})' -f $wrong.Count, $results.Count,
            (($wrong | ForEach-Object { $_.Id }) -join ', ')
    }
    $lines.Add($summary)
    return [pscustomobject]@{ Ok = ($wrong.Count -eq 0); Cases = $results.Count; Summary = $summary; Lines = $lines.ToArray() }
}

if ($SelfTest) {
    $result = Invoke-ClassificationSelfTest
    $result.Lines | ForEach-Object { Write-Output $_ }
    if ($result.Ok) { exit 0 }
    exit 1
}

# ---- Measurement: launches the app. ----

$check = Invoke-ClassificationSelfTest
if (-not $check.Ok) {
    $check.Lines | ForEach-Object { Write-Output $_ }
    Write-Output 'FAIL: the classification self-test failed; the app was not started'
    exit 1
}
Write-Output ('  classification self-test passed ({0} cases)' -f $check.Cases)

# Through "powershell -File", "-AllowHosts a,b" arrives as the single string "a,b": split it.
$AllowHosts = @($AllowHosts | ForEach-Object { ([string]$_).Split(',') } | ForEach-Object { $_.Trim() } | Where-Object { $_ })

. (Join-Path $PSScriptRoot 'app-under-test.ps1')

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
$records = [ordered]@{}
$listenPorts = @{}
$udp = @{}
$exited = $false
$exitCode = $null
$samples = 0
$job = Start-AppInJob -Exe $exePath -ArgLine $ExeArgLine -DataDir $dataFull
try {
    $watch = [System.Diagnostics.Stopwatch]::StartNew()
    $procs = @{}
    $treeAt = -1000000
    while ($watch.Elapsed.TotalSeconds -lt $Seconds) {
        Start-Sleep -Milliseconds 250
        if ($job.HasExited) { $exited = $true; $exitCode = $job.ExitCode; break }
        if ($watch.ElapsedMilliseconds - $treeAt -ge 2000) {
            $procs = @{}
            foreach ($p in @(Get-AppTree -RootId $job.Id)) {
                $procs[[int]$p.ProcessId] = [pscustomobject]@{ Name = [string]$p.Name; ParentId = [int]$p.ParentProcessId }
            }
            $treeAt = $watch.ElapsedMilliseconds
        }
        $samples++
        Add-TcpSample -Rows @(Get-NetTCPConnection -ErrorAction SilentlyContinue) -Procs $procs -RootId $job.Id -Records $records `
            -ListenPorts $listenPorts
        foreach ($u in @(Get-NetUDPEndpoint -ErrorAction SilentlyContinue)) {
            $owner = [int]$u.OwningProcess
            if (-not $procs.ContainsKey($owner)) { continue }
            # A socket bound to 0.0.0.0 or :: can reach the internet: only loopback-bound sockets are skipped.
            $local = ConvertTo-PlainIp ([string]$u.LocalAddress)
            if ($null -ne $local -and [System.Net.IPAddress]::IsLoopback($local)) { continue }
            $udp['{0} (pid {1}) {2}' -f $procs[$owner].Name, $owner, (Format-HostPort ([string]$u.LocalAddress) $u.LocalPort)] = $true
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
$reverseDns = {
    param([string]$Address)
    try { return [System.Net.Dns]::GetHostEntry($Address).HostName } catch { return '?' }
}
$verdict = Get-NetworkVerdict -Records @($records.Values) -AllowedIps $allowedIps -AllowHosts $AllowHosts -ListenPorts $listenPorts `
    -ResolveHost $reverseDns
$verdict.Allowed | ForEach-Object { Write-Output "  allowed: $_" }
$verdict.Tolerated | ForEach-Object { Write-Output "  tolerated: $_" }
$verdict.Failed | ForEach-Object { Write-Output "  outside: $_" }
$udp.Keys | Sort-Object | ForEach-Object { Write-Output "  udp socket: $_" }
@($listenPorts.Values) | Where-Object { -not ([string]$_).EndsWith(' (loopback)') } | Sort-Object |
    ForEach-Object { Write-Output "  listening socket: $_" }
if ($verdict.Failed.Count -gt 0) {
    Write-Output ("FAIL: {0} remote endpoint(s) outside the allowlist and the tolerated list:" -f $verdict.Failed.Count)
    $verdict.Failed | ForEach-Object { Write-Output "  $_" }
    exit 1
}
$list = if ($verdict.Allowed.Count -gt 0) { ($verdict.Allowed -join '; ') } else { 'none' }
Write-Output ("NETWORK ALLOWLIST OK (remote={0}, udp={1}, samples={2}, seconds={3}, tolerated={4}, hosts={5})" -f
    $verdict.Remote, $udp.Count, $samples, $Seconds, $verdict.Tolerated.Count, $list)
