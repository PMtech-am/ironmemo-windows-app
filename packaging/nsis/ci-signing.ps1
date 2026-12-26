<#
.SYNOPSIS
  CI helper for the job "sign" of .github/workflows/release-windows.yml: picks the signing method of the GitHub
  Environment release-windows, turns it into a Tauri merge-config for `tauri bundle --config <file>`, removes an
  imported certificate again, and verifies the signed bundle from its bytes.

.DESCRIPTION
  Reads environment variables only and never prints their values. Each workflow step maps only what its mode needs
  (D110, security review S3), and the script stops when a secret that its mode does not need reaches it. Only the job
  "sign" runs this script; that job compiles nothing (the app exe comes from the build job by artifact id).

  -Plan       Gets no secret value, only whether the secrets exist ('true' or 'false'): HAS_AZURE_CREDENTIALS
              (AZURE_TENANT_ID, AZURE_CLIENT_ID and AZURE_CLIENT_SECRET all set), HAS_PFX (WINDOWS_CERTIFICATE_PFX_BASE64
              set) and HAS_UPDATER_KEY (TAURI_SIGNING_PRIVATE_KEY set); plus the variables ARTIFACT_SIGNING_ENDPOINT,
              ARTIFACT_SIGNING_ACCOUNT, ARTIFACT_SIGNING_PROFILE and TAURI_UPDATER_PUBKEY. The first complete method
              wins; writes "method=<artifact-signing|pfx|none>" and "updater=<true|false>" to $GITHUB_OUTPUT. updater
              is true only when a method signs and the updater key exists; TAURI_UPDATER_PUBKEY must then hold the
              matching public key, because tauri bundle refuses createUpdaterArtifacts without plugins.updater.pubkey.

    artifact-signing  Azure Artifact Signing (formerly Trusted Signing): the three Azure secrets and the three
                      variables (ARTIFACT_SIGNING_ENDPOINT is, for example, https://eus.codesigning.azure.net).
    pfx               An exportable code-signing certificate (OV Authenticode issued as a .pfx before 2023-06-01;
                      newer OV keys live in hardware or a cloud HSM and need their vendor's tool instead).
                      Secrets WINDOWS_CERTIFICATE_PFX_BASE64 and WINDOWS_CERTIFICATE_PASSWORD; optional variable
                      WINDOWS_TIMESTAMP_URL.
    none              Nothing is signed: the sign job stops there, publishes nothing, and the build job's unsigned
                      set (marked _UNSIGNED, with SHA256SUMS.txt) stays the result of the run.

  -Method <m> -ConfigOut <file>
              Writes the merge-config for the planned method:
    artifact-signing  Needs no secret value: sets bundle.windows.signCommand (the route the Tauri signing guide
                      describes) to the artifact-signing-cli.exe named by ARTIFACT_SIGNING_CLI, with -d <productName>
                      (without it the UAC prompt of the MSI shows random characters). The job "signing-tools" builds
                      that pinned version on a runner of its own; the CLI reads the Azure secrets only in the bundle
                      step.
    pfx               Gets the PFX secrets, no Azure secret. The certificate is imported from memory into
                      Cert:\CurrentUser\My of the ephemeral runner (no file is written) and
                      bundle.windows.certificateThumbprint is set.
    none              Gets no secret; writes a config without signing (manual use; the workflow does not bundle then).
              HAS_UPDATER_KEY = 'true' switches on bundle.createUpdaterArtifacts and writes plugins.updater.pubkey from
              TAURI_UPDATER_PUBKEY, so the Tauri CLI writes .sig files next to the installers. This mode never receives
              TAURI_SIGNING_PRIVATE_KEY: only the bundle step holds it.
              Writes "signing=<method>" and "updater=<true|false>" to $GITHUB_OUTPUT when that file is set.

  -Cleanup    Removes the certificate that -Method pfx imported, together with its key.

  -Verify -BundleDir <dir> -Updater <true|false> [-WorkDir <dir>]
              Gets no secret. Proves from the bytes what `tauri bundle` produced in <dir> (target/release/bundle):
              - the NSIS setup.exe and the MSI carry a valid, timestamped Authenticode signature of one publisher
                (certificate subject; Azure Artifact Signing rotates its short-lived certificates daily, so the
                thumbprints may differ, which is reported);
              - the app exe inside each installer is signed, with a timestamp, by that same publisher: the NSIS payload
                is unpacked with 7-Zip (part of the windows-latest image), the MSI cabinet is read read-only through
                the Windows Installer API and unpacked with expand.exe (nothing is installed);
              - every other PE file of the payloads (NSIS plugins, the WebView2 bootstrapper) is listed with its
                signature status; one without a valid signature raises a workflow warning;
              - with -Updater true: each installer has a .sig whose trusted comment names that installer and the
                app version, whose key id equals the key id of TAURI_UPDATER_PUBKEY, and which was written after the
                installer's last change; with -Updater false: no .sig exists.
              Prints "SIGNED BUNDLE VERIFIED (...)", or "SIGNED BUNDLE NOT VERIFIED: <reason>" and exits 1.

  Tauri signs the app exe (once per installer type, after patching its bundle type into it), the NSIS plugins, the
  NSIS uninstaller, the NSIS installer and the MSI while bundling, and the Tauri CLI writes the updater .sig files
  only after that (tauri-cli 2.13.1 src/bundle.rs, tauri-bundler 2.11.1 src/bundle.rs). So signing has to be
  configured before `tauri bundle` runs: signing the finished installers afterwards would leave the app exe inside
  them unsigned and would change the bytes the .sig files cover.

.EXAMPLE
  powershell -NoProfile -ExecutionPolicy Bypass -File packaging/nsis/ci-signing.ps1 -Plan
  powershell -NoProfile -ExecutionPolicy Bypass -File packaging/nsis/ci-signing.ps1 -Method pfx -ConfigOut "$env:RUNNER_TEMP\tauri-signing.json"
  powershell -NoProfile -ExecutionPolicy Bypass -File packaging/nsis/ci-signing.ps1 -Cleanup
  powershell -NoProfile -ExecutionPolicy Bypass -File packaging/nsis/ci-signing.ps1 -Verify -BundleDir target/release/bundle -Updater false
#>
[CmdletBinding(DefaultParameterSetName = 'Prepare')]
param(
    [Parameter(Mandatory = $true, ParameterSetName = 'Plan')][switch]$Plan,
    [Parameter(Mandatory = $true, ParameterSetName = 'Prepare')][ValidateSet('artifact-signing', 'pfx', 'none')][string]$Method,
    [Parameter(Mandatory = $true, ParameterSetName = 'Prepare')][string]$ConfigOut,
    [Parameter(Mandatory = $true, ParameterSetName = 'Cleanup')][switch]$Cleanup,
    [Parameter(Mandatory = $true, ParameterSetName = 'Verify')][switch]$Verify,
    [Parameter(Mandatory = $true, ParameterSetName = 'Verify')][string]$BundleDir,
    [Parameter(Mandatory = $true, ParameterSetName = 'Verify')][ValidateSet('true', 'false')][string]$Updater,
    [Parameter(ParameterSetName = 'Verify')][string]$WorkDir = '',
    [string]$StateFile = ''
)

Set-StrictMode -Version 3.0
$ErrorActionPreference = 'Stop'

$DefaultTimestampUrl = 'http://timestamp.digicert.com'
# The [[bin]] of src-tauri/Cargo.toml; Tauri installs it under this name (build-msix.ps1 stages the same file).
$AppExeName = 'ironmemo-recorder.exe'
$ArtifactSigningVars = @('ARTIFACT_SIGNING_ENDPOINT', 'ARTIFACT_SIGNING_ACCOUNT', 'ARTIFACT_SIGNING_PROFILE')
$AzureSecrets = @('AZURE_TENANT_ID', 'AZURE_CLIENT_ID', 'AZURE_CLIENT_SECRET')
$PfxSecrets = @('WINDOWS_CERTIFICATE_PFX_BASE64', 'WINDOWS_CERTIFICATE_PASSWORD')
$UpdaterSecrets = @('TAURI_SIGNING_PRIVATE_KEY', 'TAURI_SIGNING_PRIVATE_KEY_PASSWORD')
$RepoRoot = (Resolve-Path -LiteralPath (Join-Path $PSScriptRoot '..\..')).Path

function Write-Step([string]$Text) { Write-Host "[ci-signing] $Text" }
function Get-Var([string]$Name) { $v = [Environment]::GetEnvironmentVariable($Name, 'Process'); if ($null -eq $v) { return '' } return $v.Trim() }
function Test-AllSet([string[]]$Names) { foreach ($n in $Names) { if (-not (Get-Var $n)) { return $false } } return $true }
function Test-Flag([string]$Name) { return (Get-Var $Name) -eq 'true' }
# Step outputs for later steps. Windows PowerShell's "-Encoding UTF8" would put a byte order mark before the first key.
function Add-StepOutput([string[]]$Lines) {
    $out = Get-Var 'GITHUB_OUTPUT'
    if (-not $out) { return }
    [System.IO.File]::AppendAllText($out, (($Lines -join "`n") + "`n"), (New-Object System.Text.UTF8Encoding($false)))
}
# D110: a step receives only the secrets its mode needs. Reports names only, never values.
function Assert-NoSecret([string[]]$Names, [string]$Why) {
    $present = @($Names | Where-Object { Get-Var $_ })
    if ($present.Count -gt 0) { throw "$($present -join ', ') must not reach this step: $Why (D110)" }
}
function Assert-Endpoint([string]$Endpoint) {
    if ($Endpoint -notmatch '^https://[A-Za-z0-9.-]+/?$') { throw 'ARTIFACT_SIGNING_ENDPOINT must be an https URL such as https://eus.codesigning.azure.net' }
}
function Get-TempBase {
    $base = Get-Var 'RUNNER_TEMP'
    if (-not $base) { $base = [System.IO.Path]::GetTempPath() }
    return $base
}
function Get-AppConfig {
    $cfg = Get-Content -LiteralPath (Join-Path $RepoRoot 'src-tauri\tauri.conf.json') -Raw -Encoding UTF8 | ConvertFrom-Json
    $name = [string]$cfg.productName
    $version = [string]$cfg.version
    if (-not $name -or $version -notmatch '^\d+\.\d+\.\d+$') { throw 'src-tauri/tauri.conf.json has no productName or no a.b.c version' }
    return [pscustomobject]@{ ProductName = $name; Version = $version }
}

# Tauri stores minisign boxes (public keys, signatures) base64-encoded; the decoded text starts with an untrusted
# comment line, followed by the base64 key or signature line (and, for signatures, the trusted comment).
function Get-MinisignLines([string]$Base64Text, [string]$What) {
    try { $text = [System.Text.Encoding]::UTF8.GetString([Convert]::FromBase64String($Base64Text.Trim())) } catch { throw "$What is not base64 text" }
    $lines = @($text -split "`r?`n" | Where-Object { $_ -ne '' })
    if ($lines.Count -lt 2 -or -not $lines[0].StartsWith('untrusted comment:')) { throw "$What is not a minisign box (no 'untrusted comment:' line)" }
    return , $lines
}
# Key id of a minisign public key line (algorithm, 8-byte key id, 32-byte key) or signature line (algorithm, key id,
# 64-byte signature), as hex.
function Get-MinisignKeyId([string]$Line, [string]$What, [int]$Length) {
    try { $blob = [Convert]::FromBase64String($Line.Trim()) } catch { throw "$What has no base64 key line" }
    if ($blob.Length -ne $Length) { throw "$What key line holds $($blob.Length) bytes, expected $Length" }
    return ([BitConverter]::ToString($blob, 2, 8) -replace '-', '')
}
function Get-UpdaterPubKey {
    $pub = Get-Var 'TAURI_UPDATER_PUBKEY'
    if (-not $pub) {
        throw 'TAURI_SIGNING_PRIVATE_KEY exists, but the variable TAURI_UPDATER_PUBKEY (its public key: the content of the .pub file that `tauri signer generate` wrote) is not set; tauri bundle writes updater .sig files only with plugins.updater.pubkey'
    }
    $lines = Get-MinisignLines $pub 'TAURI_UPDATER_PUBKEY'
    $id = Get-MinisignKeyId $lines[1] 'TAURI_UPDATER_PUBKEY' 42
    return [pscustomobject]@{ Value = $pub; KeyId = $id }
}

function Invoke-Native([string]$Path, [string[]]$Arguments, [string]$Label, [int[]]$OkCodes) {
    # Runs a native tool, keeps its output for the error message, accepts only the given exit codes.
    $previous = $ErrorActionPreference
    $ErrorActionPreference = 'Continue'
    try {
        $output = @(& $Path @Arguments 2>&1 | ForEach-Object { ("$_" -replace "`0", '').TrimEnd() } | Where-Object { $_ })
        $code = $LASTEXITCODE
    } finally {
        $ErrorActionPreference = $previous
    }
    if ($OkCodes -notcontains $code) {
        $tail = @($output | Select-Object -Last 12) -join ' | '
        throw "$Label failed with exit code ${code}: $tail"
    }
}

function Find-SevenZip {
    $cmd = Get-Command '7z.exe' -CommandType Application -ErrorAction SilentlyContinue | Select-Object -First 1
    if ($cmd) { return $cmd.Path }
    $path = Join-Path $env:ProgramFiles '7-Zip\7z.exe'
    if (Test-Path -LiteralPath $path -PathType Leaf) { return $path }
    throw '7-Zip (7z.exe) not found; the windows-latest runner image ships it, and -Verify needs it to unpack the NSIS payload'
}

function Add-MsiReader {
    if ('IronMemoMsiReader' -as [type]) { return }
    Add-Type -TypeDefinition @'
using System;
using System.Collections.Generic;
using System.IO;
using System.Runtime.InteropServices;
using System.Text;

public static class IronMemoMsiReader
{
    [DllImport("msi.dll", CharSet = CharSet.Unicode, EntryPoint = "MsiOpenDatabaseW")]
    private static extern uint MsiOpenDatabase(string databasePath, IntPtr persist, out IntPtr database);
    [DllImport("msi.dll", CharSet = CharSet.Unicode, EntryPoint = "MsiDatabaseOpenViewW")]
    private static extern uint MsiDatabaseOpenView(IntPtr database, string query, out IntPtr view);
    [DllImport("msi.dll")]
    private static extern uint MsiViewExecute(IntPtr view, IntPtr record);
    [DllImport("msi.dll")]
    private static extern uint MsiViewFetch(IntPtr view, out IntPtr record);
    [DllImport("msi.dll", CharSet = CharSet.Unicode, EntryPoint = "MsiRecordGetStringW")]
    private static extern uint MsiRecordGetString(IntPtr record, uint field, StringBuilder value, ref uint size);
    [DllImport("msi.dll")]
    private static extern uint MsiRecordReadStream(IntPtr record, uint field, byte[] buffer, ref uint size);
    [DllImport("msi.dll")]
    private static extern uint MsiCloseHandle(IntPtr handle);

    private const uint NoMoreItems = 259;
    private const uint MoreData = 234;

    private static void Check(uint code, string what)
    {
        if (code != 0) { throw new InvalidOperationException(what + " failed with Windows Installer error " + code); }
    }

    private static string GetString(IntPtr record, uint field)
    {
        uint size = 256;
        StringBuilder value = new StringBuilder((int)size);
        uint code = MsiRecordGetString(record, field, value, ref size);
        if (code == MoreData)
        {
            size += 1;
            value = new StringBuilder((int)size);
            code = MsiRecordGetString(record, field, value, ref size);
        }
        Check(code, "MsiRecordGetString");
        return value.ToString();
    }

    private static IntPtr OpenView(IntPtr database, string sql)
    {
        IntPtr view;
        Check(MsiDatabaseOpenView(database, sql, out view), "MsiDatabaseOpenView");
        uint code = MsiViewExecute(view, IntPtr.Zero);
        if (code != 0) { MsiCloseHandle(view); Check(code, "MsiViewExecute"); }
        return view;
    }

    // The database is opened read-only (MSIDBOPEN_READONLY); nothing is installed or changed.
    public static List<string[]> Query(string msiPath, string sql, int fields)
    {
        List<string[]> rows = new List<string[]>();
        IntPtr database;
        Check(MsiOpenDatabase(msiPath, IntPtr.Zero, out database), "MsiOpenDatabase");
        try
        {
            IntPtr view = OpenView(database, sql);
            try
            {
                while (true)
                {
                    IntPtr record;
                    uint code = MsiViewFetch(view, out record);
                    if (code == NoMoreItems) { break; }
                    Check(code, "MsiViewFetch");
                    try
                    {
                        string[] row = new string[fields];
                        for (int i = 0; i < fields; i++) { row[i] = GetString(record, (uint)(i + 1)); }
                        rows.Add(row);
                    }
                    finally { MsiCloseHandle(record); }
                }
            }
            finally { MsiCloseHandle(view); }
        }
        finally { MsiCloseHandle(database); }
        return rows;
    }

    // Copies the embedded stream `name` (the cabinet that Media.Cabinet names as "#<name>") to outPath.
    public static long SaveStream(string msiPath, string name, string outPath)
    {
        if (name.IndexOf('\'') >= 0) { throw new ArgumentException("stream name contains a quote: " + name); }
        long total = 0;
        IntPtr database;
        Check(MsiOpenDatabase(msiPath, IntPtr.Zero, out database), "MsiOpenDatabase");
        try
        {
            IntPtr view = OpenView(database, "SELECT `Data` FROM `_Streams` WHERE `Name` = '" + name + "'");
            try
            {
                IntPtr record;
                uint code = MsiViewFetch(view, out record);
                if (code == NoMoreItems) { throw new InvalidOperationException("the MSI has no stream named " + name); }
                Check(code, "MsiViewFetch");
                try
                {
                    using (FileStream output = new FileStream(outPath, FileMode.CreateNew, FileAccess.Write))
                    {
                        byte[] buffer = new byte[1 << 20];
                        while (true)
                        {
                            uint size = (uint)buffer.Length;
                            Check(MsiRecordReadStream(record, 1, buffer, ref size), "MsiRecordReadStream");
                            if (size == 0) { break; }
                            output.Write(buffer, 0, (int)size);
                            total += size;
                        }
                    }
                }
                finally { MsiCloseHandle(record); }
            }
            finally { MsiCloseHandle(view); }
        }
        finally { MsiCloseHandle(database); }
        return total;
    }
}
'@
}

function Expand-MsiPayload([string]$Msi, [string]$OutDir) {
    # Embedded cabinets (Media.Cabinet "#name") through the read-only Windows Installer API, unpacked with expand.exe.
    # Returns a map from each unpacked file's full path to its installed long file name (File table).
    Add-MsiReader
    New-Item -ItemType Directory -Path $OutDir | Out-Null
    $rows = @([IronMemoMsiReader]::Query($Msi, 'SELECT `File`, `FileName`, `FileSize` FROM `File`', 3) | ForEach-Object {
            [pscustomobject]@{ Key = $_[0]; Name = @($_[1] -split '\|')[-1]; Size = [long]$_[2] }
        })
    $cabinets = @([IronMemoMsiReader]::Query($Msi, 'SELECT `Cabinet` FROM `Media`', 1) | ForEach-Object { $_[0] } | Where-Object { $_ })
    if ($cabinets.Count -eq 0) { throw "$Msi names no cabinet in its Media table" }
    $expand = Join-Path $env:SystemRoot 'System32\expand.exe'
    $names = @{}
    $index = 0
    foreach ($cabinet in $cabinets) {
        if (-not $cabinet.StartsWith('#')) { throw "$Msi uses the external cabinet $cabinet; only embedded cabinets are expected" }
        $index++
        $cabPath = Join-Path $OutDir ("cabinet-{0}.cab" -f $index)
        $bytes = [IronMemoMsiReader]::SaveStream($Msi, $cabinet.Substring(1), $cabPath)
        $dest = Join-Path $OutDir ("cabinet-{0}" -f $index)
        New-Item -ItemType Directory -Path $dest | Out-Null
        Invoke-Native $expand @($cabPath, '-F:*', $dest) 'expand.exe' @(0)
        Remove-Item -LiteralPath $cabPath -Force
        $unpacked = @(Get-ChildItem -LiteralPath $dest -Recurse -File)
        foreach ($file in $unpacked) {
            $byKey = @($rows | Where-Object { $_.Key -eq $file.Name })
            if ($byKey.Count -eq 1) { $names[$file.FullName] = $byKey[0].Name; continue }
            # expand.exe names the only file of a single-file cabinet after the cabinet; the File table size names it.
            if ($unpacked.Count -eq 1) {
                $bySize = @($rows | Where-Object { $_.Size -eq $file.Length })
                if ($bySize.Count -eq 1) { $names[$file.FullName] = $bySize[0].Name }
            }
        }
        Write-Step ("MSI cabinet {0}: {1} bytes, {2} file(s) unpacked" -f $cabinet.Substring(1), $bytes, $unpacked.Count)
    }
    return $names
}

function Test-PeFile([string]$Path) {
    # MZ header plus a PE signature at e_lfanew; MSI cabinet entries carry no file extension.
    $fs = [System.IO.File]::OpenRead($Path)
    try {
        if ($fs.Length -lt 64) { return $false }
        $head = New-Object byte[] 64
        if ($fs.Read($head, 0, 64) -ne 64 -or $head[0] -ne 0x4D -or $head[1] -ne 0x5A) { return $false }
        $offset = [BitConverter]::ToInt32($head, 0x3C)
        if ($offset -le 0 -or $offset -gt ($fs.Length - 4)) { return $false }
        $fs.Position = $offset
        $signature = New-Object byte[] 4
        if ($fs.Read($signature, 0, 4) -ne 4) { return $false }
        return ($signature[0] -eq 0x50 -and $signature[1] -eq 0x45 -and $signature[2] -eq 0 -and $signature[3] -eq 0)
    } finally {
        $fs.Dispose()
    }
}

function Get-FileSignature([string]$Path, [string]$CopyDir) {
    # Cabinet entries have no extension; a copy named *.exe makes the Authenticode lookup independent of the name.
    $extension = [System.IO.Path]::GetExtension($Path).ToLowerInvariant()
    $target = $Path
    if (@('.exe', '.dll') -notcontains $extension) {
        $target = Join-Path $CopyDir ('{0}.exe' -f [guid]::NewGuid().ToString('N'))
        Copy-Item -LiteralPath $Path -Destination $target
    }
    return Get-AuthenticodeSignature -LiteralPath $target
}

function Assert-Payload([string]$Kind, [string]$Root, [hashtable]$Names, [string]$Subject, [string]$Thumbprint, [string]$CopyDir) {
    # The app exe must be signed by the installer's publisher (certificate subject: Azure Artifact Signing rotates its
    # short-lived certificates daily, so a bundle step may span two thumbprints); other PE files are listed, an
    # unsigned one warns.
    $pe = @(Get-ChildItem -LiteralPath $Root -Recurse -File | Where-Object { Test-PeFile $_.FullName })
    $apps = 0
    foreach ($file in $pe) {
        $name = $file.Name
        if ($Names.ContainsKey($file.FullName)) { $name = $Names[$file.FullName] }
        $sig = Get-FileSignature $file.FullName $CopyDir
        $signer = '(no signer)'
        if ($sig.SignerCertificate) { $signer = "$($sig.SignerCertificate.Subject) [$($sig.SignerCertificate.Thumbprint)]" }
        Write-Step ("{0} payload: {1}, {2} bytes, {3}, {4}" -f $Kind, $name, $file.Length, $sig.Status, $signer)
        if ($name -ieq $AppExeName) {
            $apps++
            if ($sig.Status -ne 'Valid') { throw "$AppExeName inside the $Kind installer has Authenticode status $($sig.Status): the app exe was not signed before bundling" }
            if ($sig.SignerCertificate.Subject -ne $Subject) { throw "$AppExeName inside the $Kind installer is signed by '$($sig.SignerCertificate.Subject)', not by the installer's publisher '$Subject'" }
            if ($sig.SignerCertificate.Thumbprint -ne $Thumbprint) { Write-Step "$AppExeName inside the $Kind installer carries another certificate of the same publisher ($($sig.SignerCertificate.Thumbprint), installer $Thumbprint)" }
            if ($null -eq $sig.TimeStamperCertificate) { throw "$AppExeName inside the $Kind installer is signed without a timestamp" }
        } elseif ($sig.Status -ne 'Valid') {
            Write-Host "::warning::$Kind payload file $name has Authenticode status $($sig.Status)"
        }
    }
    if ($apps -ne 1) { throw "the $Kind installer holds $apps copies of $AppExeName (expected exactly one)" }
    return $pe.Count
}

function Assert-UpdaterSignature([System.IO.FileInfo]$Installer, [string]$KeyId, [string]$Version) {
    $sigPath = "$($Installer.FullName).sig"
    $label = "$($Installer.Name).sig"
    if (-not (Test-Path -LiteralPath $sigPath -PathType Leaf)) { throw "$label is missing although the plan said updater=true" }
    $lines = Get-MinisignLines (Get-Content -LiteralPath $sigPath -Raw) $label
    if ($lines.Count -lt 4 -or -not $lines[2].StartsWith('trusted comment:')) { throw "$label has no trusted comment line" }
    $sigKeyId = Get-MinisignKeyId $lines[1] $label 74
    if ($sigKeyId -ne $KeyId) { throw "$label was made with key id $sigKeyId, but TAURI_UPDATER_PUBKEY has key id $KeyId" }
    $fields = @{}
    foreach ($part in ($lines[2].Substring('trusted comment:'.Length).Trim() -split "`t")) {
        $pair = $part -split ':', 2
        if ($pair.Count -eq 2) { $fields[$pair[0]] = $pair[1] }
    }
    if ($fields['file'] -ne $Installer.Name) { throw "$label names the file '$($fields['file'])', not $($Installer.Name)" }
    if ($fields['version'] -ne $Version) { throw "$label names the version '$($fields['version'])', not $Version" }
    if ((Get-Item -LiteralPath $sigPath).LastWriteTimeUtc -lt $Installer.LastWriteTimeUtc) {
        throw "$label is older than the installer: it was not written over the final signed bytes"
    }
    Write-Step "$label covers $($Installer.Name) (key id $sigKeyId, version $Version)"
}

if (-not $StateFile) { $StateFile = Join-Path (Get-TempBase) 'ironmemo-ci-signing-state.json' }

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

    # Script-scope names below must differ from the parameters: PowerShell names are case-insensitive, and an
    # assignment to $updater would go through the [ValidateSet()][string] of -Updater ($false becomes 'False').
    if ($Plan) {
        Assert-NoSecret ($AzureSecrets + $PfxSecrets + $UpdaterSecrets) 'the plan gets only the HAS_* flags'
        $planMethod = 'none'
        $azure = Test-Flag 'HAS_AZURE_CREDENTIALS'
        if ($azure -and (Test-AllSet $ArtifactSigningVars)) {
            Assert-Endpoint (Get-Var 'ARTIFACT_SIGNING_ENDPOINT')
            $planMethod = 'artifact-signing'
        } else {
            if ($azure) { Write-Step "the Azure secrets exist but the variables $($ArtifactSigningVars -join ', ') are incomplete: Azure Artifact Signing skipped" }
            if (Test-Flag 'HAS_PFX') { $planMethod = 'pfx' }
        }
        $hasUpdaterKey = Test-Flag 'HAS_UPDATER_KEY'
        $updaterOn = $hasUpdaterKey -and $planMethod -ne 'none'
        if ($updaterOn) { Write-Step "updater public key id $((Get-UpdaterPubKey).KeyId)" }
        if ($hasUpdaterKey -and $planMethod -eq 'none') { Write-Step 'the updater key exists, but without an Authenticode method nothing is signed, .sig files included' }
        $updaterText = $updaterOn.ToString().ToLowerInvariant()
        Add-StepOutput @("method=$planMethod", "updater=$updaterText")
        if ($planMethod -eq 'none') { Write-Step 'no complete signing method in the release-windows environment: nothing is signed and nothing is published; the build job artifact holds the unsigned set' }
        Write-Step "signing plan: $planMethod; updater signatures: $updaterText"
        exit 0
    }

    if ($Verify) {
        Assert-NoSecret ($AzureSecrets + $PfxSecrets + $UpdaterSecrets) 'verification reads only public data'
        $app = Get-AppConfig
        if (-not $WorkDir) { $WorkDir = Join-Path (Get-TempBase) 'ironmemo-verify-signed' }
        $work = [System.IO.Path]::GetFullPath($WorkDir)
        if (Test-Path -LiteralPath $work) { throw "$work exists already; -Verify unpacks into a fresh folder" }
        New-Item -ItemType Directory -Path $work | Out-Null
        $bundle = [System.IO.Path]::GetFullPath($BundleDir)
        $nsis = @(Get-ChildItem -LiteralPath (Join-Path $bundle 'nsis') -Filter '*-setup.exe' -File)
        $msi = @(Get-ChildItem -LiteralPath (Join-Path $bundle 'msi') -Filter '*.msi' -File)
        if ($nsis.Count -ne 1 -or $msi.Count -ne 1) { throw "expected one NSIS setup.exe and one MSI under $bundle, found $($nsis.Count) and $($msi.Count)" }
        $installers = @($nsis[0], $msi[0])
        $thumbprint = ''
        $subject = ''
        foreach ($installer in $installers) {
            $sig = Get-AuthenticodeSignature -LiteralPath $installer.FullName
            # Status only: for NotSigned the StatusMessage is PowerShell's script-policy text, which misleads here.
            if ($sig.Status -ne 'Valid') { throw "$($installer.Name) has Authenticode status $($sig.Status)" }
            if ($null -eq $sig.TimeStamperCertificate) { throw "$($installer.Name) is signed without a timestamp (it would turn invalid when the certificate expires)" }
            if (-not $thumbprint) {
                $thumbprint = $sig.SignerCertificate.Thumbprint
                $subject = $sig.SignerCertificate.Subject
            } elseif ($sig.SignerCertificate.Subject -ne $subject) {
                throw "the installers are signed by different publishers ('$subject' and '$($sig.SignerCertificate.Subject)')"
            } elseif ($sig.SignerCertificate.Thumbprint -ne $thumbprint) {
                Write-Step "the installers carry two certificates of the same publisher ($thumbprint and $($sig.SignerCertificate.Thumbprint))"
            }
            Write-Step "$($installer.Name): Valid, signer $($sig.SignerCertificate.Subject) [$($sig.SignerCertificate.Thumbprint)], timestamped by $($sig.TimeStamperCertificate.Subject)"
        }
        $copies = Join-Path $work 'pe-copies'
        New-Item -ItemType Directory -Path $copies | Out-Null
        $nsisOut = Join-Path $work 'nsis'
        # 7-Zip exit code 1 is a warning (for example data after the payload: the Authenticode signature itself).
        Invoke-Native (Find-SevenZip) @('x', '-y', "-o$nsisOut", $nsis[0].FullName) '7-Zip' @(0, 1)
        $nsisCount = Assert-Payload 'NSIS' $nsisOut @{} $subject $thumbprint $copies
        $msiOut = Join-Path $work 'msi'
        $names = Expand-MsiPayload $msi[0].FullName $msiOut
        $msiCount = Assert-Payload 'MSI' $msiOut $names $subject $thumbprint $copies
        if ($Updater -eq 'true') {
            $keyId = (Get-UpdaterPubKey).KeyId
            foreach ($installer in $installers) { Assert-UpdaterSignature $installer $keyId $app.Version }
        } else {
            $stray = @(Get-ChildItem -LiteralPath $bundle -Recurse -Filter '*.sig' -File)
            if ($stray.Count -gt 0) { throw "updater signatures exist although the plan said updater=false: $(@($stray | ForEach-Object { $_.Name }) -join ', ')" }
        }
        Write-Host "SIGNED BUNDLE VERIFIED (signer $subject [$thumbprint]; app exe signed inside both installers; PE files checked: NSIS $nsisCount, MSI $msiCount; updater signatures: $Updater)"
        exit 0
    }

    Assert-NoSecret $UpdaterSecrets 'the updater key reaches only the bundle step; preparation gets HAS_UPDATER_KEY'
    $app = Get-AppConfig
    $windows = [ordered]@{}
    $thumbprint = ''
    if ($Method -eq 'artifact-signing') {
        Assert-NoSecret ($AzureSecrets + $PfxSecrets) 'preparing Azure Artifact Signing needs no secret value'
        foreach ($n in ($ArtifactSigningVars + @('ARTIFACT_SIGNING_CLI'))) {
            if (-not (Get-Var $n)) { throw "$n is not set (ARTIFACT_SIGNING_CLI comes from the signing-tools job, which runs only when ARTIFACT_SIGNING_ACCOUNT is a repository variable)" }
        }
        $endpoint = Get-Var 'ARTIFACT_SIGNING_ENDPOINT'
        Assert-Endpoint $endpoint
        $cli = Get-Var 'ARTIFACT_SIGNING_CLI'
        if ((Split-Path -Leaf $cli) -ne 'artifact-signing-cli.exe' -or -not (Test-Path -LiteralPath $cli -PathType Leaf)) {
            throw "ARTIFACT_SIGNING_CLI does not name an existing artifact-signing-cli.exe: $cli"
        }
        $windows['signCommand'] = [ordered]@{
            cmd  = $cli
            args = @('-e', $endpoint, '-a', (Get-Var 'ARTIFACT_SIGNING_ACCOUNT'), '-c', (Get-Var 'ARTIFACT_SIGNING_PROFILE'), '-d', $app.ProductName, '%1')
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
    $config = [ordered]@{ bundle = $bundle }
    $updaterOn = Test-Flag 'HAS_UPDATER_KEY'
    if ($updaterOn) {
        $pub = Get-UpdaterPubKey
        $bundle['createUpdaterArtifacts'] = $true
        $config['plugins'] = [ordered]@{ updater = [ordered]@{ pubkey = $pub.Value } }
        Write-Step "updater signatures on, public key id $($pub.KeyId)"
    }
    $json = $config | ConvertTo-Json -Depth 6
    [System.IO.File]::WriteAllText([System.IO.Path]::GetFullPath($ConfigOut), $json, (New-Object System.Text.UTF8Encoding($false)))
    @{ thumbprint = $thumbprint; method = $Method } | ConvertTo-Json | Set-Content -LiteralPath $StateFile -Encoding ASCII

    $updaterText = $updaterOn.ToString().ToLowerInvariant()
    Add-StepOutput @("signing=$Method", "updater=$updaterText")
    Write-Step "signing method: $Method; updater artifacts: $updaterText; merge-config written to $ConfigOut"
} catch {
    if ($Verify) { Write-Host "SIGNED BUNDLE NOT VERIFIED: $($_.Exception.Message)" } else { Write-Host "CI SIGNING FAILED: $($_.Exception.Message)" }
    $exitCode = 1
}
exit $exitCode
