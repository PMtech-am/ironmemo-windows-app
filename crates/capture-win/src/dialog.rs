//! A question with two answers (decision D145: "Перезапустить" / "Позже").
//!
//! `TaskDialogIndirect` gives the buttons their own words. It lives in comctl32 version 6, which the app's manifest asks
//! for (tauri-build embeds Common-Controls 6.0) but a test binary may not, so it is looked up when needed instead of
//! being imported (a missing import would stop the executable from loading at all), and `MessageBoxW` with Yes / No and
//! a text saying what each does stands in when it is missing or fails. The call blocks until the person answers: run it
//! on a thread of its own. Nothing here forces the box to the front: Windows shows it the way it shows a background
//! program's window.

/// The person's answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Choice {
    /// The first button ("Перезапустить"), or Yes in the fallback box.
    Primary,
    /// The second button ("Позже"), No, Esc or the close button.
    Secondary,
}

/// What the question says.
#[derive(Debug, Clone, Copy)]
pub struct Question<'a> {
    /// Window title.
    pub title: &'a str,
    /// The main line.
    pub instruction: &'a str,
    /// The explanation under it.
    pub content: &'a str,
    /// First button.
    pub primary: &'a str,
    /// Second button.
    pub secondary: &'a str,
    /// The whole text of the Yes / No fallback box, which cannot name its buttons.
    pub fallback: &'a str,
}

#[cfg(windows)]
pub use imp::ask;

#[cfg(windows)]
mod imp {
    use windows::core::{s, w, BOOL, HRESULT, PCWSTR};
    use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
    use windows::Win32::UI::Controls::{
        TASKDIALOGCONFIG, TASKDIALOGCONFIG_0, TASKDIALOG_BUTTON, TDF_ALLOW_DIALOG_CANCELLATION, TD_INFORMATION_ICON,
    };
    use windows::Win32::UI::WindowsAndMessaging::{MessageBoxW, IDYES, MB_ICONINFORMATION, MB_SETFOREGROUND, MB_YESNO};

    use super::{Choice, Question};

    const PRIMARY_ID: i32 = 100;
    const SECONDARY_ID: i32 = 101;

    type TaskDialogIndirectFn = unsafe extern "system" fn(*const TASKDIALOGCONFIG, *mut i32, *mut i32, *mut BOOL) -> HRESULT;

    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain(std::iter::once(0)).collect()
    }

    /// `TaskDialogIndirect` of the comctl32 this process gets (version 6 through the app manifest), if it has one.
    fn task_dialog_indirect() -> Option<TaskDialogIndirectFn> {
        // SAFETY: a plain library load by name; the default DLL directories are System32 (main.rs), and the manifest's
        // Common-Controls 6.0 dependency redirects the name to version 6 when the executable asks for it.
        let module = unsafe { LoadLibraryW(w!("comctl32.dll")) }.ok()?;
        // SAFETY: `module` is loaded (never freed: comctl32 stays for the process); the name is NUL-terminated ASCII.
        let address = unsafe { GetProcAddress(module, s!("TaskDialogIndirect")) }?;
        // SAFETY: TaskDialogIndirect has exactly this signature (commctrl.h); both are `extern "system"` function
        // pointers of the same size.
        Some(unsafe { std::mem::transmute::<unsafe extern "system" fn() -> isize, TaskDialogIndirectFn>(address) })
    }

    /// Ask `question`; `None` when no box could be shown at all.
    pub fn ask(question: &Question) -> Option<Choice> {
        let title = wide(question.title);
        if let Some(task_dialog) = task_dialog_indirect() {
            let (instruction, content) = (wide(question.instruction), wide(question.content));
            let (primary, secondary) = (wide(question.primary), wide(question.secondary));
            let buttons = [
                TASKDIALOG_BUTTON { nButtonID: PRIMARY_ID, pszButtonText: PCWSTR(primary.as_ptr()) },
                TASKDIALOG_BUTTON { nButtonID: SECONDARY_ID, pszButtonText: PCWSTR(secondary.as_ptr()) },
            ];
            let config = TASKDIALOGCONFIG {
                cbSize: std::mem::size_of::<TASKDIALOGCONFIG>() as u32,
                dwFlags: TDF_ALLOW_DIALOG_CANCELLATION,
                pszWindowTitle: PCWSTR(title.as_ptr()),
                Anonymous1: TASKDIALOGCONFIG_0 { pszMainIcon: TD_INFORMATION_ICON },
                pszMainInstruction: PCWSTR(instruction.as_ptr()),
                pszContent: PCWSTR(content.as_ptr()),
                cButtons: buttons.len() as u32,
                pButtons: buttons.as_ptr(),
                nDefaultButton: PRIMARY_ID,
                ..Default::default()
            };
            let mut pressed: i32 = 0;
            // SAFETY: `config` and every string and button it points to live in this frame until the call returns;
            // the radio-button and check-box outputs are not used and may be null.
            let result = unsafe { task_dialog(&config, &mut pressed, std::ptr::null_mut(), std::ptr::null_mut()) };
            if result.is_ok() {
                return Some(if pressed == PRIMARY_ID { Choice::Primary } else { Choice::Secondary });
            }
            tracing::debug!(result = ?result, "the task dialog could not be shown; asking with a message box");
        }
        let text = wide(question.fallback);
        // SAFETY: both strings are NUL-terminated UTF-16 that live in this frame for the call; no owner window.
        let answer =
            unsafe { MessageBoxW(None, PCWSTR(text.as_ptr()), PCWSTR(title.as_ptr()), MB_YESNO | MB_ICONINFORMATION | MB_SETFOREGROUND) };
        match answer {
            IDYES => Some(Choice::Primary),
            other if other.0 == 0 => None,
            _ => Some(Choice::Secondary),
        }
    }
}
