<#
.SYNOPSIS
  CI helper for .github/workflows/release-windows.yml: picks the signing method of the GitHub Environment
  release-windows, turns it into a Tauri merge-config for `tauri bundle --config <file>`, or removes it again.

.DESCRIPTION
  Reads environment variables only and never prints their values. Each workflow step maps only what its mode needs
  (D110, security review S3), and the script stops when a secret that its mode does not need reaches it.

  -Plan       Gets no secret value, only whether the secrets exist ('true' or 'false'): HAS_AZURE_CREDENTIALS
              (AZURE_TENANT_ID, AZURE_CLIENT_ID and AZURE_CLIENT_SECRET all set), HAS_PFX (WINDOWS_CERTIFICATE_PFX_BASE64
              set) and HAS_UPDATER_KEY (TAURI_SIGNING_PRIVATE_KEY set); plus the variables ARTIFACT_SIGNING_ENDPOINT,
              ARTIFACT_SIGNING_ACCOUNT and ARTIFACT_SIGNING_PROFILE. The first complete method wins; writes
              "method=<artifact-signing|pfx|none>" and "updater=<true|false>" to $GITHUB_OUTPUT:

    artifact-signing  Azure Artifact Signing (formerly Trusted Signing): the three Azure secrets and the three
                      variables (ARTIFACT_SIGNING_ENDPOINT is, for example, https://eus.codesigning.azure.net).
    pfx               An exportable code-signing certificate (OV Authenticode issued as a .pfx before 2023-06-01;
                      newer OV keys live in hardware or a cloud HSM and need their vendor's tool instead).
                      Secrets WINDOWS_CERTIFICATE_PFX_BASE64 and WINDOWS_CERTIFICATE_PASSWORD; optional variable
                      WINDOWS_TIMESTAMP_URL.
    none              Unsigned installers: SmartScreen warns, and Store channel A cannot be submitted.

  -Method <m> -ConfigOut <file>
              Writes the merge-config for the planned method:
    artifact-signing  Needs no secret value: sets bundle.windows.signCommand (the route the Tauri signing guide
                      describes) to the artifact-signing-cli.exe named by ARTIFACT_SIGNING_CLI. The workflow step
                      "Install artifact-signing-cli" builds that pinned version in a step without secrets; the CLI
                      reads the Azure secrets only in the bundle step.
    pfx               Gets the PFX secrets, no Azure secret. The certificate is imported from memory into
                      Cert:\CurrentUser\My of the ephemeral runner (no file is written) and
                      bundle.windows.certificateThumbprint is set.
    none              Gets no secret; writes a config without signing.
              HAS_UPDATER_KEY = 'true' switches on bundle.createUpdaterArtifacts, so the bundler writes .sig files next
              to the installers. This mode never receives TAURI_SIGNING_PRIVATE_KEY: only the bundle steps hold it.
              Writes "signing=<method>" and "updater=<true|false>" to $GITHUB_OUTPUT when that file is set.

  -Cleanup    Removes the certificate that -Method pfx imported, together with its key.

  Tauri signs the app exe, the NSIS uninstaller, the NSIS installer and the MSI while bundling, so signing has to be
  configured before `tauri bundle` runs; signing the finished installers afterwards would leave the payload unsigned.

.EXAMPLE
  powershell -NoProfile -ExecutionPolicy Bypass -File packaging/nsis/ci-signing.ps1 -Plan
  powershell -NoProfile -ExecutionPolicy Bypass -File packaging/nsis/ci-signing.ps1 -Method pfx -ConfigOut "$env:RUNNER_TEMP\tauri-signing.json"
  powershell -NoProfile -ExecutionPolicy Bypass -File packaging/nsis/ci-signing.ps1 -Cleanup
#>
[CmdletBinding(DefaultParameterSetName = 'Prepare')]
param(
    [Parameter(Mandatory = $true, ParameterSetName = 'Plan')][switch]$Plan,
    [Parameter(Mandatory = $true, ParameterSetName = 'Prepare')][ValidateSet('artifact-signing', 'pfx', 'none')][string]$Method,
    [Parameter(Mandatory = $true, ParameterSetName = 'Prepare')][string]$ConfigOut,
    [Parameter(Mandatory = $true, ParameterSetName = 'Cleanup')][switch]$Cleanup,
    [string]$StateFile = ''
)

Set-StrictMode -Version 3.0
$ErrorActionPreference = 'Stop'

$DefaultTimestampUrl = 'http://timestamp.digicert.com'
$ArtifactSigningVars = @('ARTIFACT_SIGNING_ENDPOINT', 'ARTIFACT_SIGNING_ACCOUNT', 'ARTIFACT_SIGNING_PROFILE')
$AzureSecrets = @('AZURE_TENANT_ID', 'AZURE_CLIENT_ID', 'AZURE_CLIENT_SECRET')
$PfxSecrets = @('WINDOWS_CERTIFICATE_PFX_BASE64', 'WINDOWS_CERTIFICATE_PASSWORD')
$UpdaterSecrets = @('TAURI_SIGNING_PRIVATE_KEY', 'TAURI_SIGNING_PRIVATE_KEY_PASSWORD')

function Write-Step([string]$Text) { Write-Host "[ci-signing] $Text" }
function Get-Var([string]$Name) { $v = [Environment]::GetEnvironmentVariable($Name, 'Process'); if ($null -eq $v) { return '' } return $v.Trim() }
function Test-AllSet([string[]]$Names) { foreach ($n in $Names) { if (-not (Get-Var $n)) { return $false } } return $true }
function Test-Flag([string]$Name) { return (Get-Var $Name) -eq 'true' }
# D110: a step receives only the secrets its mode needs. Reports names only, never values.
function Assert-NoSecret([string[]]$Names, [string]$Why) {
    $present = @($Names | Where-Object { Get-Var $_ })
    if ($present.Count -gt 0) { throw "$($present -join ', ') must not reach this step: $Why (D110)" }
}
function Assert-Endpoint([string]$Endpoint) {
    if ($Endpoint -notmatch '^https://[A-Za-z0-9.-]+/?$') { throw 'ARTIFACT_SIGNING_ENDPOINT must be an https URL such as https://eus.codesigning.azure.net' }
}

if (-not $StateFile) {
    $base = Get-Var 'RUNNER_TEMP'
    if (-not $base) { $base = [System.IO.Path]::GetTempPath() }
    $StateFile = Join-Path $base 'ironmemo-ci-signing-state.json'
}

$exitCode = 0
try {
    if ($Cleanup) {
        if (-not (Test-Path -LiteralPath $StateFile)) { Write-Step 'nothing to clean up'; exit 0 }
        $state = Get-Content -LiteralPath $StateFile -Raw | ConvertFrom-Json
        $thumb = [string]$state.thumbprint
        if ($thumb) {
            $path = "Cert:\CurrentUser\My\$thumb"
            if (Test-Path -LiteralPath $path) { Remove-Item -LiteralPath $path -DeleteKey }
            if (Test-Path -LiteralPath $path) { throw "certificate $thumb is still in Cert:\CurrentUser\My" }
            Write-Step "removed the imported signing certificate $thumb and its key from Cert:\CurrentUser\My"
        }
        Remove-Item -LiteralPath $StateFile -Force
        exit 0
    }

    if ($Plan) {
        Assert-NoSecret ($AzureSecrets + $PfxSecrets + $UpdaterSecrets) 'the plan gets only the HAS_* flags'
        $method = 'none'
        $azure = Test-Flag 'HAS_AZURE_CREDENTIALS'
        if ($azure -and (Test-AllSet $ArtifactSigningVars)) {
            Assert-Endpoint (Get-Var 'ARTIFACT_SIGNING_ENDPOINT')
            $method = 'artifact-signing'
        } else {
            if ($azure) { Write-Step "the Azure secrets exist but the variables $($ArtifactSigningVars -join ', ') are incomplete: Azure Artifact Signing skipped" }
            if (Test-Flag 'HAS_PFX') { $method = 'pfx' }
        }
        $updater = Test-Flag 'HAS_UPDATER_KEY'
        $out = Get-Var 'GITHUB_OUTPUT'
        if ($out) { Add-Content -LiteralPath $out -Value @("method=$method", "updater=$($updater.ToString().ToLowerInvariant())") -Encoding UTF8 }
        if ($method -eq 'none') { Write-Step 'no complete signing method in the release-windows environment: installers stay unsigned (SmartScreen will warn)' }
        Write-Step "signing plan: $method; updater artifacts: $updater"
        exit 0
    }

    Assert-NoSecret $UpdaterSecrets 'the updater key reaches only the bundle step; preparation gets HAS_UPDATER_KEY'
    $windows = [ordered]@{}
    $thumbprint = ''
    if ($Method -eq 'artifact-signing') {
        Assert-NoSecret ($AzureSecrets + $PfxSecrets) 'preparing Azure Artifact Signing needs no secret value'
        foreach ($n in ($ArtifactSigningVars + @('ARTIFACT_SIGNING_CLI'))) { if (-not (Get-Var $n)) { throw "$n is not set" } }
        $endpoint = Get-Var 'ARTIFACT_SIGNING_ENDPOINT'
        Assert-Endpoint $endpoint
        $cli = Get-Var 'ARTIFACT_SIGNING_CLI'
        if ((Split-Path -Leaf $cli) -ne 'artifact-signing-cli.exe' -or -not (Test-Path -LiteralPath $cli -PathType Leaf)) {
            throw "ARTIFACT_SIGNING_CLI does not name an existing artifact-signing-cli.exe: $cli"
        }
        $windows['signCommand'] = [ordered]@{
            cmd  = $cli
            args = @('-e', $endpoint, '-a', (Get-Var 'ARTIFACT_SIGNING_ACCOUNT'), '-c', (Get-Var 'ARTIFACT_SIGNING_PROFILE'), '%1')
        }
        Write-Step "Azure Artifact Signing through $cli"
    } elseif ($Method -eq 'pfx') {
        Assert-NoSecret $AzureSecrets 'no step holds the secrets of both signing methods'
        if (-not (Get-Var 'WINDOWS_CERTIFICATE_PFX_BASE64')) { throw 'WINDOWS_CERTIFICATE_PFX_BASE64 is not set' }
        $bytes = [Convert]::FromBase64String((Get-Var 'WINDOWS_CERTIFICATE_PFX_BASE64'))
        $flags = [System.Security.Cryptography.X509Certificates.X509KeyStorageFlags]'UserKeySet, PersistKeySet'
        $cert = New-Object System.Security.Cryptography.X509Certificates.X509Certificate2 -ArgumentList @($bytes, (Get-Var 'WINDOWS_CERTIFICATE_PASSWORD'), $flags)
        $bytes = $null
        if (-not $cert.HasPrivateKey) { throw 'the certificate in WINDOWS_CERTIFICATE_PFX_BASE64 has no private key' }
        $codeSigning = $false
        foreach ($ext in $cert.Extensions) {
            if ($ext -is [System.Security.Cryptography.X509Certificates.X509EnhancedKeyUsageExtension]) {
                foreach ($oid in $ext.EnhancedKeyUsages) { if ($oid.Value -eq '1.3.6.1.5.5.7.3.3') { $codeSigning = $true } }
            }
        }
        if (-not $codeSigning) { throw 'the certificate in WINDOWS_CERTIFICATE_PFX_BASE64 is not a code-signing certificate (EKU 1.3.6.1.5.5.7.3.3)' }
        if ($cert.NotAfter -lt (Get-Date)) { throw "the code-signing certificate expired on $($cert.NotAfter.ToString('yyyy-MM-dd'))" }
        $store = New-Object System.Security.Cryptography.X509Certificates.X509Store('My', 'CurrentUser')
        $store.Open('ReadWrite')
        try { $store.Add($cert) } finally { $store.Close() }
        $thumbprint = $cert.Thumbprint
        $tsa = Get-Var 'WINDOWS_TIMESTAMP_URL'
        if (-not $tsa) { $tsa = $DefaultTimestampUrl }
        $windows['certificateThumbprint'] = $thumbprint
        $windows['digestAlgorithm'] = 'sha256'
        $windows['timestampUrl'] = $tsa
        $windows['tsp'] = $true
        Write-Step "imported code-signing certificate $thumbprint (subject $($cert.Subject), valid until $($cert.NotAfter.ToString('yyyy-MM-dd'))) into Cert:\CurrentUser\My; RFC 3161 timestamps from $tsa"
    } else {
        Assert-NoSecret ($AzureSecrets + $PfxSecrets) 'unsigned installers need no signing secret'
        Write-Step 'no signing: installers stay unsigned (SmartScreen will warn)'
    }

    $bundle = [ordered]@{}
    if ($windows.Count -gt 0) { $bundle['windows'] = $windows }
    $updater = Test-Flag 'HAS_UPDATER_KEY'
    if ($updater) { $bundle['createUpdaterArtifacts'] = $true }
    $config = [ordered]@{ bundle = $bundle }
    $json = $config | ConvertTo-Json -Depth 6
    [System.IO.File]::WriteAllText([System.IO.Path]::GetFullPath($ConfigOut), $json, (New-Object System.Text.UTF8Encoding($false)))
    @{ thumbprint = $thumbprint; method = $Method } | ConvertTo-Json | Set-Content -LiteralPath $StateFile -Encoding ASCII

    $out = Get-Var 'GITHUB_OUTPUT'
    if ($out) { Add-Content -LiteralPath $out -Value @("signing=$Method", "updater=$($updater.ToString().ToLowerInvariant())") -Encoding UTF8 }
    Write-Step "signing method: $Method; updater artifacts: $updater; merge-config written to $ConfigOut"
} catch {
    Write-Host "CI SIGNING FAILED: $($_.Exception.Message)"
    $exitCode = 1
}
exit $exitCode
