<#
.SYNOPSIS
  CI helper for .github/workflows/release-windows.yml: turns the signing material of the GitHub Environment
  release-windows into a Tauri merge-config for `tauri bundle --config <file>`, or removes it again.

.DESCRIPTION
  Reads environment variables only (the workflow maps secrets and variables onto them for this one step) and never
  prints their values. The first complete method wins:

    artifact-signing  Azure Artifact Signing (formerly Trusted Signing).
                      Secrets AZURE_TENANT_ID, AZURE_CLIENT_ID, AZURE_CLIENT_SECRET; variables
                      ARTIFACT_SIGNING_ENDPOINT (for example https://eus.codesigning.azure.net), ARTIFACT_SIGNING_ACCOUNT,
                      ARTIFACT_SIGNING_PROFILE. Installs the community artifact-signing-cli (pinned version) with
                      cargo and sets bundle.windows.signCommand, the route the Tauri signing guide describes.
    pfx               An exportable code-signing certificate (OV Authenticode issued as a .pfx before 2023-06-01;
                      newer OV keys live in hardware or a cloud HSM and need their vendor's tool instead).
                      Secrets WINDOWS_CERTIFICATE_PFX_BASE64 and WINDOWS_CERTIFICATE_PASSWORD; optional variable
                      WINDOWS_TIMESTAMP_URL. The certificate is imported from memory into Cert:\CurrentUser\My of the
                      ephemeral runner (no file is written) and bundle.windows.certificateThumbprint is set.
    none              Unsigned installers: SmartScreen warns, and Store channel A cannot be submitted.

  Independently, a non-empty TAURI_SIGNING_PRIVATE_KEY (secret, read by the Tauri bundler itself) switches on
  bundle.createUpdaterArtifacts so the bundler writes .sig files next to the installers.

  Tauri signs the app exe, the NSIS uninstaller, the NSIS installer and the MSI while bundling, so signing has to be
  configured before `tauri bundle` runs; signing the finished installers afterwards would leave the payload unsigned.
  Writes "signing=<method>" and "updater=<true|false>" to $GITHUB_OUTPUT when that file is set.

.EXAMPLE
  powershell -NoProfile -ExecutionPolicy Bypass -File packaging/nsis/ci-signing.ps1 -ConfigOut "$env:RUNNER_TEMP\tauri-signing.json"
  powershell -NoProfile -ExecutionPolicy Bypass -File packaging/nsis/ci-signing.ps1 -Cleanup
#>
[CmdletBinding(DefaultParameterSetName = 'Prepare')]
param(
    [Parameter(Mandatory = $true, ParameterSetName = 'Prepare')][string]$ConfigOut,
    [Parameter(Mandatory = $true, ParameterSetName = 'Cleanup')][switch]$Cleanup,
    [string]$StateFile = ''
)

Set-StrictMode -Version 3.0
$ErrorActionPreference = 'Stop'

$ArtifactSigningCliVersion = '0.12.0'
$DefaultTimestampUrl = 'http://timestamp.digicert.com'

function Write-Step([string]$Text) { Write-Host "[ci-signing] $Text" }
function Get-Var([string]$Name) { $v = [Environment]::GetEnvironmentVariable($Name, 'Process'); if ($null -eq $v) { return '' } return $v.Trim() }
function Test-AllSet([string[]]$Names) { foreach ($n in $Names) { if (-not (Get-Var $n)) { return $false } } return $true }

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

    $windows = [ordered]@{}
    $method = 'none'
    $thumbprint = ''
    if (Test-AllSet @('AZURE_TENANT_ID', 'AZURE_CLIENT_ID', 'AZURE_CLIENT_SECRET', 'ARTIFACT_SIGNING_ENDPOINT', 'ARTIFACT_SIGNING_ACCOUNT', 'ARTIFACT_SIGNING_PROFILE')) {
        $endpoint = Get-Var 'ARTIFACT_SIGNING_ENDPOINT'
        if ($endpoint -notmatch '^https://[A-Za-z0-9.-]+/?$') { throw 'ARTIFACT_SIGNING_ENDPOINT must be an https URL such as https://eus.codesigning.azure.net' }
        $root = Join-Path (Split-Path -Parent $StateFile) 'signing-tools'
        Write-Step "installing artifact-signing-cli $ArtifactSigningCliVersion into $root"
        & cargo install artifact-signing-cli --version $ArtifactSigningCliVersion --locked --root $root
        if ($LASTEXITCODE -ne 0) { throw "cargo install artifact-signing-cli failed ($LASTEXITCODE)" }
        $cli = Join-Path $root 'bin\artifact-signing-cli.exe'
        if (-not (Test-Path -LiteralPath $cli)) { throw "artifact-signing-cli.exe not found under $root" }
        $windows['signCommand'] = [ordered]@{
            cmd  = $cli
            args = @('-e', $endpoint, '-a', (Get-Var 'ARTIFACT_SIGNING_ACCOUNT'), '-c', (Get-Var 'ARTIFACT_SIGNING_PROFILE'), '%1')
        }
        $method = 'artifact-signing'
    } elseif (Test-AllSet @('WINDOWS_CERTIFICATE_PFX_BASE64')) {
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
        $method = 'pfx'
        Write-Step "imported code-signing certificate $thumbprint (subject $($cert.Subject), valid until $($cert.NotAfter.ToString('yyyy-MM-dd'))) into Cert:\CurrentUser\My; RFC 3161 timestamps from $tsa"
    } else {
        Write-Step 'no signing secrets in the release-windows environment: installers stay unsigned (SmartScreen will warn)'
    }

    $bundle = [ordered]@{}
    if ($windows.Count -gt 0) { $bundle['windows'] = $windows }
    $updater = [bool](Get-Var 'TAURI_SIGNING_PRIVATE_KEY')
    if ($updater) { $bundle['createUpdaterArtifacts'] = $true }
    $config = [ordered]@{ bundle = $bundle }
    $json = $config | ConvertTo-Json -Depth 6
    [System.IO.File]::WriteAllText([System.IO.Path]::GetFullPath($ConfigOut), $json, (New-Object System.Text.UTF8Encoding($false)))
    @{ thumbprint = $thumbprint; method = $method } | ConvertTo-Json | Set-Content -LiteralPath $StateFile -Encoding ASCII

    $out = Get-Var 'GITHUB_OUTPUT'
    if ($out) { Add-Content -LiteralPath $out -Value @("signing=$method", "updater=$($updater.ToString().ToLowerInvariant())") -Encoding UTF8 }
    Write-Step "signing method: $method; updater artifacts: $updater; merge-config written to $ConfigOut"
} catch {
    Write-Host "CI SIGNING FAILED: $($_.Exception.Message)"
    $exitCode = 1
}
exit $exitCode
