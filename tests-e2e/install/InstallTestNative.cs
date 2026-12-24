// Native helpers for the install/launch tests in tests-e2e/install (loaded with Add-Type -Path by the .ps1 scripts).
// C# 5 only: Windows PowerShell 5.1 compiles this with the .NET Framework compiler.
//
// Every process these tests stop is stopped through a handle they opened or created themselves (TerminateProcess /
// TerminateJobObject), never by image name.
using System;
using System.Collections.Generic;
using System.ComponentModel;
using System.Diagnostics;
using System.Runtime.InteropServices;
using System.Text;
using System.Threading;

namespace IronMemoInstallTests
{
    internal static class Native
    {
        [StructLayout(LayoutKind.Sequential, CharSet = CharSet.Unicode)]
        internal struct STARTUPINFO
        {
            public int cb; public string lpReserved; public string lpDesktop; public string lpTitle;
            public int dwX; public int dwY; public int dwXSize; public int dwYSize;
            public int dwXCountChars; public int dwYCountChars; public int dwFillAttribute; public int dwFlags;
            public short wShowWindow; public short cbReserved2; public IntPtr lpReserved2;
            public IntPtr hStdInput; public IntPtr hStdOutput; public IntPtr hStdError;
        }

        [StructLayout(LayoutKind.Sequential)]
        internal struct PROCESS_INFORMATION { public IntPtr hProcess; public IntPtr hThread; public int dwProcessId; public int dwThreadId; }

        [StructLayout(LayoutKind.Sequential)]
        internal struct JOBOBJECT_BASIC_LIMIT_INFORMATION
        {
            public long PerProcessUserTimeLimit; public long PerJobUserTimeLimit; public uint LimitFlags;
            public UIntPtr MinimumWorkingSetSize; public UIntPtr MaximumWorkingSetSize; public uint ActiveProcessLimit;
            public UIntPtr Affinity; public uint PriorityClass; public uint SchedulingClass;
        }

        [StructLayout(LayoutKind.Sequential)]
        internal struct IO_COUNTERS
        {
            public ulong ReadOperationCount; public ulong WriteOperationCount; public ulong OtherOperationCount;
            public ulong ReadTransferCount; public ulong WriteTransferCount; public ulong OtherTransferCount;
        }

        [StructLayout(LayoutKind.Sequential)]
        internal struct JOBOBJECT_EXTENDED_LIMIT_INFORMATION
        {
            public JOBOBJECT_BASIC_LIMIT_INFORMATION BasicLimitInformation; public IO_COUNTERS IoInfo;
            public UIntPtr ProcessMemoryLimit; public UIntPtr JobMemoryLimit; public UIntPtr PeakProcessMemoryUsed; public UIntPtr PeakJobMemoryUsed;
        }

        [StructLayout(LayoutKind.Sequential)]
        internal struct JOBOBJECT_BASIC_ACCOUNTING_INFORMATION
        {
            public long TotalUserTime; public long TotalKernelTime; public long ThisPeriodTotalUserTime; public long ThisPeriodTotalKernelTime;
            public uint TotalPageFaultCount; public uint TotalProcesses; public uint ActiveProcesses; public uint TotalTerminatedProcesses;
        }

        [DllImport("kernel32.dll", SetLastError = true, CharSet = CharSet.Unicode)]
        internal static extern IntPtr CreateJobObjectW(IntPtr attributes, string name);
        [DllImport("kernel32.dll", SetLastError = true)]
        internal static extern bool SetInformationJobObject(IntPtr job, int infoClass, ref JOBOBJECT_EXTENDED_LIMIT_INFORMATION info, int length);
        [DllImport("kernel32.dll", SetLastError = true)]
        internal static extern bool QueryInformationJobObject(IntPtr job, int infoClass, out JOBOBJECT_BASIC_ACCOUNTING_INFORMATION info, int length, IntPtr returnLength);
        [DllImport("kernel32.dll", SetLastError = true)]
        internal static extern bool AssignProcessToJobObject(IntPtr job, IntPtr process);
        [DllImport("kernel32.dll", SetLastError = true)]
        internal static extern bool TerminateJobObject(IntPtr job, uint exitCode);
        [DllImport("kernel32.dll", SetLastError = true, CharSet = CharSet.Unicode)]
        internal static extern bool CreateProcessW(string applicationName, StringBuilder commandLine, IntPtr processAttributes,
            IntPtr threadAttributes, bool inheritHandles, uint creationFlags, IntPtr environment, string currentDirectory,
            ref STARTUPINFO startupInfo, out PROCESS_INFORMATION processInformation);
        [DllImport("kernel32.dll", SetLastError = true)]
        internal static extern uint ResumeThread(IntPtr thread);
        [DllImport("kernel32.dll", SetLastError = true)]
        internal static extern uint WaitForSingleObject(IntPtr handle, uint milliseconds);
        [DllImport("kernel32.dll", SetLastError = true)]
        internal static extern bool GetExitCodeProcess(IntPtr process, out uint exitCode);
        [DllImport("kernel32.dll", SetLastError = true)]
        internal static extern bool TerminateProcess(IntPtr process, uint exitCode);
        [DllImport("kernel32.dll", SetLastError = true)]
        internal static extern bool CloseHandle(IntPtr handle);
        [DllImport("kernel32.dll", SetLastError = true)]
        internal static extern IntPtr OpenProcess(uint access, bool inheritHandle, uint processId);
        [DllImport("kernel32.dll", SetLastError = true, CharSet = CharSet.Unicode)]
        internal static extern bool QueryFullProcessImageNameW(IntPtr process, uint flags, StringBuilder name, ref uint size);
        [DllImport("kernel32.dll", SetLastError = false, CharSet = CharSet.Unicode)]
        internal static extern int GetPackageFullName(IntPtr process, ref uint length, StringBuilder name);
        [DllImport("kernel32.dll", SetLastError = true)]
        internal static extern bool GetProcessTimes(IntPtr process, out long creation, out long exit, out long kernel, out long user);

        internal const uint CREATE_SUSPENDED = 0x00000004;
        internal const uint JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE = 0x00002000;
        internal const int JobObjectBasicAccountingInformation = 1;
        internal const int JobObjectExtendedLimitInformation = 9;
        internal const uint WAIT_OBJECT_0 = 0;
        internal const uint WAIT_TIMEOUT = 0x102;
        internal const uint PROCESS_TERMINATE = 0x0001;
        internal const uint PROCESS_QUERY_LIMITED_INFORMATION = 0x1000;
        internal const uint SYNCHRONIZE = 0x00100000;
        internal const int ERROR_INSUFFICIENT_BUFFER = 122;
        internal const int APPMODEL_ERROR_NO_PACKAGE = 15700;
    }

    /// A process started suspended inside its own Job Object (KILL_ON_JOB_CLOSE), so the test can wait for the whole
    /// tree it started and stop exactly that tree. The child inherits this process's environment block.
    public sealed class JobProcess : IDisposable
    {
        private IntPtr job;
        private IntPtr process;
        public int Id { get; private set; }

        private JobProcess() { }

        public static JobProcess Start(string executable, string arguments, string workingDirectory)
        {
            JobProcess result = new JobProcess();
            result.job = Native.CreateJobObjectW(IntPtr.Zero, null);
            if (result.job == IntPtr.Zero) throw new Win32Exception(Marshal.GetLastWin32Error(), "CreateJobObject failed");
            try
            {
                Native.JOBOBJECT_EXTENDED_LIMIT_INFORMATION limits = new Native.JOBOBJECT_EXTENDED_LIMIT_INFORMATION();
                limits.BasicLimitInformation.LimitFlags = Native.JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
                if (!Native.SetInformationJobObject(result.job, Native.JobObjectExtendedLimitInformation, ref limits,
                        Marshal.SizeOf(typeof(Native.JOBOBJECT_EXTENDED_LIMIT_INFORMATION))))
                    throw new Win32Exception(Marshal.GetLastWin32Error(), "SetInformationJobObject failed");

                StringBuilder commandLine = new StringBuilder("\"" + executable + "\"" + (string.IsNullOrEmpty(arguments) ? "" : " " + arguments));
                Native.STARTUPINFO si = new Native.STARTUPINFO();
                si.cb = Marshal.SizeOf(typeof(Native.STARTUPINFO));
                Native.PROCESS_INFORMATION pi;
                if (!Native.CreateProcessW(executable, commandLine, IntPtr.Zero, IntPtr.Zero, false, Native.CREATE_SUSPENDED,
                        IntPtr.Zero, workingDirectory, ref si, out pi))
                    throw new Win32Exception(Marshal.GetLastWin32Error(), "CreateProcess failed for " + executable);
                result.process = pi.hProcess;
                result.Id = pi.dwProcessId;
                try
                {
                    if (!Native.AssignProcessToJobObject(result.job, pi.hProcess))
                    {
                        int error = Marshal.GetLastWin32Error();
                        Native.TerminateProcess(pi.hProcess, 1);
                        throw new Win32Exception(error, "AssignProcessToJobObject failed");
                    }
                    if (Native.ResumeThread(pi.hThread) == 0xFFFFFFFF)
                    {
                        int error = Marshal.GetLastWin32Error();
                        Native.TerminateProcess(pi.hProcess, 1);
                        throw new Win32Exception(error, "ResumeThread failed");
                    }
                }
                finally
                {
                    Native.CloseHandle(pi.hThread);
                }
            }
            catch
            {
                result.Dispose();
                throw;
            }
            return result;
        }

        public bool WaitForExit(int milliseconds) { return Native.WaitForSingleObject(process, (uint)milliseconds) == Native.WAIT_OBJECT_0; }

        public bool HasExited { get { return Native.WaitForSingleObject(process, 0) == Native.WAIT_OBJECT_0; } }

        public int ExitCode
        {
            get
            {
                uint code;
                if (!Native.GetExitCodeProcess(process, out code)) throw new Win32Exception(Marshal.GetLastWin32Error(), "GetExitCodeProcess failed");
                return unchecked((int)code);
            }
        }

        /// TerminateProcess on the handle saved at start: affects exactly this process.
        public void Kill()
        {
            if (!HasExited && !Native.TerminateProcess(process, 1)) throw new Win32Exception(Marshal.GetLastWin32Error(), "TerminateProcess failed");
        }

        public int ActiveProcesses
        {
            get
            {
                Native.JOBOBJECT_BASIC_ACCOUNTING_INFORMATION info;
                if (!Native.QueryInformationJobObject(job, Native.JobObjectBasicAccountingInformation, out info,
                        Marshal.SizeOf(typeof(Native.JOBOBJECT_BASIC_ACCOUNTING_INFORMATION)), IntPtr.Zero))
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

        /// Ends every process still inside this job (only processes this test started and their descendants).
        public void TerminateJob()
        {
            if (!Native.TerminateJobObject(job, 1)) throw new Win32Exception(Marshal.GetLastWin32Error(), "TerminateJobObject failed");
        }

        public void Dispose()
        {
            if (process != IntPtr.Zero) { Native.CloseHandle(process); process = IntPtr.Zero; }
            if (job != IntPtr.Zero) { Native.CloseHandle(job); job = IntPtr.Zero; }
        }
    }

    /// A handle to a process this test did not create (the packaged app and its WebView2 descendants). Holding the
    /// handle pins the process object, so a later TerminateProcess can never hit a reused PID.
    public sealed class ProcessHandle : IDisposable
    {
        private IntPtr handle;
        public uint Id { get; private set; }

        private ProcessHandle() { }

        /// Returns null when the process is already gone or cannot be opened.
        public static ProcessHandle TryOpen(uint processId)
        {
            IntPtr h = Native.OpenProcess(Native.PROCESS_TERMINATE | Native.PROCESS_QUERY_LIMITED_INFORMATION | Native.SYNCHRONIZE, false, processId);
            if (h == IntPtr.Zero) return null;
            ProcessHandle result = new ProcessHandle();
            result.handle = h;
            result.Id = processId;
            return result;
        }

        public string ImagePath
        {
            get
            {
                StringBuilder name = new StringBuilder(32768);
                uint size = (uint)name.Capacity;
                if (!Native.QueryFullProcessImageNameW(handle, 0, name, ref size)) return null;
                return name.ToString();
            }
        }

        /// The package full name of the process, or null when the process has no package identity.
        public string PackageFullName
        {
            get
            {
                uint length = 0;
                int rc = Native.GetPackageFullName(handle, ref length, null);
                if (rc == Native.APPMODEL_ERROR_NO_PACKAGE) return null;
                if (rc != Native.ERROR_INSUFFICIENT_BUFFER) throw new Win32Exception(rc, "GetPackageFullName failed");
                StringBuilder name = new StringBuilder((int)length);
                rc = Native.GetPackageFullName(handle, ref length, name);
                if (rc != 0) throw new Win32Exception(rc, "GetPackageFullName failed");
                return name.ToString();
            }
        }

        /// Creation time as a UTC DateTime.
        public DateTime CreationTimeUtc
        {
            get
            {
                long creation, exit, kernel, user;
                if (!Native.GetProcessTimes(handle, out creation, out exit, out kernel, out user))
                    throw new Win32Exception(Marshal.GetLastWin32Error(), "GetProcessTimes failed");
                return DateTime.FromFileTimeUtc(creation);
            }
        }

        public bool HasExited { get { return Native.WaitForSingleObject(handle, 0) == Native.WAIT_OBJECT_0; } }

        /// True when the process exited within the timeout.
        public bool WaitForExit(int milliseconds) { return Native.WaitForSingleObject(handle, (uint)milliseconds) == Native.WAIT_OBJECT_0; }

        public void Kill()
        {
            if (!HasExited && !Native.TerminateProcess(handle, 1))
            {
                int error = Marshal.GetLastWin32Error();
                if (!HasExited) throw new Win32Exception(error, "TerminateProcess failed");
            }
        }

        public void Dispose()
        {
            if (handle != IntPtr.Zero) { Native.CloseHandle(handle); handle = IntPtr.Zero; }
        }
    }

    /// Top-level windows of a process. A Tauri app also owns helper windows (event loop, tray icon, WebView2 hosts)
    /// that may carry WS_VISIBLE while being off-screen or zero-sized, so the user-facing window is picked by its
    /// exact title, and only that window ever gets WM_CLOSE (what its close button sends).
    public static class WindowTools
    {
        private delegate bool EnumWindowsProc(IntPtr hWnd, IntPtr lParam);
        [StructLayout(LayoutKind.Sequential)]
        private struct RECT { public int Left; public int Top; public int Right; public int Bottom; }
        [DllImport("user32.dll")]
        private static extern bool EnumWindows(EnumWindowsProc callback, IntPtr lParam);
        [DllImport("user32.dll")]
        private static extern uint GetWindowThreadProcessId(IntPtr hWnd, out uint processId);
        [DllImport("user32.dll")]
        private static extern bool IsWindowVisible(IntPtr hWnd);
        [DllImport("user32.dll", CharSet = CharSet.Unicode)]
        private static extern int GetWindowTextW(IntPtr hWnd, StringBuilder text, int maxCount);
        [DllImport("user32.dll", CharSet = CharSet.Unicode)]
        private static extern int GetClassNameW(IntPtr hWnd, StringBuilder name, int maxCount);
        [DllImport("user32.dll")]
        private static extern bool GetWindowRect(IntPtr hWnd, out RECT rect);
        [DllImport("user32.dll", SetLastError = true)]
        private static extern bool PostMessageW(IntPtr hWnd, uint msg, IntPtr wParam, IntPtr lParam);
        private const uint WM_CLOSE = 0x0010;

        private static List<IntPtr> Windows(uint processId)
        {
            List<IntPtr> found = new List<IntPtr>();
            EnumWindows(delegate (IntPtr hWnd, IntPtr lParam)
            {
                uint owner;
                GetWindowThreadProcessId(hWnd, out owner);
                if (owner == processId) found.Add(hWnd);
                return true;
            }, IntPtr.Zero);
            return found;
        }

        private static string Title(IntPtr hWnd)
        {
            StringBuilder text = new StringBuilder(512);
            GetWindowTextW(hWnd, text, text.Capacity);
            return text.ToString();
        }

        private static List<IntPtr> VisibleTitled(uint processId, string title)
        {
            List<IntPtr> found = new List<IntPtr>();
            foreach (IntPtr hWnd in Windows(processId))
            {
                if (IsWindowVisible(hWnd) && string.Equals(Title(hWnd), title, StringComparison.Ordinal)) found.Add(hWnd);
            }
            return found;
        }

        /// One line per top-level window of the process: handle, class, title, visibility and rectangle (diagnostics).
        public static string[] Describe(uint processId)
        {
            List<string> lines = new List<string>();
            foreach (IntPtr hWnd in Windows(processId))
            {
                StringBuilder cls = new StringBuilder(256);
                GetClassNameW(hWnd, cls, cls.Capacity);
                RECT r;
                GetWindowRect(hWnd, out r);
                lines.Add(string.Format("0x{0:X} class='{1}' title='{2}' visible={3} rect=({4},{5})-({6},{7})",
                    hWnd.ToInt64(), cls, Title(hWnd), IsWindowVisible(hWnd), r.Left, r.Top, r.Right, r.Bottom));
            }
            return lines.ToArray();
        }

        /// Number of visible top-level windows of the process with exactly this title.
        public static int CountVisibleTitled(uint processId, string title) { return VisibleTitled(processId, title).Count; }

        /// Posts WM_CLOSE (the close button's message) to the visible windows with exactly this title; returns how many.
        public static int CloseVisibleTitled(uint processId, string title)
        {
            int posted = 0;
            foreach (IntPtr hWnd in VisibleTitled(processId, title))
            {
                if (PostMessageW(hWnd, WM_CLOSE, IntPtr.Zero, IntPtr.Zero)) posted++;
            }
            return posted;
        }
    }

    /// The app uses tauri-plugin-single-instance: while any copy of it runs, a new launch hands its arguments to that
    /// copy and exits at once, which a launch test would misread as a crash. Detection only; nothing is stopped here.
    public static class InstanceGuard
    {
        /// "PID n (path)" for every running process with this image name (without ".exe"); empty when none.
        public static string Describe(string imageName)
        {
            List<string> found = new List<string>();
            foreach (Process p in Process.GetProcessesByName(imageName))
            {
                string path = "?";
                try { path = p.MainModule.FileName; } catch (Exception) { }
                found.Add("PID " + p.Id + " (" + path + ")");
                p.Dispose();
            }
            return string.Join(", ", found.ToArray());
        }
    }

    [Flags]
    public enum ActivateOptions
    {
        None = 0x0,
        DesignMode = 0x1,
        NoErrorUI = 0x2,
        NoSplashScreen = 0x4
    }

    [ComImport, Guid("2e941141-7f97-4756-ba1d-9decde894a3d"), InterfaceType(ComInterfaceType.InterfaceIsIUnknown)]
    internal interface IApplicationActivationManager
    {
        [PreserveSig]
        int ActivateApplication([In, MarshalAs(UnmanagedType.LPWStr)] string appUserModelId,
            [In, MarshalAs(UnmanagedType.LPWStr)] string arguments, [In] ActivateOptions options, [Out] out uint processId);
        // Declared only to keep the vtable order; not called.
        [PreserveSig]
        int ActivateForFile([In, MarshalAs(UnmanagedType.LPWStr)] string appUserModelId, [In] IntPtr itemArray,
            [In, MarshalAs(UnmanagedType.LPWStr)] string verb, [Out] out uint processId);
        [PreserveSig]
        int ActivateForProtocol([In, MarshalAs(UnmanagedType.LPWStr)] string appUserModelId, [In] IntPtr itemArray,
            [Out] out uint processId);
    }

    [ComImport, Guid("45BA127D-10A8-46EA-8AB7-56EA9078943C")]
    internal class ApplicationActivationManagerClass { }

    public static class AppActivation
    {
        /// Launches a packaged app by its AppUserModelID (PackageFamilyName!AppId) and returns the PID the shell reports.
        public static uint Activate(string appUserModelId)
        {
            IApplicationActivationManager manager = (IApplicationActivationManager)new ApplicationActivationManagerClass();
            try
            {
                uint processId;
                int hr = manager.ActivateApplication(appUserModelId, null, ActivateOptions.NoErrorUI, out processId);
                if (hr < 0) Marshal.ThrowExceptionForHR(hr);
                return processId;
            }
            finally
            {
                Marshal.ReleaseComObject(manager);
            }
        }
    }
}
