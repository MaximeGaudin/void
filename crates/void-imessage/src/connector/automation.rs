//! Whether macOS lets this program control Messages, which sending needs
//! (System Settings > Privacy & Security > Automation).

use std::ffi::c_void;

const MESSAGES: &str = "com.apple.MobileSMS";
/// `errAEEventNotPermitted`: the user said no.
const NOT_PERMITTED: i32 = -1743;

/// `AEDesc`, which `AEDataModel.h` packs on 2 bytes.
#[repr(C, packed(2))]
struct AEDesc {
    descriptor_type: u32,
    data_handle: *mut c_void,
}

#[link(name = "CoreServices", kind = "framework")]
extern "C" {
    fn AECreateDesc(type_code: u32, data: *const c_void, size: isize, result: *mut AEDesc) -> i16;
    fn AEDisposeDesc(desc: *mut AEDesc) -> i16;
    fn AEDeterminePermissionToAutomateTarget(
        target: *const AEDesc,
        event_class: u32,
        event_id: u32,
        ask_user_if_needed: u8,
    ) -> i32;
}

/// Ask macOS, without any prompt, whether it lets Messages be controlled.
/// Returns its status: 0 yes, [`NOT_PERMITTED`] no, others when it is not
/// decided yet or cannot be told (Messages is not running).
fn status() -> i32 {
    let any = u32::from_be_bytes(*b"****");
    let mut target = AEDesc {
        descriptor_type: 0,
        data_handle: std::ptr::null_mut(),
    };
    // SAFETY: `target` is written by AECreateDesc, which copies the bytes it is
    // given, read only when that worked, and freed once.
    unsafe {
        let created = AECreateDesc(
            u32::from_be_bytes(*b"bund"),
            MESSAGES.as_ptr().cast(),
            MESSAGES.len() as isize,
            &mut target,
        );
        if created != 0 {
            return i32::from(created);
        }
        let status = AEDeterminePermissionToAutomateTarget(&target, any, any, 0);
        AEDisposeDesc(&mut target);
        status
    }
}

/// The permission belongs to the program that runs void: this one may differ
/// from the one that runs the sync daemon.
pub(super) async fn warning() -> Option<String> {
    let status = tokio::task::spawn_blocking(status).await.ok()?;
    warning_for(status)
}

fn warning_for(status: i32) -> Option<String> {
    (status == NOT_PERMITTED).then(|| {
        "macOS does not let this terminal control Messages: `void send` and `void reply` fail from \
         here. Allow it in System Settings > Privacy & Security > Automation"
            .to_string()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_refusal_is_a_warning() {
        assert!(warning_for(NOT_PERMITTED).unwrap().contains("Automation"));
        // Allowed, not asked yet, Messages is not running.
        for status in [0, -1744, -600] {
            assert_eq!(warning_for(status), None);
        }
    }

    #[test]
    fn asking_macos_answers_without_a_prompt() {
        // Whatever the machine: a known status, not a bad descriptor (-50...).
        assert!([0, NOT_PERMITTED, -1744, -600].contains(&status()));
    }
}
