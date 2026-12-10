//! This close's Owner: the Owner record as the close transaction read it after claiming the
//! handle, taken from the observation seam where the decision first needs it, judged for this
//! Session, and the attestation of its recorded process.
//!
//! A record grants authority over the surface only when it is bound to this Session (`bound`)
//! and carries no other platform's identity fields (`trusted`); on macOS and Linux an ordinary
//! or dead-owner close also needs its complete control record and a non-empty TTY
//! (`controls_terminal`). A decided attestation is kept for the rest of the decision: the
//! process gone, live with only its PID recorded, or a live incarnation whose control is
//! verified or not recorded. An undecided one (a process that cannot be judged, or a live
//! incarnation whose control changed or cannot be judged) is asked again at the next call.
use super::super::ownership::{NativeSessionOwner, OwnerBinding};
use super::{CloseObservation, OwnerReading};
use crate::native::process_identity::{Attested, ProcessObservation};
use crate::native::session::owner::{ControlAttestation, OwnerAttestation};
use anyhow::Result;
use std::cell::{OnceCell, RefCell};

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

/// Whether an attestation decides the recorded process for the rest of one decision.
fn decided(attestation: &OwnerAttestation) -> bool {
    match &attestation.process {
        ProcessObservation::Gone(_) | ProcessObservation::Live(Attested::PidOnly) => true,
        ProcessObservation::Live(Attested::Incarnation) => matches!(
            attestation.control,
            ControlAttestation::Verified | ControlAttestation::NotRecorded
        ),
        ProcessObservation::Unknown(_) => false,
    }
}

/// The error of a read that found no recorded owner. The decision returns on the first such
/// error it surfaces, so it is moved out once.
struct ErrorSlot(RefCell<Option<anyhow::Error>>);

impl ErrorSlot {
    fn take(&self) -> anyhow::Error {
        self.0.borrow_mut().take().unwrap_or_else(|| {
            if cfg!(debug_assertions) {
                panic!("the close decision surfaced an Owner record's read error twice");
            }
            anyhow::anyhow!("the Owner record's read error was already reported by this close")
        })
    }
}

enum Slot {
    Absent(ErrorSlot),
    Malformed(ErrorSlot),
    Unreadable(ErrorSlot),
    Recorded(Box<NativeSessionOwner>),
}

impl From<OwnerReading> for Slot {
    fn from(reading: OwnerReading) -> Self {
        let slot = |error| ErrorSlot(RefCell::new(Some(error)));
        match reading {
            OwnerReading::Absent(error) => Self::Absent(slot(error)),
            OwnerReading::Malformed(error) => Self::Malformed(slot(error)),
            OwnerReading::Unreadable(error) => Self::Unreadable(slot(error)),
            OwnerReading::Recorded(owner) => Self::Recorded(owner),
        }
    }
}

pub(super) struct CloseOwner<'a> {
    observation: &'a dyn CloseObservation,
    expected_session_id: &'a str,
    reading: OnceCell<Slot>,
    attestation: RefCell<Option<OwnerAttestation>>,
}

impl<'a> CloseOwner<'a> {
    /// Consults nothing: the first call below takes the reading from the seam.
    pub(super) fn new(observation: &'a dyn CloseObservation, expected_session_id: &'a str) -> Self {
        Self {
            observation,
            expected_session_id,
            reading: OnceCell::new(),
            attestation: RefCell::new(None),
        }
    }

    fn slot(&self) -> &Slot {
        self.reading
            .get_or_init(|| self.observation.read_owner().into())
    }

    fn owner(&self) -> Option<&NativeSessionOwner> {
        match self.slot() {
            Slot::Recorded(owner) => Some(owner),
            _ => None,
        }
    }

    /// Whether a record exists: false only for a missing one. An unreadable record is its
    /// read's error.
    pub(super) fn present(&self) -> Result<bool> {
        match self.slot() {
            Slot::Absent(_) => Ok(false),
            Slot::Unreadable(error) => Err(error.take()),
            Slot::Malformed(_) | Slot::Recorded(_) => Ok(true),
        }
    }

    /// The recorded owner, or the error that reports why there is none.
    pub(super) fn required(&self) -> Result<&NativeSessionOwner> {
        match self.slot() {
            Slot::Recorded(owner) => Ok(owner),
            Slot::Absent(error) | Slot::Malformed(error) | Slot::Unreadable(error) => {
                Err(error.take())
            }
        }
    }

    /// The recorded owner, `None` for a missing record or one that cannot be decoded. An
    /// unreadable record is its read's error.
    pub(super) fn recorded(&self) -> Result<Option<&NativeSessionOwner>> {
        match self.slot() {
            Slot::Recorded(owner) => Ok(Some(owner)),
            Slot::Absent(_) | Slot::Malformed(_) => Ok(None),
            Slot::Unreadable(error) => Err(error.take()),
        }
    }

    pub(super) fn bound(&self) -> bool {
        self.owner()
            .is_some_and(|owner| bound(owner, self.expected_session_id))
    }

    pub(super) fn trusted(&self) -> bool {
        self.owner()
            .is_some_and(|owner| trusted(owner, self.expected_session_id))
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    pub(super) fn controls_terminal(&self) -> bool {
        self.owner()
            .is_some_and(|owner| controls_terminal(owner, self.expected_session_id))
    }

    /// The attestation of the recorded process (`observe_owner_record`), kept while decided.
    /// Only a recorded owner is attested; without one the answer is that nothing can be judged.
    pub(super) fn attestation(&self) -> OwnerAttestation {
        if let Some(kept) = self.attestation.borrow().as_ref() {
            return kept.clone();
        }
        let Some(owner) = self.owner() else {
            if cfg!(debug_assertions) {
                panic!("the close decision asked for the attestation of no recorded owner");
            }
            return OwnerAttestation {
                process: ProcessObservation::Unknown("no Owner record to attest".into()),
                control: ControlAttestation::NotRecorded,
                pid_alive: None,
            };
        };
        let attestation = self.observation.observe_owner_record(owner);
        if decided(&attestation) {
            *self.attestation.borrow_mut() = Some(attestation.clone());
        }
        attestation
    }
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
