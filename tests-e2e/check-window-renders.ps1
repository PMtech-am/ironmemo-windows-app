# Checks that a release build really shows its own page in the main window (decision D100: both windows refuse
# navigation away from the app's own pages; a guard that refused the app's own address would leave the window blank,
# and no unit test sees that). The app starts inside its own Job Object with its data (IRONMEMO_DATA_DIR,
# WEBVIEW2_USER_DATA_FOLDER) in a fresh folder under -DataRoot (tests-e2e/app-under-test.ps1), so the first-run dialog
# opens; UI Automation then reads the WebView2 content (FrameworkId "Chrome") of the app's own top-level windows and
# looks for the first-run texts in Russian or English (the window follows the Windows display language).
# Read-only towards the system; stops only the process it started (saved handle, then its own job). Never kills by
# image name.
#
# Usage: powershell -NoProfile -ExecutionPolicy Bypass -File tests-e2e/check-window-renders.ps1 -Exe <path>
#          [-DataRoot <dir>] [-Seconds 30] [-Autostart]
# Prints:  WINDOW RENDERS OK chrome_names=<n> matched=<text>
#     or:  WINDOW RENDER FAILED chrome_names=<n> (...)   (exit 1)
# -Autostart starts the app with --autostart (how Windows starts it at login: tray only, no window). That is the
# negative control: it must print WINDOW RENDER FAILED.
param(
    [Parameter(Mandatory = $true)][string]$Exe,
    [string]$DataRoot = 'D:\CLAUDE PROJECT\Temp\ironmemo-win\e2e-window-data',
    [int]$Seconds = 30,
    [switch]$Autostart
)
$ErrorActionPreference = 'Stop'
. (Join-Path $PSScriptRoot 'app-under-test.ps1')
Add-Type -AssemblyName UIAutomationClient, UIAutomationTypes

# The first-run dialog (ui/src/i18n: onboarding.step1Title, onboarding.continueLocal, onboarding.dialog). The Russian
# texts are written as \u escapes so that this file stays ASCII for Windows PowerShell 5.1.
$expected = @(
    [regex]::Unescape('\u0428\u0430\u0433 1. \u0412\u0445\u043e\u0434'),
    'Step 1. Sign in',
    [regex]::Unescape('\u041f\u0440\u043e\u0434\u043e\u043b\u0436\u0438\u0442\u044c \u0431\u0435\u0437 \u0430\u043a\u043a\u0430\u0443\u043d\u0442\u0430'),
    'Continue without an account',
    [regex]::Unescape('\u041f\u0435\u0440\u0432\u044b\u0439 \u0437\u0430\u043f\u0443\u0441\u043a'),
    'First run'
)
$dataDir = Join-Path $DataRoot ('run-' + (Get-Date -Format 'yyyyMMdd-HHmmss'))
$argLine = if ($Autostart) { '--autostart' } else { '' }
$job = Start-AppInJob -Exe $Exe -ArgLine $argLine -DataDir $dataDir
$chromeNames = @()
$matched = $null
$windows = 0
try {
    $deadline = (Get-Date).AddSeconds($Seconds)
    while ((Get-Date) -lt $deadline -and -not $matched) {
        Start-Sleep -Milliseconds 1500
        if ($job.HasExited) { break }
        $ids = @(Get-AppTree -RootId $job.Id | ForEach-Object { [int]$_.ProcessId })
        $root = [System.Windows.Automation.AutomationElement]::RootElement
        $tops = $root.FindAll([System.Windows.Automation.TreeScope]::Children, [System.Windows.Automation.Condition]::TrueCondition)
        $windows = 0
        foreach ($w in $tops) {
            if ($ids -notcontains [int]$w.Current.ProcessId) { continue }
            $windows++
            $all = $w.FindAll([System.Windows.Automation.TreeScope]::Descendants, [System.Windows.Automation.Condition]::TrueCondition)
            $names = New-Object System.Collections.Generic.List[string]
            foreach ($e in $all) {
                try {
                    if ($e.Current.FrameworkId -eq 'Chrome' -and $e.Current.Name -and $e.Current.Name.Trim().Length -gt 0) { $names.Add($e.Current.Name.Trim()) }
                } catch { }
            }
            $chromeNames = @($names | Select-Object -Unique)
            foreach ($text in $expected) {
                if ($chromeNames | Where-Object { $_ -like "*$text*" }) { $matched = $text; break }
            }
            if ($matched) { break }
        }
    }
} finally {
    $note = Stop-AppJob -Job $job
    $cleanup = Remove-DefaultDataDirIfCreated
}
Write-Output "app: $note; $cleanup; top-level windows of the app at the last scan: $windows; data: $dataDir"
if ($matched) {
    # The matched text is printed as \u escapes when it is not ASCII, so the console code page cannot garble it.
    $shown = -join ($matched.ToCharArray() | ForEach-Object { if ([int]$_ -lt 128) { $_ } else { '\u{0:x4}' -f [int]$_ } })
    Write-Output ("WINDOW RENDERS OK chrome_names={0} matched={1}" -f $chromeNames.Count, $shown)
    exit 0
}
Write-Output ("WINDOW RENDER FAILED chrome_names={0} (no first-run text in the WebView2 content within {1} s)" -f $chromeNames.Count, $Seconds)
exit 1
