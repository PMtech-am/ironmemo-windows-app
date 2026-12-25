; IronMemo Recorder: NSIS installer hooks.
;
; Wired in src-tauri/tauri.windows.conf.json (bundle.windows.nsis.installerHooks; the path there is relative to
; src-tauri). Tauri includes this file near the top of the generated installer.nsi and inserts NSIS_HOOK_PREINSTALL and
; NSIS_HOOK_PREUNINSTALL as the first commands of Section Install and Section Uninstall, right before its stock check
; CheckIfAppIsRunning (process.nsh).
;
; Why (QUESTIONS.md D22, open question 7): the stock check asks the Restart Manager which processes use
; $INSTDIR\ironmemo-recorder.exe. When the reboot reasons include RmRebootReasonPermissionDenied, i.e. a process this
; account may not close (a process of another account: the Windows 11 service Inventory and Compatibility Appraisal,
; InventorySvc in svchost, session 0, or an antivirus service), it gives up at once: Abort in silent mode (the
; uninstaller removes nothing and its copy Un.exe exits with code 2; an update run with /P ends with an error) and an
; error message otherwise. InventorySvc reads a freshly run exe briefly within about two seconds after the app exits, so
; an uninstall or update started right after the app closed could fail for no real reason.
;
; What the hooks do: before the stock check, wait while the Restart Manager reports users of the exe and gives
; "permission denied" as the only reboot reason: one check every 500 ms, at most 20 pauses (10 s). Once such a reader
; has been seen, the exe has to be free on two checks in a row before the wait ends (a reader may open the file more
; than once). The wait ends at once when the exe is missing or free, when the reasons are anything else, or when the
; Restart Manager gives no answer. No reason at all means that every user of the exe is a process of this account, for
; example a running copy of the app: the stock check then closes it (silent and passive mode) or asks, as before. A
; process of this account next to such a reader still leaves "permission denied" as the only reason, so the wait runs
; then too: the stock check refuses in that state anyway and, once the reader has gone, handles the remaining process
; as before. The hooks close nothing and skip nothing: the stock check always runs afterwards and decides.

!ifndef IRONMEMO_INSTALLER_HOOKS_NSH
!define IRONMEMO_INSTALLER_HOOKS_NSH

!include LogicLib.nsh
!include "Win\RestartManager.nsh"

!define IRONMEMO_HOLDER_PAUSE_MS 500
!define IRONMEMO_HOLDER_MAX_PAUSES 20
; Room for this many RM_PROCESS_INFO entries is passed to RmGetList; more users than that end the wait.
!define IRONMEMO_RM_SLOTS 16
; sizeof(RM_PROCESS_INFO) = RM_UNIQUE_PROCESS (12) + WCHAR[CCH_RM_MAX_APP_NAME + 1] (512)
;   + WCHAR[CCH_RM_MAX_SVC_NAME + 1] (128) + ApplicationType, AppStatus, TSSessionId, bRestartable (16) = 668 bytes.
!define /math IRONMEMO_RM_BUFFER_BYTES ${IRONMEMO_RM_SLOTS} * 668

; Optional trace for diagnostics: when the environment variable IRONMEMO_NSIS_HOOK_LOG names a file, every check and the
; final decision are appended to it, one line each (milliseconds since Windows started, GetTickCount64, then the text).
; Nothing is written when the variable is not set or the file cannot be opened.
;
; SECURITY (review S15, decision D112): this trace is safe only while the NSIS installer is per-user and never elevates
; (bundle.windows.nsis.installMode = "currentUser" in src-tauri/tauri.windows.conf.json). An elevated installer
; (installMode "perMachine" or "both") inherits the user's environment, so a process of that user could point the
; variable at a protected file and get an elevated append of partly chosen text (the process name of the first user of
; the exe goes into the line). Before any perMachine or both mode, change this first: accept only a path under $TEMP,
; or switch the trace on with a command-line option instead of the environment. scripts/gates/check-workflow.py fails
; while this file reads the variable and installMode is not currentUser.
Var IronMemoHookLog

; Appends one trace line. Uses $8 and $9.
!macro IronMemoHookTrace text
  ${If} $IronMemoHookLog != ""
    ClearErrors
    FileOpen $9 "$IronMemoHookLog" a
    ${IfNot} ${Errors}
      FileSeek $9 0 END
      System::Call 'kernel32::GetTickCount64() l .r8'
      FileWrite $9 "$8 ${text}$\r$\n"
      FileClose $9
    ${EndIf}
  ${EndIf}
!macroend

; Waits as described above for the file at `path`; `label` names the section in the trace. Leaves $0-$9, $R0 and the
; stack as it found them.
!macro IronMemoWaitForOtherAccountsToReleaseFile path label
  Push $0
  Push $1
  Push $2
  Push $3
  Push $4
  Push $5
  Push $6
  Push $7
  Push $8
  Push $9
  Push $R0
  ReadEnvStr $IronMemoHookLog IRONMEMO_NSIS_HOOK_LOG
  ${If} ${FileExists} "${path}"
    System::Alloc ${IRONMEMO_RM_BUFFER_BYTES}
    Pop $6
    StrCpy $4 0 ; pauses taken
    StrCpy $7 0 ; 0: no reader of another account seen; 1: seen, the last check found the file in use; 2: seen, the last check found it free
    ${Do}
      ; One check, made the way CheckIfAppIsRunning makes it: $0 = RmGetList result, $2 = users listed, $3 = reboot reasons.
      StrCpy $0 -1
      StrCpy $2 0
      StrCpy $3 0
      !insertmacro RestartManager_StartSession $5
      ${If} $5 != ""
        !insertmacro RestartManager_RegisterFile $5 "${path}"
        ${If} $0 = 0
          System::Call 'RSTRTMGR::RmGetList(i r5, *i .r1, *i ${IRONMEMO_RM_SLOTS} r2, p r6, *i .r3) i .r0'
        ${Else}
          StrCpy $0 -1
        ${EndIf}
        !insertmacro RestartManager_EndSession $5
      ${EndIf}
      ; Trace: this check, with the PID, name, service short name and application type of the first user.
      StrCpy $1 "${label} check $4: RmGetList $0, users $2, reboot reasons $3"
      ${If} $0 = 0
      ${AndIf} $2 > 0
        System::Call '*$6(i .r5, &v8, &w256 .R0, &w64 .r8, i .r9)'
        StrCpy $1 "$1, first user PID $5 '$R0' service=$8 type=$9"
      ${EndIf}
      !insertmacro IronMemoHookTrace "$1"
      ${If} $0 <> 0
        StrCpy $1 "no list from the Restart Manager, the stock check decides"
        ${Break}
      ${EndIf}
      ${If} $2 = 0
        ${If} $7 <> 1
          StrCpy $1 "free, the stock check runs"
          ${Break} ; never held by another account, or already free on the previous check
        ${EndIf}
        StrCpy $7 2
      ${ElseIf} $3 = ${RmRebootReasonPermissionDenied}
        StrCpy $7 1
      ${Else}
        StrCpy $1 "in use by a process this account may close or for another reason, the stock check decides"
        ${Break}
      ${EndIf}
      ${If} $4 >= ${IRONMEMO_HOLDER_MAX_PAUSES}
        StrCpy $1 "still in use after 10 s, the stock check decides"
        ${Break}
      ${EndIf}
      Sleep ${IRONMEMO_HOLDER_PAUSE_MS}
      IntOp $4 $4 + 1
    ${Loop}
    System::Free $6
    !insertmacro IronMemoHookTrace "${label} done after $4 pauses: $1"
  ${Else}
    !insertmacro IronMemoHookTrace "${label} ${path} does not exist, nothing to wait for"
  ${EndIf}
  Pop $R0
  Pop $9
  Pop $8
  Pop $7
  Pop $6
  Pop $5
  Pop $4
  Pop $3
  Pop $2
  Pop $1
  Pop $0
!macroend

!macro NSIS_HOOK_PREINSTALL
  !insertmacro IronMemoWaitForOtherAccountsToReleaseFile "$INSTDIR\${MAINBINARYNAME}.exe" install
!macroend

!macro NSIS_HOOK_PREUNINSTALL
  !insertmacro IronMemoWaitForOtherAccountsToReleaseFile "$INSTDIR\${MAINBINARYNAME}.exe" uninstall
!macroend

!endif
