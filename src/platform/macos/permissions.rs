//! Read the same macOS grants used by the capture and input backends.
//! Requests are deliberately separate from status checks.
use super::capture;

unsafe extern "C" {
    fn fw_input_allowed() -> bool;
    fn fw_microphone_permission() -> i32;
    fn fw_pasteboard_permission() -> i32;
    fn fw_network_privacy_available() -> bool;
    fn fw_manage_permission(kind: u32) -> bool;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub(crate) enum Permission {
    Screen = 1,
    Accessibility = 2,
    Microphone = 3,
    LocalNetwork = 4,
    Clipboard = 5,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Status {
    Allowed,
    Missing,
    NotRequested,
    Ask,
    Restricted,
    Manual,
    Unavailable,
}

impl Permission {
    pub(crate) const ALL: [Self; 5] = [
        Self::Screen,
        Self::Accessibility,
        Self::Microphone,
        Self::LocalNetwork,
        Self::Clipboard,
    ];

    pub(crate) fn status(self) -> Status {
        let allowed = match self {
            Self::Screen => !capture::needs_consent(),
            Self::Accessibility => unsafe { fw_input_allowed() },
            Self::Microphone => return microphone_status(unsafe { fw_microphone_permission() }),
            Self::Clipboard => return clipboard_status(unsafe { fw_pasteboard_permission() }),
            Self::LocalNetwork => {
                // There is no general preflight API for local network privacy.
                return if unsafe { fw_network_privacy_available() } {
                    Status::Manual
                } else {
                    Status::Unavailable
                };
            }
        };
        if allowed {
            Status::Allowed
        } else {
            Status::Missing
        }
    }

    pub(crate) fn manage(self) -> bool {
        unsafe { fw_manage_permission(self as u32) }
    }
}

fn clipboard_status(status: i32) -> Status {
    // NSPasteboardAccessBehaviorDefault does not appear in System Settings
    // until an actual pasteboard access has triggered the first prompt.
    match status {
        -1 => Status::Unavailable,
        0 => Status::NotRequested,
        1 => Status::Ask,
        2 => Status::Allowed,
        3 => Status::Missing,
        _ => Status::Manual,
    }
}

fn microphone_status(status: i32) -> Status {
    // AVAuthorizationStatus
    match status {
        0 => Status::NotRequested,
        1 => Status::Restricted,
        2 => Status::Missing,
        3 => Status::Allowed,
        _ => Status::Manual,
    }
}

#[test]
fn microphone_grant_requires_explicit_authorization() {
    assert_eq!(microphone_status(0), Status::NotRequested);
    assert_eq!(microphone_status(1), Status::Restricted);
    assert_eq!(microphone_status(2), Status::Missing);
    assert_eq!(microphone_status(3), Status::Allowed);
    assert_eq!(microphone_status(4), Status::Manual);
}

#[test]
fn clipboard_distinguishes_the_initial_prompt_from_persistent_access() {
    assert_eq!(clipboard_status(-1), Status::Unavailable);
    assert_eq!(clipboard_status(0), Status::NotRequested);
    assert_eq!(clipboard_status(1), Status::Ask);
    assert_eq!(clipboard_status(2), Status::Allowed);
    assert_eq!(clipboard_status(3), Status::Missing);
}
