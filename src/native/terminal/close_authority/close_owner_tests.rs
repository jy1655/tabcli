// What the close decision consults about the Owner, over real Records: the Owner record the
// close transaction read, consulted once and only where the decision needs it, and the
// attestation of its process, kept while decided and asked again while undecided.
use super::test_support::TestObservation;
use super::*;
use crate::native::process_identity::{Attested, Gone};
use crate::native::session::owner::ControlAttestation;
use crate::native::session::{CoreRecord, Store};
#[cfg(any(target_os = "macos", target_os = "linux"))]
use std::cell::Cell;

const ID: &str = "session-test";
// A process ID that no system hands out, so an attestation that a test does not script
// finds the process gone.
const PID: u32 = 2_000_000_000;

fn bound_owner() -> NativeSessionOwner {
    NativeSessionOwner {
        pid: PID,
        managed_session_id: Some(ID.into()),
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        terminal_tty: Some("/dev/test".into()),
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        terminal_tty_device: Some(1),
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        process_group: Some(PID),
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        terminal_process_group: Some(PID),
        #[cfg(target_os = "macos")]
        process_start_seconds: Some(1_790_000_000),
        #[cfg(target_os = "macos")]
        process_start_microseconds: Some(42),
        #[cfg(target_os = "linux")]
        linux_birth: Some(crate::native::terminal::LinuxBirth {
            boot_id: "00112233-4455-6677-8899-aabbccddeeff".parse().unwrap(),
            starttime_ticks: 42,
        }),
        #[cfg(windows)]
        windows_process_identity: Some(crate::native::terminal::WindowsProcessIdentity {
            creation_time: 42,
            executable_path: r"C:\tabcli\tabcli.exe".into(),
        }),
        ..NativeSessionOwner::default()
    }
}

fn foreign_owner() -> NativeSessionOwner {
    NativeSessionOwner {
        managed_session_id: Some("session-foreign".into()),
        ..bound_owner()
    }
}

fn live() -> OwnerAttestation {
    OwnerAttestation {
        process: ProcessObservation::Live(Attested::Incarnation),
        control: ControlAttestation::Verified,
        pid_alive: Some(true),
    }
}

fn exited() -> OwnerAttestation {
    OwnerAttestation {
        process: ProcessObservation::Gone(Gone::Exited),
        control: ControlAttestation::NotRecorded,
        pid_alive: Some(false),
    }
}

/// The Owner record a session directory holds.
#[derive(Clone, Copy, Debug)]
enum Shape {
    Absent,
    Malformed,
    Unreadable,
    Bound,
    Foreign,
}

fn records(shape: Shape, state: SessionState, phase: Option<launch::Phase>) -> tempfile::TempDir {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::open_unchecked(directory.path());
    crate::native::session::update_status(directory.path(), state, None, None).unwrap();
    if let Some(phase) = phase {
        store
            .record(CoreRecord::Launch)
            .write_json(&launch::Record {
                schema: 1,
                claim_token: "claim-test".into(),
                deadline_unix_ms: 1,
                phase,
            })
            .unwrap();
    }
    let path = store.record(CoreRecord::Owner).path().to_owned();
    match shape {
        Shape::Absent => {}
        Shape::Malformed => std::fs::write(&path, b"{").unwrap(),
        Shape::Unreadable => std::fs::create_dir(&path).unwrap(),
        Shape::Bound => store.write_owner(&bound_owner()).unwrap(),
        Shape::Foreign => store.write_owner(&foreign_owner()).unwrap(),
    }
    directory
}

// The kind whose core does not keep its terminals that each OS's decision runs.
fn ordinary_kind() -> terminal::TerminalKind {
    if cfg!(windows) {
        terminal::TerminalKind::WindowsConsole
    } else {
        terminal::TerminalKind::Ghostty
    }
}

// A writer that ignores the lifecycle lock replaces the Owner record while the decision runs.
// The decision judges the record the close transaction read; the fresh ownership proof is the
// check that reads the record again (`a_record_replaced_during_the_close_fails_its_fresh_proof`).
#[test]
fn a_record_replaced_during_the_decision_does_not_change_it() {
    let kind = ordinary_kind();
    let directory = records(
        Shape::Bound,
        SessionState::Failed,
        Some(launch::Phase::Pending),
    );
    let store = Store::open_unchecked(directory.path());
    let surface = TerminalSession::new(kind, "42".into()).with_binding(Some(ID.into()));
    let deadline = crate::native::session::close::budget::close_deadline();
    let observation = TestObservation::on_records(directory.path(), ID, &surface, deadline)
        .with_owner_record(|_| {
            store.write_owner(&foreign_owner()).unwrap();
            live()
        })
        .with_proof(|| Ok(()))
        .with_presence(|| Ok(false));
    #[cfg(windows)]
    let observation =
        observation.with_console_owner(|_| ProcessObservation::Live(Attested::Incarnation));
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    let observation = observation.with_evidence(terminal::close_evidence(kind));
    let result = observation.decide(ID, &surface, deadline);
    assert_eq!(
        store.owner().unwrap().managed_session_id.as_deref(),
        Some("session-foreign")
    );
    assert_eq!(
        result.unwrap(),
        TerminalCloseAuthority::LiveOwner,
        "{:?}",
        observation.calls()
    );
}

// The decision consults the Owner record once, where it first needs the Owner, and never on a
// route that decides without it: a Herdr handle bound to another Session, and on Linux the
// tmux server the close created.
#[test]
fn the_decision_consults_its_owner_only_where_needed() {
    let deadline = crate::native::session::close::budget::close_deadline();
    let herdr = TerminalSession::new(terminal::TerminalKind::Herdr, "t7".into())
        .with_binding(Some(ID.into()));

    let directory = records(Shape::Bound, SessionState::Ready, None);
    let foreign = herdr.clone().with_binding(Some("session-other".into()));
    let observation = TestObservation::on_records(directory.path(), ID, &foreign, deadline)
        .with_owner_record(|_| panic!("a foreign handle observes no owner"))
        .with_presence(|| panic!("a foreign handle asks no presence"))
        .with_proof(|| panic!("a foreign handle asks no proof"));
    assert!(observation.decide(ID, &foreign, deadline).is_err());
    assert!(
        !observation.calls().contains(&"read-owner"),
        "{:?}",
        observation.calls()
    );

    #[cfg(target_os = "linux")]
    {
        let tmux = TerminalSession::new(terminal::TerminalKind::Tmux, "pane".into())
            .with_binding(Some(ID.into()));
        let observation = TestObservation::on_records(directory.path(), ID, &tmux, deadline)
            .with_created_host(|| Ok(Some(ProcessObservation::Gone(Gone::Exited))));
        assert_eq!(
            observation.decide(ID, &tmux, deadline).unwrap(),
            TerminalCloseAuthority::Absent
        );
        assert!(observation.calls().is_empty(), "{:?}", observation.calls());
    }

    for kind in [ordinary_kind(), terminal::TerminalKind::Herdr] {
        for shape in [
            Shape::Absent,
            Shape::Malformed,
            Shape::Unreadable,
            Shape::Bound,
            Shape::Foreign,
        ] {
            for cause in [CloseCause::Explicit, CloseCause::Cleanup] {
                let directory = records(shape, SessionState::Ready, None);
                let surface = TerminalSession::new(kind, "42".into()).with_binding(Some(ID.into()));
                let observation =
                    TestObservation::on_records(directory.path(), ID, &surface, deadline)
                        .with_cause(cause)
                        .with_owner_record(|_| exited())
                        .with_proof(|| Ok(()))
                        .with_presence(|| Ok(false));
                #[cfg(windows)]
                let observation =
                    observation.with_console_owner(|_| ProcessObservation::Gone(Gone::Exited));
                #[cfg(any(target_os = "macos", target_os = "linux"))]
                let observation = observation
                    .with_evidence(terminal::close_evidence(kind))
                    .with_pid_alive(|_| false)
                    .with_attest(|| Ok(()));
                let result = observation.decide(ID, &surface, deadline);
                let calls = observation.calls();
                let label = format!("{kind:?} {shape:?} {cause:?}: {result:?} {calls:?}");
                let count = |name: &str| calls.iter().filter(|call| **call == name).count();
                assert_eq!(count("read-owner"), 1, "{label}");
                assert_eq!(count("owner-present") + count("owner"), 0, "{label}");
                assert!(count("owner-record") <= 1, "{label}");
            }
        }
    }
}

// The errors a missing, malformed or unreadable Owner record reports where the decision
// needs it: a Ghostty teardown intent validates against the recorded owner, and a Herdr close
// on the creation record keeps why no live owner was verified only for an unreadable record.
#[cfg(any(target_os = "macos", target_os = "linux"))]
#[test]
fn an_owner_record_the_decision_cannot_use_reports_its_read() {
    let deadline = crate::native::session::close::budget::close_deadline();
    let ghostty = TerminalSession::new(terminal::TerminalKind::Ghostty, "42".into())
        .with_binding(Some(ID.into()));
    for shape in [Shape::Absent, Shape::Malformed, Shape::Unreadable] {
        let directory = records(Shape::Bound, SessionState::Ready, None);
        let store = Store::open_unchecked(directory.path());
        crate::native::session::close::record_terminal_teardown_intent(
            &store,
            ID,
            &ghostty,
            &bound_owner(),
            PID,
            "owner teardown",
        )
        .unwrap();
        let path = store.record(CoreRecord::Owner).path().to_owned();
        std::fs::remove_file(&path).unwrap();
        match shape {
            Shape::Malformed => std::fs::write(&path, b"{").unwrap(),
            Shape::Unreadable => std::fs::create_dir(&path).unwrap(),
            _ => {}
        }
        let observation = TestObservation::on_records(directory.path(), ID, &ghostty, deadline)
            .with_presence(|| panic!("a refused teardown intent asks no presence"));
        let error = observation.decide(ID, &ghostty, deadline).unwrap_err();
        match shape {
            Shape::Absent => {
                assert_eq!(
                    error.to_string(),
                    format!("failed to read {}", path.display())
                );
                assert_eq!(
                    error
                        .root_cause()
                        .downcast_ref::<std::io::Error>()
                        .map(std::io::Error::kind),
                    Some(std::io::ErrorKind::NotFound)
                );
            }
            Shape::Malformed => {
                assert_eq!(
                    error.to_string(),
                    format!("invalid JSON in {}", path.display())
                );
                assert!(error.root_cause().is::<serde_json::Error>());
            }
            _ => assert_eq!(
                format!("{error:#}"),
                format!("refusing non-regular session file: {}", path.display())
            ),
        }
    }

    let herdr = TerminalSession::new(terminal::TerminalKind::Herdr, "t7".into())
        .with_binding(Some(ID.into()));
    for shape in [Shape::Malformed, Shape::Unreadable] {
        let directory = records(shape, SessionState::Ready, None);
        let path = Store::open_unchecked(directory.path())
            .record(CoreRecord::Owner)
            .path()
            .to_owned();
        let observation = TestObservation::on_records(directory.path(), ID, &herdr, deadline)
            .with_evidence(terminal::close_evidence(terminal::TerminalKind::Herdr));
        let result = observation.decide(ID, &herdr, deadline);
        let Ok(TerminalCloseAuthority::CreatedSurface(evidence)) = &result else {
            panic!("{shape:?}: {result:?}");
        };
        assert_eq!(
            evidence.unverified(),
            match shape {
                Shape::Unreadable => Some(format!(
                    "its owner record could not be read: refusing non-regular session file: {}",
                    path.display()
                )),
                _ => None,
            }
            .as_deref(),
            "{shape:?}"
        );
    }
}

// An explicit close of a failed start whose unchanged, bound owner cannot be judged at first
// and is then seen live: the undecided answer is asked again, so the live owner whose surface
// is proven absent is ended.
#[cfg(any(target_os = "macos", target_os = "linux"))]
#[test]
fn an_owner_first_undecided_then_live_reaches_its_teardown() {
    let directory = records(
        Shape::Bound,
        SessionState::Failed,
        Some(launch::Phase::Spawning),
    );
    let surface = TerminalSession::new(terminal::TerminalKind::Ghostty, "42".into())
        .with_binding(Some(ID.into()));
    let deadline = crate::native::session::close::budget::close_deadline();
    let asked = Cell::new(0);
    let observation = TestObservation::on_records(directory.path(), ID, &surface, deadline)
        .with_owner_record(|_| {
            asked.set(asked.get() + 1);
            if asked.get() == 1 {
                OwnerAttestation {
                    process: ProcessObservation::Unknown("owner inspection failed".into()),
                    control: ControlAttestation::NotRecorded,
                    pid_alive: None,
                }
            } else {
                live()
            }
        })
        .with_evidence(terminal::close_evidence(terminal::TerminalKind::Ghostty))
        .with_proof(|| bail!("injected full ownership proof failure"))
        .with_presence(|| Ok(false))
        .with_attest(|| Ok(()));
    assert_eq!(
        observation.decide(ID, &surface, deadline).unwrap(),
        TerminalCloseAuthority::OwnerTeardown
    );
    assert_eq!(asked.get(), 2);
}

// The same close with an owner seen live that exits before the decision's dead-owner rules: the
// live answer is kept, the ownership proof fails, the surface is proven absent, and the fresh
// re-verification of the owner refuses. Nothing is ended, and the next close finds the owner
// gone.
#[cfg(any(target_os = "macos", target_os = "linux"))]
#[test]
fn an_owner_seen_live_that_exits_during_the_decision_refuses_the_close() {
    let directory = records(
        Shape::Bound,
        SessionState::Failed,
        Some(launch::Phase::Spawning),
    );
    let surface = TerminalSession::new(terminal::TerminalKind::Ghostty, "42".into())
        .with_binding(Some(ID.into()));
    let deadline = crate::native::session::close::budget::close_deadline();
    let asked = Cell::new(0);
    let observation = TestObservation::on_records(directory.path(), ID, &surface, deadline)
        .with_owner_record(|_| {
            asked.set(asked.get() + 1);
            if asked.get() == 1 { live() } else { exited() }
        })
        .with_evidence(terminal::close_evidence(terminal::TerminalKind::Ghostty))
        .with_proof(|| bail!("injected full ownership proof failure"))
        .with_presence(|| Ok(false))
        .with_attest(|| bail!("the native-session owner is gone"));
    let result = observation.decide(ID, &surface, deadline);
    assert_eq!(
        result.map_err(|error| error.to_string()),
        Err("the native-session owner is gone".to_owned()),
        "{:?}",
        observation.calls()
    );
    assert_eq!(asked.get(), 1);
}

// Which attestation of the recorded process the decision keeps: a failed start that is not
// failed asks first, and the dead-owner rules after it. A decided answer (gone, a live process
// with only its PID recorded, a live incarnation whose control is verified or not recorded) is
// asked once; an undecided one is asked again, and here the owner is then seen live.
#[cfg(any(target_os = "macos", target_os = "linux"))]
#[test]
fn a_decided_attestation_is_kept_and_an_undecided_one_asked_again() {
    let incarnation = |control| OwnerAttestation {
        process: ProcessObservation::Live(Attested::Incarnation),
        control,
        pid_alive: Some(true),
    };
    let rows: Vec<(&str, OwnerAttestation, usize, TerminalCloseAuthority)> = vec![
        ("exited", exited(), 1, TerminalCloseAuthority::Absent),
        (
            "reused",
            OwnerAttestation {
                process: ProcessObservation::Gone(Gone::Reused("another birth".into())),
                ..exited()
            },
            1,
            TerminalCloseAuthority::Absent,
        ),
        (
            "PID only",
            OwnerAttestation {
                process: ProcessObservation::Live(Attested::PidOnly),
                control: ControlAttestation::NotRecorded,
                pid_alive: Some(true),
            },
            1,
            TerminalCloseAuthority::Absent,
        ),
        ("verified", live(), 1, TerminalCloseAuthority::LiveOwner),
        (
            "control not recorded",
            incarnation(ControlAttestation::NotRecorded),
            1,
            TerminalCloseAuthority::LiveOwner,
        ),
        (
            "process unknown",
            OwnerAttestation {
                process: ProcessObservation::Unknown("owner inspection failed".into()),
                control: ControlAttestation::NotRecorded,
                pid_alive: None,
            },
            2,
            TerminalCloseAuthority::LiveOwner,
        ),
        (
            "control changed",
            incarnation(ControlAttestation::Changed("owner TTY changed".into())),
            2,
            TerminalCloseAuthority::LiveOwner,
        ),
        (
            "control unknown",
            incarnation(ControlAttestation::Unknown(
                "control inspection failed".into(),
            )),
            2,
            TerminalCloseAuthority::LiveOwner,
        ),
    ];
    let surface = TerminalSession::new(terminal::TerminalKind::Ghostty, "42".into())
        .with_binding(Some(ID.into()));
    for (label, first, asks, expected) in rows {
        let directory = records(
            Shape::Bound,
            SessionState::Ready,
            Some(launch::Phase::Spawning),
        );
        let deadline = crate::native::session::close::budget::close_deadline();
        let asked = Cell::new(0);
        let observation = TestObservation::on_records(directory.path(), ID, &surface, deadline)
            .with_owner_record(|_| {
                asked.set(asked.get() + 1);
                if asked.get() == 1 {
                    first.clone()
                } else {
                    live()
                }
            })
            .with_evidence(terminal::close_evidence(terminal::TerminalKind::Ghostty))
            .with_proof(|| Ok(()))
            .with_presence(|| Ok(false));
        assert_eq!(
            observation.decide(ID, &surface, deadline).unwrap(),
            expected,
            "{label}"
        );
        assert_eq!(asked.get(), asks, "{label}");
    }
}

// The exact close intent of a close that ended its owner resumes that close only when the
// intent names the recorded owner and its attestation finds the process gone; any other answer,
// or no intent, leaves the dead-owner and live-owner rules.
#[cfg(any(target_os = "macos", target_os = "linux"))]
#[test]
fn an_exact_close_intent_resumes_only_a_gone_owner() {
    let reused = || OwnerAttestation {
        process: ProcessObservation::Gone(Gone::Reused("another birth".into())),
        ..exited()
    };
    let pid_only = || OwnerAttestation {
        process: ProcessObservation::Live(Attested::PidOnly),
        control: ControlAttestation::NotRecorded,
        pid_alive: Some(true),
    };
    let unknown = || OwnerAttestation {
        process: ProcessObservation::Unknown("owner inspection failed".into()),
        control: ControlAttestation::NotRecorded,
        pid_alive: None,
    };
    type Row = (
        &'static str,
        bool,
        fn() -> OwnerAttestation,
        TerminalCloseAuthority,
    );
    let rows: [Row; 7] = [
        (
            "intent, exited",
            true,
            exited,
            TerminalCloseAuthority::SurfaceOnly,
        ),
        (
            "intent, reused",
            true,
            reused,
            TerminalCloseAuthority::SurfaceOnly,
        ),
        (
            "intent, live",
            true,
            live,
            TerminalCloseAuthority::LiveOwner,
        ),
        (
            "intent, PID only",
            true,
            pid_only,
            TerminalCloseAuthority::Absent,
        ),
        (
            "intent, unknown",
            true,
            unknown,
            TerminalCloseAuthority::Absent,
        ),
        (
            "no intent, exited",
            false,
            exited,
            TerminalCloseAuthority::Absent,
        ),
        (
            "no intent, reused",
            false,
            reused,
            TerminalCloseAuthority::Absent,
        ),
    ];
    let surface = TerminalSession::new(terminal::TerminalKind::Ghostty, "42".into())
        .with_binding(Some(ID.into()));
    for (label, intent, answer, expected) in rows {
        let directory = records(Shape::Bound, SessionState::Ready, None);
        if intent {
            crate::native::session::close::record_terminal_close_intent(
                &Store::open_unchecked(directory.path()),
                ID,
                &surface,
                &bound_owner(),
            )
            .unwrap();
        }
        let deadline = crate::native::session::close::budget::close_deadline();
        let observation = TestObservation::on_records(directory.path(), ID, &surface, deadline)
            .with_owner_record(|_| answer())
            .with_evidence(terminal::close_evidence(terminal::TerminalKind::Ghostty))
            .with_proof(|| Ok(()))
            .with_presence(|| Ok(false));
        assert_eq!(
            observation.decide(ID, &surface, deadline).unwrap(),
            expected,
            "{label}"
        );
    }
}
