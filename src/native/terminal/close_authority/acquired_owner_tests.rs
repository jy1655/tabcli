// The close acts only on the Owner record its transaction read after claiming the handle. Each
// row runs the real close transaction (`close_for_cause`), hands the closer's reading to the
// production adapter, decides and checks through it (`authority`), and acts through the
// production dispatch over recording actions. A writer that ignores the lifecycle lock replaces
// the record at the closer's entry: after the transaction's read and before the decision first
// consults the Owner.
use super::test_support::{Call, Show, TestObservation};
use super::*;
use crate::native::process_identity::{Attested, Gone};
use crate::native::session::owner::ControlAttestation;
use crate::native::session::{CoreRecord, Store};
use std::cell::RefCell;
use std::path::PathBuf;

const ID: &str = "session-test";
const CHANGED: &str =
    "native-session owner record changed during close. Retry to use the current records";

fn owner() -> NativeSessionOwner {
    NativeSessionOwner {
        pid: 4242,
        managed_session_id: Some(ID.into()),
        #[cfg(target_os = "macos")]
        terminal_tty: Some("/dev/ttys042".into()),
        #[cfg(target_os = "macos")]
        terminal_tty_device: Some(42),
        #[cfg(target_os = "macos")]
        process_group: Some(4242),
        #[cfg(target_os = "macos")]
        terminal_process_group: Some(4242),
        #[cfg(target_os = "macos")]
        process_start_seconds: Some(1_790_000_000),
        #[cfg(target_os = "macos")]
        process_start_microseconds: Some(42),
        #[cfg(windows)]
        windows_process_identity: Some(crate::native::terminal::WindowsProcessIdentity {
            creation_time: 42,
            executable_path: r"C:\tabcli\tabcli.exe".into(),
        }),
        ..NativeSessionOwner::default()
    }
}

/// The same owner record, bound to another session: what the lock-ignoring writer leaves.
fn foreign() -> NativeSessionOwner {
    NativeSessionOwner {
        managed_session_id: Some("session-foreign".into()),
        ..owner()
    }
}

fn exited() -> OwnerAttestation {
    OwnerAttestation {
        process: ProcessObservation::Gone(Gone::Exited),
        control: ControlAttestation::NotRecorded,
        pid_alive: Some(false),
    }
}

fn live() -> OwnerAttestation {
    OwnerAttestation {
        process: ProcessObservation::Live(Attested::Incarnation),
        control: ControlAttestation::Verified,
        pid_alive: Some(true),
    }
}

/// A session directory named after the session, with its handle, status, launch record and
/// Owner record, as the close transaction finds them.
fn session(
    kind: terminal::TerminalKind,
    owner: &NativeSessionOwner,
    state: SessionState,
    phase: Option<launch::Phase>,
) -> (tempfile::TempDir, PathBuf, TerminalSession) {
    let root = tempfile::tempdir().unwrap();
    let directory = root.path().join(ID);
    std::fs::create_dir(&directory).unwrap();
    let store = Store::open_unchecked(&directory);
    crate::native::session::update_status(&directory, state, None, None).unwrap();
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
    store.write_owner(owner).unwrap();
    let surface = TerminalSession::new(kind, "42".into()).with_binding(Some(ID.into()));
    store
        .record(CoreRecord::Terminal)
        .write_json(&surface)
        .unwrap();
    (root, directory, surface)
}

/// What the close's dispatch asked for.
#[derive(Default)]
struct Actions(RefCell<Vec<String>>);

#[cfg(windows)]
impl terminal::windows_dispatch::Adapters for Actions {
    fn adapter(
        &self,
        kind: terminal::TerminalKind,
    ) -> Result<&dyn terminal::windows_dispatch::WindowsTerminalAdapter> {
        self.0.borrow_mut().push(format!("{kind:?} adapter"));
        bail!("the recording dispatch reaches no adapter")
    }
}

/// `close-session --explicit` through the transaction. At the closer's entry `replace` writes
/// what a lock-ignoring writer would; the decision observes an owner's process as `observe`
/// answers for it, and the surface as present.
fn close(
    directory: &Path,
    replace: impl Fn(&Store),
    observe: impl Fn(&NativeSessionOwner) -> OwnerAttestation,
    trace: &RefCell<Vec<Call>>,
    actions: &Actions,
) -> Result<terminal::CloseOutcome> {
    let store = Store::open_unchecked(directory);
    let deadline = crate::native::session::close::budget::close_deadline();
    crate::native::session::close::close_for_cause(
        &store,
        None,
        CloseCause::Explicit,
        deadline,
        |_| live(),
        |surface, reading| {
            replace(&store);
            let observation = TestObservation::on_records(directory, ID, surface, deadline)
                .with_trace(trace)
                .with_owner_reading(reading)
                .with_owner_record(&observe)
                .with_presence(|| Ok(true))
                .with_proof(|| bail!("injected full ownership proof failure"));
            #[cfg(windows)]
            {
                let observation = observation.with_console_owner(|owner| observe(owner).process);
                close_windows_owned_surface_with(
                    || observation.authority(),
                    actions,
                    directory,
                    surface,
                    deadline,
                )
            }
            #[cfg(target_os = "macos")]
            {
                let observation = observation
                    .with_evidence(terminal::close_evidence(surface.kind))
                    .with_pid_alive(|_| false)
                    .with_group_gone(|_| Ok(true))
                    .with_attest(|| bail!("injected re-verification failure"));
                close_owned_surface_with(
                    || observation.authority(),
                    || {
                        actions.0.borrow_mut().push("owner teardown".into());
                        Ok(terminal::CloseOutcome::Missing.into())
                    },
                    |close| {
                        actions.0.borrow_mut().push(
                            match close {
                                terminal::posix::OwnedSurfaceClose::LiveOwner => "live-owner close",
                                terminal::posix::OwnedSurfaceClose::SurfaceOnly => {
                                    "surface-only close"
                                }
                                terminal::posix::OwnedSurfaceClose::CreatedSurface(_) => {
                                    "creation-record close"
                                }
                            }
                            .into(),
                        );
                        Ok(terminal::CloseOutcome::Closed)
                    },
                    deadline,
                )
            }
        },
    )
}

// Asserts the refusal: the changed record's error, no action, and the handle as it was.
fn assert_refused(
    directory: &Path,
    handle: &Option<Vec<u8>>,
    result: Result<terminal::CloseOutcome>,
    actions: &Actions,
    label: &str,
) {
    let store = Store::open_unchecked(directory);
    assert_eq!(
        result.map_err(|error| format!("{error:#}")),
        Err(CHANGED.to_owned()),
        "{label}: {:?}",
        actions.0.borrow()
    );
    assert!(actions.0.borrow().is_empty(), "{label}");
    assert_eq!(
        &store.record(CoreRecord::Terminal).bytes().unwrap(),
        handle,
        "{label}"
    );
    assert!(
        store
            .record(CoreRecord::TerminalClosing)
            .bytes()
            .unwrap()
            .is_none(),
        "{label}"
    );
}

// A failed start whose recorded owner has exited, with its surface present. The transaction
// reads the record bound to this session; a writer then binds it to another session. The
// decision judges the record it was handed (the owner gone, the startup surface alone), and the
// close refuses because the record changed, before any action.
#[test]
fn a_failed_start_closes_nothing_when_its_owner_record_changed_after_the_read() {
    #[cfg(windows)]
    let kind = terminal::TerminalKind::WindowsConsole;
    #[cfg(target_os = "macos")]
    let kind = terminal::TerminalKind::Ghostty;
    let (_root, directory, _) = session(
        kind,
        &owner(),
        SessionState::Failed,
        Some(launch::Phase::Spawning),
    );
    let handle = Store::open_unchecked(&directory)
        .record(CoreRecord::Terminal)
        .bytes()
        .unwrap();
    let trace = RefCell::new(Vec::new());
    let actions = Actions::default();
    let result = close(
        &directory,
        |store| store.write_owner(&foreign()).unwrap(),
        |observed| {
            assert_eq!(
                observed,
                &owner(),
                "the decision observes the record it was handed"
            );
            exited()
        },
        &trace,
        &actions,
    );
    assert_refused(&directory, &handle, result, &actions, "failed start");
    // The decision consulted the record the transaction read, not the replacement.
    assert!(
        trace
            .borrow()
            .contains(&Call::new("read-owner", &owner().show())),
        "{:?}",
        trace.borrow()
    );

    // The same close without the replacement grants the startup surface and reaches the
    // dispatch.
    let (_root, directory, _) = session(
        kind,
        &owner(),
        SessionState::Failed,
        Some(launch::Phase::Spawning),
    );
    let actions = Actions::default();
    let result = close(
        &directory,
        |_| {},
        |_| exited(),
        &RefCell::new(Vec::new()),
        &actions,
    );
    #[cfg(windows)]
    {
        assert!(result.is_err());
        assert_eq!(*actions.0.borrow(), ["WindowsConsole adapter"]);
    }
    #[cfg(target_os = "macos")]
    {
        assert_eq!(result.unwrap(), terminal::CloseOutcome::Closed);
        assert_eq!(*actions.0.borrow(), ["surface-only close"]);
    }
}

// A close that resumes the exact close intent naming its exited owner: the record that intent
// names is replaced before the decision consults it. The decision judges the record it was
// handed, which the intent names, and the close refuses because the record changed.
#[cfg(target_os = "macos")]
#[test]
fn an_exact_close_intent_closes_nothing_when_its_owner_record_changed_after_the_read() {
    let (_root, directory, surface) = session(
        terminal::TerminalKind::Ghostty,
        &owner(),
        SessionState::Ready,
        None,
    );
    let store = Store::open_unchecked(&directory);
    crate::native::session::close::record_terminal_close_intent(&store, ID, &surface, &owner())
        .unwrap();
    let handle = store.record(CoreRecord::Terminal).bytes().unwrap();
    let trace = RefCell::new(Vec::new());
    let actions = Actions::default();
    let result = close(
        &directory,
        |store| store.write_owner(&foreign()).unwrap(),
        |observed| {
            assert_eq!(
                observed,
                &owner(),
                "the decision observes the record it was handed"
            );
            exited()
        },
        &trace,
        &actions,
    );
    assert_refused(&directory, &handle, result, &actions, "exact intent");
    assert!(
        trace
            .borrow()
            .contains(&Call::new("close-intent", "Ok(true)")),
        "{:?}",
        trace.borrow()
    );
}

// A close that replays its teardown intent: the intent names the owner whose record the
// transaction read, and is validated against that record, not the replacement. The decision
// finds the owner exited and its group gone, and the close refuses because the record changed.
#[cfg(target_os = "macos")]
#[test]
fn a_teardown_intent_is_judged_against_the_record_the_close_read() {
    let (_root, directory, surface) = session(
        terminal::TerminalKind::Ghostty,
        &owner(),
        SessionState::Ready,
        None,
    );
    let store = Store::open_unchecked(&directory);
    crate::native::session::close::record_terminal_teardown_intent(
        &store,
        ID,
        &surface,
        &owner(),
        4242,
        "owner teardown",
    )
    .unwrap();
    let handle = store.record(CoreRecord::Terminal).bytes().unwrap();
    let intent = store
        .record(CoreRecord::TerminalCloseIntent)
        .bytes()
        .unwrap();
    let trace = RefCell::new(Vec::new());
    let actions = Actions::default();
    let result = close(
        &directory,
        |store| store.write_owner(&foreign()).unwrap(),
        |observed| {
            assert_eq!(
                observed,
                &owner(),
                "the decision observes the record it was handed"
            );
            exited()
        },
        &trace,
        &actions,
    );
    assert_refused(&directory, &handle, result, &actions, "teardown intent");
    assert_eq!(
        store
            .record(CoreRecord::TerminalCloseIntent)
            .bytes()
            .unwrap(),
        intent
    );
    assert!(
        trace.borrow().iter().any(|call| call.name == "group-gone"),
        "{:?}",
        trace.borrow()
    );
}

// The live owner A of a Terminal.app session whose app incarnation has ended is replaced by
// another valid, live owner B bound to the same session. The decision judges A: its ended app
// proves the surface absent, and the fresh re-verification passes for B. The close refuses
// because the record changed: it records no teardown intent and stops no group.
#[cfg(target_os = "macos")]
#[test]
fn a_teardown_stops_no_owner_when_the_owner_record_changed_after_the_read() {
    use terminal::ownership::{MacTerminalAppIdentity, NativeProcessIdentity, ProcessBirth};
    use terminal::posix_ownership::{ProcessReads, verified_posix_terminal_owner_with};
    let app = |pid, start_seconds| MacTerminalAppIdentity {
        pid,
        start_seconds,
        start_microseconds: 7,
    };
    let a = NativeSessionOwner {
        terminal_app: Some(app(456, 100)),
        ..owner()
    };
    let b = NativeSessionOwner {
        pid: 4343,
        terminal_tty: Some("/dev/ttys043".into()),
        terminal_tty_device: Some(43),
        process_group: Some(4343),
        terminal_process_group: Some(4343),
        process_start_seconds: Some(1_790_000_001),
        terminal_app: Some(app(457, 200)),
        ..owner()
    };
    let (_root, directory, surface) = session(
        terminal::TerminalKind::AppleTerminal,
        &a,
        SessionState::Ready,
        None,
    );
    let store = Store::open_unchecked(&directory);
    let handle = store.record(CoreRecord::Terminal).bytes().unwrap();
    // A's app incarnation has ended; B's runs.
    let evidence = terminal::macos::apple_terminal::close_evidence::with_observations(
        |pid| Ok((pid == 457).then_some((200, 7))),
        || Ok(vec![app(457, 200)]),
    );
    // B and its shell, as the fresh re-verification reads them.
    let identity = |pid: u32| {
        Ok(if pid == 4343 {
            NativeProcessIdentity {
                pid,
                parent_pid: 4000,
                terminal_tty_device: 43,
                process_group: 4343,
                terminal_process_group: 4343,
                birth: ProcessBirth::Macos(1_790_000_001, 42),
            }
        } else {
            assert_eq!(pid, 4000, "the re-verification reads B and its shell");
            NativeProcessIdentity {
                pid,
                parent_pid: 1,
                terminal_tty_device: 43,
                process_group: 4000,
                terminal_process_group: 4343,
                birth: ProcessBirth::Macos(1, 0),
            }
        })
    };
    let tty_device = |_: &Path| Ok(43);
    let reads = ProcessReads {
        identity: &identity,
        tty_device: &tty_device,
    };
    let stops = RefCell::new(Vec::new());
    let deadline = crate::native::session::close::budget::close_deadline();
    let result = crate::native::session::close::close_for_cause(
        &store,
        None,
        CloseCause::Explicit,
        deadline,
        |_| live(),
        |surface, reading| {
            store.write_owner(&b).unwrap();
            let verify = || {
                verified_posix_terminal_owner_with(&directory, ID, surface, None, reads).map(|_| ())
            };
            let observation = TestObservation::on_records(&directory, ID, surface, deadline)
                .with_owner_reading(reading)
                .with_evidence(&evidence)
                .with_owner_record(|observed| {
                    assert_eq!(
                        observed, &a,
                        "the decision observes the record it was handed"
                    );
                    live()
                })
                .with_proof(|| panic!("an ended app grants no ownership proof"))
                .with_presence(|| panic!("an ended app proves the surface absent"))
                .with_attest(verify);
            close_owned_surface_with(
                || observation.authority(),
                || {
                    observation.owner_teardown(
                        || verified_posix_terminal_owner_with(&directory, ID, surface, None, reads),
                        |group| {
                            stops.borrow_mut().push(group);
                            Ok(())
                        },
                    )
                },
                |_| panic!("a teardown sends no surface close"),
                deadline,
            )
        },
    );
    let result = result.map_err(|error| format!("{error:#}"));
    assert!(
        stops.borrow().is_empty(),
        "stopped {:?}: {result:?}",
        stops.borrow()
    );
    assert_eq!(result, Err(CHANGED.to_owned()));
    assert!(
        store
            .record(CoreRecord::TerminalCloseIntent)
            .bytes()
            .unwrap()
            .is_none()
    );
    assert_eq!(store.record(CoreRecord::Terminal).bytes().unwrap(), handle);
    let _ = surface;
}
