<#
.SYNOPSIS
  Silent NSIS install -> launch -> stop by saved handle -> silent uninstall, leaving the machine as it was.

.DESCRIPTION
  1. Takes the newest target\release\bundle\nsis\*-setup.exe (or -Setup).
  2. Records the state BEFORE and aborts without changing anything when an IronMemo Recorder installation or any
     piece of one already exists: install folder %LOCALAPPDATA%\<productName>, HKCU uninstall key, any uninstall
     entry with the same DisplayName (HKCU/HKLM), HKCU\Software\<publisher>\<productName>, the deep-link scheme key,
     the desktop / Start menu shortcuts, or the HKCU Run value that the uninstaller deletes by name.
     It also records whether %LOCALAPPDATA%\<identifier>, the data folder and the work folder already exist.
  3. Runs "<setup> /S" in a Job Object and waits on the job handle until the installer has exited.
  4. Finds the installed exe through the uninstall key InstallLocation (fallback %LOCALAPPDATA%\<productName>),
     checks that the setup exe, the installed uninstall.exe and the installed app exe each show the IronMemo icon in
     Explorer (brand-icon.ps1: at least $BrandIconMinBluePixels IronMemo-blue pixels in the 32x32 shell icon; the
     stock NSIS icon has 12, decision D82), launches it with IRONMEMO_DATA_DIR=<DataDir> and WEBVIEW2_USER_DATA_FOLDER=<DataDir>\webview2 in its own Job
     Object, and checks that the saved PID stays alive for -AliveSeconds (default 10 s, as in TEST.md section 6;
     this also covers "alive after 5 s"). The launch is in the explicit test mode: IRONMEMO_TEST_MODE=1 and the
     marker file <DataDir>\.ironmemo-test-data, created before the start. A release build takes IRONMEMO_DATA_DIR
     only with both (founder answer 35 A); without them the installed app would use the real profile. The three
     variables are restored right after the start.
  5. Stops the app with TerminateProcess on the saved process handle (never by image name), waits until its
     WebView2 children have left the job; only if they linger, terminates that job (it contains only processes
     this test started).
  6. Closes its own handles to the app and waits until the Restart Manager reports no process using the installed exe
     for ten checks in a row, 5 s (the stock Tauri uninstaller runs the same query and, in silent mode, aborts without
     removing anything when it cannot close such a process; the installer hook packaging/nsis/installer-hooks.nsh now
     waits out readers of other accounts itself, the test still waits so that its default run does not depend on that
     hook); logs who used the exe. Then runs "<InstallLocation>\uninstall.exe /S" in a Job Object (the NSIS uninstaller
     re-launches a copy of itself from TEMP and exits at once; the job follows that copy), logs the exit code and run
     time of every process of the job (the copy's code is the real result: NSIS 0 done, 2 aborted by the script) and
     verifies that the install folder, the uninstall key, the scheme key and the shortcuts are gone.
     Installer hook (packaging/nsis/installer-hooks.nsh, decisions D22/D23): each setup and uninstaller run gets
     IRONMEMO_NSIS_HOOK_LOG=<work folder>\nsis-hook-<step>.log, so the hook appends one line per Restart Manager check
     and one with its decision; the test logs those lines and fails when a run left none (an installer built without
     the hook). While a setup or uninstaller runs the test asks the Restart Manager nothing: such a query briefly opens
     the exe in the process that asks, so the hook would see the test as a user of the exe.
     Hook checks: with -NoFreeExeWait the uninstaller starts right after the app has stopped, without waiting for a free
     exe (NSIS_HOOK_PREUNINSTALL). With -ReinstallRightAfterStop "<setup> /S" first runs again over the installed copy
     right after the app has stopped (NSIS_HOOK_PREINSTALL, the path of an update) and must exit with 0. -StartDelayMs
     delays that first run (milliseconds after the test closed the app's handles), to aim the hook's first check at the
     moment a system service reads the exe. Each of these modes ends with a "hook check" line read from the trace
     (Get-HookVerdict): "the hook waited the reader out" (a check found the exe used only by processes this account may
     not close, a later check found it free, and the process exited with 0), "not exercised" (its first check found the
     exe free) or what else the trace shows. The verdict line (SILENT INSTALL OK / FAILED) does not depend on it.
  7. Removes only what this test created and the uninstaller keeps by design (HKCU\Software\<publisher>\<productName>
     with the remembered install folder, %LOCALAPPDATA%\<identifier> if the app created it, the data and work folders;
     the test-mode marker alone when the data folder existed before the run).
  Prints SILENT INSTALL OK and exits 0 only when every step passed; otherwise prints SILENT INSTALL FAILED / ABORTED
  with the reasons and exits 1. The uninstaller runs without /DELETEAPPDATA so that it never deletes
  %APPDATA%\<identifier> or %LOCALAPPDATA%\<identifier> folders this test did not create.

.EXAMPLE
  powershell -NoProfile -ExecutionPolicy Bypass -File packaging/tests/silent-install-test.ps1

.EXAMPLE
  powershell -NoProfile -ExecutionPolicy Bypass -File packaging/tests/silent-install-test.ps1 -NoFreeExeWait -StartDelayMs 300

.EXAMPLE
  powershell -NoProfile -ExecutionPolicy Bypass -File packaging/tests/silent-install-test.ps1 -ReinstallRightAfterStop
#>
[CmdletBinding()]
param(
    [string]$Setup = '',
    [string]$DataDir = 'D:\CLAUDE PROJECT\Temp\ironmemo-win\silent-install-data',
    [int]$AliveSeconds = 10,
    [int]$TimeoutSeconds = 180,
    [switch]$NoFreeExeWait,
    [switch]$ReinstallRightAfterStop,
    [ValidateRange(0, 10000)][int]$StartDelayMs = 0
)

Set-StrictMode -Version 3.0
$ErrorActionPreference = 'Stop'

# Every line also goes to <parent of -DataDir>\silent-install-last.log (overwritten per run), so a run under a harness
# that shortens console output (a CI log view, a gate runner) can still be diagnosed afterwards.
$script:StepLog = $null
function Write-Final([string]$Text) {
    Write-Host $Text
    if ($script:StepLog) { Add-Content -LiteralPath $script:StepLog -Value $Text -Encoding UTF8 -ErrorAction SilentlyContinue }
}
function Write-Step([string]$Text) { Write-Final "[silent-install] $Text" }
try {
    $logParent = Split-Path -Parent ([System.IO.Path]::GetFullPath($DataDir).TrimEnd('\'))
    if ($logParent -and (Test-Path -LiteralPath $logParent -PathType Container)) {
        $script:StepLog = Join-Path $logParent 'silent-install-last.log'
        Set-Content -LiteralPath $script:StepLog -Value ('[silent-install] run started {0:s}' -f (Get-Date)) -Encoding UTF8
    }
} catch { $script:StepLog = $null }

$jobSource = @'
using System;
using System.Collections.Generic;
using System.ComponentModel;
using System.Diagnostics;
using System.Runtime.InteropServices;
using System.Text;
using System.Threading;

namespace IronMemoPackagingTests
{
    /// A process started suspended inside its own Job Object, so the test can wait for the whole process tree
    /// and stop exactly the processes it started (by handle), never by image name.
    public sealed class JobProcess : IDisposable
    {
        [StructLayout(LayoutKind.Sequential, CharSet = CharSet.Unicode)]
        private struct STARTUPINFO
        {
            public int cb; public string lpReserved; public string lpDesktop; public string lpTitle;
            public int dwX; public int dwY; public int dwXSize; public int dwYSize;
            public int dwXCountChars; public int dwYCountChars; public int dwFillAttribute; public int dwFlags;
            public short wShowWindow; public short cbReserved2; public IntPtr lpReserved2;
            public IntPtr hStdInput; public IntPtr hStdOutput; public IntPtr hStdError;
        }

        [StructLayout(LayoutKind.Sequential)]
        private struct PROCESS_INFORMATION { public IntPtr hProcess; public IntPtr hThread; public int dwProcessId; public int dwThreadId; }

        [StructLayout(LayoutKind.Sequential)]
        private struct JOBOBJECT_BASIC_LIMIT_INFORMATION
        {
            public long PerProcessUserTimeLimit; public long PerJobUserTimeLimit; public uint LimitFlags;
            public UIntPtr MinimumWorkingSetSize; public UIntPtr MaximumWorkingSetSize; public uint ActiveProcessLimit;
            public UIntPtr Affinity; public uint PriorityClass; public uint SchedulingClass;
        }

        [StructLayout(LayoutKind.Sequential)]
        private struct IO_COUNTERS
        {
            public ulong ReadOperationCount; public ulong WriteOperationCount; public ulong OtherOperationCount;
            public ulong ReadTransferCount; public ulong WriteTransferCount; public ulong OtherTransferCount;
        }

        [StructLayout(LayoutKind.Sequential)]
        private struct JOBOBJECT_EXTENDED_LIMIT_INFORMATION
        {
            public JOBOBJECT_BASIC_LIMIT_INFORMATION BasicLimitInformation; public IO_COUNTERS IoInfo;
            public UIntPtr ProcessMemoryLimit; public UIntPtr JobMemoryLimit; public UIntPtr PeakProcessMemoryUsed; public UIntPtr PeakJobMemoryUsed;
        }

        [StructLayout(LayoutKind.Sequential)]
        private struct JOBOBJECT_BASIC_ACCOUNTING_INFORMATION
        {
            public long TotalUserTime; public long TotalKernelTime; public long ThisPeriodTotalUserTime; public long ThisPeriodTotalKernelTime;
            public uint TotalPageFaultCount; public uint TotalProcesses; public uint ActiveProcesses; public uint TotalTerminatedProcesses;
        }

        [DllImport("kernel32.dll", SetLastError = true, CharSet = CharSet.Unicode)]
        private static extern IntPtr CreateJobObjectW(IntPtr attributes, string name);
        [DllImport("kernel32.dll", SetLastError = true)]
        private static extern bool SetInformationJobObject(IntPtr job, int infoClass, ref JOBOBJECT_EXTENDED_LIMIT_INFORMATION info, int length);
        [DllImport("kernel32.dll", SetLastError = true)]
        private static extern bool QueryInformationJobObject(IntPtr job, int infoClass, out JOBOBJECT_BASIC_ACCOUNTING_INFORMATION info, int length, IntPtr returnLength);
        [DllImport("kernel32.dll", SetLastError = true)]
        private static extern bool AssignProcessToJobObject(IntPtr job, IntPtr process);
        [DllImport("kernel32.dll", SetLastError = true)]
        private static extern bool TerminateJobObject(IntPtr job, uint exitCode);
        [DllImport("kernel32.dll", SetLastError = true, CharSet = CharSet.Unicode)]
        private static extern bool CreateProcessW(string applicationName, StringBuilder commandLine, IntPtr processAttributes,
            IntPtr threadAttributes, bool inheritHandles, uint creationFlags, IntPtr environment, string currentDirectory,
            ref STARTUPINFO startupInfo, out PROCESS_INFORMATION processInformation);
        [DllImport("kernel32.dll", SetLastError = true)]
        private static extern uint ResumeThread(IntPtr thread);
        [DllImport("kernel32.dll", SetLastError = true)]
        private static extern uint WaitForSingleObject(IntPtr handle, uint milliseconds);
        [DllImport("kernel32.dll", SetLastError = true)]
        private static extern bool GetExitCodeProcess(IntPtr process, out uint exitCode);
        [DllImport("kernel32.dll", SetLastError = true)]
        private static extern bool TerminateProcess(IntPtr process, uint exitCode);
        [DllImport("kernel32.dll", SetLastError = true)]
        private static extern bool CloseHandle(IntPtr handle);
        [DllImport("kernel32.dll", SetLastError = true, EntryPoint = "QueryInformationJobObject")]
        private static extern bool QueryJobProcessIdList(IntPtr job, int infoClass, IntPtr info, int length, IntPtr returnLength);
        [DllImport("kernel32.dll", SetLastError = true)]
        private static extern IntPtr OpenProcess(uint access, bool inheritHandle, int processId);
        [DllImport("kernel32.dll", SetLastError = true, CharSet = CharSet.Unicode)]
        private static extern bool QueryFullProcessImageNameW(IntPtr process, int flags, StringBuilder name, ref int size);
        [DllImport("kernel32.dll", SetLastError = true)]
        private static extern bool GetProcessTimes(IntPtr process, out long creationTime, out long exitTime, out long kernelTime, out long userTime);

        private const int JobObjectBasicProcessIdList = 3;
        private const uint PROCESS_QUERY_LIMITED_INFORMATION = 0x1000;
        private const uint SYNCHRONIZE = 0x00100000;
        private const uint STILL_ACTIVE = 259;
        private const uint CREATE_SUSPENDED = 0x00000004;
        private const uint JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE = 0x00002000;
        private const int JobObjectBasicAccountingInformation = 1;
        private const int JobObjectExtendedLimitInformation = 9;
        private const uint WAIT_OBJECT_0 = 0;

        /// One process seen inside the job by WaitForJobEmptyTracking (times in seconds; StartSeconds relative to StartFileTime).
        public sealed class TrackedProcess
        {
            public string Image;
            public int Pid;
            public bool Exited;
            public int ExitCode;
            public double StartSeconds = double.NaN;
            public double RunSeconds = double.NaN;
        }

        private IntPtr job;
        private IntPtr process;
        private readonly List<TrackedProcess> tracked = new List<TrackedProcess>();
        public int Id { get; private set; }
        /// FILETIME (UTC) taken right before CreateProcess; TrackedProcess.StartSeconds counts from it.
        public long StartFileTime { get; private set; }
        public TrackedProcess[] Tracked { get { return tracked.ToArray(); } }

        private JobProcess() { }

        public static JobProcess Start(string executable, string arguments, string workingDirectory)
        {
            JobProcess result = new JobProcess();
            result.job = CreateJobObjectW(IntPtr.Zero, null);
            if (result.job == IntPtr.Zero) throw new Win32Exception(Marshal.GetLastWin32Error(), "CreateJobObject failed");
            try
            {
                // Safety net: if the test itself dies, closing the job handle ends whatever it started.
                JOBOBJECT_EXTENDED_LIMIT_INFORMATION limits = new JOBOBJECT_EXTENDED_LIMIT_INFORMATION();
                limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
                if (!SetInformationJobObject(result.job, JobObjectExtendedLimitInformation, ref limits, Marshal.SizeOf(typeof(JOBOBJECT_EXTENDED_LIMIT_INFORMATION))))
                    throw new Win32Exception(Marshal.GetLastWin32Error(), "SetInformationJobObject failed");

                StringBuilder commandLine = new StringBuilder("\"" + executable + "\"" + (string.IsNullOrEmpty(arguments) ? "" : " " + arguments));
                STARTUPINFO si = new STARTUPINFO();
                si.cb = Marshal.SizeOf(typeof(STARTUPINFO));
                PROCESS_INFORMATION pi;
                result.StartFileTime = DateTime.UtcNow.ToFileTimeUtc();
                if (!CreateProcessW(executable, commandLine, IntPtr.Zero, IntPtr.Zero, false, CREATE_SUSPENDED, IntPtr.Zero, workingDirectory, ref si, out pi))
                    throw new Win32Exception(Marshal.GetLastWin32Error(), "CreateProcess failed for " + executable);
                result.process = pi.hProcess;
                result.Id = pi.dwProcessId;
                try
                {
                    if (!AssignProcessToJobObject(result.job, pi.hProcess))
                    {
                        int error = Marshal.GetLastWin32Error();
                        TerminateProcess(pi.hProcess, 1);
                        throw new Win32Exception(error, "AssignProcessToJobObject failed");
                    }
                    if (ResumeThread(pi.hThread) == 0xFFFFFFFF)
                    {
                        int error = Marshal.GetLastWin32Error();
                        TerminateProcess(pi.hProcess, 1);
                        throw new Win32Exception(error, "ResumeThread failed");
                    }
                }
                finally
                {
                    CloseHandle(pi.hThread);
                }
            }
            catch
            {
                result.Dispose();
                throw;
            }
            return result;
        }

        public bool WaitForExit(int milliseconds) { return WaitForSingleObject(process, (uint)milliseconds) == WAIT_OBJECT_0; }

        public bool HasExited { get { return WaitForSingleObject(process, 0) == WAIT_OBJECT_0; } }

        public int ExitCode
        {
            get
            {
                uint code;
                if (!GetExitCodeProcess(process, out code)) throw new Win32Exception(Marshal.GetLastWin32Error(), "GetExitCodeProcess failed");
                return unchecked((int)code);
            }
        }

        /// TerminateProcess on the handle saved at start: affects exactly this process.
        public void Kill() { if (!HasExited && !TerminateProcess(process, 1)) throw new Win32Exception(Marshal.GetLastWin32Error(), "TerminateProcess failed"); }

        public int ActiveProcesses
        {
            get
            {
                JOBOBJECT_BASIC_ACCOUNTING_INFORMATION info;
                if (!QueryInformationJobObject(job, JobObjectBasicAccountingInformation, out info, Marshal.SizeOf(typeof(JOBOBJECT_BASIC_ACCOUNTING_INFORMATION)), IntPtr.Zero))
                    throw new Win32Exception(Marshal.GetLastWin32Error(), "QueryInformationJobObject failed");
                return (int)info.ActiveProcesses;
            }
        }

        public bool WaitForJobEmpty(int milliseconds)
        {
            Stopwatch watch = Stopwatch.StartNew();
            while (ActiveProcesses > 0)
            {
                if (watch.ElapsedMilliseconds > milliseconds) return false;
                Thread.Sleep(200);
            }
            return true;
        }

        /// Process ids currently inside the job.
        private int[] ProcessIds()
        {
            int size = 8 + IntPtr.Size * 256;
            IntPtr buffer = Marshal.AllocHGlobal(size);
            try
            {
                if (!QueryJobProcessIdList(job, JobObjectBasicProcessIdList, buffer, size, IntPtr.Zero))
                    throw new Win32Exception(Marshal.GetLastWin32Error(), "QueryInformationJobObject(JobObjectBasicProcessIdList) failed");
                int count = Marshal.ReadInt32(buffer, 4);
                int[] ids = new int[count];
                for (int i = 0; i < count; i++) ids[i] = (int)Marshal.ReadIntPtr(buffer, 8 + i * IntPtr.Size).ToInt64();
                return ids;
            }
            finally
            {
                Marshal.FreeHGlobal(buffer);
            }
        }

        /// Like WaitForJobEmpty, but opens every process that enters the job while it runs and, once the job is empty,
        /// adds "image PID n exit code c, started +s s, ran t s" for each of them to the report (and to Tracked). The NSIS
        /// uninstaller re-launches a copy of itself from TEMP and exits with 0 at once, so only the copy's exit code tells
        /// whether it did its work (NSIS: 0 = done, 1 = cancelled, 2 = aborted by the script); its run time includes any
        /// wait of the installer hook.
        public bool WaitForJobEmptyTracking(int milliseconds, List<string> report)
        {
            Dictionary<int, IntPtr> handles = new Dictionary<int, IntPtr>();
            Dictionary<int, string> images = new Dictionary<int, string>();
            List<int> order = new List<int>();
            Stopwatch watch = Stopwatch.StartNew();
            bool empty = false;
            try
            {
                while (true)
                {
                    foreach (int pid in ProcessIds())
                    {
                        if (handles.ContainsKey(pid)) continue;
                        IntPtr h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION | SYNCHRONIZE, false, pid);
                        if (h == IntPtr.Zero) continue;
                        handles[pid] = h;
                        order.Add(pid);
                        StringBuilder name = new StringBuilder(1024);
                        int length = name.Capacity;
                        images[pid] = QueryFullProcessImageNameW(h, 0, name, ref length) ? name.ToString() : "?";
                    }
                    if (ActiveProcesses == 0) { empty = true; break; }
                    if (watch.ElapsedMilliseconds > milliseconds) break;
                    Thread.Sleep(10);
                }
                System.Globalization.CultureInfo inv = System.Globalization.CultureInfo.InvariantCulture;
                foreach (int pid in order)
                {
                    TrackedProcess t = new TrackedProcess();
                    t.Image = System.IO.Path.GetFileName(images[pid]);
                    t.Pid = pid;
                    uint code;
                    string exit;
                    if (!GetExitCodeProcess(handles[pid], out code)) exit = "exit code unknown";
                    else if (code == STILL_ACTIVE && WaitForSingleObject(handles[pid], 0) != WAIT_OBJECT_0) exit = "still running";
                    else
                    {
                        t.Exited = true;
                        t.ExitCode = unchecked((int)code);
                        exit = "exit code " + t.ExitCode;
                        long created, exited, kernelTime, userTime;
                        if (GetProcessTimes(handles[pid], out created, out exited, out kernelTime, out userTime) && exited >= created)
                        {
                            t.StartSeconds = (created - StartFileTime) / 1e7;
                            t.RunSeconds = (exited - created) / 1e7;
                            exit += ", started +" + t.StartSeconds.ToString("0.00", inv) + " s, ran " + t.RunSeconds.ToString("0.00", inv) + " s";
                        }
                    }
                    tracked.Add(t);
                    report.Add(t.Image + " PID " + pid + " " + exit);
                }
                return empty;
            }
            finally
            {
                foreach (IntPtr h in handles.Values) CloseHandle(h);
            }
        }

        /// Ends every process still inside this job (only processes this test started and their children).
        public void TerminateJob() { if (!TerminateJobObject(job, 1)) throw new Win32Exception(Marshal.GetLastWin32Error(), "TerminateJobObject failed"); }

        public void Dispose()
        {
            if (process != IntPtr.Zero) { CloseHandle(process); process = IntPtr.Zero; }
            if (job != IntPtr.Zero) { CloseHandle(job); job = IntPtr.Zero; }
        }
    }

    /// Asks the Restart Manager which processes use a file. The Tauri NSIS uninstaller runs the same query on the app's
    /// exe before it deletes anything (process.nsh, CheckIfAppIsRunning) and, in silent mode, aborts without removing
    /// anything when it cannot close one of those processes.
    public static class FileUsers
    {
        [StructLayout(LayoutKind.Sequential)]
        private struct RM_UNIQUE_PROCESS { public int dwProcessId; public uint StartTimeLow; public uint StartTimeHigh; }

        [StructLayout(LayoutKind.Sequential, CharSet = CharSet.Unicode)]
        private struct RM_PROCESS_INFO
        {
            public RM_UNIQUE_PROCESS Process;
            [MarshalAs(UnmanagedType.ByValTStr, SizeConst = 256)] public string strAppName;
            [MarshalAs(UnmanagedType.ByValTStr, SizeConst = 64)] public string strServiceShortName;
            public int ApplicationType;
            public uint AppStatus;
            public uint TSSessionId;
            [MarshalAs(UnmanagedType.Bool)] public bool bRestartable;
        }

        [DllImport("rstrtmgr.dll", CharSet = CharSet.Unicode)]
        private static extern int RmStartSession(out uint sessionHandle, int sessionFlags, StringBuilder sessionKey);
        [DllImport("rstrtmgr.dll")]
        private static extern int RmEndSession(uint sessionHandle);
        [DllImport("rstrtmgr.dll", CharSet = CharSet.Unicode)]
        private static extern int RmRegisterResources(uint sessionHandle, uint fileCount, string[] fileNames, uint applicationCount, IntPtr applications, uint serviceCount, IntPtr serviceNames);
        [DllImport("rstrtmgr.dll")]
        private static extern int RmGetList(uint sessionHandle, out uint procInfoNeeded, ref uint procInfo, [In, Out] RM_PROCESS_INFO[] affectedApps, out uint rebootReasons);

        private const int ERROR_MORE_DATA = 234;

        /// Reboot reasons of the last Describe call (1 = permission denied, 2 = session mismatch, 4/8 = critical).
        public static uint LastRebootReasons { get; private set; }

        /// One line per process that uses the file ("PID n image 'Restart Manager name' type=t session=s");
        /// an empty array when no process uses it.
        public static string[] Describe(string path)
        {
            LastRebootReasons = 0;
            uint session;
            StringBuilder key = new StringBuilder(64);
            int rc = RmStartSession(out session, 0, key);
            if (rc != 0) throw new Win32Exception(rc, "RmStartSession failed");
            try
            {
                rc = RmRegisterResources(session, 1, new string[] { path }, 0, IntPtr.Zero, 0, IntPtr.Zero);
                if (rc != 0) throw new Win32Exception(rc, "RmRegisterResources failed");
                uint needed;
                uint count = 0;
                uint reasons;
                RM_PROCESS_INFO[] infos = new RM_PROCESS_INFO[0];
                rc = RmGetList(session, out needed, ref count, null, out reasons);
                for (int attempt = 0; rc == ERROR_MORE_DATA && attempt < 5; attempt++)
                {
                    infos = new RM_PROCESS_INFO[needed];
                    count = needed;
                    rc = RmGetList(session, out needed, ref count, infos, out reasons);
                }
                if (rc != 0) throw new Win32Exception(rc, "RmGetList failed");
                LastRebootReasons = reasons;
                List<string> lines = new List<string>();
                for (int i = 0; i < count && i < infos.Length; i++)
                {
                    int pid = infos[i].Process.dwProcessId;
                    string image;
                    try { using (Process p = Process.GetProcessById(pid)) { image = p.ProcessName + ".exe"; } }
                    catch (ArgumentException) { image = "(not in the process list)"; }
                    catch (InvalidOperationException) { image = "(exited)"; }
                    string service = string.IsNullOrEmpty(infos[i].strServiceShortName) ? "" : " service=" + infos[i].strServiceShortName;
                    lines.Add("PID " + pid + " " + image + " '" + infos[i].strAppName + "'" + service + " type=" + infos[i].ApplicationType + " session=" + infos[i].TSSessionId);
                }
                return lines.ToArray();
            }
            finally
            {
                RmEndSession(session);
            }
        }
    }
}
'@

function Get-RegistryDefault([string]$Key, [string]$Name) {
    $item = Get-ItemProperty -LiteralPath $Key -Name $Name -ErrorAction SilentlyContinue
    if ($null -eq $item) { return $null }
    return [string]$item.$Name
}

function Find-UninstallEntries([string]$DisplayName) {
    $roots = @(
        'HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall',
        'HKLM:\Software\Microsoft\Windows\CurrentVersion\Uninstall',
        'HKLM:\Software\WOW6432Node\Microsoft\Windows\CurrentVersion\Uninstall'
    )
    $found = @()
    foreach ($root in $roots) {
        if (-not (Test-Path -LiteralPath $root)) { continue }
        foreach ($key in @(Get-ChildItem -LiteralPath $root -ErrorAction SilentlyContinue)) {
            $name = Get-RegistryDefault $key.PSPath 'DisplayName'
            if ($name -eq $DisplayName) { $found += $key.Name }
        }
    }
    return $found
}

function Remove-OwnedFolder([string]$Path, [string]$Why) {
    # Deletes a folder this test created (callers check the BEFORE state); refuses drive roots and short paths.
    if (-not (Test-Path -LiteralPath $Path)) { return $true }
    $full = [System.IO.Path]::GetFullPath($Path).TrimEnd('\')
    if ($full.Length -lt 8 -or $full -eq [System.IO.Path]::GetPathRoot($full).TrimEnd('\')) { throw "refusing to delete suspicious path '$full'" }
    $files = @(Get-ChildItem -LiteralPath $full -Recurse -File -Force -ErrorAction SilentlyContinue).Count
    # An antivirus or the search indexer may still hold a file the app just closed: retry for up to ~16 s.
    for ($attempt = 1; $attempt -le 8 -and (Test-Path -LiteralPath $full); $attempt++) {
        if ($attempt -gt 1) { Start-Sleep -Seconds 2 }
        Remove-Item -LiteralPath $full -Recurse -Force -ErrorAction SilentlyContinue
    }
    $gone = -not (Test-Path -LiteralPath $full)
    if ($gone) { Write-Step "removed $Why ($files files): $full" } else { Write-Step "WARNING: could not remove $Why : $full" }
    return $gone
}

function Format-Seconds([datetime]$Since) {
    return [math]::Round(((Get-Date) - $Since).TotalSeconds, 1).ToString([System.Globalization.CultureInfo]::InvariantCulture)
}

function Set-HookTrace([string]$Step) {
    # Points IRONMEMO_NSIS_HOOK_LOG at a fresh file for the next setup or uninstaller run. A process copies the
    # environment when it starts, so Reset-HookTrace right after the start keeps the variable away from the app.
    $path = Join-Path $workDir "nsis-hook-$Step.log"
    Remove-Item -LiteralPath $path -Force -ErrorAction SilentlyContinue
    [Environment]::SetEnvironmentVariable('IRONMEMO_NSIS_HOOK_LOG', $path, 'Process')
    return $path
}

function Reset-HookTrace { [Environment]::SetEnvironmentVariable('IRONMEMO_NSIS_HOOK_LOG', $script:savedHookTrace, 'Process') }

function Read-HookTrace([string]$Path) {
    # The trace of one run, one object per line: Ms = milliseconds since its first line, Text = the line after the tick.
    $entries = @()
    if (-not $Path -or -not (Test-Path -LiteralPath $Path)) { return $entries }
    $first = $null
    foreach ($line in @(Get-Content -LiteralPath $Path)) {
        if ($line -notmatch '^(\d+) (.+)$') { continue }
        $tick = [long]$Matches[1]
        if ($null -eq $first) { $first = $tick }
        $entries += [pscustomobject]@{ Ms = $tick - $first; Text = $Matches[2] }
    }
    return $entries
}

function Write-HookTrace([string]$Step, $Entries) {
    $all = @($Entries)
    if ($all.Count -eq 0) { Write-Step ('{0,-12}: hook trace: no line (the hook did not run; is packaging/nsis/installer-hooks.nsh in this installer?)' -f $Step); return }
    foreach ($e in $all) { Write-Step ('{0,-12}: hook trace +{1} ms: {2}' -f $Step, $e.Ms, $e.Text) }
}

function Get-HookVerdict($Entries, $Decider) {
    # Reads one hook check from the trace of one run. $Decider is the process whose exit code is the result: the
    # uninstaller copy Un.exe, or the setup run over the installed copy. "The hook waited the reader out": a check found
    # the exe used only by processes this account may not close (RmGetList 0, users > 0, reboot reasons exactly 1), a
    # later check found it free, the hook let the stock check run and the process exited with 0; the stock check alone
    # aborts in that state (D22). "Not exercised": the first check found the exe free, or there was no exe.
    $all = @($Entries)
    if ($all.Count -eq 0) { return 'no trace, the hook did not run' }
    $name = 'the process'
    $exit = 'exit code unknown'
    $ok = $false
    if ($null -ne $Decider) {
        $name = $Decider.Image
        if ($Decider.Exited) { $exit = "exit code $($Decider.ExitCode)"; $ok = ($Decider.ExitCode -eq 0) }
    }
    if (@($all | Where-Object { $_.Text -like '* does not exist, nothing to wait for' }).Count -gt 0) { return "not exercised, the exe did not exist ($name $exit)" }
    $readers = @($all | Where-Object { $_.Text -match ' check \d+: RmGetList 0, users [1-9]\d*, reboot reasons 1(,|$)' })
    $done = @($all | Where-Object { $_.Text -match ' done after \d+ pauses: ' }) | Select-Object -Last 1
    if ($null -eq $done) { return "the trace has no decision line ($name $exit)" }
    [void]($done.Text -match ' done after (\d+) pauses: (.+)$')
    $pauses = [int]$Matches[1]
    $decision = $Matches[2]
    if ($readers.Count -gt 0 -and $decision -like 'free*') {
        $who = '?'
        if ($readers[0].Text -match 'first user (.+)$') { $who = $Matches[1] }
        $facts = 'waited {0} ms ({1} pauses) while {2} used the exe, then it was free; {3} {4}' -f $done.Ms, $pauses, $who, $name, $exit
        if ($ok) { return "the hook waited the reader out: $facts" }
        return "the hook waited, but the run failed: $facts"
    }
    if ($pauses -eq 0 -and $decision -like 'free*') { return "not exercised, the exe was free at the hook's first check ($name $exit)" }
    return "the hook left it to the stock check: $decision, after $pauses pauses ($name $exit)"
}

function Wait-Until([scriptblock]$Condition, [int]$Seconds) {
    $deadline = (Get-Date).AddSeconds($Seconds)
    while ((Get-Date) -lt $deadline) {
        if (& $Condition) { return $true }
        Start-Sleep -Milliseconds 250
    }
    return [bool](& $Condition)
}

$failures = New-Object System.Collections.Generic.List[string]
$aborted = $false
$created = @{}
$installer = $null
$app = $null
$uninstaller = $null
$installDirToCheck = $null
$savedEnv = @{}
$script:savedHookTrace = [Environment]::GetEnvironmentVariable('IRONMEMO_NSIS_HOOK_LOG', 'Process')
$startedAt = Get-Date
# Assigned in the try block; initialised here so the cleanup can run under StrictMode after an early failure.
$before = @{ manuKey = $true; appLocalData = $true }
$schemeKeys = @()
$workDir = $null
$uninstKey = $null
$manuKey = $null
$manuProductKey = $null
$runKey = $null
$desktopLnk = $null
$startLnk = $null
$appLocalData = $null
$productName = $null
$reinstallCode = $null
$reinstallVerdict = $null
$uninstallVerdict = $null
$installTrace = $null
$reinstallTrace = $null
$uninstallTrace = $null
$testMarker = $null
$testMarkerCreated = $false

try {
    $repoRoot = (Resolve-Path -LiteralPath (Join-Path $PSScriptRoot '..\..')).Path
    $config = Get-Content -LiteralPath (Join-Path $repoRoot 'src-tauri\tauri.conf.json') -Raw -Encoding UTF8 | ConvertFrom-Json
    $productName = [string]$config.productName
    $identifier = [string]$config.identifier
    $publisher = [string]$config.bundle.publisher
    $mainBinary = 'ironmemo-recorder'
    $mainProp = $config.PSObject.Properties['mainBinaryName']
    if ($mainProp -and $mainProp.Value) { $mainBinary = [string]$mainProp.Value }
    $schemes = @()
    $plugins = $config.PSObject.Properties['plugins']
    if ($plugins -and $plugins.Value.PSObject.Properties['deep-link']) { $schemes = @($plugins.Value.'deep-link'.desktop.schemes) }
    if (-not $productName -or -not $identifier -or -not $publisher) { throw 'tauri.conf.json lacks productName, identifier or bundle.publisher' }

    if (-not $Setup) {
        $nsisDir = Join-Path $repoRoot 'target\release\bundle\nsis'
        if (-not (Test-Path -LiteralPath $nsisDir)) { throw "$nsisDir does not exist; build first with 'npm run tauri build'" }
        $newest = Get-ChildItem -LiteralPath $nsisDir -Filter '*-setup.exe' -File | Sort-Object LastWriteTime -Descending | Select-Object -First 1
        if (-not $newest) { throw "no *-setup.exe in $nsisDir; build first with 'npm run tauri build'" }
        $Setup = $newest.FullName
    }
    $Setup = (Resolve-Path -LiteralPath $Setup).Path
    $setupItem = Get-Item -LiteralPath $Setup
    Write-Step "setup       : $Setup ($($setupItem.Length) bytes, SHA256 $((Get-FileHash -LiteralPath $Setup -Algorithm SHA256).Hash))"

    $DataDir = [System.IO.Path]::GetFullPath($DataDir).TrimEnd('\')
    $workDir = Join-Path (Split-Path -Parent $DataDir) 'silent-install-work'
    $installDir = Join-Path $env:LOCALAPPDATA $productName
    $uninstKey = "HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall\$productName"
    $manuKey = "HKCU:\Software\$publisher"
    $manuProductKey = "$manuKey\$productName"
    $runKey = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Run'
    $desktopLnk = Join-Path ([Environment]::GetFolderPath('Desktop')) "$productName.lnk"
    $startLnk = Join-Path ([Environment]::GetFolderPath('Programs')) "$productName.lnk"
    $appLocalData = Join-Path $env:LOCALAPPDATA $identifier
    $schemeKeys = @($schemes | ForEach-Object { "HKCU:\Software\Classes\$_" })

    # ---- BEFORE: abort without touching anything if an installation (or part of one) is present ----
    $blockers = @()
    if (Test-Path -LiteralPath $installDir) { $blockers += "install folder exists: $installDir" }
    if (Test-Path -LiteralPath $uninstKey) { $blockers += "uninstall key exists: $uninstKey" }
    foreach ($entry in @(Find-UninstallEntries $productName)) { $blockers += "uninstall entry with DisplayName '$productName': $entry" }
    if (Test-Path -LiteralPath $manuProductKey) { $blockers += "installer key exists (previous install location): $manuProductKey" }
    foreach ($k in $schemeKeys) { if (Test-Path -LiteralPath $k) { $blockers += "deep-link scheme already registered: $k" } }
    if (Test-Path -LiteralPath $desktopLnk) { $blockers += "desktop shortcut exists: $desktopLnk" }
    if (Test-Path -LiteralPath $startLnk) { $blockers += "Start menu shortcut '$productName.lnk' exists" }
    if ($null -ne (Get-RegistryDefault $runKey $productName)) { $blockers += "autostart value '$productName' exists under $runKey (the uninstaller deletes it by name)" }
    # tauri-plugin-single-instance: while any copy runs, the installed copy would hand over to it and exit at once.
    foreach ($p in @(Get-CimInstance -ClassName Win32_Process -Filter "Name='$mainBinary.exe'" -ErrorAction SilentlyContinue)) {
        $blockers += "a copy of the app is running (PID $($p.ProcessId), $($p.ExecutablePath)); its single-instance guard would make the installed copy exit at once"
    }
    if ($blockers.Count -gt 0) {
        $aborted = $true
        throw ("an existing IronMemo Recorder installation or part of one was found; nothing was changed:`n  - " + ($blockers -join "`n  - "))
    }
    $before = @{
        manuKey      = Test-Path -LiteralPath $manuKey
        appLocalData = Test-Path -LiteralPath $appLocalData
        dataDir      = Test-Path -LiteralPath $DataDir
        workDir      = Test-Path -LiteralPath $workDir
    }
    Write-Step ("before      : no installation; {0} exists={1}; {2} exists={3}" -f $manuKey, $before.manuKey, $appLocalData, $before.appLocalData)

    foreach ($dir in @($DataDir, $workDir)) {
        if (-not (Test-Path -LiteralPath $dir)) { New-Item -ItemType Directory -Path $dir | Out-Null; $created[$dir] = $true }
    }
    # The installer, its uninstaller copy and Add-Type use TEMP: keep all of it in the work folder.
    $tempDir = Join-Path $workDir 'tmp'
    New-Item -ItemType Directory -Force -Path $tempDir | Out-Null
    foreach ($name in @('TEMP', 'TMP')) { $savedEnv[$name] = [Environment]::GetEnvironmentVariable($name, 'Process'); [Environment]::SetEnvironmentVariable($name, $tempDir, 'Process') }
    Add-Type -TypeDefinition $jobSource -Language CSharp

    # ---- install ----
    $t0 = Get-Date
    $installTrace = Set-HookTrace 'install'
    try { $installer = [IronMemoPackagingTests.JobProcess]::Start($Setup, '/S', $workDir) } finally { Reset-HookTrace }
    Write-Step "install     : started '$($setupItem.Name) /S' as PID $($installer.Id) in a job object"
    if (-not $installer.WaitForJobEmpty($TimeoutSeconds * 1000)) { throw "installer still running after $TimeoutSeconds s" }
    $installCode = $installer.ExitCode
    Write-Step "install     : exit code $installCode after $(Format-Seconds $t0) s"
    $installDirToCheck = $installDir
    $installHook = @(Read-HookTrace $installTrace)
    Write-HookTrace 'install' $installHook
    if ($installHook.Count -eq 0) { $failures.Add('the installer left no hook trace (NSIS_HOOK_PREINSTALL did not run: packaging/nsis/installer-hooks.nsh missing from this build?)') }
    if ($installCode -ne 0) { throw "installer exit code $installCode" }

    if (-not (Test-Path -LiteralPath $uninstKey)) { throw "uninstall key missing after install: $uninstKey" }
    $location = Get-RegistryDefault $uninstKey 'InstallLocation'
    if ($location) { $location = $location.Trim('"').TrimEnd('\') } else { $location = $installDir }
    if (-not [string]::Equals($location, $installDir, [System.StringComparison]::OrdinalIgnoreCase)) {
        $failures.Add("InstallLocation '$location' differs from the per-user default '$installDir'")
        $installDirToCheck = $location
    }
    $installedExe = Join-Path $location "$mainBinary.exe"
    $uninstallExe = Join-Path $location 'uninstall.exe'
    if (-not (Test-Path -LiteralPath $installedExe)) { throw "installed exe missing: $installedExe" }
    if (-not (Test-Path -LiteralPath $uninstallExe)) { throw "uninstaller missing: $uninstallExe" }
    Write-Step ("installed   : {0} ({1} bytes), DisplayVersion {2}, Publisher {3}" -f $installedExe, (Get-Item -LiteralPath $installedExe).Length, (Get-RegistryDefault $uninstKey 'DisplayVersion'), (Get-RegistryDefault $uninstKey 'Publisher'))
    foreach ($k in $schemeKeys) {
        $command = Get-RegistryDefault "$k\shell\open\command" '(default)'
        if (-not $command -or $command.IndexOf($installedExe, [System.StringComparison]::OrdinalIgnoreCase) -lt 0) { $failures.Add("deep-link command under $k does not point at the installed exe") }
        else { Write-Step "deep link   : $k -> $command" }
    }
    # Icons Explorer shows (D82): the setup, the installed uninstaller and the installed app carry the IronMemo icon.
    . (Join-Path $PSScriptRoot 'brand-icon.ps1')
    $iconFiles = [ordered]@{ setup = $Setup; uninstaller = $uninstallExe; app = $installedExe }
    $iconCounts = @()
    foreach ($kind in @($iconFiles.Keys)) {
        $blue = Get-BrandBluePixels -Path $iconFiles[$kind]
        $iconCounts += "$kind $blue"
        if ($blue -lt $BrandIconMinBluePixels) {
            $failures.Add("the $kind ($($iconFiles[$kind])) does not show the IronMemo icon: $blue IronMemo-blue pixels of 1024, at least $BrandIconMinBluePixels needed")
        }
    }
    Write-Step ("icons       : IronMemo-blue pixels of 1024: {0} (at least {1} each)" -f ($iconCounts -join ', '), $BrandIconMinBluePixels)

    # ---- launch with the test data folder, check the saved PID after AliveSeconds ----
    # The installed release build takes IRONMEMO_DATA_DIR only in the explicit test mode (founder answer 35 A):
    # IRONMEMO_TEST_MODE=1 and the marker file .ironmemo-test-data already in that folder.
    $testMarker = Join-Path $DataDir '.ironmemo-test-data'
    if (-not (Test-Path -LiteralPath $testMarker)) {
        Set-Content -LiteralPath $testMarker -Value 'IronMemo test data folder (packaging/tests/silent-install-test.ps1): a release build uses it only with IRONMEMO_TEST_MODE=1' -Encoding ASCII
        $testMarkerCreated = $true
    }
    if (-not (Test-Path -LiteralPath $testMarker -PathType Leaf)) { throw "$testMarker is not a file: the installed release build would ignore IRONMEMO_DATA_DIR and use the real profile" }
    $appEnv = @{ IRONMEMO_DATA_DIR = $DataDir; WEBVIEW2_USER_DATA_FOLDER = (Join-Path $DataDir 'webview2'); IRONMEMO_TEST_MODE = '1' }
    foreach ($name in $appEnv.Keys) { $savedEnv[$name] = [Environment]::GetEnvironmentVariable($name, 'Process'); [Environment]::SetEnvironmentVariable($name, $appEnv[$name], 'Process') }
    try {
        $app = [IronMemoPackagingTests.JobProcess]::Start($installedExe, '', $DataDir)
    } finally {
        foreach ($name in $appEnv.Keys) { [Environment]::SetEnvironmentVariable($name, $savedEnv[$name], 'Process') }
    }
    $appPid = $app.Id
    Write-Step "launch      : PID $appPid with IRONMEMO_DATA_DIR=$DataDir in the test mode (IRONMEMO_TEST_MODE=1, $testMarker)"
    if ($app.WaitForExit($AliveSeconds * 1000)) { throw ("app PID {0} exited within {1} s (exit code {2})" -f $appPid, $AliveSeconds, $app.ExitCode) }
    $live = Get-Process -Id $appPid -ErrorAction SilentlyContinue
    if (-not $live) { throw "PID $appPid not found after $AliveSeconds s" }
    $livePath = $null
    try { $livePath = $live.Path } catch { $livePath = $null }
    if ($livePath -and -not [string]::Equals($livePath, $installedExe, [System.StringComparison]::OrdinalIgnoreCase)) { throw "PID $appPid runs '$livePath', not the installed exe" }
    Write-Step ("alive       : PID {0} alive after {1} s, {2} process(es) in its job, working set {3} bytes" -f $appPid, $AliveSeconds, $app.ActiveProcesses, $live.WorkingSet64)
    # Positive control for the Restart Manager probe used before the uninstall: the running app must be listed.
    $held = @([IronMemoPackagingTests.FileUsers]::Describe($installedExe))
    if (@($held | Where-Object { $_ -like "PID $appPid *" }).Count -ne 1) { throw ("the Restart Manager probe does not list the running app PID {0} as a user of {1} (got: {2})" -f $appPid, $installedExe, ($held -join '; ')) }
    Write-Step ("in use      : while the app runs: {0} (probe control)" -f ($held -join '; '))

    # ---- stop by the saved handle only ----
    $app.Kill()
    if (-not $app.WaitForExit(10000)) { throw "PID $appPid did not exit after TerminateProcess" }
    Write-Step "stop        : PID $appPid terminated through its saved process handle (exit code $($app.ExitCode))"
    if (-not $app.WaitForJobEmpty(20000)) {
        Write-Step "stop        : $($app.ActiveProcesses) child process(es) of PID $appPid still running after 20 s; terminating the test's job object"
        $app.TerminateJob()
        if (-not $app.WaitForJobEmpty(10000)) { throw 'child processes of the app survived TerminateJobObject' }
    } else {
        Write-Step 'stop        : no child process of the app left'
    }

    # ---- the installed exe must be free before the uninstaller runs (unless -NoFreeExeWait) ----
    # The stock Tauri uninstaller asks the Restart Manager which processes use the exe and, in silent mode, aborts
    # without removing anything when it cannot close one of them (process.nsh, CheckIfAppIsRunning). Record who uses it,
    # close this test's own handles (nothing holds a handle to a closed app in real use), then wait until the exe has
    # been free for ten checks in a row (5 s; people uninstall long after they closed the app).
    $held = @([IronMemoPackagingTests.FileUsers]::Describe($installedExe))
    if ($held.Count -gt 0) { Write-Step ("in use      : while the test still holds the app's handles: {0} (reboot reasons 0x{1:X})" -f ($held -join '; '), [IronMemoPackagingTests.FileUsers]::LastRebootReasons) }
    $app.Dispose(); $app = $null
    $installer.Dispose(); $installer = $null
    $t2 = Get-Date
    if ($StartDelayMs -gt 0 -and ($NoFreeExeWait -or $ReinstallRightAfterStop)) {
        Start-Sleep -Milliseconds $StartDelayMs
        Write-Step "in use      : waited $StartDelayMs ms (-StartDelayMs) before the next setup or uninstaller run"
    }
    if ($ReinstallRightAfterStop) {
        # Hook check for Section Install (NSIS_HOOK_PREINSTALL; an update or reinstall over the installed copy): run the
        # same setup again right after the app has stopped; its hook trace shows whether a process of another account
        # used the exe at the hook's check (the state in which the stock check alone aborts the installer).
        $t3 = Get-Date
        $reinstaller = $null
        try {
            $reinstallTrace = Set-HookTrace 'reinstall'
            try { $reinstaller = [IronMemoPackagingTests.JobProcess]::Start($Setup, '/S', $workDir) } finally { Reset-HookTrace }
            Write-Step "reinstall   : started '$($setupItem.Name) /S' over the installed copy as PID $($reinstaller.Id) in a job object"
            $reinstallStages = New-Object 'System.Collections.Generic.List[string]'
            if (-not $reinstaller.WaitForJobEmptyTracking($TimeoutSeconds * 1000, $reinstallStages)) { throw "reinstaller still running after $TimeoutSeconds s" }
            $reinstallCode = $reinstaller.ExitCode
            Write-Step "reinstall   : exit code $reinstallCode, job empty after $(Format-Seconds $t3) s"
            foreach ($stage in $reinstallStages) { Write-Step "reinstall   : process $stage" }
            $reinstallHook = @(Read-HookTrace $reinstallTrace)
            Write-HookTrace 'reinstall' $reinstallHook
            if ($reinstallHook.Count -eq 0) { $failures.Add('the setup run over the installed copy left no hook trace') }
            $reinstallVerdict = Get-HookVerdict $reinstallHook ($reinstaller.Tracked | Select-Object -First 1)
        } finally {
            if ($null -ne $reinstaller) { $reinstaller.Dispose() }
        }
        if ($reinstallCode -ne 0) { $failures.Add("reinstaller exit code $reinstallCode (NSIS: 2 = aborted by the script)") }
        if (-not (Test-Path -LiteralPath $installedExe)) { throw "installed exe missing after the reinstall: $installedExe" }
        $t2 = Get-Date
    }
    if ($NoFreeExeWait) {
        # Hook check for Section Uninstall (NSIS_HOOK_PREUNINSTALL): no wait for a free exe; the uninstaller starts right
        # away and its hook trace shows what the hook found (see the uninstall step).
        Write-Step "in use      : free-exe wait skipped (-NoFreeExeWait); the uninstaller starts $(Format-Seconds $t2) s after the test closed its handles"
    } else {
        $seen = [ordered]@{}
        $quiet = 0
        while ($quiet -lt 10) {
            $held = @([IronMemoPackagingTests.FileUsers]::Describe($installedExe))
            if ($held.Count -eq 0) { $quiet++ } else { $quiet = 0; foreach ($h in $held) { $seen[$h] = [IronMemoPackagingTests.FileUsers]::LastRebootReasons } }
            if ($quiet -lt 10) {
                if (((Get-Date) - $t2).TotalSeconds -gt 60) { throw ("the installed exe is still in use after 60 s: {0}" -f ($held -join '; ')) }
                Start-Sleep -Milliseconds 500
            }
        }
        if ($seen.Count -gt 0) { Write-Step ("in use      : after closing the test's handles: {0}; free for 5 s after {1} s" -f (@($seen.Keys | ForEach-Object { '{0} (reboot reasons 0x{1:X})' -f $_, $seen[$_] }) -join '; '), (Format-Seconds $t2)) }
        else { Write-Step "in use      : no process uses the installed exe (Restart Manager, 10 checks in $(Format-Seconds $t2) s)" }
    }

    # ---- silent uninstall ----
    $t1 = Get-Date
    $uninstallTrace = Set-HookTrace 'uninstall'
    try { $uninstaller = [IronMemoPackagingTests.JobProcess]::Start($uninstallExe, '/S', $workDir) } finally { Reset-HookTrace }
    Write-Step "uninstall   : started 'uninstall.exe /S' as PID $($uninstaller.Id) in a job object"
    $stages = New-Object 'System.Collections.Generic.List[string]'
    if (-not $uninstaller.WaitForJobEmptyTracking($TimeoutSeconds * 1000, $stages)) { throw "uninstaller still running after $TimeoutSeconds s" }
    Write-Step "uninstall   : exit code $($uninstaller.ExitCode), job empty after $(Format-Seconds $t1) s"
    if ($uninstaller.ExitCode -ne 0) { $failures.Add("uninstaller exit code $($uninstaller.ExitCode)") }
    foreach ($stage in $stages) {
        Write-Step "uninstall   : process $stage"
        if ($stage -notmatch ' exit code 0(,|$)') { $failures.Add("uninstaller process $stage (NSIS exit codes: 0 done, 1 cancelled, 2 aborted by the script)") }
    }
    $uninstallHook = @(Read-HookTrace $uninstallTrace)
    Write-HookTrace 'uninstall' $uninstallHook
    if ($uninstallHook.Count -eq 0) { $failures.Add('the uninstaller left no hook trace (NSIS_HOOK_PREUNINSTALL did not run: packaging/nsis/installer-hooks.nsh missing from this build?)') }
    if ($NoFreeExeWait) { $uninstallVerdict = Get-HookVerdict $uninstallHook (@($uninstaller.Tracked | Where-Object { $_.Image -ieq 'Un.exe' }) | Select-Object -Last 1) }

    $dirGone = Wait-Until { -not (Test-Path -LiteralPath $installDirToCheck) } 15
    if ($dirGone) { Write-Step "verify      : install folder removed ($installDirToCheck)" } else { $failures.Add("install folder still exists after uninstall: $installDirToCheck") }
    if (Test-Path -LiteralPath $uninstKey) { $failures.Add("uninstall key still exists: $uninstKey") } else { Write-Step "verify      : uninstall key removed ($uninstKey)" }
    foreach ($k in $schemeKeys) { if (Test-Path -LiteralPath $k) { $failures.Add("deep-link scheme key still exists: $k") } else { Write-Step "verify      : deep-link scheme key removed ($k)" } }
    if (Test-Path -LiteralPath $desktopLnk) { $failures.Add("desktop shortcut still exists: $desktopLnk") }
    if (Test-Path -LiteralPath $startLnk) { $failures.Add("Start menu shortcut '$productName.lnk' still exists") }
    if (-not (Test-Path -LiteralPath $desktopLnk) -and -not (Test-Path -LiteralPath $startLnk)) { Write-Step 'verify      : desktop and Start menu shortcuts removed' }
    if (-not $dirGone -and (Test-Path -LiteralPath $installedExe)) {
        $held = @([IronMemoPackagingTests.FileUsers]::Describe($installedExe))
        Write-Step ("in use      : after the uninstaller: {0}" -f $(if ($held.Count -gt 0) { $held -join '; ' } else { 'no process (Restart Manager)' }))
    }
    if ($ReinstallRightAfterStop) { Write-Step "hook check  : install hook ('$($setupItem.Name) /S' over the installed copy): $reinstallVerdict" }
    if ($NoFreeExeWait) { Write-Step "hook check  : uninstall hook ('uninstall.exe /S'): $uninstallVerdict" }
} catch {
    $failures.Add($_.Exception.Message)
    Write-Step ('error       : {0} (script line {1})' -f $_.Exception.Message, $_.InvocationInfo.ScriptLineNumber)
} finally {
  if (-not $aborted) {
    # Stop anything this test started that is still alive (handles and jobs only).
    foreach ($jp in @($app, $installer, $uninstaller)) {
        if ($null -eq $jp) { continue }
        try {
            if ($jp.ActiveProcesses -gt 0) { Write-Step "cleanup     : terminating job of PID $($jp.Id) ($($jp.ActiveProcesses) process(es))"; $jp.TerminateJob(); [void]$jp.WaitForJobEmpty(10000) }
        } catch { Write-Step "WARNING: $($_.Exception.Message)" }
    }
    # If the uninstall step did not run or failed, uninstall the copy this test installed (and nothing else).
    if ($installDirToCheck -and (Test-Path -LiteralPath $uninstKey) -and (Test-Path -LiteralPath (Join-Path $installDirToCheck 'uninstall.exe'))) {
        $registered = Get-RegistryDefault $uninstKey 'InstallLocation'
        if ($registered -and [string]::Equals($registered.Trim('"').TrimEnd('\'), $installDirToCheck, [System.StringComparison]::OrdinalIgnoreCase)) {
            Write-Step 'cleanup     : running the uninstaller of the copy this test installed'
            try {
                $retry = [IronMemoPackagingTests.JobProcess]::Start((Join-Path $installDirToCheck 'uninstall.exe'), '/S', $workDir)
                $retryStages = New-Object 'System.Collections.Generic.List[string]'
                [void]$retry.WaitForJobEmptyTracking($TimeoutSeconds * 1000, $retryStages)
                Write-Step "cleanup     : uninstaller processes: $($retryStages -join '; ')"
                $retry.Dispose()
            } catch { Write-Step "WARNING: cleanup uninstall failed: $($_.Exception.Message)" }
        }
    }
    if ($installDirToCheck -and (Test-Path -LiteralPath $installDirToCheck)) { [void](Remove-OwnedFolder $installDirToCheck 'install folder created by this test') }
    foreach ($k in @($schemeKeys | Where-Object { $_ })) {
        if ($installDirToCheck -and (Test-Path -LiteralPath $k)) { Remove-Item -LiteralPath $k -Recurse -Force -ErrorAction SilentlyContinue; Write-Step "cleanup     : removed $k" }
    }
    # Kept by the NSIS uninstaller unless /DELETEAPPDATA: the remembered install folder and installer language.
    if ($installDirToCheck -and (Test-Path -LiteralPath $manuProductKey)) {
        Remove-Item -LiteralPath $manuProductKey -Recurse -Force -ErrorAction SilentlyContinue
        if (Test-Path -LiteralPath $manuProductKey) { $failures.Add("could not remove $manuProductKey") } else { Write-Step "cleanup     : removed $manuProductKey (kept by the uninstaller by design, created by this test)" }
    }
    if ($installDirToCheck -and -not $before.manuKey -and (Test-Path -LiteralPath $manuKey)) {
        $publisherKey = Get-Item -LiteralPath $manuKey
        if ($publisherKey.SubKeyCount -eq 0 -and $publisherKey.ValueCount -eq 0) { Remove-Item -LiteralPath $manuKey -Force -ErrorAction SilentlyContinue; Write-Step "cleanup     : removed empty $manuKey" }
    }
    if ($installDirToCheck -and (Test-Path -LiteralPath $desktopLnk)) { Remove-Item -LiteralPath $desktopLnk -Force -ErrorAction SilentlyContinue }
    if ($installDirToCheck -and (Test-Path -LiteralPath $startLnk)) { Remove-Item -LiteralPath $startLnk -Force -ErrorAction SilentlyContinue }
    if ($installDirToCheck -and $null -ne (Get-RegistryDefault $runKey $productName)) { Remove-ItemProperty -LiteralPath $runKey -Name $productName -ErrorAction SilentlyContinue }
    if ($installDirToCheck -and -not $before.appLocalData -and (Test-Path -LiteralPath $appLocalData)) {
        $createdAt = (Get-Item -LiteralPath $appLocalData).CreationTime
        if ($createdAt -ge $startedAt.AddSeconds(-2)) { [void](Remove-OwnedFolder $appLocalData 'app data folder created by the launched app') }
        else { Write-Step "WARNING: $appLocalData appeared but predates this test; left in place" }
    } elseif ($installDirToCheck) {
        Write-Step "cleanup     : $appLocalData was not created by this run (exists before=$($before.appLocalData))"
    }
    foreach ($jp in @($app, $installer, $uninstaller)) { if ($null -ne $jp) { $jp.Dispose() } }
    foreach ($name in @('TEMP', 'TMP')) { if ($savedEnv.ContainsKey($name)) { [Environment]::SetEnvironmentVariable($name, $savedEnv[$name], 'Process') } }
    Reset-HookTrace
    if ($testMarkerCreated -and -not $created.ContainsKey($DataDir) -and (Test-Path -LiteralPath $testMarker -PathType Leaf)) {
        Remove-Item -LiteralPath $testMarker -Force -ErrorAction SilentlyContinue
        Write-Step "cleanup     : removed the test-mode marker $testMarker from the data folder that existed before the run"
    }
    foreach ($dir in @($workDir, $DataDir)) {
        if ($dir -and $created.ContainsKey($dir)) { if (-not (Remove-OwnedFolder $dir 'test folder')) { $failures.Add("could not remove test folder $dir") } }
    }
  }
}

if ($aborted) {
    Write-Final "SILENT INSTALL ABORTED: $($failures -join '; ')"
    exit 1
}
if ($failures.Count -gt 0) {
    Write-Final "SILENT INSTALL FAILED: $($failures -join '; ')"
    exit 1
}
Write-Final 'SILENT INSTALL OK'
exit 0
