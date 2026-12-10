//! This close's Owner: what the decision may conclude from the Owner record. A record grants
//! authority over the surface only when it is bound to this Session (`bound`) and carries no
//! other platform's identity fields (`trusted`); on macOS and Linux an ordinary or dead-owner
//! close also needs its complete control record and a non-empty TTY (`controls_terminal`).
use super::super::ownership::{NativeSessionOwner, OwnerBinding};

/// Bound to this Session.
pub(super) fn bound(owner: &NativeSessionOwner, expected_session_id: &str) -> bool {
    owner.binding(expected_session_id) == OwnerBinding::Bound
}

/// Bound to this Session, with no other platform's identity fields.
pub(super) fn trusted(owner: &NativeSessionOwner, expected_session_id: &str) -> bool {
    bound(owner, expected_session_id) && !crate::native::session::owner::record_conflicts(owner)
}

/// Trusted, with a complete control record and a non-empty controlling TTY.
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub(super) fn controls_terminal(owner: &NativeSessionOwner, expected_session_id: &str) -> bool {
    trusted(owner, expected_session_id)
        && owner.control_record().is_complete()
        && owner
            .terminal_tty
            .as_deref()
            .is_some_and(|tty| !tty.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    const SESSION: &str = "session-test";

    /// The record shapes the judgments separate, with what each answers:
    /// (bound, trusted, controls the terminal).
    fn shapes() -> Vec<(&'static str, NativeSessionOwner, [bool; 3])> {
        let mut complete = NativeSessionOwner {
            pid: 4242,
            managed_session_id: Some(SESSION.into()),
            ..Default::default()
        };
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        {
            complete.terminal_tty = Some("/dev/test".into());
            complete.terminal_tty_device = Some(1);
            complete.process_group = Some(4242);
            complete.terminal_process_group = Some(4242);
        }
        #[cfg(target_os = "macos")]
        {
            complete.process_start_seconds = Some(1_790_000_000);
            complete.process_start_microseconds = Some(42);
        }
        #[cfg(target_os = "linux")]
        {
            complete.linux_birth = Some(crate::native::terminal::LinuxBirth {
                boot_id: "00112233-4455-6677-8899-aabbccddeeff".parse().unwrap(),
                starttime_ticks: 42,
            });
        }
        #[cfg(windows)]
        {
            complete.windows_process_identity =
                Some(crate::native::terminal::WindowsProcessIdentity {
                    creation_time: 42,
                    executable_path: r"C:\tabcli\tabcli.exe".into(),
                });
        }
        // Windows records no control identity: a bound record that is not contradictory is
        // the most a Windows record can be.
        let controls = cfg!(any(target_os = "macos", target_os = "linux"));
        let with = |change: fn(&mut NativeSessionOwner)| {
            let mut owner = complete.clone();
            change(&mut owner);
            owner
        };
        vec![
            ("bound, complete", complete.clone(), [true, true, controls]),
            (
                "unbound",
                with(|owner| owner.managed_session_id = None),
                [false, false, false],
            ),
            (
                "another session's",
                with(|owner| owner.managed_session_id = Some("session-other".into())),
                [false, false, false],
            ),
            (
                "another platform's incarnation",
                with(|owner| {
                    if cfg!(target_os = "linux") {
                        owner.process_start_seconds = Some(1_790_000_000);
                    } else {
                        owner.linux_birth = Some(crate::native::terminal::LinuxBirth {
                            boot_id: "00112233-4455-6677-8899-aabbccddeeff".parse().unwrap(),
                            starttime_ticks: 42,
                        });
                    }
                }),
                [true, false, false],
            ),
            (
                "another platform's nested identity",
                with(|owner| {
                    if cfg!(target_os = "macos") {
                        owner.windows_process_identity =
                            Some(crate::native::terminal::WindowsProcessIdentity {
                                creation_time: 42,
                                executable_path: r"C:\tabcli\tabcli.exe".into(),
                            });
                    } else {
                        owner.terminal_app =
                            Some(crate::native::terminal::ownership::MacTerminalAppIdentity {
                                pid: 501,
                                start_seconds: 1_790_000_000,
                                start_microseconds: 7,
                            });
                    }
                }),
                [true, false, false],
            ),
            (
                "partial control record",
                with(|owner| {
                    if cfg!(any(target_os = "macos", target_os = "linux")) {
                        owner.process_group = None;
                    }
                }),
                [true, true, false],
            ),
            (
                "no TTY",
                with(|owner| {
                    if cfg!(any(target_os = "macos", target_os = "linux")) {
                        owner.terminal_tty = None;
                    }
                }),
                [true, true, false],
            ),
            (
                "an empty TTY",
                with(|owner| {
                    if cfg!(any(target_os = "macos", target_os = "linux")) {
                        owner.terminal_tty = Some(String::new());
                    }
                }),
                [true, true, false],
            ),
        ]
    }

    #[test]
    fn the_judgments_of_a_decoded_owner_record() {
        for (label, owner, expected) in shapes() {
            #[cfg(any(target_os = "macos", target_os = "linux"))]
            let controls = controls_terminal(&owner, SESSION);
            #[cfg(not(any(target_os = "macos", target_os = "linux")))]
            let controls = false;
            assert_eq!(
                [bound(&owner, SESSION), trusted(&owner, SESSION), controls],
                expected,
                "{label}"
            );
        }
    }
}
