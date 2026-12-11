//! These tests cover the close transaction's use of its cause when it encounters a Copy. An
//! explicit close settles an ended Copy from its records, and the cleanup after a refused reopen
//! refuses it and changes nothing. Each test
//! starts at the production call that states the cause: `close-session --explicit` through
//! `native::run`, and `close_surface_after_reopen_verification_failure` for the cleanup. Neither
//! the fixture nor the test passes a cause of its own.
//!
//! The transaction meets the Copy at one of two points. "At the first reading" the records show it
//! when the close takes the lifecycle lock. "After Repair" they show it only once Repair has run
//! under that lock: the fixture is a launch of this OS whose receipt deadline has passed, and
//! another OS's Owner record arrives when Repair fails the launch. That arrival is the scripted
//! external action; Repair's status write is the only thing that can raise the hook it rides on,
//! and the advanced status generation shows that Repair ran before the Copy was settled or refused.
use super::{
    ReopenGate, close_surface_after_reopen_verification_failure, reopen_refusal,
    reopen_refusal_gate,
};
use crate::native::session::launch::test_support::pending_launch;
use crate::native::session::primitives::STATE_DIR_ENV;
use crate::native::session::primitives::close_io_test::{self, Point};
use crate::native::session::{CoreRecord, Reader, SessionState, Store, update_status};
use crate::native::terminal::ownership::NativeSessionOwner;
use std::cell::Cell;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::rc::Rc;
use std::time::{Duration, Instant};

const CHILD: &str = "TABCLI_TEST_COPY_CAUSE_CHILD";
const PREFIX: &str = "session-copycause-";

/// The OS this test's Copy names: another one than the OS that runs it.
fn origin() -> &'static str {
    if cfg!(windows) { "macOS" } else { "Windows" }
}

/// An Owner record bound to `id` that carries only another OS's process identity.
fn foreign_owner(id: &str) -> NativeSessionOwner {
    let mut owner = NativeSessionOwner {
        pid: std::process::id(),
        managed_session_id: Some(id.into()),
        ..Default::default()
    };
    if cfg!(windows) {
        owner.process_start_seconds = Some(7);
    } else {
        owner.windows_process_identity = Some(crate::native::terminal::WindowsProcessIdentity {
            creation_time: 1,
            executable_path: "foreign.exe".into(),
        });
    }
    owner
}

fn id_of(directory: &Path) -> String {
    directory.file_name().unwrap().to_str().unwrap().to_owned()
}

fn snapshot(store: &Store) -> Vec<Option<Vec<u8>>> {
    [
        CoreRecord::Owner,
        CoreRecord::Terminal,
        CoreRecord::TerminalClosing,
        CoreRecord::TerminalClosed,
        CoreRecord::Closed,
        CoreRecord::Status,
        CoreRecord::TurnClaim,
        CoreRecord::Launch,
    ]
    .map(|name| store.record(name).bytes().unwrap())
    .to_vec()
}

/// An ended Copy whose records show it from the start.
fn copy_from_the_start(root: &Path) -> (PathBuf, Store) {
    let directory = tempfile::Builder::new()
        .prefix(PREFIX)
        .tempdir_in(root)
        .unwrap()
        .keep();
    std::fs::create_dir(directory.join("events")).unwrap();
    update_status(&directory, SessionState::Exited, None, None).unwrap();
    let store = Store::open_unchecked(&directory);
    store
        .write_owner(&foreign_owner(&id_of(&directory)))
        .unwrap();
    (directory, store)
}

/// A pending launch of this OS whose receipt deadline has passed, so that Repair fails it.
fn expired_launch(root: &Path) -> (PathBuf, Store) {
    let (directory, store, _) = pending_launch(PREFIX, root, Duration::from_secs(60));
    let directory = directory.keep();
    let mut receipt = crate::native::session::launch::read(&store)
        .unwrap()
        .unwrap();
    receipt.deadline_unix_ms = 1;
    store
        .record(CoreRecord::Launch)
        .write_json(&receipt)
        .unwrap();
    (directory, store)
}

/// Runs `close` while another OS's Owner record arrives at the first status lock it requests,
/// and returns its result with the number of times that lock was requested.
fn with_copy_arriving_during_repair<T>(directory: &Path, close: impl FnOnce() -> T) -> (T, u32) {
    let requests = Rc::new(Cell::new(0));
    let counted = requests.clone();
    let owner = foreign_owner(&id_of(directory));
    let directory = directory.to_owned();
    let result = close_io_test::during(
        move |point| {
            if point == Point::BeforeLock("status") {
                counted.set(counted.get() + 1);
                if counted.get() == 1 {
                    Store::open_unchecked(&directory)
                        .write_owner(&owner)
                        .unwrap();
                }
            }
        },
        close,
    );
    (result, requests.get())
}

fn cleanup(directory: &Path) -> anyhow::Error {
    let error = close_surface_after_reopen_verification_failure(
        directory,
        &id_of(directory),
        reopen_refusal(ReopenGate::ReopenConflict, "a live holder remains".into()),
        Instant::now() + Duration::from_secs(60),
    );
    assert_eq!(
        reopen_refusal_gate(&error),
        Some(ReopenGate::ReopenConflict)
    );
    error
}

fn refused_cleanup(directory: &Path) -> String {
    format!(
        "the reopened session {} could not be closed and may still hold the conversation: This session was recorded on {}. Only an explicit close can settle it from its records.: reopen refused (reopen-conflict): a live holder remains",
        id_of(directory),
        origin()
    )
}

/// Runs `close-session <id> --explicit` as the command line does.
fn explicit_close_command(directory: &Path) -> anyhow::Result<()> {
    let id = id_of(directory);
    let command = crate::native::parse_args(["close-session", id.as_str(), "--explicit"]).unwrap();
    crate::native::run(command)
}

/// Runs `test` again as a child of this test binary whose state root is a new temporary
/// directory, and returns `None`; in that child it returns the state root. The command resolves
/// the session directory from the state root alone.
fn in_child_with_state_root(test: &str) -> Option<PathBuf> {
    if crate::native::tests::is_child_run(CHILD) {
        return Some(Reader::state_root().unwrap());
    }
    let root = tempfile::tempdir().unwrap();
    let (_token, child) = crate::native::tests::child_run_token(CHILD);
    let output = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", test, "--nocapture", "--test-threads=1"])
        .envs(child)
        .env(STATE_DIR_ENV, root.path())
        .output()
        .unwrap();
    crate::native::tests::assert_child_ran_this_test(&output);
    None
}

// The cleanup refuses a Copy that its records show from the start and leaves every record as
// it was. An explicit close settles the same records (see the next test).
#[test]
fn a_cleanup_refuses_an_ended_copy_shown_at_the_first_reading() {
    let root = tempfile::tempdir().unwrap();
    let (directory, store) = copy_from_the_start(root.path());
    let before = snapshot(&store);
    let error = cleanup(&directory);
    assert_eq!(format!("{error:#}"), refused_cleanup(&directory));
    assert_eq!(snapshot(&store), before);
}

#[test]
fn an_explicit_close_command_settles_an_ended_copy_shown_at_the_first_reading() {
    let Some(root) = in_child_with_state_root(
        "native::reopen::copy_cause_tests::an_explicit_close_command_settles_an_ended_copy_shown_at_the_first_reading",
    ) else {
        return;
    };
    let (directory, store) = copy_from_the_start(&root);
    let generation = store.status().unwrap().generation;
    explicit_close_command(&directory).unwrap();
    let closed = store.closed_if_present().unwrap().unwrap();
    assert_eq!(closed.state, SessionState::Closed);
    assert_eq!(closed.generation, generation + 1);
    assert_eq!(
        closed.error.as_deref(),
        Some("settled from its records alone; no terminal or process was observed or closed")
    );
    assert_eq!(
        store.record(CoreRecord::Status).bytes().unwrap(),
        store.record(CoreRecord::Closed).bytes().unwrap()
    );
}

// The cleanup refuses a Copy that the records show only after Repair, under the same lock. Repair
// has failed the launch; the Copy itself is neither settled nor closed.
#[test]
fn a_cleanup_refuses_an_ended_copy_shown_only_after_repair() {
    let root = tempfile::tempdir().unwrap();
    let (directory, store) = expired_launch(root.path());
    let generation = store.status().unwrap().generation;
    let (error, requests) = with_copy_arriving_during_repair(&directory, || cleanup(&directory));
    assert!(requests >= 1);
    assert_eq!(format!("{error:#}"), refused_cleanup(&directory));
    let status = store.status().unwrap();
    assert_eq!(status.state, SessionState::Failed);
    assert_eq!(status.generation, generation + 1);
    assert!(store.closed_if_present().unwrap().is_none());
    assert_eq!(
        store.owner().unwrap(),
        foreign_owner(&id_of(&directory)),
        "the Copy's Owner record was kept"
    );
}

#[test]
fn an_explicit_close_command_settles_an_ended_copy_shown_only_after_repair() {
    let Some(root) = in_child_with_state_root(
        "native::reopen::copy_cause_tests::an_explicit_close_command_settles_an_ended_copy_shown_only_after_repair",
    ) else {
        return;
    };
    let (directory, store) = expired_launch(&root);
    let generation = store.status().unwrap().generation;
    let (result, requests) =
        with_copy_arriving_during_repair(&directory, || explicit_close_command(&directory));
    result.unwrap();
    assert!(requests >= 1);
    let closed = store.closed_if_present().unwrap().unwrap();
    assert_eq!(closed.state, SessionState::Closed);
    // Failed by Repair, then Closed by the settlement.
    assert_eq!(closed.generation, generation + 2);
    assert_eq!(
        store.record(CoreRecord::Status).bytes().unwrap(),
        store.record(CoreRecord::Closed).bytes().unwrap()
    );
}
