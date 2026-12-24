//! Following the input desktop.

#[cfg(windows)]
mod imp {
    use std::cell::RefCell;

    use windows::Win32::Foundation::{CloseHandle, GENERIC_ALL, HANDLE};
    use windows::Win32::Security::{
        GetTokenInformation, IsWellKnownSid, TOKEN_QUERY, TOKEN_USER, TokenUser, WinLocalSystemSid,
    };
    use windows::Win32::System::StationsAndDesktops::{
        CloseDesktop, DESKTOP_ACCESS_FLAGS, DESKTOP_CONTROL_FLAGS, GetThreadDesktop,
        GetUserObjectInformationW, HDESK, OpenInputDesktop, SetThreadDesktop, UOI_NAME,
    };
    use windows::Win32::System::Threading::{
        GetCurrentProcess, GetCurrentThreadId, OpenProcessToken,
    };

    /// The desktop this thread was moved to, and the one it started on.
    struct Attached {
        opened: HDESK,
        original: HDESK,
    }

    impl Drop for Attached {
        fn drop(&mut self) {
            // SAFETY: this runs on the thread that was moved, as `Attached` lives in its
            // thread-local. `original` came from GetThreadDesktop, which needs no closing, and
            // `opened` is a handle we opened and close once. If the thread cannot go back, the
            // close is refused instead of pulling the desktop from under it.
            unsafe {
                let _ = SetThreadDesktop(self.original);
                let _ = CloseDesktop(self.opened);
            }
        }
    }

    thread_local! {
        static ATTACHED: RefCell<Option<Attached>> = const { RefCell::new(None) };
    }

    fn name(desk: HDESK) -> Option<String> {
        let mut buf = [0u16; 256];
        let mut needed = 0u32;
        // SAFETY: `buf` is writable for its length in bytes.
        unsafe {
            GetUserObjectInformationW(
                HANDLE(desk.0),
                UOI_NAME,
                Some(buf.as_mut_ptr().cast()),
                size_of_val(&buf) as u32,
                Some(&mut needed),
            )
        }
        .ok()?;
        let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        Some(String::from_utf16_lossy(&buf[..len]))
    }

    /// Whether a thread on the desktop `current` should move to `input`, the one with the input.
    /// An input desktop without a readable name is not followed: nothing would tell it from the
    /// one the thread is on, so every call would switch again.
    fn should_follow(current: Option<&str>, input: Option<&str>) -> bool {
        input.is_some() && current != input
    }

    /// Attaches the calling thread to the desktop that receives input now, if it is on another one.
    pub fn follow_input_desktop() -> bool {
        // SAFETY: plain calls; the returned handle is closed or kept below.
        let input = match unsafe {
            OpenInputDesktop(
                DESKTOP_CONTROL_FLAGS(0),
                false,
                DESKTOP_ACCESS_FLAGS(GENERIC_ALL.0),
            )
        } {
            Ok(d) => d,
            Err(_) => return false,
        };
        // SAFETY: the current thread's desktop handle needs no closing.
        let current = unsafe { GetThreadDesktop(GetCurrentThreadId()) }.ok();
        let input_name = name(input);
        let Some(current) = current else {
            // SAFETY: we opened `input` and nothing uses it.
            let _ = unsafe { CloseDesktop(input) };
            return false;
        };
        if !should_follow(name(current).as_deref(), input_name.as_deref()) {
            // SAFETY: we opened `input` and nothing uses it.
            let _ = unsafe { CloseDesktop(input) };
            return false;
        }
        // SAFETY: `input` is a valid desktop handle.
        if let Err(e) = unsafe { SetThreadDesktop(input) } {
            tracing::debug!("cannot switch to the input desktop: {e}");
            // SAFETY: we opened `input`, and the switch to it just failed, so nothing uses it.
            let _ = unsafe { CloseDesktop(input) };
            return false;
        }
        tracing::info!(
            desktop = input_name.as_deref(),
            "following the input desktop"
        );
        ATTACHED.with(|a| {
            let mut a = a.borrow_mut();
            match a.as_mut() {
                Some(prev) => {
                    // SAFETY: we opened it, and this thread is off it now.
                    let _ = unsafe { CloseDesktop(std::mem::replace(&mut prev.opened, input)) };
                }
                None => {
                    *a = Some(Attached {
                        opened: input,
                        original: current,
                    })
                }
            }
        });
        true
    }

    /// True if this process runs as LocalSystem.
    pub fn running_as_system() -> bool {
        let mut token = HANDLE::default();
        // SAFETY: the pseudo handle needs no closing; `token` is closed below.
        if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) }.is_err() {
            return false;
        }
        let token = Owned(token);
        let mut buf = vec![0u8; 256];
        let mut len = 0u32;
        // SAFETY: `buf` is writable for its length.
        let ok = unsafe {
            GetTokenInformation(
                token.0,
                TokenUser,
                Some(buf.as_mut_ptr().cast()),
                buf.len() as u32,
                &mut len,
            )
        }
        .is_ok();
        if !ok {
            return false;
        }
        // SAFETY: GetTokenInformation filled a TOKEN_USER at the start of `buf`; read unaligned.
        let user: TOKEN_USER = unsafe { std::ptr::read_unaligned(buf.as_ptr().cast()) };
        // SAFETY: the SID points into `buf`, which is still alive.
        unsafe { IsWellKnownSid(user.User.Sid, WinLocalSystemSid) }.as_bool()
    }

    struct Owned(HANDLE);

    impl Drop for Owned {
        fn drop(&mut self) {
            // SAFETY: we own the handle.
            let _ = unsafe { CloseHandle(self.0) };
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn follows_only_a_named_desktop_it_is_not_on() {
            // The lock screen and UAC prompts are on Winlogon.
            assert!(should_follow(Some("Default"), Some("Winlogon")));
            assert!(should_follow(Some("Winlogon"), Some("Default")));
            assert!(!should_follow(Some("Default"), Some("Default")));
            assert!(should_follow(None, Some("Default")));
            assert!(!should_follow(Some("Default"), None));
            assert!(!should_follow(None, None));
        }

        #[test]
        fn reads_a_desktops_name() {
            // SAFETY: the current thread's desktop handle needs no closing.
            let current = unsafe { GetThreadDesktop(GetCurrentThreadId()) }.unwrap();
            assert!(name(current).is_some_and(|n| !n.is_empty()));
            assert_eq!(name(HDESK::default()), None);
        }

        #[test]
        fn a_followed_desktop_is_not_followed_again() {
            // Whatever the first call did (nothing, unless the tests run on another desktop than
            // the one with the input), the thread is where it should be afterwards.
            follow_input_desktop();
            assert!(!follow_input_desktop());
        }

        #[test]
        fn only_localsystem_is_the_system() {
            // LocalSystem's profile folder is in System32, nobody else's is.
            let system = std::env::var("USERPROFILE")
                .is_ok_and(|p| p.to_ascii_lowercase().ends_with(r"\config\systemprofile"));
            assert_eq!(running_as_system(), system);
        }
    }
}

#[cfg(not(windows))]
mod imp {
    /// There is one desktop off Windows.
    pub fn follow_input_desktop() -> bool {
        false
    }

    pub fn running_as_system() -> bool {
        false
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn there_is_nothing_to_follow() {
            assert!(!follow_input_desktop());
            assert!(!running_as_system());
        }
    }
}

pub use imp::*;
