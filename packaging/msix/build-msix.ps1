<#
.SYNOPSIS
  Packs IronMemo Recorder into an MSIX with makeappx (channel C: self-signed test package; channel B: Store upload).

.DESCRIPTION
  `tauri build` produces only the NSIS setup.exe and the MSI; it does not produce an MSIX. This script is the
  separate MSIX path:
    1. stages target\release\ironmemo-recorder.exe, packaging\msix\AppxManifest.xml (Identity stamped through the
       XML DOM) and packaging\msix\Assets\*.png into <OutDir>\layout-<arch>;
    2. indexes the qualified assets with makepri (resources.pri);
    3. runs makeappx pack /h SHA256 /d <layout> /p <out.msix>, then reads AppxManifest.xml back from the package
       and refuses (and deletes) a package without uap17:UpdateWhileInUse = defer, uap17 in IgnorableNamespaces
       and MaxVersionTested 10.0.26100.0 or higher (D143: a Store update must not close a running recorder);
    4. channel Test only: creates a temporary self-signed code-signing certificate in Cert:\CurrentUser\My
       (non-exportable key), signs with signtool /fd SHA256 /sha1 <thumbprint> /s My, exports the PUBLIC
       certificate (.cer, no private key) next to the package, and ALWAYS deletes the certificate together with
       its private key in a finally block. Nothing is added to Root, TrustedPeople or any LocalMachine store and
       no .pfx is ever written.
  Channel Store leaves the package unsigned: the Microsoft Store signs it after certification.
  The last line on success is exactly: MSIX BUILT <full path to .msix> <size> bytes. Any failure exits 1.

.PARAMETER OutDir
  Output folder outside the repository (created when missing). Receives layout-<arch>\, the .msix, the .cer and
  the makepri configuration.

.PARAMETER Channel
  Test (default): Publisher CN=Oxford Construction LLC TEST, signed with a throwaway certificate.
  Store: requires -IdentityName and -Publisher exactly as Partner Center shows them; unsigned output.

.EXAMPLE
  powershell -NoProfile -ExecutionPolicy Bypass -File packaging/msix/build-msix.ps1 -OutDir "D:\CLAUDE PROJECT\Temp\ironmemo-win\msix-out"
#>
[CmdletBinding()]
param(
    [Parameter(Mandatory = $true)][string]$OutDir,
    [ValidateSet('Test', 'Store')][string]$Channel = 'Test',
    [string]$IdentityName = 'OxfordConstructionLLC.IronMemoRecorder',
    [string]$Publisher = 'CN=Oxford Construction LLC TEST',
    [string]$PublisherDisplayName = 'Oxford Construction LLC',
    [ValidateSet('x64', 'arm64')][string]$Arch = 'x64',
    [string]$Version = '',
    [string]$ExePath = '',
    [string]$SdkBinDir = '',
    [string]$TimestampUrl = ''
)

Set-StrictMode -Version 3.0
$ErrorActionPreference = 'Stop'

$TestPublisher = 'CN=Oxford Construction LLC TEST'
$FoundationNs = 'http://schemas.microsoft.com/appx/manifest/foundation/windows10'
$ExeName = 'ironmemo-recorder.exe'
# Manifest image references and their scale-100 pixel sizes (packaging/msix/make-assets.py writes them).
$LogoSizes = [ordered]@{
    'Square44x44Logo'   = @(44, 44)
    'StoreLogo'         = @(50, 50)
    'Square150x150Logo' = @(150, 150)
    'Wide310x150Logo'   = @(310, 150)
    'SplashScreen'      = @(620, 300)
}

function Write-Step([string]$Text) { Write-Host "[build-msix] $Text" }

function Invoke-Tool {
    # Runs a native tool, streams its output with a prefix and throws on a non-zero exit code.
    param([string]$Path, [string[]]$Arguments, [string]$Label)
    $previous = $ErrorActionPreference
    $ErrorActionPreference = 'Continue'
    try {
        # makepri writes UTF-16; dropping NUL characters keeps its ASCII messages readable. Blank lines are skipped.
        & $Path @Arguments 2>&1 | ForEach-Object {
            $line = ("$_" -replace "`0", '').TrimEnd()
            if ($line) { Write-Host "  [$Label] $line" }
        }
        $code = $LASTEXITCODE
    } finally {
        $ErrorActionPreference = $previous
    }
    if ($code -ne 0) { throw "$Label failed with exit code $code" }
}

function Get-FullPath([string]$Path) {
    return [System.IO.Path]::GetFullPath($ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($Path))
}

function Test-IsUnder([string]$Child, [string]$Parent) {
    $p = $Parent.TrimEnd('\') + '\'
    return ($Child.TrimEnd('\') + '\').StartsWith($p, [System.StringComparison]::OrdinalIgnoreCase)
}

function Find-SdkTools([string]$Preferred) {
    $candidates = New-Object System.Collections.Generic.List[string]
    if ($Preferred) { $candidates.Add($Preferred) }
    $kits = Join-Path ${env:ProgramFiles(x86)} 'Windows Kits\10\bin'
    $candidates.Add((Join-Path $kits '10.0.26100.0\x64'))
    if (Test-Path -LiteralPath $kits) {
        Get-ChildItem -LiteralPath $kits -Directory |
            Where-Object { $_.Name -match '^10\.0\.\d+\.\d+$' } |
            Sort-Object { [version]$_.Name } -Descending |
            ForEach-Object { $candidates.Add((Join-Path $_.FullName 'x64')) }
    }
    foreach ($dir in $candidates) {
        $tools = @{
            makeappx = Join-Path $dir 'makeappx.exe'
            makepri  = Join-Path $dir 'makepri.exe'
            signtool = Join-Path $dir 'signtool.exe'
        }
        if ((Test-Path -LiteralPath $tools.makeappx) -and (Test-Path -LiteralPath $tools.makepri) -and (Test-Path -LiteralPath $tools.signtool)) {
            return $tools
        }
    }
    throw "makeappx.exe, makepri.exe and signtool.exe not found (looked in: $($candidates -join '; ')). Install the Windows 10/11 SDK or pass -SdkBinDir."
}

function Get-PeMachine([string]$Path) {
    $fs = [System.IO.File]::OpenRead($Path)
    try {
        $reader = New-Object System.IO.BinaryReader($fs)
        if ($reader.ReadUInt16() -ne 0x5A4D) { throw "$Path is not a PE file (no MZ header)" }
        $fs.Position = 0x3C
        $peOffset = $reader.ReadInt32()
        $fs.Position = $peOffset
        if ($reader.ReadUInt32() -ne 0x00004550) { throw "$Path has no PE signature" }
        return $reader.ReadUInt16()
    } finally {
        $fs.Dispose()
    }
}

function Get-PngSize([string]$Path) {
    $bytes = New-Object byte[] 24
    $fs = [System.IO.File]::OpenRead($Path)
    try { $read = $fs.Read($bytes, 0, 24) } finally { $fs.Dispose() }
    $signature = @(137, 80, 78, 71, 13, 10, 26, 10)
    for ($i = 0; $i -lt 8; $i++) { if ($read -lt 24 -or $bytes[$i] -ne $signature[$i]) { throw "$Path is not a PNG file" } }
    $w = ([int]$bytes[16] -shl 24) -bor ([int]$bytes[17] -shl 16) -bor ([int]$bytes[18] -shl 8) -bor [int]$bytes[19]
    $h = ([int]$bytes[20] -shl 24) -bor ([int]$bytes[21] -shl 16) -bor ([int]$bytes[22] -shl 8) -bor [int]$bytes[23]
    return @($w, $h)
}

function Get-MsixVersion([string]$ConfigPath, [string]$Explicit) {
    if ($Explicit) {
        if ($Explicit -notmatch '^\d+\.\d+\.\d+\.0$') { throw "-Version must look like a.b.c.0 (the Store reserves the fourth part), got '$Explicit'" }
        $v = $Explicit
    } else {
        $cfg = Get-Content -LiteralPath $ConfigPath -Raw -Encoding UTF8 | ConvertFrom-Json
        $semver = [string]$cfg.version
        if ($semver -notmatch '^\d+\.\d+\.\d+$') { throw "src-tauri/tauri.conf.json version '$semver' is not a plain a.b.c version; pass -Version a.b.c.0" }
        $v = "$semver.0"
    }
    foreach ($part in $v.Split('.')) { if ([int]$part -gt 65535) { throw "MSIX version part $part is larger than 65535" } }
    return $v
}

function Assert-NoExtraBundleFiles([string]$ConfigPath) {
    # The MSIX layout carries only the main exe. Fail loudly if the app starts shipping extra files.
    $cfg = Get-Content -LiteralPath $ConfigPath -Raw -Encoding UTF8 | ConvertFrom-Json
    $bundle = $cfg.PSObject.Properties['bundle']
    if (-not $bundle) { return }
    foreach ($key in @('resources', 'externalBin')) {
        $prop = $bundle.Value.PSObject.Properties[$key]
        if ($prop -and $prop.Value) {
            throw "tauri.conf.json bundle.$key is set; build-msix.ps1 stages only $ExeName. Add those files to the layout step before packing an MSIX."
        }
    }
}

function New-StampedManifest([string]$Template, [string]$Destination, [hashtable]$Identity, [string]$DisplayPublisher) {
    $doc = New-Object System.Xml.XmlDocument
    $doc.PreserveWhitespace = $true
    $doc.Load($Template)
    $ns = New-Object System.Xml.XmlNamespaceManager($doc.NameTable)
    $ns.AddNamespace('m', $FoundationNs)
    $node = $doc.SelectSingleNode('/m:Package/m:Identity', $ns)
    if (-not $node) { throw "Identity element not found in $Template" }
    foreach ($key in @('Name', 'Publisher', 'Version', 'ProcessorArchitecture')) { $node.SetAttribute($key, $Identity[$key]) }
    $pdn = $doc.SelectSingleNode('/m:Package/m:Properties/m:PublisherDisplayName', $ns)
    if (-not $pdn) { throw "PublisherDisplayName element not found in $Template" }
    $pdn.InnerText = $DisplayPublisher
    # The template's explanatory comment describes the defaults, not this stamped copy.
    foreach ($comment in @($doc.ChildNodes | Where-Object { $_.NodeType -eq [System.Xml.XmlNodeType]::Comment })) {
        $next = $comment.NextSibling
        if ($next -and $next.NodeType -eq [System.Xml.XmlNodeType]::Whitespace) { [void]$doc.RemoveChild($next) }
        [void]$doc.RemoveChild($comment)
    }
    $settings = New-Object System.Xml.XmlWriterSettings
    $settings.Encoding = New-Object System.Text.UTF8Encoding($false)
    $writer = [System.Xml.XmlWriter]::Create($Destination, $settings)
    try { $doc.Save($writer) } finally { $writer.Dispose() }
}

function Remove-TestCertificate([string]$Thumbprint, [string]$FriendlyName, [string]$KeyName) {
    # Deletes every certificate this run created (matched by thumbprint or by the per-run friendly name) from
    # CurrentUser\My with its private key, plus any copy in CurrentUser\CA. Returns $true when nothing is left.
    $ok = $true
    $targets = @()
    if ($Thumbprint) { $targets += $Thumbprint }
    if ($FriendlyName) {
        $targets += @(Get-ChildItem -LiteralPath 'Cert:\CurrentUser\My' | Where-Object { $_.FriendlyName -eq $FriendlyName } | ForEach-Object { $_.Thumbprint })
    }
    foreach ($t in @($targets | Select-Object -Unique)) {
        $my = "Cert:\CurrentUser\My\$t"
        if (Test-Path -LiteralPath $my) {
            try { Remove-Item -LiteralPath $my -DeleteKey -ErrorAction Stop } catch { Write-Step "WARNING: could not remove $my with its key: $($_.Exception.Message)"; $ok = $false }
        }
        $ca = "Cert:\CurrentUser\CA\$t"
        if (Test-Path -LiteralPath $ca) {
            try { Remove-Item -LiteralPath $ca -ErrorAction Stop } catch { Write-Step "WARNING: could not remove $ca : $($_.Exception.Message)"; $ok = $false }
        }
        if ((Test-Path -LiteralPath $my) -or (Test-Path -LiteralPath $ca)) { $ok = $false }
    }
    if ($KeyName) {
        $provider = [System.Security.Cryptography.CngProvider]::MicrosoftSoftwareKeyStorageProvider
        if ([System.Security.Cryptography.CngKey]::Exists($KeyName, $provider)) {
            try {
                $key = [System.Security.Cryptography.CngKey]::Open($KeyName, $provider)
                $key.Delete()
            } catch { Write-Step "WARNING: private key container still present: $($_.Exception.Message)" }
            if ([System.Security.Cryptography.CngKey]::Exists($KeyName, $provider)) { $ok = $false }
        }
    }
    return $ok
}

function Assert-PackageContents([string]$MsixPath, [string[]]$Required) {
    Add-Type -AssemblyName System.IO.Compression.FileSystem
    $zip = [System.IO.Compression.ZipFile]::OpenRead($MsixPath)
    try {
        $names = @($zip.Entries | ForEach-Object { $_.FullName })
    } finally {
        $zip.Dispose()
    }
    $missing = @($Required | Where-Object { $names -notcontains $_ })
    if ($missing.Count -gt 0) { throw "package is missing entries: $($missing -join ', ')" }
    return $names.Count
}

function Assert-DeferredUpdate([string]$MsixPath) {
    # D143: the manifest inside the package must keep the Store update deferral - exactly one
    # uap17:UpdateWhileInUse = defer in Properties, uap17 declared and ignorable (older Windows skips it), and every
    # MaxVersionTested at 10.0.26100.0 or higher (below that Windows treats uap17 as inapplicable and ignores it).
    # Returns the MaxVersionTested it checked.
    $uap17 = 'http://schemas.microsoft.com/appx/manifest/uap/windows10/17'
    Add-Type -AssemblyName System.IO.Compression.FileSystem
    $doc = New-Object System.Xml.XmlDocument
    $zip = [System.IO.Compression.ZipFile]::OpenRead($MsixPath)
    try {
        $entry = $zip.GetEntry('AppxManifest.xml')
        if (-not $entry) { throw "the package has no AppxManifest.xml" }
        $stream = $entry.Open()
        try { $doc.Load($stream) } finally { $stream.Dispose() }
    } finally {
        $zip.Dispose()
    }
    $ns = New-Object System.Xml.XmlNamespaceManager($doc.NameTable)
    $ns.AddNamespace('m', $FoundationNs)
    $ns.AddNamespace('u17', $uap17)
    $defer = @($doc.SelectNodes('/m:Package/m:Properties/u17:UpdateWhileInUse', $ns))
    if ($defer.Count -ne 1 -or $defer[0].InnerText -cne 'defer') {
        throw "the packed manifest needs exactly one uap17:UpdateWhileInUse = defer inside Properties (D143)"
    }
    $root = $doc.DocumentElement
    $ignorable = @($root.GetAttribute('IgnorableNamespaces') -split '\s+' | Where-Object { $_ })
    if ($root.GetNamespaceOfPrefix('uap17') -ne $uap17 -or $ignorable -notcontains 'uap17') {
        throw "the packed manifest must declare uap17 as $uap17 and list it in IgnorableNamespaces (D143)"
    }
    $families = @($doc.SelectNodes('/m:Package/m:Dependencies/m:TargetDeviceFamily', $ns))
    if ($families.Count -eq 0) { throw "the packed manifest has no TargetDeviceFamily" }
    foreach ($family in $families) {
        $tested = $family.GetAttribute('MaxVersionTested')
        $parsed = $null
        if (-not [version]::TryParse($tested, [ref]$parsed) -or $parsed -lt [version]'10.0.26100.0') {
            throw "the packed manifest has MaxVersionTested '$tested'; below 10.0.26100.0 Windows ignores uap17:UpdateWhileInUse (D143)"
        }
    }
    return $families[0].GetAttribute('MaxVersionTested')
}

$exitCode = 0
try {
    $repoRoot = (Resolve-Path -LiteralPath (Join-Path $PSScriptRoot '..\..')).Path
    $outFull = Get-FullPath $OutDir
    if (Test-IsUnder $outFull $repoRoot) { throw "-OutDir must be outside the repository ($repoRoot); got $outFull" }

    $configPath = Join-Path $repoRoot 'src-tauri\tauri.conf.json'
    $template = Join-Path $PSScriptRoot 'AppxManifest.xml'
    $assetsDir = Join-Path $PSScriptRoot 'Assets'
    if (-not $ExePath) { $ExePath = Join-Path $repoRoot "target\release\$ExeName" }
    $ExePath = Get-FullPath $ExePath
    if (-not (Test-Path -LiteralPath $ExePath -PathType Leaf)) {
        throw "$ExePath not found. Build the app first with 'npm run tauri build' (gate G3), then run this script again."
    }

    if ($Channel -eq 'Store') {
        if (-not $PSBoundParameters.ContainsKey('Publisher') -or -not $PSBoundParameters.ContainsKey('IdentityName')) {
            throw "Channel Store needs -IdentityName and -Publisher exactly as Partner Center shows them (Product identity page)."
        }
        if ($Publisher -eq $TestPublisher) { throw "Channel Store cannot use the test publisher $TestPublisher" }
    }
    if ($Publisher -notmatch '^CN=.+') { throw "-Publisher must be a distinguished name starting with CN=, got '$Publisher'" }
    if ($IdentityName -notmatch '^[A-Za-z0-9.\-]{3,50}$') { throw "-IdentityName must be 3-50 characters of letters, digits, '.' or '-', got '$IdentityName'" }

    $machine = Get-PeMachine $ExePath
    $expectedMachine = @{ 'x64' = 0x8664; 'arm64' = 0xAA64 }[$Arch]
    if ($machine -ne $expectedMachine) { throw ("{0} is PE machine 0x{1:X4}, which does not match -Arch {2}" -f $ExePath, $machine, $Arch) }
    Assert-NoExtraBundleFiles $configPath

    $msixVersion = Get-MsixVersion $configPath $Version
    $tools = Find-SdkTools $SdkBinDir
    $suffix = if ($Channel -eq 'Test') { 'test' } else { 'store' }
    $baseName = "IronMemoRecorder_${msixVersion}_${Arch}_$suffix"
    $layout = Join-Path $outFull "layout-$Arch"
    $msixPath = Join-Path $outFull "$baseName.msix"
    $cerPath = Join-Path $outFull "$baseName.cer"
    $priConfig = Join-Path $outFull "priconfig-$Arch.xml"

    Write-Step "repository  : $repoRoot"
    Write-Step "channel     : $Channel ($Publisher, $IdentityName, $msixVersion, $Arch)"
    Write-Step "exe         : $ExePath ($((Get-Item -LiteralPath $ExePath).Length) bytes)"
    Write-Step "SDK tools   : $(Split-Path -Parent $tools.makeappx)"

    New-Item -ItemType Directory -Force -Path $outFull | Out-Null
    if (Test-Path -LiteralPath $layout) {
        if (-not (Test-Path -LiteralPath (Join-Path $layout 'AppxManifest.xml'))) {
            throw "$layout exists but is not a previous MSIX layout (no AppxManifest.xml); refusing to delete it."
        }
        Remove-Item -LiteralPath $layout -Recurse -Force
    }
    foreach ($old in @($msixPath, $cerPath)) { if (Test-Path -LiteralPath $old) { Remove-Item -LiteralPath $old -Force } }
    New-Item -ItemType Directory -Force -Path (Join-Path $layout 'Assets') | Out-Null

    Copy-Item -LiteralPath $ExePath -Destination (Join-Path $layout $ExeName)
    foreach ($name in $LogoSizes.Keys) {
        $probe = Join-Path $assetsDir "$name.scale-100.png"
        if (-not (Test-Path -LiteralPath $probe)) { throw "missing asset $probe (run: python -I packaging/msix/make-assets.py)" }
        $size = Get-PngSize $probe
        $want = $LogoSizes[$name]
        if ($size[0] -ne $want[0] -or $size[1] -ne $want[1]) { throw "$probe is $($size[0])x$($size[1]), expected $($want[0])x$($want[1])" }
    }
    $assetFiles = @(Get-ChildItem -LiteralPath $assetsDir -Filter '*.png' -File)
    foreach ($file in $assetFiles) {
        [void](Get-PngSize $file.FullName)
        Copy-Item -LiteralPath $file.FullName -Destination (Join-Path $layout "Assets\$($file.Name)")
    }
    New-StampedManifest -Template $template -Destination (Join-Path $layout 'AppxManifest.xml') -DisplayPublisher $PublisherDisplayName -Identity @{
        Name = $IdentityName; Publisher = $Publisher; Version = $msixVersion; ProcessorArchitecture = $Arch
    }
    Write-Step "layout      : $layout ($($assetFiles.Count) assets)"

    # resources.pri maps Assets\Square44x44Logo.png and friends to the scale/targetsize files.
    Invoke-Tool $tools.makepri @('createconfig', '/cf', $priConfig, '/dq', 'en-US', '/pv', '10.0.0', '/o') 'makepri'
    $cfgXml = New-Object System.Xml.XmlDocument
    $cfgXml.Load($priConfig)
    # One package, no resource packs: drop the autoResourcePackage split so makepri writes a single resources.pri.
    foreach ($packaging in @($cfgXml.SelectNodes('/resources/packaging'))) { [void]$packaging.ParentNode.RemoveChild($packaging) }
    $cfgXml.Save($priConfig)
    # Written outside the layout (makepri warns about re-indexing PRI files under the project root), then copied in.
    $priOut = Join-Path $outFull "resources-$Arch.pri"
    if (Test-Path -LiteralPath $priOut) { Remove-Item -LiteralPath $priOut -Force }
    Invoke-Tool $tools.makepri @('new', '/pr', $layout, '/cf', $priConfig, '/mn', (Join-Path $layout 'AppxManifest.xml'), '/of', $priOut, '/o') 'makepri'
    if (-not (Test-Path -LiteralPath $priOut)) { throw "makepri did not write $priOut" }
    Copy-Item -LiteralPath $priOut -Destination (Join-Path $layout 'resources.pri')
    $extraPri = @(Get-ChildItem -LiteralPath $layout -Filter '*.pri' -File | Where-Object { $_.Name -ne 'resources.pri' })
    if ($extraPri.Count -gt 0) { throw "makepri wrote unexpected files: $($extraPri.Name -join ', ')" }

    Invoke-Tool $tools.makeappx @('pack', '/h', 'SHA256', '/d', $layout, '/p', $msixPath, '/o') 'makeappx'
    # Checked before signing; a package that would let an update close a running recorder is not left behind.
    try { $testedChecked = Assert-DeferredUpdate $msixPath } catch { Remove-Item -LiteralPath $msixPath -Force -ErrorAction SilentlyContinue; throw }
    Write-Step "manifest    : packed AppxManifest.xml has uap17:UpdateWhileInUse = defer, MaxVersionTested $testedChecked (D143)"
    $required = @('AppxManifest.xml', 'AppxBlockMap.xml', '[Content_Types].xml', $ExeName, 'resources.pri')

    if ($Channel -eq 'Test') {
        $runTag = [guid]::NewGuid().ToString('N')
        $friendly = "IronMemo Recorder MSIX test signing (temporary $runTag)"
        $cert = $null
        $keyName = ''
        $removed = $false
        try {
            $cert = New-SelfSignedCertificate -Type Custom -Subject $Publisher -KeyUsage DigitalSignature `
                -FriendlyName $friendly -CertStoreLocation 'Cert:\CurrentUser\My' `
                -TextExtension @('2.5.29.37={text}1.3.6.1.5.5.7.3.3', '2.5.29.19={text}') `
                -KeyExportPolicy NonExportable -KeyAlgorithm RSA -KeyLength 3072 -HashAlgorithm SHA256 `
                -NotAfter (Get-Date).AddYears(1)
            $rsa = [System.Security.Cryptography.X509Certificates.RSACertificateExtensions]::GetRSAPrivateKey($cert)
            if ($rsa -is [System.Security.Cryptography.RSACng]) { $keyName = $rsa.Key.KeyName }
            Write-Step "test cert   : created $($cert.Thumbprint) in Cert:\CurrentUser\My ($($cert.Subject), key non-exportable)"

            $signArgs = @('sign', '/fd', 'SHA256', '/sha1', $cert.Thumbprint, '/s', 'My')
            if ($TimestampUrl) { $signArgs += @('/tr', $TimestampUrl, '/td', 'SHA256') }
            $signArgs += $msixPath
            Invoke-Tool $tools.signtool $signArgs 'signtool'

            # Public part only, so a tester's administrator can trust this one build (manual step, see README).
            Export-Certificate -Cert "Cert:\CurrentUser\My\$($cert.Thumbprint)" -FilePath $cerPath -Type CERT | Out-Null

            $sig = Get-AuthenticodeSignature -LiteralPath $msixPath
            if (-not $sig.SignerCertificate) { throw "signtool reported success but the package has no signer certificate" }
            if ($sig.SignerCertificate.Thumbprint -ne $cert.Thumbprint) { throw "package signer $($sig.SignerCertificate.Thumbprint) is not the test certificate $($cert.Thumbprint)" }
            Write-Step "signature   : signer $($sig.SignerCertificate.Subject) ($($sig.SignerCertificate.Thumbprint)); trust status $($sig.Status) (expected: the throwaway certificate is not trusted here)"
        } finally {
            $thumb = ''
            if ($cert) { $thumb = $cert.Thumbprint }
            $removed = Remove-TestCertificate -Thumbprint $thumb -FriendlyName $friendly -KeyName $keyName
            if ($removed) { Write-Step "test cert   : removed $thumb with its private key from Cert:\CurrentUser\My" }
        }
        if (-not $removed) { throw "the temporary test certificate could not be removed completely; check Cert:\CurrentUser\My for '$friendly'" }
        $required += 'AppxSignature.p7x'
    }

    $entries = Assert-PackageContents $msixPath $required
    $item = Get-Item -LiteralPath $msixPath
    $hash = (Get-FileHash -LiteralPath $msixPath -Algorithm SHA256).Hash
    Write-Step "package     : $entries entries, SHA256 $hash"
    if (Test-Path -LiteralPath $cerPath) { Write-Step "public cert : $cerPath" }
    Write-Host "MSIX BUILT $($item.FullName) $($item.Length) bytes"
} catch {
    Write-Host "MSIX BUILD FAILED: $($_.Exception.Message)"
    $exitCode = 1
}
exit $exitCode
