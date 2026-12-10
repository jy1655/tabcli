// The close decision judges the Owner record that the close transaction read after claiming the
// handle, and decides again over the current record if a writer that ignores the lifecycle lock
// changed it. Each row runs the real close transaction (`close_for_cause`) and the production
// close adapter (`TestObservation::on_close`, which builds it as `close_owned_surface` does) and
// its dispatch (`close_windows` and `close_posix`), with only the system observations and the
// external actions scripted. `base-equivalence.md` in the router's reports compares every row
// with the same sequence on `03fcb69`.
use super::test_support::{Call, Show, TestObservation};
use super::*;
use crate::native::process_identity::{Attested, Gone};
use crate::native::session::owner::ControlAttestation;
use crate::native::session::{CoreRecord, Store};
use std::cell::RefCell;
use std::path::PathBuf;

const ID: &str = "session-test";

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

fn kind() -> terminal::TerminalKind {
    if cfg!(windows) {
        terminal::TerminalKind::WindowsConsole
    } else {
        terminal::TerminalKind::Ghostty
    }
}

/// The ordinary close's refusal of a present surface without a verified owner.
fn still_present(kind: terminal::TerminalKind) -> String {
    format!(
        "The recorded {} surface is still present. End it, then run `tabcli close-session {ID} --explicit` again.",
        kind.display_name()
    )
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

/// A close through the transaction for `cause`. At the closer's entry `replace` writes what a
/// lock-ignoring writer would; the decision observes an owner's process as `observe` answers
/// for it, and the surface as present.
fn close(
    directory: &Path,
    cause: CloseCause,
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
        cause,
        deadline,
        |_| live(),
        |surface, reading| {
            replace(&store);
            let observation =
                TestObservation::on_close(directory, ID, surface, cause, deadline, reading)
                    .with_trace(trace)
                    .with_owner_record(&observe)
                    .with_presence(|| Ok(true))
                    .with_proof(|| bail!("injected full ownership proof failure"));
            #[cfg(windows)]
            {
                observation
                    .with_console_owner(|owner| observe(owner).process)
                    .close_windows(actions)
            }
            #[cfg(target_os = "macos")]
            {
                observation
                    .with_evidence(terminal::close_evidence(surface.kind))
                    .with_pid_alive(|_| false)
                    .with_group_gone(|_| Ok(true))
                    .with_attest(|| bail!("injected re-verification failure"))
                    .close_posix(
                        || bail!("no owner teardown"),
                        |_| panic!("no owner teardown"),
                        |close| {
                            actions.0.borrow_mut().push(
                                match close {
                                    terminal::posix::OwnedSurfaceClose::LiveOwner => {
                                        "live-owner close"
                                    }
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
                    )
            }
        },
    )
}

/// The Owner records the decisions consulted, in order.
fn owners_read(trace: &RefCell<Vec<Call>>) -> Vec<String> {
    trace
        .borrow()
        .iter()
        .filter(|call| call.name == "read-owner")
        .map(|call| call.result.clone())
        .collect()
}

// A refusal: no action, and the handle as it was.
fn assert_refused(
    directory: &Path,
    handle: &Option<Vec<u8>>,
    result: Result<terminal::CloseOutcome>,
    expected: &str,
    actions: &Actions,
    label: &str,
) {
    let store = Store::open_unchecked(directory);
    assert_eq!(
        result.map_err(|error| format!("{error:#}")),
        Err(expected.to_owned()),
        "{label}: {:?}",
        actions.0.borrow()
    );
    assert!(actions.0.borrow().is_empty(), "{label}");
    assert_eq!(
        &store.record(CoreRecord::Terminal).bytes().unwrap(),
        handle,
        "{label}"
    );
}

// A failed start whose recorded owner has exited, its surface present. After the transaction
// read the record, a writer binds it to another session. The decision judges the record it was
// handed (the owner gone: the startup surface alone), finds the record changed, and decides
// again over the replacement, which verifies no owner: the present surface refuses the close.
#[test]
fn a_failed_start_whose_owner_record_changed_after_the_read_is_decided_on_the_replacement() {
    let (_root, directory, _) = session(
        kind(),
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
        CloseCause::Explicit,
        |store| store.write_owner(&foreign()).unwrap(),
        |_| exited(),
        &trace,
        &actions,
    );
    assert_refused(
        &directory,
        &handle,
        result,
        &still_present(kind()),
        &actions,
        "failed start",
    );
    assert_eq!(owners_read(&trace), [owner().show(), foreign().show()]);
}

// The same failed start with its record unchanged, for each cause: the decision judges the
// record it was handed, once, and grants the startup surface alone.
#[test]
fn a_failed_start_with_its_owner_record_unchanged_closes_its_startup_surface() {
    for cause in [CloseCause::Explicit, CloseCause::Cleanup] {
        let (_root, directory, _) = session(
            kind(),
            &owner(),
            SessionState::Failed,
            Some(launch::Phase::Spawning),
        );
        let trace = RefCell::new(Vec::new());
        let actions = Actions::default();
        let result = close(&directory, cause, |_| {}, |_| exited(), &trace, &actions);
        #[cfg(windows)]
        {
            assert!(result.is_err(), "{cause:?}");
            assert_eq!(*actions.0.borrow(), ["WindowsConsole adapter"], "{cause:?}");
        }
        #[cfg(target_os = "macos")]
        {
            assert_eq!(result.unwrap(), terminal::CloseOutcome::Closed, "{cause:?}");
            assert_eq!(*actions.0.borrow(), ["surface-only close"], "{cause:?}");
        }
        assert_eq!(owners_read(&trace), [owner().show()], "{cause:?}");
    }
}

// A writer binds the record to another session before the handle is claimed: the transaction
// reads the replacement after the claim, and the decision judges it once.
#[test]
fn a_record_changed_before_the_claim_is_the_one_the_close_judges() {
    let (_root, directory, _) = session(
        kind(),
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
    let path = directory.clone();
    let result = crate::native::session::primitives::with_step_at(
        "claiming the terminal handle for close",
        move || {
            Store::open_unchecked(&path)
                .write_owner(&foreign())
                .unwrap()
        },
        || {
            close(
                &directory,
                CloseCause::Explicit,
                |_| {},
                |_| exited(),
                &trace,
                &actions,
            )
        },
    );
    assert_refused(
        &directory,
        &handle,
        result,
        &still_present(kind()),
        &actions,
        "changed before the claim",
    );
    assert_eq!(owners_read(&trace), [foreign().show()]);
}

// A close that would resume the exact close intent naming its exited owner: the record the
// intent names is replaced after the transaction read it. The second decision, over the
// replacement, resumes nothing, and the present surface refuses the close.
#[cfg(target_os = "macos")]
#[test]
fn an_exact_close_intent_whose_owner_record_changed_after_the_read_is_decided_on_the_replacement() {
    let (_root, directory, surface) = session(kind(), &owner(), SessionState::Ready, None);
    let store = Store::open_unchecked(&directory);
    crate::native::session::close::record_terminal_close_intent(&store, ID, &surface, &owner())
        .unwrap();
    let handle = store.record(CoreRecord::Terminal).bytes().unwrap();
    let trace = RefCell::new(Vec::new());
    let actions = Actions::default();
    let result = close(
        &directory,
        CloseCause::Explicit,
        |store| store.write_owner(&foreign()).unwrap(),
        |_| exited(),
        &trace,
        &actions,
    );
    assert_refused(
        &directory,
        &handle,
        result,
        &still_present(kind()),
        &actions,
        "exact intent",
    );
    assert_eq!(owners_read(&trace), [owner().show(), foreign().show()]);
}

// A close that replays its teardown intent, which names the owner whose record the transaction
// read: that record is bound to another session after the read. The second decision validates
// the intent against the replacement, which the intent does not name.
#[cfg(target_os = "macos")]
#[test]
fn a_teardown_intent_whose_owner_record_changed_after_the_read_is_judged_on_the_replacement() {
    let (_root, directory, surface) = session(kind(), &owner(), SessionState::Ready, None);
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
    let trace = RefCell::new(Vec::new());
    let actions = Actions::default();
    let result = close(
        &directory,
        CloseCause::Explicit,
        |store| store.write_owner(&foreign()).unwrap(),
        |_| exited(),
        &trace,
        &actions,
    );
    assert_refused(
        &directory,
        &handle,
        result,
        "terminal teardown intent does not match the attested owner and exact handle",
        &actions,
        "teardown intent",
    );
    assert_eq!(owners_read(&trace), [owner().show(), foreign().show()]);
}

// The live owner A of a Terminal.app session whose app incarnation has ended is replaced by
// another valid, live owner B bound to the same session. The decision judges A (its ended app
// proves the surface absent) and selects the owner teardown, then finds the record changed and
// decides again over B: B's app runs, the proof fails and the surface is present, so the close
// keeps the proof's error and stops nothing.
#[cfg(target_os = "macos")]
#[test]
fn a_teardown_whose_owner_record_changed_after_the_read_is_decided_on_the_replacement() {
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
    let (_root, directory, _) = session(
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
    let trace = RefCell::new(Vec::new());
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
            TestObservation::on_close(
                &directory,
                ID,
                surface,
                CloseCause::Explicit,
                deadline,
                reading,
            )
            .with_trace(&trace)
            .with_evidence(&evidence)
            .with_owner_record(|_| live())
            .with_proof(|| bail!("injected full ownership proof failure"))
            .with_presence(|| Ok(true))
            .with_attest(verify)
            .close_posix(
                || verified_posix_terminal_owner_with(&directory, ID, surface, None, reads),
                |group| {
                    stops.borrow_mut().push(group);
                    Ok(())
                },
                |_| panic!("a refused teardown sends no surface close"),
            )
        },
    );
    let result = result.map_err(|error| format!("{error:#}"));
    assert!(
        stops.borrow().is_empty(),
        "stopped {:?}: {result:?}",
        stops.borrow()
    );
    assert_eq!(
        result,
        Err("injected full ownership proof failure".to_owned())
    );
    assert_eq!(owners_read(&trace), [a.show(), b.show()]);
    assert_eq!(store.record(CoreRecord::Terminal).bytes().unwrap(), handle);
}
