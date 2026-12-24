<#
.SYNOPSIS
  MSIX launch test without elevation: registers the MSIX layout for the current user (Developer Mode, loose files),
  launches the packaged app, checks that it runs WITH package identity and stays alive, stops it by handle and
  unregisters the package.

.DESCRIPTION
  1. Reads <Layout>\AppxManifest.xml (Identity Name/Publisher/Version, Application Id/Executable) and, with -Msix,
     checks that the signed .msix carries a signature whose signer subject equals the manifest Publisher (and, when
     the .cer that build-msix.ps1 exported sits next to it, that the thumbprints match).
  2. Aborts WITHOUT changing anything when Developer Mode is off (it never turns it on: a system setting) or when a
     package with the same Name is already registered for this user (it never touches a package it did not register).
  3. Add-AppxPackage -Register <Layout>\AppxManifest.xml; checks InstallLocation = <Layout>, IsDevelopmentMode and
     Version.
  4. Launches <PackageFamilyName>!<AppId> through IApplicationActivationManager, which returns the exact PID; opens
     a handle to it and checks the image path (<Layout>\<Executable>), the package full name of the process
     (GetPackageFullName: the app really runs in package context) and that it started after the activation call.
  5. Checks the app stays alive for -AliveSeconds (default 10, as TEST.md section 6), then lists its descendants
     (WebView2) created after it, holds a handle to each, and requires at least one msedgewebview2.exe unless
     -NoWebView2Check is given.
  6. Stops the app with TerminateProcess on the held handle, waits for the descendants to leave on their own and
     terminates only the held descendant handles that linger.
  7. Remove-AppxPackage (also on failure, when this run registered the package) and checks the package is gone;
     Windows deletes the package's per-user data with it.
  Prints MSIX LAUNCH OK ... and exits 0 only when every step passed; otherwise MSIX LAUNCH FAILED / ABORTED with the
  reasons and exits 1.

.EXAMPLE
  powershell -NoProfile -ExecutionPolicy Bypass -File tests-e2e/install/msix-register-launch.ps1 -Layout "D:\CLAUDE PROJECT\Temp\ironmemo-win\msix-out\layout-x64" -Msix "D:\CLAUDE PROJECT\Temp\ironmemo-win\msix-out\IronMemoRecorder_0.1.0.0_x64_test.msix"
#>
[CmdletBinding()]
param(
    [string]$Layout = 'D:\CLAUDE PROJECT\Temp\ironmemo-win\msix-out\layout-x64',
    [string]$Msix = '',
    [int]$AliveSeconds = 10,
    [int]$ChildExitSeconds = 20,
    [switch]$NoWebView2Check
)

Set-StrictMode -Version 3.0
$ErrorActionPreference = 'Stop'

function Write-Step([string]$Text) { Write-Host "[msix-launch] $Text" }

Add-Type -Path (Join-Path $PSScriptRoot 'InstallTestNative.cs')

$FoundationNs = 'http://schemas.microsoft.com/appx/manifest/foundation/windows10'
$failures = New-Object System.Collections.Generic.List[string]
$aborted = $false
$registered = $false
$packageFullName = $null
$identityName = $null
$app = $null
$held = New-Object System.Collections.Generic.List[object]
$summary = ''

function Get-OptionalProperty($Object, [string]$Name) {
    if ($null -eq $Object) { return $null }
    $prop = $Object.PSObject.Properties[$Name]
    if ($null -eq $prop) { return $null }
    return $prop.Value
}

function Get-Descendants([uint32]$RootId, [DateTime]$NotBeforeUtc) {
    # One snapshot of all processes; walk ParentProcessId links from the root. A child must have been created after
    # its parent (and after the app), which rules out unrelated processes that inherited a recycled parent PID.
    $all = @(Get-CimInstance -ClassName Win32_Process -Property ProcessId, ParentProcessId, Name, CreationDate)
    $byParent = @{}
    foreach ($p in $all) {
        $key = [uint32]$p.ParentProcessId
        if (-not $byParent.ContainsKey($key)) { $byParent[$key] = New-Object System.Collections.Generic.List[object] }
        $byParent[$key].Add($p)
    }
    $result = New-Object System.Collections.Generic.List[object]
    $queue = New-Object System.Collections.Generic.Queue[uint32]
    $queue.Enqueue($RootId)
    $seen = @{}
    while ($queue.Count -gt 0) {
        $parent = $queue.Dequeue()
        if (-not $byParent.ContainsKey($parent)) { continue }
        foreach ($child in $byParent[$parent]) {
            $childId = [uint32]$child.ProcessId
            if ($seen.ContainsKey($childId) -or $childId -eq $RootId) { continue }
            if ($null -eq $child.CreationDate -or $child.CreationDate.ToUniversalTime() -lt $NotBeforeUtc.AddSeconds(-1)) { continue }
            $seen[$childId] = $true
            $result.Add($child)
            $queue.Enqueue($childId)
        }
    }
    return , $result
}

function Test-SamePath([string]$A, [string]$B) {
    if (-not $A -or -not $B) { return $false }
    return [string]::Equals($A.TrimEnd('\'), $B.TrimEnd('\'), [StringComparison]::OrdinalIgnoreCase)
}

try {
    # 1. Manifest of the layout.
    $layoutFull = [System.IO.Path]::GetFullPath($Layout)
    $manifestPath = Join-Path $layoutFull 'AppxManifest.xml'
    if (-not (Test-Path -LiteralPath $manifestPath -PathType Leaf)) { throw "no AppxManifest.xml in $layoutFull (run packaging/msix/build-msix.ps1 first)" }
    $manifest = New-Object System.Xml.XmlDocument
    $manifest.Load($manifestPath)
    $ns = New-Object System.Xml.XmlNamespaceManager($manifest.NameTable)
    $ns.AddNamespace('f', $FoundationNs)
    $identity = $manifest.SelectSingleNode('/f:Package/f:Identity', $ns)
    $appNode = $manifest.SelectSingleNode('/f:Package/f:Applications/f:Application', $ns)
    if ($null -eq $identity -or $null -eq $appNode) { throw "AppxManifest.xml lacks Identity or Application" }
    $identityName = $identity.GetAttribute('Name')
    $publisher = $identity.GetAttribute('Publisher')
    $version = $identity.GetAttribute('Version')
    $appId = $appNode.GetAttribute('Id')
    $exeName = $appNode.GetAttribute('Executable')
    $exePath = Join-Path $layoutFull $exeName
    if (-not (Test-Path -LiteralPath $exePath -PathType Leaf)) { throw "the manifest names $exeName but $exePath does not exist" }
    Write-Step "layout      : $layoutFull"
    Write-Step "identity    : $identityName $version ($publisher), app $appId -> $exeName"

    # 1b. Signature of the .msix (optional).
    if ($Msix) {
        $msixFull = [System.IO.Path]::GetFullPath($Msix)
        if (-not (Test-Path -LiteralPath $msixFull -PathType Leaf)) { throw "-Msix $msixFull does not exist" }
        $sig = Get-AuthenticodeSignature -LiteralPath $msixFull
        if ($null -eq $sig.SignerCertificate) {
            $failures.Add("the .msix carries no signature (status $($sig.Status))")
        } else {
            Write-Step "msix signer : $($sig.SignerCertificate.Subject) thumbprint $($sig.SignerCertificate.Thumbprint) (status $($sig.Status): the test certificate is not trusted on this PC by design)"
            if ($sig.SignerCertificate.Subject -ne $publisher) {
                $failures.Add("signer subject '$($sig.SignerCertificate.Subject)' differs from the manifest Publisher '$publisher'")
            }
            $cerPath = [System.IO.Path]::ChangeExtension($msixFull, '.cer')
            if (Test-Path -LiteralPath $cerPath -PathType Leaf) {
                $cer = New-Object System.Security.Cryptography.X509Certificates.X509Certificate2($cerPath)
                if ($cer.HasPrivateKey) { $failures.Add("$cerPath contains a private key") }
                if ($cer.Thumbprint -ne $sig.SignerCertificate.Thumbprint) {
                    $failures.Add("the exported .cer thumbprint $($cer.Thumbprint) differs from the signer $($sig.SignerCertificate.Thumbprint)")
                } else {
                    Write-Step "msix cert   : $cerPath matches the signer (public certificate only)"
                }
            }
        }
    }

    # 2. Preconditions; nothing is changed when they fail.
    $unlock = Get-ItemProperty -LiteralPath 'HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\AppModelUnlock' -ErrorAction SilentlyContinue
    if ((Get-OptionalProperty $unlock 'AllowDevelopmentWithoutDevLicense') -ne 1) {
        $aborted = $true
        throw "Developer Mode is off: loose-file registration needs it (Settings > System > For developers). This test does not change system settings."
    }
    $existing = @(Get-AppxPackage -Name $identityName)
    if ($existing.Count -gt 0) {
        $aborted = $true
        throw "a package named $identityName is already registered for this user ($($existing[0].PackageFullName)); this test does not touch a package it did not register"
    }
    $others = [IronMemoInstallTests.InstanceGuard]::Describe([System.IO.Path]::GetFileNameWithoutExtension($exeName))
    if ($others) {
        $aborted = $true
        throw "a copy of the app is already running ($others): its single-instance guard would make the packaged copy exit at once; close it and rerun"
    }

    # 3. Register the layout.
    Write-Step "registering : Add-AppxPackage -Register $manifestPath"
    Add-AppxPackage -Register $manifestPath
    $registered = $true
    $packages = @(Get-AppxPackage -Name $identityName)
    if ($packages.Count -ne 1) { throw "expected exactly one registered $identityName package, found $($packages.Count)" }
    $package = $packages[0]
    $packageFullName = $package.PackageFullName
    Write-Step "registered  : $packageFullName at $($package.InstallLocation)"
    if (-not (Test-SamePath $package.InstallLocation $layoutFull)) { $failures.Add("InstallLocation '$($package.InstallLocation)' is not the layout '$layoutFull'") }
    if (-not $package.IsDevelopmentMode) { $failures.Add('the package is not registered in development mode') }
    if ([string]$package.Version -ne $version) { $failures.Add("registered version $($package.Version) differs from the manifest $version") }
    $aumid = "$($package.PackageFamilyName)!$appId"

    # 4. Launch through the activation manager (exact PID).
    $activatedAt = [DateTime]::UtcNow
    $appId32 = [IronMemoInstallTests.AppActivation]::Activate($aumid)
    Write-Step "activated   : $aumid -> pid $appId32"
    $app = [IronMemoInstallTests.ProcessHandle]::TryOpen($appId32)
    if ($null -eq $app) { throw "pid $appId32 exited before it could be opened" }
    $image = $app.ImagePath
    $processPackage = $app.PackageFullName
    $created = $app.CreationTimeUtc
    Write-Step "process     : $image (package $processPackage, created $($created.ToString('o')))"
    if (-not (Test-SamePath $image $exePath)) { $failures.Add("the activated process runs '$image', expected '$exePath'") }
    if ($processPackage -ne $packageFullName) { $failures.Add("the process package identity is '$processPackage', expected '$packageFullName'") }
    if ($created -lt $activatedAt.AddSeconds(-2)) { $failures.Add("pid $appId32 was created at $($created.ToString('o')), before the activation call: not the launched app") }

    # 5. Alive, then its WebView2 descendants.
    if ($app.WaitForExit($AliveSeconds * 1000)) {
        throw "the app exited within $AliveSeconds s after launch"
    }
    Write-Step "alive       : still running after $AliveSeconds s"
    $descendants = Get-Descendants -RootId $appId32 -NotBeforeUtc $created
    foreach ($d in $descendants) {
        $h = [IronMemoInstallTests.ProcessHandle]::TryOpen([uint32]$d.ProcessId)
        if ($null -eq $h) { continue }
        # Re-check through the handle: same process as in the snapshot (creation time within 1 s).
        if ([Math]::Abs(($h.CreationTimeUtc - $d.CreationDate.ToUniversalTime()).TotalSeconds) -gt 1) { $h.Dispose(); continue }
        $held.Add([pscustomobject]@{ Name = [string]$d.Name; Handle = $h })
    }
    $webviewCount = @($held | Where-Object { $_.Name -ieq 'msedgewebview2.exe' }).Count
    Write-Step "descendants : $($held.Count) (msedgewebview2.exe: $webviewCount)"
    if (-not $NoWebView2Check -and $webviewCount -lt 1) { $failures.Add('no msedgewebview2.exe descendant: the UI runtime did not start') }
    if ($app.HasExited) { $failures.Add('the app exited while its descendants were listed') }

    # 6. Stop by handle.
    $app.Kill()
    if (-not $app.WaitForExit(10000)) { $failures.Add("pid $appId32 did not exit within 10 s after TerminateProcess") }
    $deadline = [DateTime]::UtcNow.AddSeconds($ChildExitSeconds)
    foreach ($entry in $held) {
        $left = [int][Math]::Max(0, ($deadline - [DateTime]::UtcNow).TotalMilliseconds)
        if (-not $entry.Handle.WaitForExit($left)) {
            Write-Step "lingering   : $($entry.Name) pid $($entry.Handle.Id), terminating its held handle"
            $entry.Handle.Kill()
            [void]$entry.Handle.WaitForExit(5000)
        }
    }
    $summary = "pid=$appId32 package=$packageFullName alive=${AliveSeconds}s descendants=$($held.Count) webview2=$webviewCount"
} catch {
    $failures.Add($_.Exception.Message)
} finally {
    if ($null -ne $app) {
        try { if (-not $app.HasExited) { $app.Kill(); [void]$app.WaitForExit(10000) } } catch { $failures.Add("stopping the app: $($_.Exception.Message)") }
        $app.Dispose()
    }
    foreach ($entry in $held) {
        try { if (-not $entry.Handle.HasExited) { $entry.Handle.Kill() } } catch { $failures.Add("stopping $($entry.Name): $($_.Exception.Message)") }
        $entry.Handle.Dispose()
    }
    # 7. Unregister what this run registered.
    if ($registered) {
        try {
            if (-not $packageFullName) {
                $packageFullName = @(Get-AppxPackage -Name $identityName | ForEach-Object { $_.PackageFullName }) | Select-Object -First 1
            }
            if ($packageFullName) {
                Write-Step "removing    : Remove-AppxPackage $packageFullName"
                Remove-AppxPackage -Package $packageFullName
            }
            $left = @(Get-AppxPackage -Name $identityName)
            if ($left.Count -gt 0) { $failures.Add("the package is still registered after Remove-AppxPackage: $($left[0].PackageFullName)") }
            else { Write-Step 'removed     : no package left' }
        } catch {
            $failures.Add("Remove-AppxPackage: $($_.Exception.Message)")
        }
    }
}

if ($failures.Count -eq 0) {
    Write-Host "MSIX LAUNCH OK $summary"
    exit 0
}
$label = if ($aborted -and -not $registered) { 'MSIX LAUNCH ABORTED' } else { 'MSIX LAUNCH FAILED' }
Write-Host $label
foreach ($f in $failures) { Write-Host "  - $f" }
exit 1
