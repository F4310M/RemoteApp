//! Windows keeps the logon screen, the lock screen and UAC prompts on their
//! own "secure" desktop (Winlogon), separate from the user's desktop. A
//! thread sees and types into only the desktop it is attached to, so the
//! capture and input threads follow whichever desktop has the input right
//! now. Only a process running as LocalSystem (the Windows service) may
//! attach to the Winlogon desktop; elsewhere this does nothing.

#[cfg(windows)]
mod imp {
    use std::cell::RefCell;

    use windows::Win32::System::StationsAndDesktops::*;
    use windows::Win32::System::Threading::GetCurrentThreadId;

    thread_local! {
        /// The desktop this thread switched to, kept open while in use.
        static CURRENT: RefCell<Option<HDESK>> = const { RefCell::new(None) };
    }

    fn name(desk: HDESK) -> Option<String> {
        let mut buf = [0u16; 128];
        let mut needed = 0u32;
        unsafe {
            GetUserObjectInformationW(
                windows::Win32::Foundation::HANDLE(desk.0),
                UOI_NAME,
                Some(buf.as_mut_ptr().cast()),
                (buf.len() * 2) as u32,
                Some(&mut needed),
            )
            .ok()?;
        }
        let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        Some(String::from_utf16_lossy(&buf[..len]))
    }

    /// Attaches this thread to the desktop that receives input, if it is
    /// not attached already. True when it switched.
    pub fn follow_input() -> bool {
        // DESKTOP_READOBJECTS | CREATEWINDOW | CREATEMENU | HOOKCONTROL |
        // JOURNALRECORD | JOURNALPLAYBACK | ENUMERATE | WRITEOBJECTS |
        // SWITCHDESKTOP, plus GENERIC_ALL for good measure.
        const ACCESS: DESKTOP_ACCESS_FLAGS = DESKTOP_ACCESS_FLAGS(0x1000_01FF);
        unsafe {
            let Ok(input) = OpenInputDesktop(DESKTOP_CONTROL_FLAGS(0), false, ACCESS) else {
                return false;
            };
            let current = GetThreadDesktop(GetCurrentThreadId()).ok();
            let same = match (name(input), current.and_then(name)) {
                (Some(a), Some(b)) => a.eq_ignore_ascii_case(&b),
                _ => true,
            };
            if same || SetThreadDesktop(input).is_err() {
                let _ = CloseDesktop(input);
                return false;
            }
            tracing::info!(
                "now on the {} desktop",
                name(input).unwrap_or_else(|| "?".into())
            );
            if let Some(old) = CURRENT.with(|c| c.borrow_mut().replace(input)) {
                let _ = CloseDesktop(old);
            }
            true
        }
    }
}

#[cfg(windows)]
pub use imp::follow_input;

#[cfg(not(windows))]
pub fn follow_input() -> bool {
    false
}
