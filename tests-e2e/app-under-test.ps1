# Shared helpers for the measurement scripts (dot-sourced): start the app under test inside its own Job Object,
# list its process tree safely, and stop exactly what was started.
#
# Safety rules (TEST.md, K11): nothing is ever stopped by image name or by a PID read from a process listing.
# The app and everything it spawns live in one Job Object (KILL_ON_JOB_CLOSE); stopping means TerminateProcess on
# the saved handle of the app and, if descendants linger, TerminateJobObject on that job only.

Add-Type -Path (Join-Path $PSScriptRoot 'install\InstallTestNative.cs')

# Tauri creates the app's default data folder %LOCALAPPDATA%\<identifier> at every start even when IRONMEMO_DATA_DIR
# and WEBVIEW2_USER_DATA_FOLDER point elsewhere; it stays empty (measured 2026-12-24: 0 files). Remembered when this
# file is dot-sourced, before any launch; Remove-DefaultDataDirIfCreated deletes it afterwards only if it was absent
# before and is still empty, so a measurement leaves the user's profile as it found it.
$script:ImDefaultDataDir = Join-Path $env:LOCALAPPDATA ((Get-Content -LiteralPath (Join-Path $PSScriptRoot '..\src-tauri\tauri.conf.json') -Raw -Encoding UTF8 | ConvertFrom-Json).identifier)
$script:ImDefaultDataDirExisted = Test-Path -LiteralPath $script:ImDefaultDataDir

function Remove-DefaultDataDirIfCreated {
    # Returns a note for the log.
    $dir = $script:ImDefaultDataDir
    if ($script:ImDefaultDataDirExisted) { return "$dir existed before the test; left as it was" }
    if (-not (Test-Path -LiteralPath $dir)) { return "$dir not created" }
    $files = @(Get-ChildItem -LiteralPath $dir -Recurse -Force -File -ErrorAction SilentlyContinue).Count
    if ($files -gt 0) { return "WARNING: the app created $dir with $files file(s) despite IRONMEMO_DATA_DIR; left in place" }
    for ($attempt = 1; $attempt -le 8 -and (Test-Path -LiteralPath $dir); $attempt++) {
        if ($attempt -gt 1) { Start-Sleep -Milliseconds 500 }
        Remove-Item -LiteralPath $dir -Recurse -Force -ErrorAction SilentlyContinue
    }
    if (Test-Path -LiteralPath $dir) { return "WARNING: could not remove the empty $dir" }
    return "removed the empty $dir that the app created"
}

# A release build takes IRONMEMO_DATA_DIR (and IRONMEMO_LOG) only in the explicit test mode (founder answer 35 A of
# 2026-12-26): IRONMEMO_TEST_MODE=1 and a file .ironmemo-test-data already in the folder IRONMEMO_DATA_DIR names.
# Without both it ignores the variable and uses the user's real data folder and Documents, so every launch here sets
# both and checks the marker before the start.
$script:ImTestDataMarker = '.ironmemo-test-data'

function Set-TestDataMarker {
    # Creates <DataDir>\.ironmemo-test-data unless it exists (a measurement script may have written its own note into
    # it); throws when something other than a file holds that name, because the release build would then not take the
    # folder.
    param([Parameter(Mandatory = $true)][string]$DataDir)
    $marker = Join-Path $DataDir $script:ImTestDataMarker
    if (-not (Test-Path -LiteralPath $marker)) {
        Set-Content -LiteralPath $marker -Value 'IronMemo test data folder (tests-e2e/app-under-test.ps1): a release build uses it only with IRONMEMO_TEST_MODE=1' -Encoding ASCII
    }
    if (-not (Test-Path -LiteralPath $marker -PathType Leaf)) { throw "$marker is not a file: the release build would ignore IRONMEMO_DATA_DIR and use the real profile" }
}

function Start-AppInJob {
    # Starts <Exe> with IRONMEMO_DATA_DIR and WEBVIEW2_USER_DATA_FOLDER pointed into <DataDir> (so the app writes
    # nothing to the user's profile) inside a new Job Object, in the explicit test mode: IRONMEMO_TEST_MODE=1 and the
    # marker .ironmemo-test-data in <DataDir>. Returns the JobProcess. The three variables are restored afterwards.
    # -SecondInstance launches a further copy on purpose (the single-instance hand-over test): it skips the check
    # that no copy is running and expects the new process to hand its arguments over and exit.
    param([Parameter(Mandatory = $true)][string]$Exe, [string]$ArgLine = '', [Parameter(Mandatory = $true)][string]$DataDir,
        [switch]$SecondInstance)
    $others = [IronMemoInstallTests.InstanceGuard]::Describe([System.IO.Path]::GetFileNameWithoutExtension($Exe))
    if ($others -and -not $SecondInstance) { throw "another copy of the app is already running ($others): its single-instance guard would make the launch under test exit at once; close it and rerun" }
    New-Item -ItemType Directory -Force -Path $DataDir | Out-Null
    Set-TestDataMarker -DataDir $DataDir
    $previousData = $env:IRONMEMO_DATA_DIR
    $previousWebView = $env:WEBVIEW2_USER_DATA_FOLDER
    $previousTestMode = $env:IRONMEMO_TEST_MODE
    $env:IRONMEMO_DATA_DIR = $DataDir
    $env:WEBVIEW2_USER_DATA_FOLDER = Join-Path $DataDir 'webview2'
    $env:IRONMEMO_TEST_MODE = '1'
    try {
        return [IronMemoInstallTests.JobProcess]::Start($Exe, $ArgLine, (Split-Path -Parent $Exe))
    } finally {
        $env:IRONMEMO_DATA_DIR = $previousData
        $env:WEBVIEW2_USER_DATA_FOLDER = $previousWebView
        $env:IRONMEMO_TEST_MODE = $previousTestMode
    }
}

function Get-AppTree {
    # The root and its descendants from ONE process snapshot. A child joins only if it was created at or after the
    # parent it hangs off: an unrelated older process whose recorded parent PID was later recycled for our app is
    # therefore never counted (it was created before our app existed).
    # Emits the processes one by one (callers collect them with @(...)): nothing when the root is gone.
    param([Parameter(Mandatory = $true)][int]$RootId)
    $all = @(Get-CimInstance -ClassName Win32_Process -Property ProcessId, ParentProcessId, Name, CreationDate)
    $root = $all | Where-Object { [int]$_.ProcessId -eq $RootId } | Select-Object -First 1
    if ($null -eq $root) { return }
    $tree = New-Object System.Collections.Generic.List[object]
    $tree.Add($root)
    $queue = New-Object System.Collections.Generic.Queue[object]
    $queue.Enqueue($root)
    $seen = @{ $RootId = $true }
    while ($queue.Count -gt 0) {
        $parent = $queue.Dequeue()
        foreach ($p in $all) {
            $id = [int]$p.ProcessId
            if ($seen.ContainsKey($id) -or [int]$p.ParentProcessId -ne [int]$parent.ProcessId) { continue }
            if ($null -eq $p.CreationDate -or $null -eq $parent.CreationDate -or $p.CreationDate -lt $parent.CreationDate) { continue }
            $seen[$id] = $true
            $tree.Add($p)
            $queue.Enqueue($p)
        }
    }
    return $tree.ToArray()
}

function Stop-AppJob {
    # TerminateProcess on the app's saved handle, then wait for its descendants to leave the job; terminate the job
    # (only processes this script started) if they linger. Returns a short note for the log.
    param([Parameter(Mandatory = $true)]$Job)
    $note = 'stopped by handle'
    try {
        if (-not $Job.HasExited) {
            $Job.Kill()
            [void]$Job.WaitForExit(10000)
        }
        if (-not $Job.WaitForJobEmpty(15000)) {
            $Job.TerminateJob()
            [void]$Job.WaitForJobEmpty(10000)
            $note = 'stopped by handle; lingering descendants ended with the job'
        }
    } finally {
        $Job.Dispose()
    }
    return $note
}
