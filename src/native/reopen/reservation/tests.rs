use super::*;
use crate::native::clock::FakeClock;
use crate::native::reopen::*;
use crate::native::session::close as session_close;
use crate::native::session::launch;
#[cfg(windows)]
use crate::native::session::launch::wrapper::provision;
use crate::native::session::launch::wrapper::record_provider_process;
use crate::native::session::primitives::STATE_DIR_ENV;
use crate::native::session::primitives::{
    event_paths, read_json, read_manifest, remove_file_if_present, valid_event_file_name,
    write_json_atomic, write_private,
};
use crate::native::session::schema::{
    ProviderProcessRecord, RecordedReopenRefusal, SESSION_SCHEMA, SessionEvent, SessionManifest,
};
use crate::native::session::test_support::{
    CLOSED_STATUS_FILE, PROVIDER_PROCESS_FILE, REOPEN_MARKER_FILE, REOPEN_REFUSAL_FILE,
    SESSION_OWNER_FILE, TERMINAL_HANDLE_FILE, TERMINAL_TOMBSTONE_FILE, TURN_CLAIM_FILE,
};
use crate::native::session::{CoreRecord, SessionState, SessionStatus, requests, update_status};
use crate::native::session::{Reader, Store, turn};
use crate::native::terminal::ownership::NativeSessionOwner;
use crate::native::tests::{
    spawn_surviving_process, test_windows_process_identity, write_provider_process_record,
};
use crate::native::{
    DEFAULT_TIMEOUT_SECS, NativeCommand, SessionSpec, create_session_within, delegation_prompt,
    delivery, parse_args, provider, query, terminal,
};
use agent_bridge::{FirstPartyCli, process_is_alive};
use anyhow::bail;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::str::FromStr;
use std::time::{Duration, Instant};
use std::{fs, thread};

#[cfg(windows)]
mod launch_failure;
#[cfg(windows)]
mod launch_recovery;
mod read_policy;

fn test_launch_refusal(gate: ReopenGate) -> RecordedReopenRefusal {
    RecordedReopenRefusal {
        schema: if gate == ReopenGate::LaunchFailed {
            3
        } else {
            2
        },
        phase: "launch".to_owned(),
        gate: gate.as_str().to_owned(),
        detail: String::new(),
        created_unix_ms: 1,
        claim_token: (gate == ReopenGate::LaunchFailed).then(|| "fixture-launch".to_owned()),
        cleanup: None,
        cleanup_detail: None,
    }
}

const REOPEN_TEST_CONVERSATION: &str = "6928ca1c-1234-4abc-8def-0123456789ab";

#[test]
fn pre_creation_refusal_releases_the_marker_after_the_competing_holder() {
    use std::sync::mpsc;

    let base = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir_in(base.path()).unwrap();
    let durable = [base.path().to_owned()];
    assert_eq!(
        session::primitives::create_state_root(root.path(), &durable).unwrap(),
        None
    );
    let worker_root = root.path().to_owned();
    let id = "session-precreation";
    let directory = write_closed_reopen_source(
        root.path(),
        id,
        "claude",
        Some(REOPEN_TEST_CONVERSATION),
        true,
    );
    let source = inspect_reopen_source(&directory, id).unwrap();
    let worker_directory = directory.clone();
    let before = snapshot_directory(root.path());
    let before_root = fs::read_dir(root.path()).unwrap().count();
    let (reserved, wait_reserved) = mpsc::channel();
    let (held, wait_held) = mpsc::channel();
    let (rolling_back, wait_rollback) = mpsc::channel();
    let rendezvous = Duration::from_secs(3);
    let worker = thread::spawn(move || {
        use crate::native::session::primitives::close_io_test::{Point, during};
        during(
            move |point| {
                if point == Point::BlockingLock {
                    rolling_back.send(()).unwrap();
                }
            },
            || {
                let start = Instant::now();
                let end = start + Duration::from_secs(1);
                let clock = FakeClock::new(start);
                let now = clock.shared();
                preparation_budget::during_with_clock(end, clock, || {
                    create_reopened_session(&worker_directory, id, &source, || {
                        reserved.send(()).unwrap();
                        wait_held.recv_timeout(rendezvous).unwrap();
                        now.set(end);
                        Store::create_directory(&worker_root, &durable)?;
                        panic!("expired directory allocation")
                    })
                })
            },
        )
        .err()
        .unwrap()
    });

    wait_reserved.recv_timeout(rendezvous).unwrap();
    let lock = Store::open_unchecked(&directory).lock().unwrap();
    held.send(()).unwrap();
    let rollback = wait_rollback.recv_timeout(rendezvous);
    drop(lock);
    let error = worker.join().unwrap();
    rollback.expect("expired rollback did not use the ordinary lock");
    assert!(
        error.is::<crate::native::failure_kind::TimedOut>(),
        "{error:#}"
    );
    assert_eq!(
        error.to_string(),
        "the request's deadline passed before creating the Session directory; no Session was created"
    );
    assert_eq!(snapshot_directory(root.path()), before);
    assert_eq!(fs::read_dir(root.path()).unwrap().count(), before_root);
    Reservation::claim(&directory, id, REOPEN_TEST_CONVERSATION).unwrap();
}

#[test]
fn request_deadline_contended_claim_returns_with_the_lock_still_held() {
    let root = tempfile::tempdir().unwrap();
    let id = "session-contended-source";
    let directory = write_closed_reopen_source(
        root.path(),
        id,
        "claude",
        Some(REOPEN_TEST_CONVERSATION),
        true,
    );
    let before = snapshot_directory(&directory);
    let source = inspect_reopen_source(&directory, id).unwrap();
    let lock = Store::open_unchecked(&directory).lock().unwrap();
    let worker_directory = directory.clone();
    let (done, outcome) = std::sync::mpsc::channel();
    let worker = thread::spawn(move || {
        let start = Instant::now();
        let deadline = start + Duration::from_millis(7);
        let clock = FakeClock::new(start);
        let now = clock.shared();
        let result = preparation_budget::during_with_clock(deadline, clock, || {
            create_reopened_session(&worker_directory, id, &source, || bail!("entered creation"))
        });
        done.send((result.err().unwrap(), now.get() - start))
            .unwrap();
    });
    let refused = outcome.recv_timeout(Duration::from_secs(3));
    drop(lock);
    worker.join().unwrap();
    assert_eq!(snapshot_directory(&directory), before);
    assert_eq!(fs::read_dir(root.path()).unwrap().count(), 1);
    let (error, elapsed) = refused.expect("claim waited past its deadline");
    assert_eq!(
        crate::native::failure_kind::classify(&error),
        Some(crate::native::failure_kind::FailureKind::TimedOut)
    );
    assert_eq!(
        error.to_string(),
        "the request's deadline passed before claiming the reopen source lock; no Session was created"
    );
    assert_eq!(elapsed, Duration::from_millis(7));
    let start = Instant::now();
    preparation_budget::during_with_clock(
        start + Duration::from_millis(7),
        FakeClock::new(start),
        || Reservation::claim(&directory, id, REOPEN_TEST_CONVERSATION),
    )
    .unwrap();
    assert_eq!(snapshot_directory(&directory), before);
}

#[test]
fn request_deadline_marker_is_absent() {
    let expiries = preparation_budget::sweep_expiry(|clock, end| {
        let root = tempfile::tempdir().unwrap();
        let id = "session-expired-marker";
        let directory = write_closed_reopen_source(
            root.path(),
            id,
            "claude",
            Some(REOPEN_TEST_CONVERSATION),
            true,
        );
        let lock = directory.join(crate::native::session::test_support::TURN_CLAIM_LOCK_FILE);
        fs::remove_file(&lock).unwrap();
        let result = preparation_budget::during_with_clock(end, clock, || {
            Reservation::claim(&directory, id, REOPEN_TEST_CONVERSATION)
        });
        let marker_exists = directory.join(REOPEN_MARKER_FILE).exists();
        (result.map(drop), (lock.exists(), marker_exists))
    });
    assert!(expiries.iter().all(|(_, (_, marker))| !marker));
    assert!(expiries.iter().any(|(error, (lock, _))| {
        !lock && error.to_string() ==
            "the request's deadline passed before claiming the reopen source lock; no Session was created"
    }), "{expiries:?}");
    assert!(expiries.iter().any(|(error, (lock, _))| {
        *lock && error.to_string().starts_with(
            "the request's deadline passed before writing the reopen marker; no Session was created; the reopen source lock file was created"
        )
    }), "{expiries:?}");
}

#[test]
fn request_deadline_expired_after_creation_does_not_prevent_marker_finalization() {
    let root = tempfile::tempdir().unwrap();
    let id = "session-finalizing-source";
    let directory = write_closed_reopen_source(
        root.path(),
        id,
        "claude",
        Some(REOPEN_TEST_CONVERSATION),
        true,
    );
    let start = Instant::now();
    let end = start + Duration::from_millis(7);
    let clock = FakeClock::new(start);
    let now = clock.shared();
    preparation_budget::during_with_clock(end, clock, || {
        let marker = Reservation::claim(&directory, id, REOPEN_TEST_CONVERSATION).unwrap();
        now.set(end);
        marker.finalize("session-created-child").unwrap();
    });
    let marker: ReopenMarker = Reader::open_unchecked(&directory)
        .record(CoreRecord::ReopenMarker)
        .json()
        .unwrap();
    assert_eq!(marker.reopened_by.as_deref(), Some("session-created-child"));
}

#[test]
fn creation_binds_both_sessions_or_releases_the_source_reservation() {
    for failure in [None, Some("create"), Some("consent"), Some("provenance")] {
        // The state root is inside the test's own directory, which bounds its ancestry walk.
        let base = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir_in(base.path()).unwrap();
        let source_id = "session-creation-source";
        let directory = write_closed_reopen_source(
            root.path(),
            source_id,
            "claude",
            Some(REOPEN_TEST_CONVERSATION),
            true,
        );
        let source = inspect_reopen_source(&directory, source_id).unwrap();
        let before = snapshot_directory(&directory);
        let mut created_directory = None;
        let result = create_reopened_session(&directory, source_id, &source, || {
            // The source must already exclude another Reopen before creation starts.
            assert!(Reservation::claim(&directory, source_id, REOPEN_TEST_CONVERSATION).is_err());
            if failure == Some("create") {
                bail!("injected creation failure");
            }
            let created = create_session_within(
                root.path(),
                &[root.path().parent().unwrap().to_owned()],
                SessionSpec {
                    provider: FirstPartyCli::Claude,
                    provider_path: PathBuf::from("claude"),
                    provider_version: "fixture".to_owned(),
                    workspace: root.path().to_owned(),
                    title: "reopened".to_owned(),
                    model: None,
                    effort: None,
                    yolo: false,
                    prompt: "test".to_owned(),
                },
            )?;
            created_directory = Some(created.directory.clone());
            if failure == Some("consent") {
                // The consent record is written after the source is reserved and before
                // provenance is recorded and the marker is finalized. A failed consent write
                // releases the reservation.
                fs::create_dir(created.directory.join("workspace-consent.json"))?;
                let assessment = consent::assess(root.path(), root.path())?;
                session_start::record_consent(&created, Some(&assessment))?;
            }
            if failure == Some("provenance") {
                fs::remove_file(created.directory.join("manifest.json"))?;
                fs::create_dir(created.directory.join("manifest.json"))?;
            }
            Ok(created)
        });
        if failure.is_some() {
            assert!(result.is_err());
            assert_eq!(snapshot_directory(&directory), before);
            if let Some(created) = created_directory {
                assert_eq!(
                    Reader::open_unchecked(created).status().unwrap().state,
                    SessionState::Failed
                );
            }
        } else {
            let (created, provenance) = result.unwrap();
            assert_eq!(
                read_resumed_from(&created.directory).unwrap(),
                Some(provenance)
            );
            let marker: ReopenMarker = Reader::open_unchecked(&directory)
                .record(CoreRecord::ReopenMarker)
                .json()
                .unwrap();
            assert_eq!(marker.reopened_by.as_deref(), Some(created.id.as_str()));
            let mut after = snapshot_directory(&directory);
            after.remove(CoreRecord::ReopenMarker.name());
            assert_eq!(after, before);
            assert!(Reservation::claim(&directory, source_id, REOPEN_TEST_CONVERSATION).is_err());
        }
    }
}

fn write_reopen_test_manifest(
    directory: &Path,
    id: &str,
    provider: &str,
    provider_path: PathBuf,
    workspace: PathBuf,
    with_policy: bool,
) {
    write_json_atomic(
        &directory.join("manifest.json"),
        &SessionManifest {
            schema: SESSION_SCHEMA,
            id: id.to_owned(),
            provider: provider.to_owned(),
            provider_path,
            provider_version: "2.1.302".to_owned(),
            workspace,
            title: id.to_owned(),
            model: with_policy.then(|| "Fable5".to_owned()),
            effort: with_policy.then(|| "max".to_owned()),
            yolo: with_policy,
            created_unix_ms: 1,
        },
    )
    .unwrap();
}

fn reopen_test_terminal(id: &str) -> terminal::TerminalSession {
    let kind = if cfg!(windows) {
        terminal::TerminalKind::WindowsConsole
    } else if cfg!(target_os = "linux") {
        terminal::TerminalKind::Tmux
    } else {
        terminal::TerminalKind::Iterm2
    };
    terminal::TerminalSession::new(kind, format!("{id}-terminal")).with_binding(Some(id.to_owned()))
}

// A closed session with one resolved request: its turn completed (or failed, when
// `completed` is false) with the given provider session id, its terminal handle was
// consumed into the tombstone, and its status is `closed` with `closed.json`. The source
// manifest deliberately carries yolo, model, and effort so inheritance would be visible.
fn write_closed_reopen_source(
    root: &Path,
    id: &str,
    provider: &str,
    provider_session_id: Option<&str>,
    completed: bool,
) -> PathBuf {
    let directory = root.join(id);
    fs::create_dir(&directory).unwrap();
    fs::create_dir(directory.join("events")).unwrap();
    write_reopen_test_manifest(
        &directory,
        id,
        provider,
        PathBuf::from("/opt/provider"),
        root.to_owned(),
        true,
    );
    write_json_atomic(
        &directory.join(TERMINAL_HANDLE_FILE),
        &reopen_test_terminal(id),
    )
    .unwrap();
    update_status(&directory, SessionState::Running, None, None).unwrap();
    let claim = turn::claim(&Store::open_unchecked(&directory), &[]).unwrap();
    let token = claim.token().to_owned();
    claim.retain();
    let provider = FirstPartyCli::from_str(provider).unwrap();
    if completed {
        turn::Report::for_claim(&Store::open_unchecked(&directory), provider, Some(&token))
            .complete(
                "done",
                provider_session_id.map(str::to_owned),
                Some("turn-1".to_owned()),
            )
            .unwrap();
    } else {
        turn::Report::for_claim(&Store::open_unchecked(&directory), provider, Some(&token))
            .fail(
                "the only turn failed",
                provider_session_id.map(str::to_owned),
                None,
            )
            .unwrap();
    }
    session_close::close(
        &Store::open_unchecked(&directory),
        None,
        session_close::budget::close_deadline(),
        |_| Ok(terminal::CloseOutcome::Closed.into()),
    )
    .unwrap();
    assert!(directory.join(CLOSED_STATUS_FILE).is_file());
    assert!(directory.join(TERMINAL_TOMBSTONE_FILE).is_file());
    directory
}

pub(in crate::native) fn snapshot_directory(
    directory: &Path,
) -> std::collections::BTreeMap<String, Vec<u8>> {
    fn visit(root: &Path, current: &Path, files: &mut std::collections::BTreeMap<String, Vec<u8>>) {
        for entry in fs::read_dir(current).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                visit(root, &path, files);
            } else {
                let name = path
                    .strip_prefix(root)
                    .unwrap()
                    .to_string_lossy()
                    .replace('\\', "/");
                files.insert(name, fs::read(&path).unwrap());
            }
        }
    }
    let mut files = std::collections::BTreeMap::new();
    visit(directory, directory, &mut files);
    files
}

#[test]
fn reopen_parses_only_explicit_policy_and_rejects_ask_only_options() {
    let NativeCommand::Reopen(request) =
        parse_args(["reopen", "session-src1", "--prompt", "continue"]).unwrap()
    else {
        panic!("expected reopen");
    };
    assert_eq!(request.id, "session-src1");
    assert_eq!(request.prompt, "continue");
    assert!(!request.yolo);
    assert_eq!(request.model, None);
    assert_eq!(request.effort, None);
    assert_eq!(request.title, None);
    assert_eq!(request.timeout, Duration::from_secs(DEFAULT_TIMEOUT_SECS));
    assert!(!request.detach && !request.json);

    let NativeCommand::Reopen(request) = parse_args([
        "reopen",
        "session-src1",
        "--prompt",
        "continue",
        "--yolo",
        "--model",
        "Fable5",
        "--effort",
        "max",
        "--title",
        "again",
        "--timeout-secs",
        "30",
        "--detach",
        "--json",
    ])
    .unwrap() else {
        panic!("expected reopen");
    };
    assert!(request.yolo);
    assert_eq!(request.model.as_deref(), Some("Fable5"));
    assert_eq!(request.effort.as_deref(), Some("max"));
    assert_eq!(request.title.as_deref(), Some("again"));
    assert_eq!(request.timeout, Duration::from_secs(30));
    assert!(request.detach && request.json);

    for arguments in [
        vec!["reopen"],
        vec!["reopen", "session-src1"],
        vec!["reopen", "session-src1", "--prompt", " "],
        vec!["reopen", "not-a-session", "--prompt", "x"],
        vec![
            "reopen",
            "session-src1",
            "--prompt",
            "x",
            "--workspace",
            ".",
        ],
        vec![
            "reopen",
            "session-src1",
            "--prompt",
            "x",
            "--context-result",
            "session-a/request-1",
        ],
        vec![
            "reopen",
            "session-src1",
            "--prompt",
            "x",
            "--yolo",
            "--yolo",
        ],
    ] {
        assert!(parse_args(arguments.clone()).is_err(), "{arguments:?}");
    }
}

#[test]
fn concurrent_reopen_of_one_closed_session_admits_exactly_one_winner_and_leaves_the_source_unchanged()
 {
    let root = tempfile::tempdir().unwrap();
    let id = "session-reopensrc1";
    let source = write_closed_reopen_source(
        root.path(),
        id,
        "claude",
        Some(REOPEN_TEST_CONVERSATION),
        true,
    );
    let before = snapshot_directory(&source);

    let attempts = (0..8)
        .map(|_| {
            let source = source.clone();
            thread::spawn(move || Reservation::claim(&source, id, REOPEN_TEST_CONVERSATION))
        })
        .collect::<Vec<_>>()
        .into_iter()
        .map(|attempt| attempt.join().unwrap())
        .collect::<Vec<_>>();
    let (winners, losers): (Vec<_>, Vec<_>) = attempts.into_iter().partition(Result::is_ok);
    assert_eq!(winners.len(), 1);
    assert_eq!(losers.len(), 7);
    for loser in &losers {
        let error = loser.as_ref().unwrap_err();
        assert_eq!(
            reopen_refusal_gate(error),
            Some(ReopenGate::AlreadyReopened),
            "{error:#}"
        );
    }
    let winner = winners.into_iter().next().unwrap().unwrap();
    winner.finalize("session-reopennew1").unwrap();

    let mut after = snapshot_directory(&source);
    let marker_text = after
        .remove(REOPEN_MARKER_FILE)
        .expect("the winner leaves its marker in the source");
    assert_eq!(after, before);
    let marker: ReopenMarker = serde_json::from_slice(&marker_text).unwrap();
    assert_eq!(marker.schema, 1);
    assert_eq!(marker.reopened_by.as_deref(), Some("session-reopennew1"));
    assert_eq!(marker.provider_session_id, REOPEN_TEST_CONVERSATION);

    let refused = Reservation::claim(&source, id, REOPEN_TEST_CONVERSATION).unwrap_err();
    assert_eq!(
        reopen_refusal_gate(&refused),
        Some(ReopenGate::AlreadyReopened)
    );
    assert!(
        format!("{refused:#}").contains("already reopened as session-reopennew1"),
        "{refused:#}"
    );
    let refused = inspect_reopen_source(&source, id).unwrap_err();
    assert_eq!(
        reopen_refusal_gate(&refused),
        Some(ReopenGate::AlreadyReopened)
    );
}

#[test]
fn reopen_marker_is_released_when_the_new_session_is_never_created() {
    let root = tempfile::tempdir().unwrap();
    let id = "session-reopensrc2";
    let source = write_closed_reopen_source(
        root.path(),
        id,
        "claude",
        Some(REOPEN_TEST_CONVERSATION),
        true,
    );
    {
        let _claim = Reservation::claim(&source, id, REOPEN_TEST_CONVERSATION).unwrap();
        assert!(source.join(REOPEN_MARKER_FILE).is_file());
        assert_eq!(
            reopen_refusal_gate(
                &Reservation::claim(&source, id, REOPEN_TEST_CONVERSATION).unwrap_err()
            ),
            Some(ReopenGate::AlreadyReopened)
        );
    }
    assert!(!source.join(REOPEN_MARKER_FILE).exists());
    let claim = Reservation::claim(&source, id, REOPEN_TEST_CONVERSATION).unwrap();
    claim.finalize("session-reopennew2").unwrap();
    assert!(source.join(REOPEN_MARKER_FILE).is_file());
}

#[test]
fn a_marker_write_that_fails_after_creating_the_file_leaves_the_source_reopenable() {
    use crate::native::session::primitives::with_fault_at;
    for label in [
        "writing a private record's permissions and content",
        "syncing a private record",
    ] {
        let root = tempfile::tempdir().unwrap();
        let id = "session-unwritten-marker";
        let directory = write_closed_reopen_source(
            root.path(),
            id,
            "claude",
            Some(REOPEN_TEST_CONVERSATION),
            true,
        );
        let source = inspect_reopen_source(&directory, id).unwrap();
        let before = snapshot_directory(&directory);
        let Err(error) = with_fault_at(label, || {
            create_reopened_session(&directory, id, &source, || bail!("creation started"))
        }) else {
            panic!("{label}: the reopen must fail");
        };
        let text = format!("{error:#}");
        assert!(
            text.contains(&format!("injected fault before {label}")),
            "{text}"
        );
        assert!(!text.contains("creation started"), "{text}");
        assert_eq!(snapshot_directory(&directory), before, "{label}");
        let source = inspect_reopen_source(&directory, id).unwrap();
        Reservation::claim(&directory, id, &source.provider_session_id)
            .unwrap()
            .finalize("session-retried-child")
            .unwrap();
        let marker: ReopenMarker = Reader::open_unchecked(&directory)
            .record(CoreRecord::ReopenMarker)
            .json()
            .unwrap();
        assert_eq!(marker.reopened_by.as_deref(), Some("session-retried-child"));
    }
}

#[test]
fn an_incomplete_marker_that_cannot_be_removed_is_reported_and_kept() {
    use crate::native::session::primitives::{with_fault_budget, with_sync_failure};
    let mut kept = 0;
    for budget in 0.. {
        let root = tempfile::tempdir().unwrap();
        let id = "session-kept-marker";
        let directory = write_closed_reopen_source(
            root.path(),
            id,
            "claude",
            Some(REOPEN_TEST_CONVERSATION),
            true,
        );
        let source = inspect_reopen_source(&directory, id).unwrap();
        // Every boundary after the budget fails, the marker's removal included.
        let result = with_fault_budget(budget, || {
            Reservation::claim(&directory, id, &source.provider_session_id)
        });
        let Err(error) = result else {
            break;
        };
        let text = format!("{error:#}");
        if directory.join(REOPEN_MARKER_FILE).exists() {
            assert!(
                text.contains("the incomplete reopen marker could not be removed"),
                "{text}"
            );
            assert_eq!(
                reopen_refusal_gate(&error),
                Some(ReopenGate::AlreadyReopened)
            );
            kept += 1;
        }
    }
    assert!(kept > 0);

    // A directory that cannot be synced fails the marker's write and then its removal's sync.
    let root = tempfile::tempdir().unwrap();
    let id = "session-unsynced-marker";
    let directory = write_closed_reopen_source(
        root.path(),
        id,
        "claude",
        Some(REOPEN_TEST_CONVERSATION),
        true,
    );
    let source = inspect_reopen_source(&directory, id).unwrap();
    let error = with_sync_failure(&directory, || {
        Reservation::claim(&directory, id, &source.provider_session_id)
    })
    .unwrap_err();
    assert!(
        format!("{error:#}").contains(
            "the incomplete reopen marker was removed, but its removal could not be made durable"
        ),
        "{error:#}"
    );
    assert!(!directory.join(REOPEN_MARKER_FILE).exists());
}

#[test]
fn a_marker_that_another_writer_created_first_is_never_removed() {
    use crate::native::session::primitives::with_step_at;
    let root = tempfile::tempdir().unwrap();
    let id = "session-competing-marker";
    let directory = write_closed_reopen_source(
        root.path(),
        id,
        "claude",
        Some(REOPEN_TEST_CONVERSATION),
        true,
    );
    let source = inspect_reopen_source(&directory, id).unwrap();
    let path = directory.join(REOPEN_MARKER_FILE);
    let competing =
        b"{\"schema\":1,\"claim\":\"other\",\"provider_session_id\":\"p\",\"created_unix_ms\":1}";
    let step_path = path.clone();
    let Err(error) = with_step_at(
        "creating a private record file",
        move || fs::write(&step_path, competing).unwrap(),
        || create_reopened_session(&directory, id, &source, || bail!("creation started")),
    ) else {
        panic!("the reopen must fail");
    };
    assert_eq!(
        reopen_refusal_gate(&error),
        Some(ReopenGate::AlreadyReopened)
    );
    assert_eq!(fs::read(&path).unwrap(), competing);
}

#[test]
fn reopen_gates_refuse_open_unconverged_identity_less_and_delivery_uncertain_sources() {
    let root = tempfile::tempdir().unwrap();

    let open = root.path().join("session-reopenopen");
    fs::create_dir(&open).unwrap();
    fs::create_dir(open.join("events")).unwrap();
    write_reopen_test_manifest(
        &open,
        "session-reopenopen",
        "claude",
        PathBuf::from("/opt/claude"),
        root.path().to_owned(),
        false,
    );
    update_status(&open, SessionState::Ready, None, None).unwrap();
    let error = inspect_reopen_source(&open, "session-reopenopen").unwrap_err();
    assert_eq!(
        reopen_refusal_gate(&error),
        Some(ReopenGate::SourceNotClosed),
        "{error:#}"
    );
    assert!(format!("{error:#}").contains("is ready"));

    let lingering = write_closed_reopen_source(
        root.path(),
        "session-reopenclaim",
        "claude",
        Some(REOPEN_TEST_CONVERSATION),
        true,
    );
    fs::write(lingering.join(TURN_CLAIM_FILE), "1-2-3\n").unwrap();
    let error = inspect_reopen_source(&lingering, "session-reopenclaim").unwrap_err();
    assert_eq!(
        reopen_refusal_gate(&error),
        Some(ReopenGate::SourceNotConverged),
        "{error:#}"
    );

    let no_identity =
        write_closed_reopen_source(root.path(), "session-reopennoid", "claude", None, true);
    let error = inspect_reopen_source(&no_identity, "session-reopennoid").unwrap_err();
    assert_eq!(
        reopen_refusal_gate(&error),
        Some(ReopenGate::SourceIdentityMissing),
        "{error:#}"
    );

    let only_failed =
        write_closed_reopen_source(root.path(), "session-reopenfail", "claude", None, false);
    let error = inspect_reopen_source(&only_failed, "session-reopenfail").unwrap_err();
    assert_eq!(
        reopen_refusal_gate(&error),
        Some(ReopenGate::SourceIdentityMissing),
        "{error:#}"
    );

    // Unchanged: a receipt without an event (a refusal recorded by an earlier TAB release, or a
    // reopened-conversation refusal) is never inferred to be a refusal; it stays unresolved.
    let unresolved = write_closed_reopen_source(
        root.path(),
        "session-reopenunres",
        "claude",
        Some(REOPEN_TEST_CONVERSATION),
        true,
    );
    let receipt = requests::create(&Store::open_unchecked(&unresolved), "9-9-9", &[]).unwrap();
    assert!(!unresolved.join("events").join(&receipt.event_file).exists());
    let error = inspect_reopen_source(&unresolved, "session-reopenunres").unwrap_err();
    assert_eq!(
        reopen_refusal_gate(&error),
        Some(ReopenGate::RequestUnresolved),
        "{error:#}"
    );
    assert!(format!("{error:#}").contains(&receipt.request_id));

    let healthy = write_closed_reopen_source(
        root.path(),
        "session-reopenok",
        "claude",
        Some(REOPEN_TEST_CONVERSATION),
        true,
    );
    let source = inspect_reopen_source(&healthy, "session-reopenok").unwrap();
    assert_eq!(source.provider, FirstPartyCli::Claude);
    assert_eq!(source.provider_session_id, REOPEN_TEST_CONVERSATION);
    assert!(valid_event_file_name(&source.event_id));
    assert!(healthy.join("events").join(&source.event_id).is_file());
    assert_eq!(source.manifest.id, "session-reopenok");
    assert!(!healthy.join(REOPEN_MARKER_FILE).exists());
}

#[test]
fn non_claude_sources_are_refused_with_each_adapters_own_reason() {
    let root = tempfile::tempdir().unwrap();
    let codex = write_closed_reopen_source(
        root.path(),
        "session-reopencodex",
        "codex",
        Some("01a0d22a-e41e-7661-b666-229f7f1e6435"),
        true,
    );
    let source = inspect_reopen_source(&codex, "session-reopencodex").unwrap();
    assert_eq!(source.provider, FirstPartyCli::Codex);
    let error = provider::reopen(source.provider)
        .and_then(|support| support.verify_available(&source.provider_session_id))
        .unwrap_err();
    assert!(
        format!("{error:#}").starts_with("reopen unsupported: Codex"),
        "{error:#}"
    );

    for (provider, expected) in [
        (FirstPartyCli::Agy, "reopen unsupported: Agy"),
        (FirstPartyCli::Pi, "reopen unsupported: Pi"),
    ] {
        let error = provider::reopen(provider)
            .and_then(|support| support.verify_available("5e58ec26-0000-4000-8000-000000000000"))
            .unwrap_err();
        assert!(format!("{error:#}").starts_with(expected), "{error:#}");
    }
    for provider in [FirstPartyCli::Codex, FirstPartyCli::Agy, FirstPartyCli::Pi] {
        let error = provider::reopen(provider)
            .and_then(|support| {
                support.prepare(provider::ResumeContext {
                    bridge_executable: Path::new("/opt/agent-bridge"),
                    directory: root.path(),
                    provider_session_id: REOPEN_TEST_CONVERSATION,
                    yolo: false,
                    model: None,
                    effort: None,
                })
            })
            .unwrap_err();
        assert!(
            format!("{error:#}").starts_with("reopen unsupported: "),
            "{error:#}"
        );
        let error = provider::reopen(provider)
            .and_then(|support| {
                support.other_holders_after_registration(
                    provider::ResumedSessionContext {
                        directory: root.path(),
                        provider_session_id: REOPEN_TEST_CONVERSATION,
                    },
                    Instant::now() + Duration::from_secs(1),
                )
            })
            .unwrap_err();
        assert!(
            format!("{error:#}").starts_with("reopen unsupported: "),
            "{error:#}"
        );
    }
}

#[test]
fn late_hook_into_a_closed_source_records_nothing() {
    let root = tempfile::tempdir().unwrap();
    let source = write_closed_reopen_source(
        root.path(),
        "session-reopenlate",
        "claude",
        Some(REOPEN_TEST_CONVERSATION),
        true,
    );
    let old_marker = "<!-- agent-bridge-claude-turn:claude-turn-1-1-1 -->";
    write_json_atomic(
        &source.join("claude-pending-turn.json"),
        &serde_json::json!({
            "schema": 1,
            "request_id": "claude-turn-1-1-1",
            "marker": old_marker,
        }),
    )
    .unwrap();
    let stop = serde_json::json!({
        "hook_event_name": "Stop",
        "session_id": REOPEN_TEST_CONVERSATION,
        "last_assistant_message": format!("late answer\n{old_marker}"),
    });
    let stop_failure = serde_json::json!({
        "hook_event_name": "StopFailure",
        "session_id": REOPEN_TEST_CONVERSATION,
        "error": "late failure",
    });

    let before = snapshot_directory(&source);
    provider::handle_hook(FirstPartyCli::Claude, &source, &stop).unwrap();
    provider::handle_hook(FirstPartyCli::Claude, &source, &stop_failure).unwrap();
    assert_eq!(snapshot_directory(&source), before);

    fs::remove_file(source.join("claude-pending-turn.json")).unwrap();
    let before = snapshot_directory(&source);
    provider::handle_hook(FirstPartyCli::Claude, &source, &stop).unwrap();
    provider::handle_hook(FirstPartyCli::Claude, &source, &stop_failure).unwrap();
    assert_eq!(snapshot_directory(&source), before);
    assert_eq!(event_paths(&source).unwrap().len(), 1);
    assert_eq!(
        read_json::<SessionStatus>(&source.join("status.json"))
            .unwrap()
            .state
            .as_str(),
        "closed"
    );
}

#[test]
fn late_hook_carrying_the_previous_marker_into_the_new_directory_is_ignored() {
    let directory = tempfile::tempdir().unwrap();
    fs::create_dir(directory.path().join("events")).unwrap();
    update_status(directory.path(), SessionState::Working, None, None).unwrap();
    let claim = turn::claim(&Store::open_unchecked(directory.path()), &[]).unwrap();
    let token = claim.token().to_owned();
    claim.retain();
    let new_request = "claude-turn-2-2-2";
    write_json_atomic(
        &directory.path().join("claude-pending-turn.json"),
        &serde_json::json!({
            "schema": 1,
            "request_id": new_request,
            "marker": format!("<!-- agent-bridge-claude-turn:{new_request} -->"),
        }),
    )
    .unwrap();

    provider::handle_hook(
        FirstPartyCli::Claude,
        directory.path(),
        &serde_json::json!({
            "hook_event_name": "Stop",
            "session_id": REOPEN_TEST_CONVERSATION,
            "last_assistant_message":
                "answer to the closed source\n<!-- agent-bridge-claude-turn:claude-turn-1-1-1 -->",
        }),
    )
    .unwrap();
    assert!(event_paths(directory.path()).unwrap().is_empty());
    assert_eq!(
        turn::current_claim_token(&Reader::open_unchecked(directory.path()))
            .unwrap()
            .as_deref(),
        Some(token.as_str())
    );
    assert_eq!(
        read_json::<SessionStatus>(&directory.path().join("status.json"))
            .unwrap()
            .state
            .as_str(),
        "working"
    );

    provider::handle_hook(
        FirstPartyCli::Claude,
        directory.path(),
        &serde_json::json!({
            "hook_event_name": "Stop",
            "session_id": REOPEN_TEST_CONVERSATION,
            "last_assistant_message":
                format!("answer to the reopened request\n<!-- agent-bridge-claude-turn:{new_request} -->"),
        }),
    )
    .unwrap();
    let paths = event_paths(directory.path()).unwrap();
    assert_eq!(paths.len(), 1);
    let event: SessionEvent = read_json(&paths[0]).unwrap();
    assert_eq!(event.message, "answer to the reopened request");
    assert_eq!(event.turn_id.as_deref(), Some(new_request));
    assert_eq!(
        event.provider_session_id.as_deref(),
        Some(REOPEN_TEST_CONVERSATION)
    );
    assert!(!directory.path().join(TURN_CLAIM_FILE).exists());
    assert_eq!(
        read_json::<SessionStatus>(&directory.path().join("status.json"))
            .unwrap()
            .state
            .as_str(),
        "ready"
    );
}

#[test]
fn reopen_refuses_a_source_whose_events_path_is_not_a_directory() {
    let root = tempfile::tempdir().unwrap();
    let source = write_closed_reopen_source(
        root.path(),
        "session-reopenevfile",
        "claude",
        Some(REOPEN_TEST_CONVERSATION),
        true,
    );
    // The closed source is otherwise healthy; only its `events` path is damaged. Such a
    // path is not an identity-less source but an unreadable one.
    let events = source.join("events");
    fs::remove_dir_all(&events).unwrap();
    fs::write(&events, b"not a directory").unwrap();
    let error = inspect_reopen_source(&source, "session-reopenevfile").unwrap_err();
    assert_eq!(
        reopen_refusal_gate(&error),
        Some(ReopenGate::RequestUnresolved),
        "{error:#}"
    );
    let rendered = format!("{error:#}");
    assert!(rendered.contains("events is not a directory"), "{rendered}");
    assert!(!rendered.contains("source-identity-missing"), "{rendered}");

    // An absent `events` directory is not rejected by the directory gate: the source holds
    // no event, so the later gates name what is actually missing. This source recorded a
    // request, so its receipt is what no longer resolves.
    fs::remove_file(&events).unwrap();
    let error = inspect_reopen_source(&source, "session-reopenevfile").unwrap_err();
    assert_eq!(
        reopen_refusal_gate(&error),
        Some(ReopenGate::RequestUnresolved),
        "{error:#}"
    );
    let rendered = format!("{error:#}");
    assert!(rendered.contains("has no recorded result"), "{rendered}");
    assert!(!rendered.contains("cannot be read"), "{rendered}");
}

#[cfg(unix)]
#[test]
fn reopen_refuses_a_source_whose_events_directory_is_a_link() {
    let root = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let source = write_closed_reopen_source(
        root.path(),
        "session-reopenevlink",
        "claude",
        Some(REOPEN_TEST_CONVERSATION),
        true,
    );
    let target = outside.path().join("events");
    fs::rename(source.join("events"), &target).unwrap();
    std::os::unix::fs::symlink(&target, source.join("events")).unwrap();
    let error = inspect_reopen_source(&source, "session-reopenevlink").unwrap_err();
    assert_eq!(
        reopen_refusal_gate(&error),
        Some(ReopenGate::RequestUnresolved),
        "{error:#}"
    );
    assert!(
        format!("{error:#}").contains(
            "the recorded results of session session-reopenevlink cannot be read: events directory is a symlink"
        ),
        "{error:#}"
    );
}

#[test]
fn reopened_session_close_consumes_only_its_own_handle_and_leaves_the_source_tombstone() {
    let root = tempfile::tempdir().unwrap();
    let source_id = "session-reopensrc3";
    let source = write_closed_reopen_source(
        root.path(),
        source_id,
        "claude",
        Some(REOPEN_TEST_CONVERSATION),
        true,
    );
    let new_id = "session-reopennew3";
    let claim = Reservation::claim(&source, source_id, REOPEN_TEST_CONVERSATION).unwrap();
    claim.finalize(new_id).unwrap();
    let new = root.path().join(new_id);
    fs::create_dir(&new).unwrap();
    fs::create_dir(new.join("events")).unwrap();
    write_reopen_test_manifest(
        &new,
        new_id,
        "claude",
        PathBuf::from("/opt/claude"),
        root.path().to_owned(),
        false,
    );
    record_resumed_from(
        &new,
        &read_manifest(&new).unwrap(),
        &ResumedFrom {
            session: source_id.to_owned(),
            provider_session_id: REOPEN_TEST_CONVERSATION.to_owned(),
            event_id: "event-1-1.json".to_owned(),
        },
    )
    .unwrap();
    write_json_atomic(
        &new.join(TERMINAL_HANDLE_FILE),
        &reopen_test_terminal(new_id),
    )
    .unwrap();
    update_status(&new, SessionState::Running, None, None).unwrap();
    let source_before = snapshot_directory(&source);

    let mut closed_terminals = Vec::new();
    session_close::close(
        &Store::open_unchecked(&new),
        None,
        session_close::budget::close_deadline(),
        |session| {
            closed_terminals.push(session.id.clone());
            Ok(terminal::CloseOutcome::Closed.into())
        },
    )
    .unwrap();
    assert_eq!(closed_terminals, [format!("{new_id}-terminal")]);
    assert!(new.join(TERMINAL_TOMBSTONE_FILE).is_file());
    assert!(!new.join(TERMINAL_HANDLE_FILE).exists());
    assert_eq!(snapshot_directory(&source), source_before);

    update_status(&new, SessionState::Exited, Some(1), None).unwrap();
    update_status(
        &new,
        SessionState::Failed,
        None,
        Some("provider exited after close".to_owned()),
    )
    .unwrap();
    let status: SessionStatus = read_json(&new.join("status.json")).unwrap();
    assert_eq!(status.state.as_str(), "closed");
    assert_eq!(status.exit_code, None);
    assert_eq!(status.error, None);

    let mut close_calls = 0;
    session_close::close(
        &Store::open_unchecked(&new),
        None,
        session_close::budget::close_deadline(),
        |_| {
            close_calls += 1;
            Ok(terminal::CloseOutcome::Closed.into())
        },
    )
    .unwrap();
    assert_eq!(close_calls, 0);
    assert_eq!(snapshot_directory(&source), source_before);

    let mut close_calls = 0;
    session_close::close(
        &Store::open_unchecked(&source),
        None,
        session_close::budget::close_deadline(),
        |_| {
            close_calls += 1;
            Ok(terminal::CloseOutcome::Closed.into())
        },
    )
    .unwrap();
    assert_eq!(close_calls, 0);
    assert_eq!(
        read_json::<SessionStatus>(&source.join("status.json"))
            .unwrap()
            .state
            .as_str(),
        "closed"
    );
    let marker: ReopenMarker = read_json(&source.join(REOPEN_MARKER_FILE)).unwrap();
    assert_eq!(marker.reopened_by.as_deref(), Some(new_id));
    assert_eq!(read_resumed_from(&source).unwrap(), None);
}

#[test]
fn inspect_reports_resumed_from_for_reopened_sessions_and_schema_one_readers_still_parse() {
    let root = tempfile::tempdir().unwrap();
    let id = "session-reopeninsp";
    let directory = root.path().join(id);
    fs::create_dir(&directory).unwrap();
    fs::create_dir(directory.join("events")).unwrap();
    write_reopen_test_manifest(
        &directory,
        id,
        "claude",
        PathBuf::from("/opt/claude"),
        root.path().to_owned(),
        false,
    );
    update_status(&directory, SessionState::Ready, None, None).unwrap();
    assert_eq!(
        query::inspect_value(&Reader::open_unchecked(&directory), id).unwrap()["resumed_from"],
        serde_json::Value::Null
    );
    assert_eq!(read_resumed_from(&directory).unwrap(), None);

    let resumed_from = ResumedFrom {
        session: "session-reopensrc4".to_owned(),
        provider_session_id: REOPEN_TEST_CONVERSATION.to_owned(),
        event_id: "event-1-1.json".to_owned(),
    };
    record_resumed_from(
        &directory,
        &read_manifest(&directory).unwrap(),
        &resumed_from,
    )
    .unwrap();
    let value = query::inspect_value(&Reader::open_unchecked(&directory), id).unwrap();
    assert_eq!(
        value["resumed_from"],
        serde_json::json!({
            "session": "session-reopensrc4",
            "provider_session_id": REOPEN_TEST_CONVERSATION,
            "event_id": "event-1-1.json",
        })
    );
    assert_eq!(value["configured"]["yolo"], false);
    assert_eq!(value["configured"]["model"], serde_json::Value::Null);
    assert_eq!(read_resumed_from(&directory).unwrap(), Some(resumed_from));
    let manifest = read_manifest(&directory).unwrap();
    assert_eq!(manifest.schema, SESSION_SCHEMA);
    assert_eq!(manifest.id, id);
    assert_eq!(manifest.model, None);
    assert!(!manifest.yolo);
    let raw: serde_json::Value = read_json(&directory.join("manifest.json")).unwrap();
    assert_eq!(raw["schema"], 1);
    assert_eq!(raw["resumed_from"]["session"], "session-reopensrc4");
}

// Proves only what the wrapper passes: the official resume arguments and no policy
// argument the request did not state. Which model the reopened process then runs on is
// Claude's own resume decision and is not observable from a stub.
#[cfg(windows)]
#[test]
fn resumed_session_launch_passes_the_official_resume_plan_and_no_policy_the_request_omitted() {
    let root = tempfile::tempdir().unwrap();
    let registry = root.path().join("sessions");
    fs::create_dir(&registry).unwrap();
    provider::claude::override_session_registry_for_test(Some(registry));
    let provider = root.path().join("claude.cmd");
    write_private(
        &provider,
        b"@echo off\r\nif \"%~1\"==\"--version\" (\r\n  echo 2.1.302\r\n  exit /b 0\r\n)\r\nif exist \"%AGENT_BRIDGE_NATIVE_SESSION_DIR%\\claude-dialog-scope.json\" echo present> \"%AGENT_BRIDGE_NATIVE_SESSION_DIR%\\scope-at-start.txt\"\r\necho %*> \"%AGENT_BRIDGE_NATIVE_SESSION_DIR%\\argv.txt\"\r\n",
    )
    .unwrap();
    let id = "session-reopenlaunch";
    let directory = root.path().join(id);
    fs::create_dir(&directory).unwrap();
    fs::create_dir(directory.join("events")).unwrap();
    let workspace = root.path().join("workspace");
    fs::create_dir(&workspace).unwrap();
    write_reopen_test_manifest(
        &directory,
        id,
        "claude",
        provider.clone(),
        workspace.clone(),
        false,
    );
    record_resumed_from(
        &directory,
        &read_manifest(&directory).unwrap(),
        &ResumedFrom {
            session: "session-reopensrc9".to_owned(),
            provider_session_id: REOPEN_TEST_CONVERSATION.to_owned(),
            event_id: "event-1-1.json".to_owned(),
        },
    )
    .unwrap();
    write_private(
        &directory.join("initial-prompt.txt"),
        delegation_prompt("review this again").as_bytes(),
    )
    .unwrap();
    update_status(&directory, SessionState::Launching, None, None).unwrap();
    let claim = turn::claim(&Store::open_unchecked(&directory), &[]).unwrap();
    claim.retain();

    let result = provision(&directory);
    launch::finalize(&Store::open_unchecked(&directory), &result).unwrap();
    result.unwrap();

    let arguments = fs::read_to_string(directory.join("argv.txt")).unwrap();
    // The scope record of Claude's launch dialog was in the new Session's directory when its
    // provider started.
    assert!(directory.join("scope-at-start.txt").is_file());
    // The spawned provider is recorded with its Windows identity before the session leaves
    // its launch state; the stub has exited by now, so the record verifies it gone.
    let record: ProviderProcessRecord = read_json(&directory.join(PROVIDER_PROCESS_FILE)).unwrap();
    assert_eq!(record.schema, 1);
    assert_eq!(record.managed_session_id, id);
    assert_ne!(record.pid, 0);
    assert!(record.windows_process_identity.is_some(), "{record:?}");
    assert!(record.spawned_unix_ms > 0);
    assert!(arguments.contains("--resume"), "{arguments}");
    assert!(arguments.contains(REOPEN_TEST_CONVERSATION), "{arguments}");
    assert!(arguments.contains("--name"), "{arguments}");
    assert!(arguments.contains(id), "{arguments}");
    assert!(arguments.contains("--settings"), "{arguments}");
    for inherited in [
        "--dangerously-skip-permissions",
        "--model",
        "--effort",
        "Fable",
        "review this again",
    ] {
        assert!(
            !arguments.contains(inherited),
            "{inherited} leaked into {arguments}"
        );
    }
    let settings: serde_json::Value = read_json(&directory.join("claude-settings.json")).unwrap();
    assert_eq!(settings["crossSessionInbound"], "accept");
    assert!(directory.join("initial-prompt.txt").is_file());
}

#[test]
fn reopen_inspection_decodes_each_recorded_result_once() {
    let root = tempfile::tempdir().unwrap();
    let id = "session-reopenreads";
    let source = write_closed_reopen_source(
        root.path(),
        id,
        "claude",
        Some(REOPEN_TEST_CONVERSATION),
        true,
    );
    let events = source.join("events");
    let event = |name: &str, turn: &str| {
        fs::write(
            events.join(name),
            serde_json::json!({
                "provider": "claude",
                "message": "earlier answer",
                "provider_session_id": REOPEN_TEST_CONVERSATION,
                "turn_id": turn,
                "created_unix_ms": 1,
            })
            .to_string(),
        )
        .unwrap();
    };
    // Two receipts name one result, and a legacy result has no receipt.
    event("event-1-1.json", "turn-0");
    event("event-2-2.json", "turn-legacy");
    fs::create_dir_all(source.join("requests")).unwrap();
    for (claim, request) in [("1-1-1", "request-older"), ("1-1-2", "request-again")] {
        write_json_atomic(
            &source.join("requests").join(format!("{claim}.json")),
            &requests::Receipt {
                schema: 1,
                request_id: request.to_owned(),
                claim_token: claim.to_owned(),
                event_file: "event-1-1.json".to_owned(),
                created_unix_ms: Some(1),
                source: None,
                context_sources: Vec::new(),
            },
        )
        .unwrap();
    }
    let decodes = || EVENT_DECODES.with(|decodes| std::mem::take(&mut *decodes.borrow_mut()));
    decodes();
    let resolved = inspect_reopen_source(&source, id).unwrap();
    let mut decoded = decodes();
    decoded.sort();
    let recorded = Reader::open_unchecked(&source).events().unwrap();
    let newest = recorded.last().unwrap().file_name().unwrap().to_owned();
    let mut recorded = recorded;
    recorded.sort();
    assert_eq!(recorded.len(), 3);
    assert_eq!(decoded, recorded);
    assert_eq!(resolved.event_id, newest.to_str().unwrap());

    // A damaged result that nothing names is still decoded, and refuses the reopen.
    fs::write(events.join("event-9-9.json"), "").unwrap();
    let error = inspect_reopen_source(&source, id).unwrap_err();
    assert_eq!(
        reopen_refusal_gate(&error),
        Some(ReopenGate::RequestUnresolved),
        "{error:#}"
    );
    assert!(format!("{error:#}").contains("event-9-9.json"), "{error:#}");
}

// A receipt whose recorded result exists but cannot be read, or belongs to another provider,
// resolves nothing, however healthy the latest identity-bearing event is.
#[test]
fn reopen_refuses_receipts_whose_recorded_result_is_empty_malformed_or_foreign() {
    let root = tempfile::tempdir().unwrap();
    let id = "session-reopenrcpt";
    let source = write_closed_reopen_source(
        root.path(),
        id,
        "claude",
        Some(REOPEN_TEST_CONVERSATION),
        true,
    );
    assert!(inspect_reopen_source(&source, id).is_ok());
    let older_event = "event-1-1.json";
    let older_path = source.join("events").join(older_event);
    fs::create_dir_all(source.join("requests")).unwrap();
    write_json_atomic(
        &source.join("requests").join("1-1-1.json"),
        &requests::Receipt {
            schema: 1,
            request_id: "request-older".to_owned(),
            claim_token: "1-1-1".to_owned(),
            event_file: older_event.to_owned(),
            created_unix_ms: Some(1),
            source: None,
            context_sources: Vec::new(),
        },
    )
    .unwrap();
    let (latest_event, latest_identity) =
        latest_provider_event_identity(&source, FirstPartyCli::Claude, id, HashMap::new())
            .unwrap()
            .unwrap();
    assert_ne!(latest_event, older_event);
    assert_eq!(latest_identity, REOPEN_TEST_CONVERSATION);

    for (label, contents) in [
        ("empty", String::new()),
        (
            "truncated",
            "{\"provider\": \"claude\", \"message\": \"do".to_owned(),
        ),
        ("field-less", "{\"provider\": \"claude\"}".to_owned()),
        (
            "foreign provider",
            serde_json::json!({
                "provider": "codex",
                "message": "done",
                "provider_session_id": "01a0d22a-e41e-7661-b666-229f7f1e6435",
                "turn_id": null,
                "created_unix_ms": 1,
            })
            .to_string(),
        ),
    ] {
        fs::write(&older_path, contents).unwrap();
        let error = inspect_reopen_source(&source, id).unwrap_err();
        assert_eq!(
            reopen_refusal_gate(&error),
            Some(ReopenGate::RequestUnresolved),
            "{label}: {error:#}"
        );
        assert!(
            format!("{error:#}").contains("request-older"),
            "{label}: {error:#}"
        );
    }

    fs::write(
        &older_path,
        serde_json::json!({
            "provider": "claude",
            "message": "earlier answer",
            "provider_session_id": REOPEN_TEST_CONVERSATION,
            "turn_id": "turn-0",
            "created_unix_ms": 1,
        })
        .to_string(),
    )
    .unwrap();
    let resolved = inspect_reopen_source(&source, id).unwrap();
    assert_eq!(resolved.event_id, latest_event);

    // The newest event, which the receipt of the source's own turn points at, is corrupt:
    // receipt validation runs before identity discovery, so the typed gate is returned.
    let latest_path = source.join("events").join(&latest_event);
    let latest_contents = fs::read(&latest_path).unwrap();
    fs::write(&latest_path, "{\"provider\": \"claude\", \"mess").unwrap();
    let error = inspect_reopen_source(&source, id).unwrap_err();
    assert_eq!(
        reopen_refusal_gate(&error),
        Some(ReopenGate::RequestUnresolved),
        "{error:#}"
    );
    assert!(format!("{error:#}").contains(&latest_event), "{error:#}");

    // A corrupt newest event that no receipt points at (a legacy record) still refuses under
    // the same gate from identity discovery itself.
    fs::write(&latest_path, latest_contents).unwrap();
    let legacy_path = source.join("events").join("event-9-9.json");
    fs::write(&legacy_path, "").unwrap();
    let error = inspect_reopen_source(&source, id).unwrap_err();
    assert_eq!(
        reopen_refusal_gate(&error),
        Some(ReopenGate::RequestUnresolved),
        "{error:#}"
    );
    assert!(format!("{error:#}").contains("event-9-9.json"), "{error:#}");
    fs::remove_file(&legacy_path).unwrap();
    assert!(inspect_reopen_source(&source, id).is_ok());

    // An older legacy record that no receipt points at is validated too, even though the
    // newest usable identity is found in a later event: identity discovery reads every
    // recorded event rather than stopping at the newest one it can use.
    let older_legacy_path = source.join("events").join("event-0-0.json");
    for (label, contents) in [
        ("empty", ""),
        ("truncated", "{\"provider\": \"claude\", \"mess"),
    ] {
        fs::write(&older_legacy_path, contents).unwrap();
        assert_eq!(
            requests::list(&Reader::open_unchecked(&source))
                .unwrap()
                .receipts
                .iter()
                .filter(|receipt| receipt.event_file == "event-0-0.json")
                .count(),
            0,
            "{label}: no receipt points at the legacy record"
        );
        let error = inspect_reopen_source(&source, id).unwrap_err();
        assert_eq!(
            reopen_refusal_gate(&error),
            Some(ReopenGate::RequestUnresolved),
            "{label}: {error:#}"
        );
        assert!(
            format!("{error:#}").contains("event-0-0.json"),
            "{label}: {error:#}"
        );
        let error =
            latest_provider_event_identity(&source, FirstPartyCli::Claude, id, HashMap::new())
                .unwrap_err();
        assert_eq!(
            reopen_refusal_gate(&error),
            Some(ReopenGate::RequestUnresolved),
            "{label}: {error:#}"
        );
    }
    // A readable older event without an identity leaves the newest usable identity in place.
    fs::write(
        &older_legacy_path,
        serde_json::json!({
            "provider": "claude",
            "message": "the first turn failed",
            "provider_session_id": null,
            "turn_id": null,
            "created_unix_ms": 1,
        })
        .to_string(),
    )
    .unwrap();
    let resolved = inspect_reopen_source(&source, id).unwrap();
    assert_eq!(resolved.event_id, latest_event);
    assert_eq!(resolved.provider_session_id, REOPEN_TEST_CONVERSATION);
    fs::remove_file(&older_legacy_path).unwrap();
}

#[test]
fn reopen_refusal_record_carries_the_gate_and_only_a_holder_check_failure_closes_the_surface() {
    let directory = tempfile::tempdir().unwrap();
    assert_eq!(read_reopen_refusal_gate(directory.path()), None);
    let error = record_reopen_refusal(
        directory.path(),
        ReopenGate::ProviderUnsupported,
        "a holder registered after the initial scan".to_owned(),
    );
    assert_eq!(
        reopen_refusal_gate(&error),
        Some(ReopenGate::ProviderUnsupported)
    );
    assert!(
        format!("{error:#}").starts_with("reopen refused (provider-unsupported): a holder"),
        "{error:#}"
    );
    assert_eq!(
        read_reopen_refusal_gate(directory.path()),
        Some(ReopenGate::ProviderUnsupported)
    );
    let record: RecordedReopenRefusal =
        read_json(&directory.path().join(REOPEN_REFUSAL_FILE)).unwrap();
    assert_eq!(record.schema, 2);
    assert_eq!(record.phase, "launch");
    assert_eq!(record.detail, "a holder registered after the initial scan");

    // Only a launch-phase record of the current schema names a gate: a record of another
    // phase, or one without a phase, is not a launch refusal.
    for (label, record) in [
        (
            "follow-up phase",
            serde_json::json!({
                "schema": 2,
                "phase": "follow-up",
                "gate": "reopen-conflict",
                "detail": "held by pid 4242",
                "created_unix_ms": 1,
            }),
        ),
        (
            "schema without a phase",
            serde_json::json!({
                "schema": 1,
                "gate": "reopen-conflict",
                "detail": "held by pid 4242",
                "created_unix_ms": 1,
            }),
        ),
    ] {
        write_json_atomic(&directory.path().join(REOPEN_REFUSAL_FILE), &record).unwrap();
        assert_eq!(read_reopen_refusal_gate(directory.path()), None, "{label}");
    }
    fs::remove_file(directory.path().join(REOPEN_REFUSAL_FILE)).unwrap();
    let error = record_reopen_refusal(
        directory.path(),
        ReopenGate::ProviderUnsupported,
        "a holder registered after the initial scan".to_owned(),
    );

    // A non-conflict failure reaches the caller unchanged and touches no session state.
    let before = snapshot_directory(directory.path());
    let passed = close_surface_after_reopen_verification_failure(
        directory.path(),
        "session-reopenrefuse",
        anyhow::anyhow!("delivery failed"),
        crate::native::session::close::budget::close_deadline(),
    );
    assert_eq!(format!("{passed:#}"), "delivery failed");
    let passed = close_surface_after_reopen_verification_failure(
        directory.path(),
        "session-reopenrefuse",
        error,
        crate::native::session::close::budget::close_deadline(),
    );
    assert_eq!(
        reopen_refusal_gate(&passed),
        Some(ReopenGate::ProviderUnsupported)
    );
    assert_eq!(snapshot_directory(directory.path()), before);

    // A session without a resumed_from has no conversation to check at either boundary.
    for check in [
        ResumedHolderCheck::AfterLaunch,
        ResumedHolderCheck::BeforeInitialDelivery,
    ] {
        verify_reopened_conversation_exclusive(
            FirstPartyCli::Claude,
            directory.path(),
            None,
            Instant::now() + Duration::from_secs(1),
            check,
        )
        .unwrap();
    }
    assert_eq!(snapshot_directory(directory.path()), before);

    // The close outcome is reported only after it is known; the detected refusal itself
    // never claims a closure.
    for gate in [
        ReopenGate::ReopenConflict,
        ReopenGate::ReopenVerificationFailed,
    ] {
        let detected = reopen_refusal(gate, "detected; no prompt was delivered".to_owned());
        let mut closed_with = None;
        let reported = close_surface_after_reopen_verification_failure_with(
            "session-reopenrefuse",
            detected,
            |detected| {
                closed_with = Some(format!("{detected:#}"));
                Ok(())
            },
        );
        assert_eq!(
            closed_with.as_deref(),
            Some(format!("reopen refused ({gate}): detected; no prompt was delivered").as_str())
        );
        assert_eq!(reopen_refusal_gate(&reported), Some(gate));
        assert!(
            format!("{reported:#}").starts_with(
                "the reopened session session-reopenrefuse was closed before any prompt was delivered: reopen refused"
            ),
            "{reported:#}"
        );
        // Start::run adds the same initial Delivery sentence for ask and reopen; marking it
        // keeps the typed refusal and its gate below.
        let text = format!("{reported:#}");
        let marked = crate::native::session_start::initial_delivery_failure(
            reported,
            true,
            agent_bridge::FirstPartyCli::Claude,
            "session-reopenrefuse",
            None,
        );
        assert_eq!(reopen_refusal_gate(&marked), Some(gate));
        assert_eq!(
            crate::native::failure_kind::classify(&marked),
            Some(crate::native::failure_kind::FailureKind::DeliveryUncertain)
        );
        assert_eq!(
            format!("{marked:#}"),
            format!(
                "failed to deliver the initial prompt to claude session session-reopenrefuse: {text}"
            )
        );
        let detected = reopen_refusal(gate, "detected; no prompt was delivered".to_owned());
        let reported = close_surface_after_reopen_verification_failure_with(
            "session-reopenrefuse",
            detected,
            |_| Err(anyhow::anyhow!("terminal adapter unavailable")),
        );
        assert_eq!(reopen_refusal_gate(&reported), Some(gate));
        let text = format!("{reported:#}");
        assert!(text.starts_with("the reopened session session-reopenrefuse could not be closed and may still hold the conversation: terminal adapter unavailable"), "{text}");
        assert!(!text.contains("was closed"), "{text}");
    }
}

// Marker claim, session creation, and an explicit close of the source are interleaved in
// every order through a command channel; each order admits exactly one reopen, refuses the
// rival, and leaves the source closed with its tombstone.
#[test]
fn reopen_lifecycle_interleavings_each_admit_one_outcome_and_keep_the_source_tombstone() {
    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Step {
        Claim,
        Create,
        Finalize,
        Close,
        RivalClaim,
    }
    use Step::*;
    let orders: [[Step; 5]; 5] = [
        [Claim, Close, RivalClaim, Create, Finalize],
        [Close, Claim, Create, RivalClaim, Finalize],
        [Claim, Create, Close, Finalize, RivalClaim],
        [Claim, Create, Finalize, Close, RivalClaim],
        [RivalClaim, Claim, Close, Create, Finalize],
    ];
    for (index, order) in orders.iter().enumerate() {
        let root = tempfile::tempdir().unwrap();
        let source_id = format!("session-reopenlc{index}");
        let new_id = format!("session-reopenlcnew{index}");
        let source = write_closed_reopen_source(
            root.path(),
            &source_id,
            "claude",
            Some(REOPEN_TEST_CONVERSATION),
            true,
        );
        let before = snapshot_directory(&source);

        // The reopening thread executes only the step it is handed and reports back, so the
        // main thread decides the exact order of every boundary.
        let (command_sender, command_receiver) = std::sync::mpsc::channel::<Step>();
        let (report_sender, report_receiver) = std::sync::mpsc::channel::<Result<(), String>>();
        let reopener = {
            let source = source.clone();
            let source_id = source_id.clone();
            let new_id = new_id.clone();
            let root = root.path().to_owned();
            thread::spawn(move || {
                let mut claim: Option<Reservation> = None;
                for step in command_receiver {
                    let outcome = match step {
                        Claim => Reservation::claim(&source, &source_id, REOPEN_TEST_CONVERSATION)
                            .map(|held| claim = Some(held)),
                        Create => (|| {
                            let new = root.join(&new_id);
                            fs::create_dir(&new)?;
                            fs::create_dir(new.join("events"))?;
                            write_reopen_test_manifest(
                                &new,
                                &new_id,
                                "claude",
                                PathBuf::from("/opt/claude"),
                                root.clone(),
                                false,
                            );
                            record_resumed_from(
                                &new,
                                &read_manifest(&new)?,
                                &ResumedFrom {
                                    session: source_id.clone(),
                                    provider_session_id: REOPEN_TEST_CONVERSATION.to_owned(),
                                    event_id: "event-1-1.json".to_owned(),
                                },
                            )
                        })(),
                        Finalize => claim
                            .take()
                            .expect("finalize follows a successful claim")
                            .finalize(&new_id),
                        Close | RivalClaim => unreachable!("main-thread steps"),
                    };
                    report_sender
                        .send(outcome.map_err(|error| format!("{error:#}")))
                        .unwrap();
                }
            })
        };

        let mut rival_refusals = 0;
        for step in order {
            match step {
                Claim | Create | Finalize => {
                    command_sender.send(*step).unwrap();
                    report_receiver
                        .recv()
                        .unwrap()
                        .unwrap_or_else(|error| panic!("order {index} {step:?}: {error}"));
                }
                Close => {
                    let mut close_calls = 0;
                    session_close::close(
                        &Store::open_unchecked(&source),
                        None,
                        session_close::budget::close_deadline(),
                        |_| {
                            close_calls += 1;
                            Ok(terminal::CloseOutcome::Closed.into())
                        },
                    )
                    .unwrap();
                    assert_eq!(
                        close_calls, 0,
                        "order {index}: a closed source has no surface"
                    );
                }
                RivalClaim => {
                    match Reservation::claim(&source, &source_id, REOPEN_TEST_CONVERSATION) {
                        Ok(rival) => {
                            // Only a rival that runs before the claim can win; it releases
                            // its hold immediately so the scripted claim still proceeds.
                            assert_eq!(order[0], RivalClaim, "order {index}");
                            drop(rival);
                        }
                        Err(error) => {
                            assert_eq!(
                                reopen_refusal_gate(&error),
                                Some(ReopenGate::AlreadyReopened),
                                "order {index}: {error:#}"
                            );
                            rival_refusals += 1;
                        }
                    }
                }
            }
        }
        drop(command_sender);
        reopener.join().unwrap();
        if order[0] != RivalClaim {
            assert_eq!(rival_refusals, 1, "order {index}");
        }

        let marker: ReopenMarker = read_json(&source.join(REOPEN_MARKER_FILE)).unwrap();
        assert_eq!(
            marker.reopened_by.as_deref(),
            Some(new_id.as_str()),
            "order {index}"
        );
        assert_eq!(
            read_resumed_from(&root.path().join(&new_id))
                .unwrap()
                .unwrap()
                .session,
            source_id
        );
        let refused =
            Reservation::claim(&source, &source_id, REOPEN_TEST_CONVERSATION).unwrap_err();
        assert_eq!(
            reopen_refusal_gate(&refused),
            Some(ReopenGate::AlreadyReopened)
        );
        assert!(source.join(CLOSED_STATUS_FILE).is_file(), "order {index}");
        let tombstone: serde_json::Value =
            read_json(&source.join(TERMINAL_TOMBSTONE_FILE)).unwrap();
        assert_eq!(tombstone["consumed"], true, "order {index}");
        assert_eq!(
            read_json::<SessionStatus>(&source.join("status.json"))
                .unwrap()
                .state
                .as_str(),
            "closed"
        );
        let mut after = snapshot_directory(&source);
        after.remove(REOPEN_MARKER_FILE).unwrap();
        // An explicit close of an already closed source rewrites only its tombstone.
        let mut expected = before.clone();
        after.remove(TERMINAL_TOMBSTONE_FILE);
        expected.remove(TERMINAL_TOMBSTONE_FILE);
        assert_eq!(after, expected, "order {index}");
    }
}

fn write_reopen_launch_session(root: &Path, id: &str, provider: &Path) -> PathBuf {
    let directory = root.join(id);
    fs::create_dir(&directory).unwrap();
    fs::create_dir(directory.join("events")).unwrap();
    let workspace = root.join(format!("{id}-workspace"));
    fs::create_dir(&workspace).unwrap();
    write_reopen_test_manifest(
        &directory,
        id,
        "claude",
        provider.to_owned(),
        workspace,
        false,
    );
    record_resumed_from(
        &directory,
        &read_manifest(&directory).unwrap(),
        &ResumedFrom {
            session: "session-reopensrc9".to_owned(),
            provider_session_id: REOPEN_TEST_CONVERSATION.to_owned(),
            event_id: "event-1-1.json".to_owned(),
        },
    )
    .unwrap();
    write_private(
        &directory.join("initial-prompt.txt"),
        delegation_prompt("review this again").as_bytes(),
    )
    .unwrap();
    update_status(&directory, SessionState::Launching, None, None).unwrap();
    directory
}

#[cfg(windows)]
fn write_live_registry_entry(registry: &Path, pid: u32, name: &str) {
    let identity = terminal::windows_process_identity(pid).unwrap();
    fs::write(
        registry.join(format!("{pid}.json")),
        serde_json::json!({
            "pid": pid,
            "sessionId": REOPEN_TEST_CONVERSATION,
            "procStart": identity.creation_time.to_string(),
            "name": name,
        })
        .to_string(),
    )
    .unwrap();
}

// The read-only gate passed on an empty registry; a live holder registered before the
// launch wrapper reached its spawn boundary. The recheck refuses under the same gate, no
// provider process is started, and the record carries the gate to the reopen command.
#[cfg(windows)]
#[test]
fn resumed_session_launch_refuses_before_spawn_when_a_holder_registered_after_the_scan() {
    let root = tempfile::tempdir().unwrap();
    let registry = root.path().join("sessions");
    fs::create_dir(&registry).unwrap();
    provider::claude::override_session_registry_for_test(Some(registry.clone()));
    let provider_path = root.path().join("claude.cmd");
    write_private(
        &provider_path,
        b"@echo off\r\nif \"%~1\"==\"--version\" (\r\n  echo 2.1.302\r\n  exit /b 0\r\n)\r\necho %*> \"%AGENT_BRIDGE_NATIVE_SESSION_DIR%\\argv.txt\"\r\n",
    )
    .unwrap();
    // The initial read-only scan sees nobody.
    provider::reopen(FirstPartyCli::Claude)
        .and_then(|support| support.verify_available(REOPEN_TEST_CONVERSATION))
        .unwrap();
    // A foreign resume registers between that scan and the launch boundary.
    write_live_registry_entry(&registry, std::process::id(), "foreign-resume");

    let id = "session-reopenrecheck";
    let directory = write_reopen_launch_session(root.path(), id, &provider_path);
    let claim = turn::claim(&Store::open_unchecked(&directory), &[]).unwrap();
    claim.retain();
    let result = provision(&directory);
    launch::finalize(&Store::open_unchecked(&directory), &result).unwrap();
    let error = result.unwrap_err();
    assert_eq!(
        reopen_refusal_gate(&error),
        Some(ReopenGate::ProviderUnsupported)
    );
    assert!(
        format!("{error:#}").contains(&format!("live Claude Code process {}", std::process::id())),
        "{error:#}"
    );
    assert!(
        !directory.join("argv.txt").exists(),
        "the provider was spawned"
    );
    assert!(
        !directory.join(PROVIDER_PROCESS_FILE).exists(),
        "a provider process was recorded"
    );
    assert!(directory.join("initial-prompt.txt").is_file());
    let status: SessionStatus = read_json(&directory.join("status.json")).unwrap();
    assert_eq!(status.state.as_str(), "failed");
    assert!(
        status
            .error
            .as_deref()
            .unwrap_or_default()
            .starts_with("reopen refused (provider-unsupported)"),
        "{status:?}"
    );
    assert_eq!(
        read_reopen_refusal_gate(&directory),
        Some(ReopenGate::ProviderUnsupported)
    );
    provider::claude::override_session_registry_for_test(None);
}

// After launch the reopened process has registered under its managed name; a second live
// holder of the same conversation is a detected conflict that fails the new session under
// its own gate before any prompt is delivered.
#[cfg(windows)]
#[test]
fn post_launch_holder_conflict_fails_the_reopened_session_under_its_own_gate() {
    let root = tempfile::tempdir().unwrap();
    let registry = root.path().join("sessions");
    fs::create_dir(&registry).unwrap();
    provider::claude::override_session_registry_for_test(Some(registry.clone()));
    let id = "session-reopenconflict";
    let directory = write_reopen_launch_session(root.path(), id, Path::new("/opt/claude"));
    let resumed_from = read_resumed_from(&directory).unwrap().unwrap();

    // The reopened process (stood in for by this test process) registers alone: exclusive
    // at the post-launch scan and at the delivery re-scan.
    write_live_registry_entry(&registry, std::process::id(), id);
    for check in [
        ResumedHolderCheck::AfterLaunch,
        ResumedHolderCheck::BeforeInitialDelivery,
    ] {
        verify_reopened_conversation_exclusive(
            FirstPartyCli::Claude,
            &directory,
            Some(&resumed_from),
            Instant::now() + Duration::from_secs(5),
            check,
        )
        .unwrap();
    }
    assert_eq!(read_reopen_refusal_gate(&directory), None);

    // A foreign live process resumes the same conversation.
    let mut foreign = std::process::Command::new("cmd.exe")
        .args(["/c", "pause"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    write_live_registry_entry(&registry, foreign.id(), "foreign-resume");
    let error = verify_reopened_conversation_exclusive(
        FirstPartyCli::Claude,
        &directory,
        Some(&resumed_from),
        Instant::now() + Duration::from_secs(5),
        ResumedHolderCheck::AfterLaunch,
    )
    .unwrap_err();
    let _ = foreign.kill();
    let _ = foreign.wait();
    assert_eq!(
        reopen_refusal_gate(&error),
        Some(ReopenGate::ReopenConflict)
    );
    assert!(
        format!("{error:#}").contains(&foreign.id().to_string()),
        "{error:#}"
    );
    // Detection is recorded without claiming a closure that has not happened yet.
    assert!(
        format!("{error:#}").ends_with("; no prompt was delivered"),
        "{error:#}"
    );
    assert!(!format!("{error:#}").contains("closed"), "{error:#}");
    assert_eq!(
        read_reopen_refusal_gate(&directory),
        Some(ReopenGate::ReopenConflict)
    );
    let record: RecordedReopenRefusal = read_json(&directory.join(REOPEN_REFUSAL_FILE)).unwrap();
    assert!(!record.detail.contains("closed"), "{}", record.detail);
    provider::claude::override_session_registry_for_test(None);
}

// Round 5 reproduction: the initial prompt was delivered and its turn completed while the
// initial messenger was still settling; a later `tell` was refused by its holder check; the
// session was closed; the initial messenger finally reported only that delivery is
// uncertain. The reopen command must not read the `tell` refusal as a refusal of its own
// launch: no launch-phase refusal was recorded, so the response names no gate and the
// source's reopen marker stays consumed. Only a launch-phase record releases it.
#[test]
fn a_later_tell_refusal_never_releases_the_marker_of_a_delivered_initial_prompt() {
    let root = tempfile::tempdir().unwrap();
    let registry = root.path().join("sessions");
    fs::create_dir(&registry).unwrap();
    provider::claude::override_session_registry_for_test(Some(registry.clone()));
    let source_id = "session-reopensrc13";
    let source = write_closed_reopen_source(
        root.path(),
        source_id,
        "claude",
        Some(REOPEN_TEST_CONVERSATION),
        true,
    );
    let new_id = "session-reopennew13";
    let new = write_reopen_launch_session(root.path(), new_id, Path::new("/opt/claude"));
    let resumed_from = read_resumed_from(&new).unwrap().unwrap();
    let marker = Reservation::claim(&source, source_id, REOPEN_TEST_CONVERSATION).unwrap();
    marker.finalize(new_id).unwrap();
    let marker_before = fs::read(source.join(REOPEN_MARKER_FILE)).unwrap();

    // Both launch-phase holder checks passed: the managed process registered alone.
    #[cfg(windows)]
    write_live_registry_entry(&registry, std::process::id(), new_id);
    #[cfg(windows)]
    for check in [
        ResumedHolderCheck::AfterLaunch,
        ResumedHolderCheck::BeforeInitialDelivery,
    ] {
        verify_reopened_conversation_exclusive(
            FirstPartyCli::Claude,
            &new,
            Some(&resumed_from),
            Instant::now() + Duration::from_secs(5),
            check,
        )
        .unwrap();
    }
    assert!(!new.join(REOPEN_REFUSAL_FILE).exists());

    // The initial prompt was delivered and its turn completed.
    fs::remove_file(new.join("initial-prompt.txt")).unwrap();
    for state in ["awaiting-initial-input", "working", "ready"] {
        update_status(&new, state.parse().unwrap(), None, None).unwrap();
    }

    // A later `tell` is refused by its holder check. On native Windows a foreign resume
    // holds the conversation; elsewhere the adapter cannot verify the conversation at all.
    #[cfg(windows)]
    let mut foreign = std::process::Command::new("cmd.exe")
        .args(["/c", "pause"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    #[cfg(windows)]
    write_live_registry_entry(&registry, foreign.id(), "foreign-resume");
    let (mut claim, _) = turn::claim_ready(&Store::open_unchecked(&new), new_id, &[]).unwrap();
    let error = refuse_follow_up_to_shared_conversation(
        FirstPartyCli::Claude,
        &new,
        new_id,
        Some(&resumed_from),
        Instant::now() + Duration::from_secs(5),
        &mut claim,
        &SessionState::Ready,
    )
    .unwrap_err();
    drop(claim);
    #[cfg(windows)]
    {
        let _ = foreign.kill();
        let _ = foreign.wait();
        assert_eq!(
            reopen_refusal_gate(&error),
            Some(ReopenGate::ReopenConflict)
        );
    }
    #[cfg(not(windows))]
    assert_eq!(
        reopen_refusal_gate(&error),
        Some(ReopenGate::ReopenVerificationFailed)
    );
    let status: SessionStatus = read_json(&new.join("status.json")).unwrap();
    assert_eq!(status.state.as_str(), "ready");
    let tell_reason = status.error.clone().unwrap();
    assert!(tell_reason.contains("reopen refused"), "{tell_reason}");
    // The refusal lives in the status alone: nothing was persisted as a launch refusal.
    assert!(
        !new.join(REOPEN_REFUSAL_FILE).exists(),
        "a follow-up refusal was recorded as a launch refusal"
    );
    assert_eq!(read_reopen_refusal_gate(&new), None);

    // The session is closed with that reason, and only then does the initial messenger
    // report that its delivery could not be confirmed.
    update_status(&new, SessionState::Closed, None, Some(tell_reason)).unwrap();
    let uncertain = || {
        anyhow::anyhow!(
            "Claude initial cross-session delivery could not be confirmed; the turn remains claimed until completion or explicit close"
        )
    };
    let (outcome, gate) = settle_reopen_outcome(&source, &new, Err(uncertain()));
    assert_eq!(gate, None);
    assert_eq!(
        format!("{:#}", outcome.unwrap_err()),
        format!("{:#}", uncertain())
    );
    assert_eq!(
        fs::read(source.join(REOPEN_MARKER_FILE)).unwrap(),
        marker_before,
        "the reopen marker was released by a follow-up refusal"
    );
    assert!(
        Reservation::claim(&source, source_id, REOPEN_TEST_CONVERSATION).is_err(),
        "a second reopen was admitted"
    );

    // The same uncertain report with a launch-phase refusal recorded in the session is the
    // launch refusal it looks like: the gate is named. The closed session alone does not
    // release the marker; the provider process the launch recorded must be verified gone.
    let recorded = record_reopen_refusal(
        &new,
        ReopenGate::ReopenConflict,
        "held by another live process; no prompt was delivered".to_owned(),
    );
    assert_eq!(
        reopen_refusal_gate(&recorded),
        Some(ReopenGate::ReopenConflict)
    );
    let (outcome, gate) = settle_reopen_outcome(&source, &new, Err(uncertain()));
    assert_eq!(gate, Some(ReopenGate::ReopenConflict));
    let text = format!("{:#}", outcome.unwrap_err());
    assert!(
        text.starts_with(&format!(
            "the reopen marker of source session {source_id} was not released: the refused launch may still hold the conversation: refused session {new_id} is closed with no provider process record"
        )) && text.ends_with(&format!(": {:#}", uncertain())),
        "{text}"
    );
    assert!(source.join(REOPEN_MARKER_FILE).is_file());
    write_provider_process_record(&new, new_id, 0);
    let (outcome, gate) = settle_reopen_outcome(&source, &new, Err(uncertain()));
    assert_eq!(gate, Some(ReopenGate::ReopenConflict));
    assert_eq!(
        format!("{:#}", outcome.unwrap_err()),
        format!("{:#}", uncertain())
    );
    assert!(!source.join(REOPEN_MARKER_FILE).exists());
    provider::claude::override_session_registry_for_test(None);
}

// A long-running attempt must revalidate its saved Session directories before reading
// a persisted refusal or mutating either Session during settlement.
#[test]
fn settlement_rechecks_replaced_session_directories_without_touching_outside_records() {
    for (target, typed) in [(false, true), (true, true), (true, false)] {
        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let source_id = "session-settlement-source";
        let child_id = "session-settlement-child";
        let source = write_closed_reopen_source(
            root.path(),
            source_id,
            "claude",
            Some(REOPEN_TEST_CONVERSATION),
            true,
        );
        let child = write_reopen_launch_session(root.path(), child_id, Path::new("claude"));
        Reservation::claim(&source, source_id, REOPEN_TEST_CONVERSATION)
            .unwrap()
            .finalize(child_id)
            .unwrap();
        update_status(&child, SessionState::Failed, None, None).unwrap();
        record_reopen_refusal(
            &child,
            ReopenGate::ProviderUnsupported,
            "pre-spawn refusal".into(),
        );
        let replaced = if target { &child } else { &source };
        let replaced_id = if target { child_id } else { source_id };
        let relocated = outside.path().join("records");
        fs::rename(replaced, &relocated).unwrap();
        assert!(crate::native::tests::link_directory(&relocated, replaced));
        assert!(Reader::session_directory_in(root.path(), replaced_id).is_err());
        let before_outside = snapshot_directory(&relocated);
        let before_source = snapshot_directory(&source);
        let outcome = if typed {
            Err(reopen_refusal(
                ReopenGate::ProviderUnsupported,
                "original refusal".into(),
            ))
        } else {
            Err(anyhow::anyhow!("ordinary launch error"))
        };
        let (outcome, gate) = settle_reopen_outcome(&source, &child, outcome);
        assert!(
            snapshot_directory(&relocated) == before_outside,
            "outside records changed: target={target}, typed={typed}"
        );
        assert!(
            snapshot_directory(&source) == before_source,
            "source changed through replaced directory"
        );
        let detail = format!("{:#}", outcome.unwrap_err());
        if typed {
            assert_eq!(gate, Some(ReopenGate::ProviderUnsupported));
            assert!(
                detail.contains("refusing non-directory TAB session"),
                "{detail}"
            );
            assert!(
                detail.ends_with("reopen refused (provider-unsupported): original refusal"),
                "{detail}"
            );
        } else {
            assert_eq!(
                gate, None,
                "a linked target cannot supply a persisted refusal"
            );
            assert_eq!(detail, "ordinary launch error");
        }
        #[cfg(windows)]
        fs::remove_dir(replaced).unwrap();
        #[cfg(unix)]
        fs::remove_file(replaced).unwrap();
    }
}

// A refused follow-up records its reason only while the turn is still its own. Between the
// refusal being decided and being recorded, the refused claim can already be gone (a dead
// owner repair, or the pre-fix code that released the claim before writing the reason) and
// a second `tell` can claim the turn and enter `working`. Recording the old refusal then
// must not roll that turn back to `ready`: its claim, its receipt, and its status stay
// intact. The Claim test also covers an unresolved stale receipt; here a completed
// stale turn exercises the reopen-specific error framing through Report.
#[test]
fn a_refused_follow_up_never_overwrites_the_status_of_the_turn_that_claimed_after_it() {
    let directory = tempfile::tempdir().unwrap();
    let directory = directory.path();
    fs::create_dir(directory.join("events")).unwrap();
    update_status(directory, SessionState::Ready, None, None).unwrap();
    let (mut refused, _) =
        turn::claim_ready(&Store::open_unchecked(directory), "session-test", &[]).unwrap();
    let refused_request = refused.receipt().request_id.clone();
    let refusal = anyhow::anyhow!("reopen refused (reopen-conflict): held by pid 4242");

    // The refused claim is released out from under the refusal before it is recorded, and
    // the next `tell` claims the turn and starts working.
    refused.begin_delivery().unwrap();
    turn::Report::for_claim(
        &Store::open_unchecked(directory),
        FirstPartyCli::Codex,
        Some(refused.token()),
    )
    .complete("completed before refusal", None, None)
    .unwrap();
    update_status(directory, SessionState::Ready, None, None).unwrap();
    let (next, _) =
        turn::claim_ready(&Store::open_unchecked(directory), "session-test", &[]).unwrap();
    let next_token = next.token().to_owned();
    let next_request = next.receipt().request_id.clone();
    update_status(directory, SessionState::Working, None, None).unwrap();

    let reported =
        record_follow_up_refusal("session-test", &mut refused, &SessionState::Ready, refusal);
    drop(refused);
    assert_eq!(
        format!("{reported:#}"),
        "the turn claim of session session-test already belonged to another request; its status was left unchanged: reopen refused (reopen-conflict): held by pid 4242"
    );

    let status: SessionStatus = read_json(&directory.join("status.json")).unwrap();
    assert_eq!(status.state.as_str(), "working", "{status:?}");
    assert_eq!(status.error, None, "{status:?}");
    assert_eq!(
        fs::read_to_string(directory.join(TURN_CLAIM_FILE))
            .unwrap()
            .trim(),
        next_token
    );
    let receipts = requests::list(&Reader::open_unchecked(directory)).unwrap();
    assert_eq!(receipts.unreadable, 0);
    let mut recorded: Vec<&str> = receipts
        .receipts
        .iter()
        .map(|receipt| receipt.request_id.as_str())
        .collect();
    recorded.sort_unstable();
    let mut expected = [refused_request.as_str(), next_request.as_str()];
    expected.sort_unstable();
    assert_eq!(recorded, expected);
    for receipt in &receipts.receipts {
        assert!(
            directory.join("events").join(&receipt.event_file).exists()
                == (receipt.request_id == refused_request),
            "{}: only the completed stale request has a result",
            receipt.request_id
        );
    }
    next.retain();
    assert!(directory.join(TURN_CLAIM_FILE).is_file());

    // With the turn still its own, the refusal releases the claim and publishes its reason
    // in the same write.
    turn::Report::for_claim(
        &Store::open_unchecked(directory),
        FirstPartyCli::Codex,
        Some(&next_token),
    )
    .complete("next completed", None, None)
    .unwrap();
    update_status(directory, SessionState::Ready, None, None).unwrap();
    let (mut refused, _) =
        turn::claim_ready(&Store::open_unchecked(directory), "session-test", &[]).unwrap();
    let refusal = anyhow::anyhow!("reopen refused (reopen-conflict): held by pid 4242");
    let reported =
        record_follow_up_refusal("session-test", &mut refused, &SessionState::Ready, refusal);
    drop(refused);
    let status: SessionStatus = read_json(&directory.join("status.json")).unwrap();
    assert_eq!(status.state.as_str(), "ready", "{status:?}");
    assert_eq!(
        status.error.as_deref(),
        Some(format!("{reported:#}").as_str())
    );
    assert!(!directory.join(TURN_CLAIM_FILE).exists());
}

// The post-launch scan returns as soon as the reopened process has registered. A foreign
// resume that registers after that scan is caught by the re-scan immediately before the
// initial prompt is sent, and the same re-scan refuses a later `tell` while keeping the
// session ready. Detection is per boundary: nothing prevents the registration itself.
#[cfg(windows)]
#[test]
fn a_holder_that_registers_after_the_post_launch_scan_is_caught_before_the_initial_prompt_and_before_a_tell()
 {
    let root = tempfile::tempdir().unwrap();
    let registry = root.path().join("sessions");
    fs::create_dir(&registry).unwrap();
    provider::claude::override_session_registry_for_test(Some(registry.clone()));
    let id = "session-reopenlate2";
    let directory = write_reopen_launch_session(root.path(), id, Path::new("/opt/claude"));
    let resumed_from = read_resumed_from(&directory).unwrap().unwrap();

    // The post-launch scan finds the managed process registered alone and returns.
    write_live_registry_entry(&registry, std::process::id(), id);
    verify_reopened_conversation_exclusive(
        FirstPartyCli::Claude,
        &directory,
        Some(&resumed_from),
        Instant::now() + Duration::from_secs(5),
        ResumedHolderCheck::AfterLaunch,
    )
    .unwrap();

    // A foreign resume registers only now, after that scan and before the initial delivery.
    let mut foreign = std::process::Command::new("cmd.exe")
        .args(["/c", "pause"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    write_live_registry_entry(&registry, foreign.id(), "foreign-resume");
    let error = verify_reopened_conversation_exclusive(
        FirstPartyCli::Claude,
        &directory,
        Some(&resumed_from),
        Instant::now() + Duration::from_secs(5),
        ResumedHolderCheck::BeforeInitialDelivery,
    )
    .unwrap_err();
    assert_eq!(
        reopen_refusal_gate(&error),
        Some(ReopenGate::ReopenConflict)
    );
    assert!(
        format!("{error:#}").contains(&foreign.id().to_string()),
        "{error:#}"
    );

    // The same session, later ready and being told: the re-scan refuses before delivery,
    // the claim is released with its receipt unresolved, the session stays ready, and the
    // status keeps the reason.
    for state in ["awaiting-initial-input", "working", "ready"] {
        update_status(&directory, state.parse().unwrap(), None, None).unwrap();
    }
    let (mut claim, _) = turn::claim_ready(&Store::open_unchecked(&directory), id, &[]).unwrap();
    let refused_request = claim.receipt().request_id.clone();
    assert_eq!(
        read_json::<SessionStatus>(&directory.join("status.json"))
            .unwrap()
            .state
            .as_str(),
        "claimed"
    );
    let launch_record_before = fs::read(directory.join(REOPEN_REFUSAL_FILE)).unwrap();
    let error = refuse_follow_up_to_shared_conversation(
        FirstPartyCli::Claude,
        &directory,
        id,
        Some(&resumed_from),
        Instant::now() + Duration::from_secs(5),
        &mut claim,
        &SessionState::Ready,
    )
    .unwrap_err();
    assert_eq!(
        reopen_refusal_gate(&error),
        Some(ReopenGate::ReopenConflict)
    );
    assert!(
        format!("{error:#}").starts_with(&format!(
            "follow-up to reopened session {id} was refused before delivery: reopen refused (reopen-conflict)"
        )),
        "{error:#}"
    );
    assert!(!directory.join(TURN_CLAIM_FILE).exists());
    // The follow-up refusal is not a launch refusal: the launch record is left as it was.
    assert_eq!(
        fs::read(directory.join(REOPEN_REFUSAL_FILE)).unwrap(),
        launch_record_before
    );
    drop(claim);
    let status: SessionStatus = read_json(&directory.join("status.json")).unwrap();
    assert_eq!(status.state.as_str(), "ready");
    assert!(
        status
            .error
            .as_deref()
            .unwrap_or_default()
            .contains(&foreign.id().to_string()),
        "{status:?}"
    );
    let result =
        query::request_result(&Reader::open_unchecked(&directory), &refused_request).unwrap();
    assert_eq!(result["request_state"], "unresolved", "{result}");
    assert_eq!(result["session_state"], "ready", "{result}");

    // Once the foreign holder is gone, the next delivery is admitted again and the claim
    // is left to the delivery.
    let _ = foreign.kill();
    let _ = foreign.wait();
    let (mut claim, _) = turn::claim_ready(&Store::open_unchecked(&directory), id, &[]).unwrap();
    refuse_follow_up_to_shared_conversation(
        FirstPartyCli::Claude,
        &directory,
        id,
        Some(&resumed_from),
        Instant::now() + Duration::from_secs(5),
        &mut claim,
        &SessionState::Ready,
    )
    .unwrap();
    assert!(directory.join(TURN_CLAIM_FILE).is_file());
    drop(claim);
    assert!(!directory.join(TURN_CLAIM_FILE).exists());

    // The managed registration disappearing is a verification failure, not exclusivity.
    fs::remove_file(registry.join(format!("{}.json", std::process::id()))).unwrap();
    let (mut claim, _) = turn::claim_ready(&Store::open_unchecked(&directory), id, &[]).unwrap();
    let error = refuse_follow_up_to_shared_conversation(
        FirstPartyCli::Claude,
        &directory,
        id,
        Some(&resumed_from),
        Instant::now() + Duration::from_secs(5),
        &mut claim,
        &SessionState::Ready,
    )
    .unwrap_err();
    drop(claim);
    assert_eq!(
        reopen_refusal_gate(&error),
        Some(ReopenGate::ReopenVerificationFailed),
        "{error:#}"
    );
    assert!(
        format!("{error:#}").contains("no longer registered"),
        "{error:#}"
    );
    let status: SessionStatus = read_json(&directory.join("status.json")).unwrap();
    assert_eq!(status.state.as_str(), "ready");
    assert!(
        status
            .error
            .as_deref()
            .unwrap_or_default()
            .contains("reopen-verification-failed"),
        "{status:?}"
    );
    provider::claude::override_session_registry_for_test(None);
}

// Every failure to complete the post-launch holder check takes the conflict path: the
// gate is recorded, the initial claim is released with its receipt unresolved, only the new
// surface is closed, and the source's marker is released once the provider process the
// launch recorded is verified gone. A closed surface with a provider that survived it, and
// a refusal with no provider record at all, both keep the marker consumed.
#[test]
fn post_launch_verification_failure_closes_only_the_new_surface_and_releases_the_source_marker() {
    let root = tempfile::tempdir().unwrap();
    let unreadable_registry = root.path().join("sessions-as-a-file");
    fs::write(&unreadable_registry, "not a directory").unwrap();
    let empty_registry = root.path().join("sessions-empty");
    fs::create_dir(&empty_registry).unwrap();
    let source_id = "session-reopensrc10";
    let source = write_closed_reopen_source(
        root.path(),
        source_id,
        "claude",
        Some(REOPEN_TEST_CONVERSATION),
        true,
    );

    // `provider` is the pid the launch wrapper recorded for the spawned provider: 0 is a
    // process verified dead, this process stands in for one that survived, and `None` is a
    // launch that recorded no process.
    for (label, registry, expected_detail, close_succeeds, provider) in [
        (
            "unreadable registry, surface closed, provider gone",
            &unreadable_registry,
            "failed to read the Claude session registry",
            true,
            Some(0),
        ),
        (
            "registration timeout, surface closed, provider survived",
            &empty_registry,
            "did not register",
            true,
            Some(std::process::id()),
        ),
        (
            "unreadable registry, close failed, no provider record",
            &unreadable_registry,
            "failed to read the Claude session registry",
            false,
            None,
        ),
    ] {
        provider::claude::override_session_registry_for_test(Some(registry.clone()));
        let new_id = "session-reopennew10";
        let new = root.path().join(new_id);
        let claim = Reservation::claim(&source, source_id, REOPEN_TEST_CONVERSATION).unwrap();
        claim.finalize(new_id).unwrap();
        let source_before = snapshot_directory(&source);
        fs::create_dir(&new).unwrap();
        fs::create_dir(new.join("events")).unwrap();
        write_reopen_test_manifest(
            &new,
            new_id,
            "claude",
            PathBuf::from("/opt/claude"),
            root.path().to_owned(),
            false,
        );
        let resumed_from = ResumedFrom {
            session: source_id.to_owned(),
            provider_session_id: REOPEN_TEST_CONVERSATION.to_owned(),
            event_id: "event-1-1.json".to_owned(),
        };
        record_resumed_from(&new, &read_manifest(&new).unwrap(), &resumed_from).unwrap();
        write_json_atomic(
            &new.join(TERMINAL_HANDLE_FILE),
            &reopen_test_terminal(new_id),
        )
        .unwrap();
        update_status(&new, SessionState::Launching, None, None).unwrap();
        let mut initial_claim = turn::claim(&Store::open_unchecked(&new), &[]).unwrap();
        let request_id = initial_claim.receipt().request_id.clone();
        update_status(&new, SessionState::AwaitingInitialInput, None, None).unwrap();

        let error = verify_reopened_conversation_exclusive(
            FirstPartyCli::Claude,
            &new,
            Some(&resumed_from),
            Instant::now() + Duration::from_millis(200),
            ResumedHolderCheck::AfterLaunch,
        )
        .unwrap_err();
        assert_eq!(
            reopen_refusal_gate(&error),
            Some(ReopenGate::ReopenVerificationFailed),
            "{label}: {error:#}"
        );
        if cfg!(windows) {
            assert!(
                format!("{error:#}").contains(expected_detail),
                "{label}: {error:#}"
            );
        }
        assert!(
            format!("{error:#}").ends_with("; no prompt was delivered"),
            "{label}: {error:#}"
        );
        assert_eq!(
            read_reopen_refusal_gate(&new),
            Some(ReopenGate::ReopenVerificationFailed),
            "{label}"
        );

        // The launch path: the delivery failure is recorded, the surface is closed through
        // the same path a detected conflict takes, and the initial claim is released.
        initial_claim
            .settle_delivery(turn::Delivery::NotSent(&error))
            .unwrap();
        let mut closed_terminals = Vec::new();
        let reported =
            close_surface_after_reopen_verification_failure_with(new_id, error, |detected| {
                if !close_succeeds {
                    anyhow::bail!("terminal adapter unavailable");
                }
                session_close::close(
                    &Store::open_unchecked(&new),
                    Some(format!("{detected:#}")),
                    crate::native::session::close::budget::close_deadline(),
                    |session| {
                        closed_terminals.push(session.id.clone());
                        Ok(terminal::CloseOutcome::Closed.into())
                    },
                )
                .map(|_| ())
            });
        drop(initial_claim);
        assert_eq!(
            reopen_refusal_gate(&reported),
            Some(ReopenGate::ReopenVerificationFailed)
        );
        let status: SessionStatus = read_json(&new.join("status.json")).unwrap();
        if close_succeeds {
            assert_eq!(closed_terminals, [format!("{new_id}-terminal")], "{label}");
            assert!(
                format!("{reported:#}").starts_with(&format!(
                    "the reopened session {new_id} was closed before any prompt was delivered"
                )),
                "{label}: {reported:#}"
            );
            assert_eq!(status.state.as_str(), "closed", "{label}");
            assert!(
                status
                    .error
                    .as_deref()
                    .unwrap_or_default()
                    .contains("reopen refused (reopen-verification-failed)"),
                "{label}: {status:?}"
            );
            assert!(new.join(TERMINAL_TOMBSTONE_FILE).is_file(), "{label}");
            assert!(!new.join(TERMINAL_HANDLE_FILE).exists(), "{label}");
        } else {
            assert!(closed_terminals.is_empty(), "{label}");
            assert!(
                format!("{reported:#}").starts_with(&format!(
                    "the reopened session {new_id} could not be closed and may still hold the conversation"
                )),
                "{label}: {reported:#}"
            );
            assert_eq!(status.state.as_str(), "failed", "{label}");
            assert!(new.join(TERMINAL_HANDLE_FILE).is_file(), "{label}");
        }
        assert!(
            !new.join(TURN_CLAIM_FILE).exists(),
            "{label}: claim not released"
        );
        // Changed deliberately: the after-launch holder check refuses the initial delivery
        // through shared settlement (`Outcome::NotSent`), so the receipt now carries the
        // refusal as its failed event; nothing was delivered.
        let result = query::request_result(&Reader::open_unchecked(&new), &request_id).unwrap();
        assert_eq!(result["request_state"], "failed", "{label}: {result}");
        assert!(
            result["error"]
                .as_str()
                .unwrap()
                .starts_with("reopen refused (reopen-verification-failed)"),
            "{label}: {result}"
        );
        assert_eq!(
            Reader::open_unchecked(&new)
                .event_strict(result["event_id"].as_str().unwrap())
                .unwrap()
                .provenance
                .as_deref(),
            Some(turn::DELIVERY_NOT_SENT_PROVENANCE),
            "{label}"
        );

        // The source is untouched except for its marker. Only a refusal whose recorded
        // provider process is verified gone releases it. A closed surface is not that
        // evidence while the provider survives it, and a refusal with no provider record
        // keeps the marker consumed: the spawned process may survive without ever
        // registering, so the next reopen's registry scan would not see it. The retention
        // is noted in the refusal record.
        let mut source_after = snapshot_directory(&source);
        assert!(
            source_after.remove("reopen.marker.json").is_some(),
            "{label}: marker missing before release"
        );
        let mut expected = source_before.clone();
        expected.remove("reopen.marker.json");
        assert_eq!(source_after, expected, "{label}");
        match provider {
            Some(pid) => write_provider_process_record(&new, new_id, pid),
            None => remove_file_if_present(&new.join(PROVIDER_PROCESS_FILE)).unwrap(),
        }
        let released = provider == Some(0);
        let retained_condition = match provider {
            None => format!(
                "refused session {new_id} is {} with no provider process record",
                status.state
            ),
            Some(pid) => {
                format!("provider process {pid} of refused session {new_id} is still running")
            }
        };
        let outcome = release_reopen_marker_after_refusal(
            &source,
            &new,
            ReopenGate::ReopenVerificationFailed,
            Err(anyhow::anyhow!("refused")),
        );
        let outcome = outcome.unwrap_err();
        if released {
            assert_eq!(format!("{outcome:#}"), "refused", "{label}");
            assert!(!source.join(REOPEN_MARKER_FILE).exists(), "{label}");
            assert_eq!(snapshot_directory(&source), expected, "{label}");
            let record: RecordedReopenRefusal = read_json(&new.join(REOPEN_REFUSAL_FILE)).unwrap();
            assert_eq!(record.cleanup, None, "{label}");
        } else {
            let text = format!("{outcome:#}");
            assert!(
                text.starts_with(&format!(
                    "the reopen marker of source session {source_id} was not released: the refused launch may still hold the conversation: {retained_condition}"
                )) && text.ends_with(": refused"),
                "{label}: {text}"
            );
            assert!(source.join(REOPEN_MARKER_FILE).is_file(), "{label}");
            let record: RecordedReopenRefusal = read_json(&new.join(REOPEN_REFUSAL_FILE)).unwrap();
            assert_eq!(record.gate, "reopen-verification-failed", "{label}");
            assert_eq!(record.cleanup.as_deref(), Some("pending"), "{label}");
            assert!(
                record
                    .cleanup_detail
                    .as_deref()
                    .unwrap_or_default()
                    .contains(&retained_condition),
                "{label}: {record:?}"
            );
            // The launch wrapper is dead; that is never evidence about the provider process
            // it spawned.
            write_json_atomic(
                &new.join(SESSION_OWNER_FILE),
                &NativeSessionOwner {
                    pid: 0,
                    managed_session_id: Some(new_id.to_owned()),
                    ..NativeSessionOwner::default()
                },
            )
            .unwrap();
            // Every later reopen is refused naming the blocking condition, under both the
            // read-only gate and the claim lock, and the marker is left as it is.
            let marker_before = fs::read(source.join(REOPEN_MARKER_FILE)).unwrap();
            for record in [
                None,
                Some((std::process::id(), new_id)),
                Some((0, "session-reopenother")),
            ] {
                match record {
                    Some((pid, session)) => write_provider_process_record(&new, session, pid),
                    None => remove_file_if_present(&new.join(PROVIDER_PROCESS_FILE)).unwrap(),
                }
                let expected_condition = match record {
                    None => "with no provider process record".to_owned(),
                    Some((0, _)) => format!(
                        "the provider process record of refused session {new_id} names \"session-reopenother\""
                    ),
                    Some((pid, _)) => format!(
                        "provider process {pid} of refused session {new_id} is still running"
                    ),
                };
                for refused in [
                    inspect_reopen_source(&source, source_id)
                        .expect_err("gate admitted a retained marker"),
                    Reservation::claim(&source, source_id, REOPEN_TEST_CONVERSATION)
                        .expect_err("claim admitted a retained marker"),
                ] {
                    assert_eq!(
                        reopen_refusal_gate(&refused),
                        Some(ReopenGate::AlreadyReopened),
                        "{label}: {record:?}"
                    );
                    let text = format!("{refused:#}");
                    assert!(
                        text.starts_with(&format!(
                            "reopen refused (already-reopened): session {source_id} was already reopened as {new_id}; that launch was refused (reopen-verification-failed) but the refused launch may still hold the conversation: "
                        )) && text.contains(&expected_condition),
                        "{label}: {record:?}: {text}"
                    );
                }
                assert_eq!(
                    fs::read(source.join(REOPEN_MARKER_FILE)).unwrap(),
                    marker_before,
                    "{label}: {record:?}"
                );
            }
            // The provider process is later found dead: the next reopen reconciles the
            // marker below.
            write_provider_process_record(&new, new_id, 0);
        }
        assert_eq!(
            read_resumed_from(&new).unwrap().as_ref(),
            Some(&resumed_from),
            "{label}: provenance of the refused session is kept"
        );
        // A subsequent reopen of the same source passes its gates and claims the marker; a
        // retained marker whose process is now verified dead is released by that claim.
        provider::claude::override_session_registry_for_test(Some(empty_registry.clone()));
        inspect_reopen_source(&source, source_id).unwrap();
        // The adapter admits the conversation only on native Windows; elsewhere it refuses
        // before consulting the registry, and the marker gates below are platform-neutral.
        let availability = provider::reopen(FirstPartyCli::Claude)
            .and_then(|support| support.verify_available(REOPEN_TEST_CONVERSATION));
        if cfg!(windows) {
            availability.unwrap();
        } else {
            assert!(
                format!("{:#}", availability.unwrap_err())
                    .contains("implemented only for native Windows"),
                "{label}"
            );
        }
        let next = Reservation::claim(&source, source_id, REOPEN_TEST_CONVERSATION).unwrap();
        drop(next);
        assert!(!source.join(REOPEN_MARKER_FILE).exists(), "{label}");
        assert_eq!(snapshot_directory(&source), expected, "{label}");
        fs::remove_dir_all(&new).unwrap();
    }

    // Release is refused while the refused session still accepts prompts, when a spawned
    // process cannot be verified gone, and when the marker names another reopen.
    let new_id = "session-reopennew11";
    let new = root.path().join(new_id);
    fs::create_dir(&new).unwrap();
    write_reopen_test_manifest(
        &new,
        new_id,
        "claude",
        PathBuf::from("/opt/claude"),
        root.path().to_owned(),
        false,
    );
    let claim = Reservation::claim(&source, source_id, REOPEN_TEST_CONVERSATION).unwrap();
    claim.finalize(new_id).unwrap();
    update_status(&new, SessionState::Ready, None, None).unwrap();
    let outcome =
        release_reopen_marker_after_refusal(&source, &new, ReopenGate::ProviderUnsupported, Ok(()))
            .unwrap_err();
    assert!(format!("{outcome:#}").contains("is ready"), "{outcome:#}");
    assert!(source.join(REOPEN_MARKER_FILE).is_file());
    update_status(&new, SessionState::Failed, None, Some("refused".to_owned())).unwrap();
    // A post-spawn gate with no verified cleanup retains the marker; the refusal record is
    // absent here (its write failed when the refusal was decided), so only the retention
    // itself is observable.
    let outcome =
        release_reopen_marker_after_refusal(&source, &new, ReopenGate::ReopenConflict, Ok(()))
            .unwrap_err();
    assert!(
        format!("{outcome:#}").contains("may still hold the conversation"),
        "{outcome:#}"
    );
    assert!(source.join(REOPEN_MARKER_FILE).is_file());
    assert!(!new.join(REOPEN_REFUSAL_FILE).exists());
    let other = root.path().join("session-reopennew12");
    fs::create_dir(&other).unwrap();
    update_status(
        &other,
        SessionState::Failed,
        None,
        Some("refused".to_owned()),
    )
    .unwrap();
    let outcome = release_reopen_marker_after_refusal(
        &source,
        &other,
        ReopenGate::ProviderUnsupported,
        Ok(()),
    )
    .unwrap_err();
    assert!(
        format!("{outcome:#}").contains("not the refused session"),
        "{outcome:#}"
    );
    assert!(source.join(REOPEN_MARKER_FILE).is_file());
    // The pre-spawn gate is not taken at its word: a recorded provider process that is
    // still running retains the marker whatever gate the refusal names.
    write_provider_process_record(&new, new_id, std::process::id());
    let outcome =
        release_reopen_marker_after_refusal(&source, &new, ReopenGate::ProviderUnsupported, Ok(()))
            .unwrap_err();
    assert!(
        format!("{outcome:#}").contains(&format!(
            "provider process {} of refused session {new_id} is still running",
            std::process::id()
        )),
        "{outcome:#}"
    );
    assert!(source.join(REOPEN_MARKER_FILE).is_file());
    fs::remove_file(new.join(PROVIDER_PROCESS_FILE)).unwrap();
    // The pre-spawn gate recorded no process: nothing can hold the conversation.
    release_reopen_marker_after_refusal(&source, &new, ReopenGate::ProviderUnsupported, Ok(()))
        .unwrap();
    assert!(!source.join(REOPEN_MARKER_FILE).exists());
    // Releasing an already released marker is not an error.
    release_reopen_marker_after_refusal(&source, &new, ReopenGate::ProviderUnsupported, Ok(()))
        .unwrap();
    provider::claude::override_session_registry_for_test(None);
}

// A marker whose parent reopen never settled is reconciled by the next reopen, under the
// source lock and from the refused session's durable records alone. A parent that crashed
// after a post-launch refusal was recorded, and a parent that timed out before the wrapper
// recorded its pre-spawn refusal, both leave the marker consumed. Nothing is inferred from
// missing records: a launch refusal must exist, and it releases the marker only once the
// refused launch is verified unable to hold the conversation.
#[test]
fn stale_launch_refusals_are_reconciled_by_the_next_reopen_only_once_cleanup_is_verified() {
    let root = tempfile::tempdir().unwrap();
    let source_id = "session-reopensrc14";
    let source = write_closed_reopen_source(
        root.path(),
        source_id,
        "claude",
        Some(REOPEN_TEST_CONVERSATION),
        true,
    );
    let source_before = snapshot_directory(&source);
    let expect_refused = |expected: &str| {
        let marker_before = fs::read(source.join(REOPEN_MARKER_FILE)).unwrap();
        for (label, refused) in [
            ("gate", inspect_reopen_source(&source, source_id).err()),
            (
                "claim",
                Reservation::claim(&source, source_id, REOPEN_TEST_CONVERSATION).err(),
            ),
        ] {
            let refused =
                refused.unwrap_or_else(|| panic!("the {label} admitted the marker: {expected}"));
            assert_eq!(
                reopen_refusal_gate(&refused),
                Some(ReopenGate::AlreadyReopened),
                "{label}: {refused:#}"
            );
            assert_eq!(
                format!("{refused:#}"),
                format!("reopen refused (already-reopened): {expected}"),
                "{label}"
            );
        }
        // The same Records must explain the refusal in doctor without acquiring
        // mutation authority or collapsing an invalid/missing target into no refusal.
        let before = snapshot_directory(&source);
        let mut checks = Vec::new();
        marker_check(&Reader::open_unchecked(&source), source_id, &mut checks);
        assert_eq!(checks.len(), 1);
        let check = serde_json::to_value(&checks[0]).unwrap();
        assert_ne!(check["availability"], "available");
        for detail in [
            "invalid session id",
            "records of session-reopenmissing are missing",
        ] {
            if expected.contains(detail) {
                assert!(
                    check["detail"].as_str().unwrap().contains(detail),
                    "{check}"
                );
            }
        }
        assert_eq!(snapshot_directory(&source), before);
        assert_eq!(
            fs::read(source.join(REOPEN_MARKER_FILE)).unwrap(),
            marker_before,
            "a refusal altered the marker"
        );
    };
    let reconcile = || {
        // The read-only gate admits the source; the claim releases the stale marker under
        // the lock and writes its own in its place.
        inspect_reopen_source(&source, source_id).unwrap();
        let before = snapshot_directory(&source);
        let mut checks = Vec::new();
        marker_check(&Reader::open_unchecked(&source), source_id, &mut checks);
        assert_eq!(checks[0].reason_code, "reopen_marker_reconcilable");
        assert_eq!(snapshot_directory(&source), before);
        let stale: ReopenMarker = read_json(&source.join(REOPEN_MARKER_FILE)).unwrap();
        let next = Reservation::claim(&source, source_id, REOPEN_TEST_CONVERSATION).unwrap();
        let marker: ReopenMarker = read_json(&source.join(REOPEN_MARKER_FILE)).unwrap();
        assert_eq!(marker.reopened_by, None);
        assert_ne!(marker.claim, stale.claim);
        drop(next);
        assert_eq!(snapshot_directory(&source), source_before);
    };
    let owner = |pid: u32, session: &str| NativeSessionOwner {
        pid,
        managed_session_id: Some(session.to_owned()),
        ..NativeSessionOwner::default()
    };

    // The parent crashed after the post-launch holder check recorded its refusal and before
    // it closed the new surface or settled the marker.
    let new_id = "session-reopennew14";
    let new = write_reopen_launch_session(root.path(), new_id, Path::new("/opt/claude"));
    let claim = Reservation::claim(&source, source_id, REOPEN_TEST_CONVERSATION).unwrap();
    claim.finalize(new_id).unwrap();
    // Both Linux terminal kinds survive owner exit. Its native legacy implicit
    // kind exercises the same no-retention Repair as the macOS/Windows fixtures.
    #[cfg(target_os = "linux")]
    write_json_atomic(
        &new.join(TERMINAL_HANDLE_FILE),
        &serde_json::json!({"session_id":"surface","managed_session_id":new_id}),
    )
    .unwrap();
    #[cfg(not(target_os = "linux"))]
    write_json_atomic(
        &new.join(TERMINAL_HANDLE_FILE),
        &reopen_test_terminal(new_id),
    )
    .unwrap();
    update_status(&new, SessionState::AwaitingInitialInput, None, None).unwrap();
    let recorded = record_reopen_refusal(
        &new,
        ReopenGate::ReopenConflict,
        "held by pid 4242; no prompt was delivered".to_owned(),
    );
    assert_eq!(
        reopen_refusal_gate(&recorded),
        Some(ReopenGate::ReopenConflict)
    );
    expect_refused(&format!(
        "session {source_id} was already reopened as {new_id}; that launch was refused (reopen-conflict) but the refused launch may still hold the conversation: refused session {new_id} is awaiting-initial-input with no provider process record (provider-process.json), so the provider process it spawned cannot be verified gone"
    ));
    // Its wrapper is dead, but the provider process the wrapper spawned (stood in for by
    // this process) is still running: the wrapper's death is not evidence.
    write_json_atomic(&new.join(SESSION_OWNER_FILE), &owner(0, new_id)).unwrap();
    write_provider_process_record(&new, new_id, std::process::id());
    let still_running = format!(
        "session {source_id} was already reopened as {new_id}; that launch was refused (reopen-conflict) but the refused launch may still hold the conversation: provider process {} of refused session {new_id} is still running",
        std::process::id()
    );
    expect_refused(&still_running);
    // Finish the refused launch fixture before dead-owner repair consumes its handle.
    // A closed surface is not evidence that the provider process has gone.
    update_status(&new, SessionState::Failed, None, Some("refused".to_owned())).unwrap();
    session_close::close(
        &Store::open_unchecked(&new),
        Some("refused".to_owned()),
        session_close::budget::close_deadline(),
        |_| panic!("failed dead-owner repair must consume the handle without an adapter"),
    )
    .unwrap();
    assert!(new.join(TERMINAL_TOMBSTONE_FILE).is_file());
    assert!(!new.join(TERMINAL_HANDLE_FILE).exists());
    expect_refused(&still_running);
    // Only the provider process being verified gone releases the marker; the closed
    // surface is reported alongside.
    write_provider_process_record(&new, new_id, 0);
    assert_eq!(
        refused_launch_cleanup(&new, &test_launch_refusal(ReopenGate::ReopenConflict))
            .unwrap()
            .to_string(),
        "provider process 0 is verified gone (it has exited) and the refused session's surface was closed"
    );
    reconcile();

    // The parent timed out while the session was still launching, before the wrapper
    // recorded anything. The marker stays consumed until a launch refusal is observable,
    // whatever else happens to the session.
    let new_id = "session-reopennew16";
    let new = write_reopen_launch_session(root.path(), new_id, Path::new("/opt/claude"));
    let claim = Reservation::claim(&source, source_id, REOPEN_TEST_CONVERSATION).unwrap();
    claim.finalize(new_id).unwrap();
    let plain = format!("session {source_id} was already reopened as {new_id}");
    expect_refused(&plain);
    write_json_atomic(&new.join(SESSION_OWNER_FILE), &owner(0, new_id)).unwrap();
    update_status(
        &new,
        SessionState::Failed,
        None,
        Some("timed out".to_owned()),
    )
    .unwrap();
    expect_refused(&plain);
    // A refusal of another phase is not a launch refusal.
    write_json_atomic(
        &new.join(REOPEN_REFUSAL_FILE),
        &serde_json::json!({
            "schema": 2,
            "phase": "follow-up",
            "gate": "reopen-conflict",
            "detail": "held by pid 4242",
            "created_unix_ms": 1,
        }),
    )
    .unwrap();
    expect_refused(&plain);
    // The wrapper's pre-spawn refusal arrives late: no process was ever spawned.
    fs::remove_file(new.join(REOPEN_REFUSAL_FILE)).unwrap();
    let recorded = record_reopen_refusal(
        &new,
        ReopenGate::ProviderUnsupported,
        "a holder registered after the initial scan".to_owned(),
    );
    assert_eq!(
        reopen_refusal_gate(&recorded),
        Some(ReopenGate::ProviderUnsupported)
    );
    reconcile();

    // A post-launch refusal whose parent died before the close: the marker is retained
    // while the wrapper may be alive or belongs to another session, and released once its
    // process is verified gone.
    let new_id = "session-reopennew17";
    let new = write_reopen_launch_session(root.path(), new_id, Path::new("/opt/claude"));
    let claim = Reservation::claim(&source, source_id, REOPEN_TEST_CONVERSATION).unwrap();
    claim.finalize(new_id).unwrap();
    update_status(&new, SessionState::AwaitingInitialInput, None, None).unwrap();
    record_reopen_refusal(
        &new,
        ReopenGate::ReopenVerificationFailed,
        "could not verify; no prompt was delivered".to_owned(),
    );
    let prefix = format!(
        "session {source_id} was already reopened as {new_id}; that launch was refused (reopen-verification-failed) but the refused launch may still hold the conversation: "
    );
    write_json_atomic(&new.join(SESSION_OWNER_FILE), &owner(0, new_id)).unwrap();
    write_provider_process_record(&new, new_id, std::process::id());
    expect_refused(&format!(
        "{prefix}provider process {} of refused session {new_id} is still running",
        std::process::id()
    ));
    write_provider_process_record(&new, "session-reopenother", 0);
    expect_refused(&format!(
        "{prefix}the provider process record of refused session {new_id} names \"session-reopenother\" (schema 1)"
    ));
    // A record that cannot be read leaves the launch unverifiable rather than gone.
    fs::write(new.join(PROVIDER_PROCESS_FILE), "not json").unwrap();
    let unverifiable = refused_launch_cleanup(
        &new,
        &test_launch_refusal(ReopenGate::ReopenVerificationFailed),
    )
    .unwrap_err();
    assert!(
        format!("{unverifiable:#}").contains("invalid JSON"),
        "{unverifiable:#}"
    );
    assert_eq!(
        reopen_refusal_gate(&inspect_reopen_source(&source, source_id).unwrap_err()),
        Some(ReopenGate::AlreadyReopened)
    );
    write_provider_process_record(&new, new_id, 0);
    reconcile();

    // Markers that cannot be resolved to a refused launch are consumed, never released.
    let marker = |reopened_by: &str| ReopenMarker {
        schema: 1,
        claim: "1-2-3".to_owned(),
        provider_session_id: REOPEN_TEST_CONVERSATION.to_owned(),
        reopened_by: Some(reopened_by.to_owned()),
        created_unix_ms: 1,
    };
    write_json_atomic(
        &source.join(REOPEN_MARKER_FILE),
        &marker("session-reopenmissing"),
    )
    .unwrap();
    expect_refused(&format!(
        "session {source_id} was already reopened as session-reopenmissing; the records of session-reopenmissing are missing, so the marker is treated as consumed"
    ));
    write_json_atomic(
        &source.join(REOPEN_MARKER_FILE),
        &marker("../session-reopennew17"),
    )
    .unwrap();
    expect_refused(&format!(
        "session {source_id} was already reopened as ../session-reopennew17; the marker names an invalid session id, so it is treated as consumed"
    ));
    fs::write(source.join(REOPEN_MARKER_FILE), "not json").unwrap();
    expect_refused(&format!(
        "session {source_id} carries a reopen marker that cannot be read; it is treated as consumed"
    ));
    fs::remove_file(source.join(REOPEN_MARKER_FILE)).unwrap();
    assert_eq!(snapshot_directory(&source), source_before);
}

// The launch wrapper records the provider process it spawned, and the refusal predicate
// judges that process: a live one retains the marker under every gate, and the same record
// verifies it gone once it has exited.
#[test]
fn recorded_provider_process_is_verified_from_the_record_until_it_exits() {
    let root = tempfile::tempdir().unwrap();
    let id = "session-reopenrecord";
    let directory = write_reopen_launch_session(root.path(), id, Path::new("/opt/claude"));
    let mut child = spawn_surviving_process();
    record_provider_process(&directory, id, &child).unwrap();
    let record: ProviderProcessRecord = read_json(&directory.join(PROVIDER_PROCESS_FILE)).unwrap();
    assert_eq!(record.schema, 1);
    assert_eq!(record.managed_session_id, id);
    assert_eq!(record.pid, child.id());
    assert_eq!(
        record.windows_process_identity,
        test_windows_process_identity(child.id())
    );
    assert!(record.spawned_unix_ms > 0);
    assert_eq!(
        observe_provider_process(&record),
        ProviderProcessObservation::Alive
    );

    update_status(&directory, SessionState::AwaitingInitialInput, None, None).unwrap();
    record_reopen_refusal(
        &directory,
        ReopenGate::ReopenConflict,
        "held by pid 4242; no prompt was delivered".to_owned(),
    );
    Store::open_unchecked(&directory)
        .record(CoreRecord::Launch)
        .write_json(&json!({
            "schema":1,"claim_token":"fixture-launch","deadline_unix_ms":1,"phase":"spawned"
        }))
        .unwrap();
    for gate in ReopenGate::POST_CREATION {
        assert_eq!(
            refused_launch_cleanup(&directory, &test_launch_refusal(gate)).unwrap(),
            RefusedLaunchCleanup::Pending(format!(
                "provider process {} of refused session {id} is still running",
                child.id()
            )),
            "{gate}"
        );
    }
    child.kill().unwrap();
    child.wait().unwrap();
    assert_eq!(
        observe_provider_process(&record),
        ProviderProcessObservation::Gone(ProviderProcessGone::Exited)
    );
    for gate in ReopenGate::POST_CREATION {
        let cleanup = refused_launch_cleanup(&directory, &test_launch_refusal(gate)).unwrap();
        assert_eq!(
            cleanup,
            RefusedLaunchCleanup::ProviderProcessGone {
                pid: record.pid,
                evidence: ProviderProcessGone::Exited,
                surface_closed: false,
            },
            "{gate}"
        );
        assert!(cleanup.releases_marker());
        assert_eq!(
            cleanup.to_string(),
            format!(
                "provider process {} is verified gone (it has exited)",
                record.pid
            )
        );
    }
}

// The case the marker exists for: the launch wrapper died and the refused session's console
// was closed, but the provider process survived both (Windows does not end a child with its
// parent). The marker is retained until that process is verified gone, and the next reopen
// then releases it.
#[test]
fn surviving_provider_process_retains_the_source_marker_until_it_is_verified_gone() {
    let root = tempfile::tempdir().unwrap();
    let source_id = "session-reopensrc18";
    let source = write_closed_reopen_source(
        root.path(),
        source_id,
        "claude",
        Some(REOPEN_TEST_CONVERSATION),
        true,
    );
    let source_before = snapshot_directory(&source);
    let new_id = "session-reopennew18";
    let new = write_reopen_launch_session(root.path(), new_id, Path::new("/opt/claude"));
    let claim = Reservation::claim(&source, source_id, REOPEN_TEST_CONVERSATION).unwrap();
    claim.finalize(new_id).unwrap();
    write_json_atomic(
        &new.join(TERMINAL_HANDLE_FILE),
        &reopen_test_terminal(new_id),
    )
    .unwrap();
    // The wrapper recorded its owner record and the provider it spawned, then the
    // post-launch check refused.
    let mut provider = spawn_surviving_process();
    record_provider_process(&new, new_id, &provider).unwrap();
    update_status(&new, SessionState::AwaitingInitialInput, None, None).unwrap();
    let refusal = record_reopen_refusal(
        &new,
        ReopenGate::ReopenConflict,
        "held by pid 4242; no prompt was delivered".to_owned(),
    );
    // The parent closed the surface (the console is gone) and the wrapper died with it;
    // the provider ignored the console close.
    let mut closed_terminals = Vec::new();
    session_close::close(
        &Store::open_unchecked(&new),
        Some(format!("{refusal:#}")),
        crate::native::session::close::budget::close_deadline(),
        |session| {
            closed_terminals.push(session.id.clone());
            Ok(terminal::CloseOutcome::Closed.into())
        },
    )
    .unwrap();
    assert_eq!(closed_terminals, [format!("{new_id}-terminal")]);
    write_json_atomic(
        &new.join(SESSION_OWNER_FILE),
        &NativeSessionOwner {
            pid: 0,
            managed_session_id: Some(new_id.to_owned()),
            ..NativeSessionOwner::default()
        },
    )
    .unwrap();
    let status: SessionStatus = read_json(&new.join("status.json")).unwrap();
    assert_eq!(status.state.as_str(), "closed");
    assert!(new.join(TERMINAL_TOMBSTONE_FILE).is_file());
    assert!(query::observe_owner(&Reader::open_unchecked(&new)).process_alive == Some(false));

    let condition = format!(
        "provider process {} of refused session {new_id} is still running",
        provider.id()
    );
    let retained = format!("the refused launch may still hold the conversation: {condition}");
    // Settlement by the parent retains the marker and notes why.
    let outcome =
        release_reopen_marker_after_refusal(&source, &new, ReopenGate::ReopenConflict, Ok(()))
            .unwrap_err();
    assert!(format!("{outcome:#}").ends_with(&retained), "{outcome:#}");
    let record: RecordedReopenRefusal = read_json(&new.join(REOPEN_REFUSAL_FILE)).unwrap();
    assert_eq!(record.cleanup.as_deref(), Some("pending"));
    assert_eq!(record.cleanup_detail.as_deref(), Some(condition.as_str()));
    // Every later reopen is refused under the gate and under the lock.
    let marker_before = fs::read(source.join(REOPEN_MARKER_FILE)).unwrap();
    for refused in [
        inspect_reopen_source(&source, source_id).unwrap_err(),
        Reservation::claim(&source, source_id, REOPEN_TEST_CONVERSATION).unwrap_err(),
    ] {
        assert_eq!(
            reopen_refusal_gate(&refused),
            Some(ReopenGate::AlreadyReopened)
        );
        assert_eq!(
            format!("{refused:#}"),
            format!(
                "reopen refused (already-reopened): session {source_id} was already reopened as {new_id}; that launch was refused (reopen-conflict) but {retained}"
            )
        );
    }
    assert_eq!(
        fs::read(source.join(REOPEN_MARKER_FILE)).unwrap(),
        marker_before
    );

    // The provider exits. The next reopen verifies it gone and releases the marker under
    // the source lock; the closed surface is reported with it.
    provider.kill().unwrap();
    provider.wait().unwrap();
    assert_eq!(
        refused_launch_cleanup(&new, &test_launch_refusal(ReopenGate::ReopenConflict))
            .unwrap()
            .to_string(),
        format!(
            "provider process {} is verified gone (it has exited) and the refused session's surface was closed",
            provider.id()
        )
    );
    inspect_reopen_source(&source, source_id).unwrap();
    let next = Reservation::claim(&source, source_id, REOPEN_TEST_CONVERSATION).unwrap();
    let marker: ReopenMarker = read_json(&source.join(REOPEN_MARKER_FILE)).unwrap();
    assert_eq!(marker.reopened_by, None);
    drop(next);
    assert_eq!(snapshot_directory(&source), source_before);
}

// The reopen-local observation keeps a confirmed identity mismatch (a reused pid, which
// proves the recorded process gone) apart from a process that cannot be inspected or whose
// image contradicts its recorded creation time (which proves nothing and retains the
// marker), and from a pid that is simply dead.
#[test]
fn provider_process_observation_separates_reuse_absence_and_unknown() {
    let identity = terminal::WindowsProcessIdentity {
        creation_time: 1,
        executable_path: "C:/Claude.exe".into(),
    };
    let mut record = ProviderProcessRecord {
        schema: 1,
        managed_session_id: "session-test".into(),
        pid: std::process::id(),
        windows_process_identity: Some(identity.clone()),
        spawned_unix_ms: 1,
    };
    for (live, expected) in [
        (
            Ok(Some(identity.clone())),
            ProviderProcessObservation::Alive,
        ),
        (
            Ok(Some(terminal::WindowsProcessIdentity {
                executable_path: "c:/CLAUDE.EXE".into(),
                ..identity.clone()
            })),
            ProviderProcessObservation::Alive,
        ),
        (
            Ok(None),
            ProviderProcessObservation::Gone(ProviderProcessGone::Exited),
        ),
        (
            Ok(Some(terminal::WindowsProcessIdentity {
                creation_time: 2,
                ..identity.clone()
            })),
            ProviderProcessObservation::Gone(ProviderProcessGone::IdentityMismatch(
                "Windows console process id was reused".into(),
            )),
        ),
        (
            Ok(Some(terminal::WindowsProcessIdentity {
                creation_time: 2,
                executable_path: "C:/other.exe".into(),
            })),
            ProviderProcessObservation::Gone(ProviderProcessGone::IdentityMismatch(
                "Windows console process id was reused".into(),
            )),
        ),
        (
            Err(anyhow::anyhow!("access denied").context("inspection")),
            ProviderProcessObservation::Unknown("inspection: access denied".into()),
        ),
    ] {
        assert_eq!(observe_provider_process_with(&record, |_| live), expected);
    }
    let conflicting = terminal::WindowsProcessIdentity {
        executable_path: "C:/other.exe".into(),
        ..identity.clone()
    };
    assert_eq!(
        observe_provider_process_with(&record, |_| Ok(Some(conflicting.clone()))),
        ProviderProcessObservation::Unknown(format!(
            "process {} cannot be judged: the live process has the recorded creation time and another image: recorded {:?}, live {:?}",
            record.pid,
            terminal::WindowsIncarnation(identity.clone()),
            terminal::WindowsIncarnation(conflicting),
        ))
    );
    record.windows_process_identity = None;
    assert_eq!(
        observe_provider_process_with(&record, |_| panic!("PID-only must not inspect identity")),
        ProviderProcessObservation::Alive
    );
    record.pid = 0;
    assert_eq!(
        observe_provider_process_with(&record, |_| panic!("PID-only must not inspect identity")),
        ProviderProcessObservation::Gone(ProviderProcessGone::Exited)
    );
}

// A recorded provider pid that is alive under a different creation time is a reused pid:
// the recorded process is gone and the marker is released. The same pid with its recorded
// identity is the surviving provider, and another image at the recorded creation time cannot
// be judged; both retain it.
#[cfg(windows)]
#[test]
fn reused_provider_pid_with_a_different_identity_releases_the_marker() {
    let root = tempfile::tempdir().unwrap();
    let source_id = "session-reopensrc19";
    let source = write_closed_reopen_source(
        root.path(),
        source_id,
        "claude",
        Some(REOPEN_TEST_CONVERSATION),
        true,
    );
    let source_before = snapshot_directory(&source);
    let new_id = "session-reopennew19";
    let new = write_reopen_launch_session(root.path(), new_id, Path::new("/opt/claude"));
    let claim = Reservation::claim(&source, source_id, REOPEN_TEST_CONVERSATION).unwrap();
    claim.finalize(new_id).unwrap();
    update_status(&new, SessionState::Failed, None, Some("refused".to_owned())).unwrap();
    record_reopen_refusal(
        &new,
        ReopenGate::ReopenVerificationFailed,
        "could not verify; no prompt was delivered".to_owned(),
    );
    let pid = std::process::id();
    let identity = terminal::windows_process_identity(pid).unwrap();
    let record = |identity: terminal::WindowsProcessIdentity| {
        write_json_atomic(
            &new.join(PROVIDER_PROCESS_FILE),
            &ProviderProcessRecord {
                schema: 1,
                managed_session_id: new_id.to_owned(),
                pid,
                windows_process_identity: Some(identity),
                spawned_unix_ms: 1,
            },
        )
        .unwrap();
    };
    let already = format!(
        "reopen refused (already-reopened): session {source_id} was already reopened as {new_id}; that launch was refused (reopen-verification-failed) but "
    );

    record(identity.clone());
    assert_eq!(
        refused_launch_cleanup(
            &new,
            &test_launch_refusal(ReopenGate::ReopenVerificationFailed)
        )
        .unwrap(),
        RefusedLaunchCleanup::Pending(format!(
            "provider process {pid} of refused session {new_id} is still running"
        ))
    );
    assert_eq!(
        format!(
            "{:#}",
            inspect_reopen_source(&source, source_id).unwrap_err()
        ),
        format!(
            "{already}the refused launch may still hold the conversation: provider process {pid} of refused session {new_id} is still running"
        )
    );

    let conflicting = terminal::WindowsProcessIdentity {
        executable_path: format!("{}.other", identity.executable_path),
        ..identity.clone()
    };
    record(conflicting.clone());
    let cleanup = refused_launch_cleanup(
        &new,
        &test_launch_refusal(ReopenGate::ReopenVerificationFailed),
    )
    .unwrap();
    let pending = format!(
        "provider process {pid} of refused session {new_id} could not be verified: process {pid} cannot be judged: the live process has the recorded creation time and another image: recorded {:?}, live {:?}",
        terminal::WindowsIncarnation(conflicting),
        terminal::WindowsIncarnation(identity.clone()),
    );
    assert_eq!(cleanup, RefusedLaunchCleanup::Pending(pending.clone()));
    assert_eq!(
        format!(
            "{:#}",
            inspect_reopen_source(&source, source_id).unwrap_err()
        ),
        format!("{already}the refused launch may still hold the conversation: {pending}")
    );

    for (label, reused, reason) in [
        (
            "creation time",
            terminal::WindowsProcessIdentity {
                creation_time: identity.creation_time.wrapping_add(1),
                ..identity.clone()
            },
            "Windows console process id was reused",
        ),
        (
            "creation time and executable path",
            terminal::WindowsProcessIdentity {
                creation_time: identity.creation_time.wrapping_add(1),
                executable_path: format!("{}.other", identity.executable_path),
            },
            "Windows console process id was reused",
        ),
    ] {
        record(reused);
        let cleanup = refused_launch_cleanup(
            &new,
            &test_launch_refusal(ReopenGate::ReopenVerificationFailed),
        )
        .unwrap();
        assert_eq!(
            cleanup,
            RefusedLaunchCleanup::ProviderProcessGone {
                pid,
                evidence: ProviderProcessGone::IdentityMismatch(reason.into()),
                surface_closed: false,
            },
            "{label}"
        );
        assert_eq!(
            cleanup.to_string(),
            format!(
                "provider process {pid} is verified gone (the pid now belongs to another process: {reason})"
            ),
            "{label}"
        );
        inspect_reopen_source(&source, source_id).unwrap();
    }
    let next = Reservation::claim(&source, source_id, REOPEN_TEST_CONVERSATION).unwrap();
    drop(next);
    assert_eq!(snapshot_directory(&source), source_before);
}

// A recorded provider process whose identity cannot be inspected while its pid is alive is
// neither verified surviving nor verified gone, and the marker stays consumed. The System
// process (pid 4) is alive and cannot report an executable image.
#[cfg(windows)]
#[test]
fn uninspectable_provider_process_retains_the_marker() {
    let root = tempfile::tempdir().unwrap();
    let source_id = "session-reopensrc20";
    let source = write_closed_reopen_source(
        root.path(),
        source_id,
        "claude",
        Some(REOPEN_TEST_CONVERSATION),
        true,
    );
    let new_id = "session-reopennew20";
    let new = write_reopen_launch_session(root.path(), new_id, Path::new("/opt/claude"));
    let claim = Reservation::claim(&source, source_id, REOPEN_TEST_CONVERSATION).unwrap();
    claim.finalize(new_id).unwrap();
    update_status(&new, SessionState::Failed, None, Some("refused".to_owned())).unwrap();
    record_reopen_refusal(
        &new,
        ReopenGate::ReopenConflict,
        "held by pid 4242; no prompt was delivered".to_owned(),
    );
    let system_pid = 4;
    assert!(process_is_alive(system_pid));
    let error = terminal::observe_windows_process_identity(system_pid)
        .expect_err("the System process reported an identity");
    write_json_atomic(
        &new.join(PROVIDER_PROCESS_FILE),
        &ProviderProcessRecord {
            schema: 1,
            managed_session_id: new_id.to_owned(),
            pid: system_pid,
            windows_process_identity: Some(terminal::WindowsProcessIdentity {
                creation_time: 1,
                executable_path: "C:\\Windows\\System32\\claude.exe".to_owned(),
            }),
            spawned_unix_ms: 1,
        },
    )
    .unwrap();
    let cleanup =
        refused_launch_cleanup(&new, &test_launch_refusal(ReopenGate::ReopenConflict)).unwrap();
    assert_eq!(
        cleanup,
        RefusedLaunchCleanup::Pending(format!(
            "provider process {system_pid} of refused session {new_id} could not be verified: {error:#}"
        ))
    );
    assert!(!cleanup.releases_marker());
    let refused = inspect_reopen_source(&source, source_id).unwrap_err();
    assert_eq!(
        reopen_refusal_gate(&refused),
        Some(ReopenGate::AlreadyReopened)
    );
    assert!(
        format!("{refused:#}").contains("could not be verified"),
        "{refused:#}"
    );
    assert!(source.join(REOPEN_MARKER_FILE).is_file());
}

#[test]
fn close_deadline_reopen_refusals_preserve_conversation_warning() {
    for gate in [
        ReopenGate::ReopenConflict,
        ReopenGate::ReopenVerificationFailed,
    ] {
        let directory = tempfile::tempdir().unwrap();
        let error = close_surface_after_reopen_verification_failure(
            directory.path(),
            "session-reopenrefuse",
            reopen_refusal(gate, "no prompt was delivered".into()),
            Instant::now(),
        );
        let text = format!("{error:#}");
        assert_eq!(reopen_refusal_gate(&error), Some(gate));
        assert!(text.contains("may still hold the conversation"));
        assert!(text.contains("deadline"));
        assert!(text.contains("--timeout-secs"));
        assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 0);
    }
}

#[test]
fn reopen_refuses_a_journal_before_examining_request_results() {
    for claimed in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let id = "session-reopenjournal";
        let directory = write_closed_reopen_source(
            root.path(),
            id,
            "claude",
            Some(REOPEN_TEST_CONVERSATION),
            true,
        );
        // Even an invalid journal and an unresolved receipt stop at convergence, before
        // journal decoding or receipt/event validation. A claim takes precedence.
        write_private(&directory.join(CoreRecord::Completion.name()), b"{").unwrap();
        if claimed {
            write_private(&directory.join(CoreRecord::TurnClaim.name()), b"1-2-3").unwrap();
        }
        requests::create(&Store::open_unchecked(&directory), "9-9-9", &[]).unwrap();
        let before = snapshot_directory(&directory);
        let error = inspect_reopen_source(&directory, id).unwrap_err();
        let name = if claimed {
            CoreRecord::TurnClaim.name()
        } else {
            CoreRecord::Completion.name()
        };
        assert_eq!(
            reopen_refusal_gate(&error),
            Some(ReopenGate::SourceNotConverged)
        );
        assert_eq!(
            error.to_string(),
            format!(
                "reopen refused (source-not-converged): session {id} still carries {name}; its close has not converged"
            )
        );
        assert_eq!(snapshot_directory(&directory), before);
    }
}

#[test]
fn inspection_error_with_dead_provider_pid_retains_reopen_marker() {
    let root = tempfile::tempdir().unwrap();
    let source_id = "session-reopensrcb1";
    let source = write_closed_reopen_source(
        root.path(),
        source_id,
        "claude",
        Some(REOPEN_TEST_CONVERSATION),
        true,
    );
    let new_id = "session-reopennewb1";
    let new = write_reopen_launch_session(root.path(), new_id, Path::new("/opt/claude"));
    Reservation::claim(&source, source_id, REOPEN_TEST_CONVERSATION)
        .unwrap()
        .finalize(new_id)
        .unwrap();
    let before = snapshot_directory(&source);
    update_status(&new, SessionState::Failed, None, Some("refused".into())).unwrap();
    let record = ProviderProcessRecord {
        schema: 1,
        managed_session_id: new_id.into(),
        pid: 0,
        windows_process_identity: Some(terminal::WindowsProcessIdentity {
            creation_time: 1,
            executable_path: "C:\\claude.exe".into(),
        }),
        spawned_unix_ms: 1,
    };
    assert!(!process_is_alive(record.pid));
    write_json_atomic(&new.join(PROVIDER_PROCESS_FILE), &record).unwrap();
    let observe = |record: &ProviderProcessRecord| {
        observe_provider_process_with(record, |_| Err(anyhow::anyhow!("inspection failed")))
    };
    let cleanup = refused_launch_cleanup_with::<()>(
        &new,
        &test_launch_refusal(ReopenGate::ReopenVerificationFailed),
        || panic!("specific refusal did not need a lifecycle lock"),
        observe,
    )
    .unwrap();
    assert!(!cleanup.releases_marker(), "{cleanup:?}");
    assert_eq!(
        observe(&record),
        ProviderProcessObservation::Unknown("inspection failed".into())
    );
    assert!(cleanup.to_string().contains("inspection failed"));
    let error = release_reopen_marker_after_refusal_with(&source, &new, Ok(()), || Ok(cleanup))
        .unwrap_err();
    assert!(format!("{error:#}").contains("was not released"));
    assert_eq!(snapshot_directory(&source), before);
}

// A provider process with its recorded creation time and another image is not proven gone:
// the refused launch keeps the reopen marker on every OS.
#[test]
fn image_conflict_at_the_recorded_creation_time_retains_reopen_marker() {
    let root = tempfile::tempdir().unwrap();
    let source_id = "session-reopensrcb2";
    let source = write_closed_reopen_source(
        root.path(),
        source_id,
        "claude",
        Some(REOPEN_TEST_CONVERSATION),
        true,
    );
    let new_id = "session-reopennewb2";
    let new = write_reopen_launch_session(root.path(), new_id, Path::new("/opt/claude"));
    Reservation::claim(&source, source_id, REOPEN_TEST_CONVERSATION)
        .unwrap()
        .finalize(new_id)
        .unwrap();
    let before = snapshot_directory(&source);
    update_status(&new, SessionState::Failed, None, Some("refused".into())).unwrap();
    let identity = terminal::WindowsProcessIdentity {
        creation_time: 1,
        executable_path: "C:\\claude.exe".into(),
    };
    let record = ProviderProcessRecord {
        schema: 1,
        managed_session_id: new_id.into(),
        pid: std::process::id(),
        windows_process_identity: Some(identity.clone()),
        spawned_unix_ms: 1,
    };
    write_json_atomic(&new.join(PROVIDER_PROCESS_FILE), &record).unwrap();
    let conflicting = terminal::WindowsProcessIdentity {
        executable_path: "C:\\other.exe".into(),
        ..identity.clone()
    };
    let observe = |record: &ProviderProcessRecord| {
        observe_provider_process_with(record, |_| Ok(Some(conflicting.clone())))
    };
    let cleanup = refused_launch_cleanup_with::<()>(
        &new,
        &test_launch_refusal(ReopenGate::ReopenVerificationFailed),
        || panic!("specific refusal did not need a lifecycle lock"),
        observe,
    )
    .unwrap();
    assert!(!cleanup.releases_marker(), "{cleanup:?}");
    let expected_cleanup = format!(
        "the refused launch may still hold the conversation: provider process {pid} of refused session {new_id} could not be verified: process {pid} cannot be judged: the live process has the recorded creation time and another image: recorded {:?}, live {:?}",
        terminal::WindowsIncarnation(identity.clone()),
        terminal::WindowsIncarnation(conflicting.clone()),
        pid = record.pid,
    );
    assert_eq!(cleanup.to_string(), expected_cleanup);
    let error = release_reopen_marker_after_refusal_with(&source, &new, Ok(()), || Ok(cleanup))
        .unwrap_err();
    assert_eq!(
        format!("{error:#}"),
        format!(
            "the reopen marker of source session {source_id} was not released: {expected_cleanup}"
        )
    );
    assert_eq!(snapshot_directory(&source), before);
}

#[test]
fn incomplete_provider_identity_retains_reopen_marker_until_confirmed_exit() {
    let root = tempfile::tempdir().unwrap();
    let source_id = "session-reopensrcb2";
    let source = write_closed_reopen_source(
        root.path(),
        source_id,
        "claude",
        Some(REOPEN_TEST_CONVERSATION),
        true,
    );
    let new_id = "session-reopennewb2";
    let new = write_reopen_launch_session(root.path(), new_id, Path::new("/opt/claude"));
    Reservation::claim(&source, source_id, REOPEN_TEST_CONVERSATION)
        .unwrap()
        .finalize(new_id)
        .unwrap();
    let before = snapshot_directory(&source);
    update_status(&new, SessionState::Failed, None, Some("refused".into())).unwrap();
    let identity = terminal::WindowsProcessIdentity {
        creation_time: 0,
        executable_path: "C:\\claude.exe".into(),
    };
    let record = ProviderProcessRecord {
        schema: 1,
        managed_session_id: new_id.into(),
        pid: std::process::id(),
        windows_process_identity: Some(identity.clone()),
        spawned_unix_ms: 1,
    };
    write_json_atomic(&new.join(PROVIDER_PROCESS_FILE), &record).unwrap();
    let provider_bytes = std::fs::read(new.join(PROVIDER_PROCESS_FILE)).unwrap();
    let live = terminal::WindowsProcessIdentity {
        creation_time: 2,
        ..identity.clone()
    };
    let observe = |record: &ProviderProcessRecord| {
        observe_provider_process_with(record, |_| Ok(Some(live.clone())))
    };
    let cleanup = refused_launch_cleanup_with::<()>(
        &new,
        &test_launch_refusal(ReopenGate::ReopenVerificationFailed),
        || panic!("specific refusal did not need a lifecycle lock"),
        observe,
    )
    .unwrap();
    assert!(!cleanup.releases_marker(), "{cleanup:?}");
    let expected_cleanup = format!(
        "the refused launch may still hold the conversation: provider process {pid} of refused session {new_id} could not be verified: process {pid} cannot be judged: the recorded Windows process identity is incomplete: recorded {:?}, live {:?}",
        terminal::WindowsIncarnation(identity.clone()),
        terminal::WindowsIncarnation(live.clone()),
        pid = record.pid,
    );
    assert_eq!(cleanup.to_string(), expected_cleanup);
    let error = release_reopen_marker_after_refusal_with(&source, &new, Ok(()), || Ok(cleanup))
        .unwrap_err();
    assert_eq!(
        format!("{error:#}"),
        format!(
            "the reopen marker of source session {source_id} was not released: {expected_cleanup}"
        )
    );
    assert_eq!(snapshot_directory(&source), before);
    let cleanup = refused_launch_cleanup_with::<()>(
        &new,
        &test_launch_refusal(ReopenGate::ReopenVerificationFailed),
        || panic!("specific refusal did not need a lifecycle lock"),
        |record| observe_provider_process_with(record, |_| Ok(None)),
    )
    .unwrap();
    assert!(cleanup.releases_marker(), "{cleanup:?}");
    release_reopen_marker_after_refusal_with(&source, &new, Ok(()), || Ok(cleanup)).unwrap();
    assert!(!source.join(REOPEN_MARKER_FILE).exists());
    assert_eq!(
        std::fs::read(new.join(PROVIDER_PROCESS_FILE)).unwrap(),
        provider_bytes
    );
}

#[test]
fn unsupported_reopen_getter_preserves_holder_gates_and_none_bypass() {
    for provider in [FirstPartyCli::Codex, FirstPartyCli::Pi, FirstPartyCli::Agy] {
        for check in [
            ResumedHolderCheck::AfterLaunch,
            ResumedHolderCheck::BeforeInitialDelivery,
            ResumedHolderCheck::BeforeFollowUp,
        ] {
            let directory = tempfile::tempdir().unwrap();
            verify_reopened_conversation_exclusive(
                provider,
                directory.path(),
                None,
                Instant::now(),
                check,
            )
            .unwrap();
            assert!(fs::read_dir(directory.path()).unwrap().next().is_none());
            let resumed = ResumedFrom {
                session: "session-source".into(),
                provider_session_id: REOPEN_TEST_CONVERSATION.into(),
                event_id: "event-1-1.json".into(),
            };
            let reason = provider::reopen(provider)
                .err()
                .expect("unsupported provider");
            let error = verify_reopened_conversation_exclusive(
                provider,
                directory.path(),
                Some(&resumed),
                Instant::now(),
                check,
            )
            .unwrap_err();
            assert_eq!(
                reopen_refusal_gate(&error),
                Some(ReopenGate::ReopenVerificationFailed)
            );
            let detail = format!(
                "could not verify that the reopened {} conversation {} has no other live holder: {reason:#}; no prompt was delivered",
                provider.as_str(),
                REOPEN_TEST_CONVERSATION
            );
            assert_eq!(
                error.to_string(),
                format!("reopen refused (reopen-verification-failed): {detail}")
            );
            if check == ResumedHolderCheck::BeforeFollowUp {
                assert!(fs::read_dir(directory.path()).unwrap().next().is_none());
            } else {
                let record: serde_json::Value = serde_json::from_slice(
                    &fs::read(directory.path().join(REOPEN_REFUSAL_FILE)).unwrap(),
                )
                .unwrap();
                assert_eq!(record["schema"], 2);
                assert_eq!(record["phase"], "launch");
                assert_eq!(
                    record["gate"],
                    ReopenGate::ReopenVerificationFailed.as_str()
                );
                assert_eq!(record["detail"], detail);
            }
        }
    }
}

#[cfg(windows)]
#[test]
fn holder_checks_select_registration_wait_or_immediate_check() {
    for check in [
        ResumedHolderCheck::AfterLaunch,
        ResumedHolderCheck::BeforeInitialDelivery,
        ResumedHolderCheck::BeforeFollowUp,
    ] {
        // The state root is inside the test's own directory, which bounds its ancestry walk.
        let base = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir_in(base.path()).unwrap();
        let registry = root.path().join("registry");
        fs::create_dir(&registry).unwrap();
        let directory = root.path().join("session-mapping");
        fs::create_dir(&directory).unwrap();
        provider::claude::override_session_registry_for_test(Some(registry.clone()));
        let resumed = ResumedFrom {
            session: "session-source".into(),
            provider_session_id: REOPEN_TEST_CONVERSATION.into(),
            event_id: "event-1-1.json".into(),
        };
        let deadline = Instant::now();
        let error = verify_reopened_conversation_exclusive(
            FirstPartyCli::Claude,
            &directory,
            Some(&resumed),
            deadline,
            check,
        )
        .unwrap_err();
        // Exercise the new source joints against the same registry and preserve every
        // existing helper assertion below. Follow-up remains outside InitialSource.
        if check != ResumedHolderCheck::BeforeFollowUp {
            use crate::native::session_start::InitialSource;
            let mut adapter = attempt_fixture(root.path());
            adapter.resumed_from = resumed.clone();
            let gate = if check == ResumedHolderCheck::AfterLaunch {
                delivery::Gate::AfterLaunch
            } else {
                delivery::Gate::BeforeDelivery
            };
            let mapped = adapter.gate(&directory, gate, deadline).unwrap_err();
            assert_eq!(format!("{mapped:#}"), format!("{error:#}"));
            assert_eq!(
                reopen_refusal_gate(&mapped),
                Some(ReopenGate::ReopenVerificationFailed)
            );
        }
        provider::claude::override_session_registry_for_test(None);
        let reason = if check == ResumedHolderCheck::AfterLaunch {
            format!(
                "reopened Claude session session-mapping did not register conversation {REOPEN_TEST_CONVERSATION} under {} before the deadline",
                registry.display()
            )
        } else {
            format!(
                "reopened Claude session session-mapping is no longer registered for conversation {REOPEN_TEST_CONVERSATION} under {}",
                registry.display()
            )
        };
        let detail = format!(
            "could not verify that the reopened claude conversation {REOPEN_TEST_CONVERSATION} has no other live holder: {reason}; no prompt was delivered"
        );
        assert_eq!(
            reopen_refusal_gate(&error),
            Some(ReopenGate::ReopenVerificationFailed)
        );
        assert_eq!(
            error.to_string(),
            format!("reopen refused (reopen-verification-failed): {detail}")
        );
        if check == ResumedHolderCheck::BeforeFollowUp {
            assert!(fs::read_dir(&directory).unwrap().next().is_none());
        } else {
            let record: serde_json::Value =
                serde_json::from_slice(&fs::read(directory.join(REOPEN_REFUSAL_FILE)).unwrap())
                    .unwrap();
            assert_eq!(record["schema"], 2);
            assert_eq!(record["phase"], "launch");
            assert_eq!(
                record["gate"],
                ReopenGate::ReopenVerificationFailed.as_str()
            );
            assert_eq!(record["detail"], detail);
        }
    }
}

fn start_source_fixture(root: &Path) -> ResolvedReopen {
    start_source_fixture_on(root, terminal::TerminalKind::WindowsConsole)
}

fn start_source_fixture_on(root: &Path, terminal_kind: terminal::TerminalKind) -> ResolvedReopen {
    let id = "session-start-source";
    let directory =
        write_closed_reopen_source(root, id, "claude", Some(REOPEN_TEST_CONVERSATION), true);
    let source = inspect_reopen_source(&directory, id).unwrap();
    let spec = SessionSpec {
        provider: source.provider,
        provider_path: PathBuf::from("claude"),
        provider_version: "fixture".into(),
        workspace: source.manifest.workspace.clone(),
        title: "new title".into(),
        model: None,
        effort: None,
        yolo: false,
        prompt: "new prompt".into(),
    };
    ResolvedReopen {
        source_id: id.into(),
        source_directory: directory,
        source,
        start: session_start::Resolved::from_parts(spec, terminal_kind, Vec::new(), None),
    }
}

// `root` is inside a directory of the caller's own, which bounds the ancestry walk.
fn attempt_fixture(root: &Path) -> ReopenAttempt {
    start_source_fixture(root)
        .create_with(|spec, consent| {
            let created = create_session_within(root, &[root.parent().unwrap().to_owned()], spec)?;
            session_start::record_consent(&created, consent)?;
            Ok(created)
        })
        .unwrap()
}

fn start_operation() -> session_start::Start {
    session_start::Start::new(session_start::StartOptions {
        timeout: Duration::from_secs(30),
        detach: false,
        json: false,
    })
    .unwrap()
}

// The reopen row of `session_start::tests::fresh_and_reopen_rows_resolve_through_one_step`
// covers the new session's own consent assessment of the canonical source workspace (#202).

#[test]
fn a_failure_before_the_launch_records_a_start_failed_refusal_and_releases_the_source() {
    // A reopened session that fails between create and the launch (its result context or its
    // initial claim could not be made) records a launch-phase refusal with the start-failed
    // gate. No provider process exists, so the refusal's cleanup is NoProcessSpawned: the
    // next reopen's gate finds the marker stale, the command's own settlement releases it,
    // and a second reopen of the source is admitted (#245).
    const CHILD: &str = "TABCLI_REOPEN_START_FAILED_CHILD";
    const TEST: &str = "native::reopen::reservation::tests::a_failure_before_the_launch_records_a_start_failed_refusal_and_releases_the_source";
    if std::env::var_os(CHILD).is_none() {
        // The state root is inside the test's own directory, which bounds the walk of the
        // reopened session's creation below. The first creation, through the production
        // `create`, takes its bounds from `HOME` and `USERPROFILE`.
        let base = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir_in(base.path()).unwrap();
        let out = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", TEST, "--nocapture", "--test-threads=1"])
            .env(CHILD, "1")
            .env(STATE_DIR_ENV, root.path())
            .output()
            .unwrap();
        crate::native::tests::assert_child_ran_this_test(&out);
        return;
    }
    let root = Reader::state_root().unwrap();
    // A real Claim failure before a Request address exists still reaches the same
    // operation settlement as every failure after the address.
    let adapter = start_source_fixture(&root).create().unwrap();
    let source_id = adapter.source_id.clone();
    let source_directory = adapter.source_directory.clone();
    let created_directory = adapter.prepared.created.directory.clone();
    fs::create_dir(created_directory.join(CoreRecord::TurnClaim.name())).unwrap();
    assert!(
        Reservation::claim(&source_directory, &source_id, REOPEN_TEST_CONVERSATION).is_err(),
        "the marker is consumed while the launch is prepared"
    );
    let mut report = TurnReport::new(false, serde_json::Map::new());
    let (outcome, gate) = adapter.run(&start_operation(), &mut report);
    let error = outcome.unwrap_err();
    assert_eq!(gate, Some(ReopenGate::StartFailed));
    assert_eq!(reopen_refusal_gate(&error), Some(ReopenGate::StartFailed));
    assert!(report.address().is_none());
    let refusal = read_reopen_launch_refusal(&created_directory).unwrap();
    assert_eq!(refusal.gate, ReopenGate::StartFailed.as_str());
    assert!(
        refusal
            .detail
            .starts_with("another tell request already owns this session turn"),
        "{}",
        refusal.detail
    );
    assert_eq!(
        error.to_string(),
        format!("reopen refused (start-failed): {}", refusal.detail)
    );
    assert_eq!(
        Reader::open_unchecked(&created_directory)
            .status()
            .unwrap()
            .state,
        SessionState::Failed
    );
    assert_eq!(
        refused_launch_cleanup(
            &created_directory,
            &test_launch_refusal(ReopenGate::StartFailed)
        )
        .unwrap(),
        RefusedLaunchCleanup::NoProcessSpawned
    );
    assert!(
        !Reader::open_unchecked(&source_directory)
            .record(CoreRecord::ReopenMarker)
            .path()
            .exists(),
        "the operation releases the source marker without a Request address"
    );
    assert!(
        verify_reopen_source_is_closed(&source_directory, &source_id)
            .unwrap()
            .is_none()
    );
    let second = Reservation::claim(&source_directory, &source_id, REOPEN_TEST_CONVERSATION)
        .expect("a second reopen of the source is admitted");
    drop(second);

    // A reopen that died after recording the refusal and before the release (its status
    // still launching): the next reopen's gate finds the marker stale and admits the reopen.
    let died_id = "session-start-died";
    let died_source = write_closed_reopen_source(
        &root,
        died_id,
        "claude",
        Some(REOPEN_TEST_CONVERSATION),
        true,
    );
    let inspected = inspect_reopen_source(&died_source, died_id).unwrap();
    let (died, _) = create_reopened_session(&died_source, died_id, &inspected, || {
        create_session_within(
            &root,
            &[root.parent().unwrap().to_owned()],
            SessionSpec {
                provider: FirstPartyCli::Claude,
                provider_path: PathBuf::from("claude"),
                provider_version: "fixture".to_owned(),
                workspace: root.clone(),
                title: "reopened".to_owned(),
                model: None,
                effort: None,
                yolo: false,
                prompt: "test".to_owned(),
            },
        )
    })
    .unwrap();
    record_reopen_refusal(
        &died.directory,
        ReopenGate::StartFailed,
        "died before the release".to_owned(),
    );
    let stale = verify_reopen_source_is_closed(&died_source, died_id)
        .unwrap()
        .expect("the consumed marker names a reconcilable refusal");
    assert_eq!(stale.refused_session, died.id);
    assert_eq!(stale.gate, ReopenGate::StartFailed.as_str());
    assert_eq!(stale.cleanup, RefusedLaunchCleanup::NoProcessSpawned);
    let admitted = Reservation::claim(&died_source, died_id, REOPEN_TEST_CONVERSATION)
        .expect("the next reopen releases the stale marker and is admitted");
    drop(admitted);
}

// A reopen launch that fails before the launcher fences its Claim keeps the reopen's own
// settlement: it fences the Claim itself, records the launch-failed refusal, fences the
// failed start through the launch receipt and releases the source. The launch host step
// fails on a recorded host record, before any terminal, on every platform.
#[test]
fn a_reopen_launch_failure_before_the_fence_keeps_its_refusal_settlement() {
    const CHILD: &str = "TABCLI_REOPEN_LAUNCH_BEFORE_FENCE_CHILD";
    const TEST: &str = "native::reopen::reservation::tests::a_reopen_launch_failure_before_the_fence_keeps_its_refusal_settlement";
    if std::env::var_os(CHILD).is_none() {
        let root = tempfile::tempdir().unwrap();
        let out = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", TEST, "--nocapture", "--test-threads=1"])
            .env(CHILD, "1")
            .env(STATE_DIR_ENV, root.path())
            .output()
            .unwrap();
        crate::native::tests::assert_child_ran_this_test(&out);
        return;
    }
    let root = Reader::state_root().unwrap();
    let adapter = start_source_fixture_on(&root, terminal::TerminalKind::Iterm2)
        .create()
        .unwrap();
    let source_id = adapter.source_id.clone();
    let source_directory = adapter.source_directory.clone();
    let directory = adapter.prepared.created.directory.clone();
    fs::write(directory.join(CoreRecord::LaunchHost.name()), b"{}").unwrap();
    let mut report = TurnReport::new(false, serde_json::Map::new());
    let (outcome, gate) = adapter.run(&start_operation(), &mut report);
    let error = outcome.unwrap_err();
    const FAILURE: &str = "launch host is already recorded";
    assert_eq!(gate, Some(ReopenGate::LaunchFailed));
    assert_eq!(
        format!("{error:#}"),
        format!("reopen refused (launch-failed): {FAILURE}")
    );
    let reader = Reader::open_unchecked(&directory);
    let status = reader.status().unwrap();
    assert_eq!(status.state, SessionState::Failed);
    assert_eq!(status.error.as_deref(), Some(FAILURE));
    assert!(turn::current_claim_token(&reader).unwrap().is_none());
    let receipt = launch::read(&reader).unwrap().unwrap();
    assert_eq!(receipt.phase, launch::Phase::Pending);
    let refusal = read_reopen_launch_refusal(&directory).unwrap();
    assert_eq!(refusal.gate, ReopenGate::LaunchFailed.as_str());
    assert_eq!(refusal.detail, FAILURE);
    assert_eq!(
        refusal.claim_token.as_deref(),
        Some(receipt.claim_token.as_str())
    );
    assert_eq!(refusal.cleanup, None);
    let (_, request) = report.address().unwrap();
    let result = query::request_result(&reader, request).unwrap();
    assert_eq!(result["request_state"], "failed", "{result}");
    assert_eq!(result["error"], FAILURE, "{result}");
    assert!(
        !Reader::open_unchecked(&source_directory)
            .record(CoreRecord::ReopenMarker)
            .path()
            .exists(),
        "the settlement releases the source marker"
    );
    let second = Reservation::claim(&source_directory, &source_id, REOPEN_TEST_CONVERSATION)
        .expect("a second reopen of the source is admitted");
    drop(second);
}

#[test]
fn reopened_source_creation_extra_and_failure_joints() {
    use crate::native::session_start::InitialSource;
    const CHILD: &str = "TABCLI_REOPEN_START_CHILD";
    const TEST: &str =
        "native::reopen::reservation::tests::reopened_source_creation_extra_and_failure_joints";
    if std::env::var_os(CHILD).is_none() {
        let root = tempfile::tempdir().unwrap();
        let out = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", TEST, "--nocapture", "--test-threads=1"])
            .env(CHILD, "1")
            .env(STATE_DIR_ENV, root.path())
            .output()
            .unwrap();
        crate::native::tests::assert_child_ran_this_test(&out);
        return;
    }
    let root = Reader::state_root().unwrap();
    let resolved = start_source_fixture(&root);
    let original = snapshot_directory(&resolved.source_directory);
    let adapter = resolved.create().unwrap();
    let created = &adapter.prepared.created;
    let provenance = &adapter.resumed_from;
    assert_eq!(
        read_resumed_from(&created.directory).unwrap().as_ref(),
        Some(provenance)
    );
    let extra = adapter.result_extra().unwrap();
    assert_eq!(extra["source_session"], adapter.source_id);
    assert_eq!(
        extra["resumed_from"],
        serde_json::to_value(provenance).unwrap()
    );
    assert_eq!(extra.len(), 2);
    assert!(!created.directory.join("workspace-consent.json").exists());
    assert_eq!(created.manifest.model, None);
    assert_eq!(created.manifest.effort, None);
    assert!(!created.manifest.yolo);
    assert_eq!(created.manifest.title, "new title");
    assert_eq!(
        fs::read_to_string(created.directory.join(CoreRecord::InitialPrompt.name())).unwrap(),
        "new prompt"
    );
    let directory = &adapter.source_directory;
    let marker: ReopenMarker = Reader::open_unchecked(directory)
        .record(CoreRecord::ReopenMarker)
        .json()
        .unwrap();
    assert_eq!(marker.reopened_by.as_deref(), Some(created.id.as_str()));
    let mut after = snapshot_directory(directory);
    after.remove(CoreRecord::ReopenMarker.name());
    assert_eq!(after, original);

    let before = snapshot_directory(&created.directory);
    let ordinary = std::io::Error::new(std::io::ErrorKind::BrokenPipe, "original delivery error");
    let error = close_surface_after_reopen_verification_failure(
        &created.directory,
        &created.id,
        ordinary.into(),
        Instant::now(),
    );
    assert_eq!(
        error.downcast_ref::<std::io::Error>().unwrap().kind(),
        std::io::ErrorKind::BrokenPipe
    );
    let error = close_surface_after_reopen_verification_failure(
        &created.directory,
        &created.id,
        reopen_refusal(ReopenGate::ProviderUnsupported, "unsupported".into()),
        Instant::now(),
    );
    assert_eq!(
        reopen_refusal_gate(&error),
        Some(ReopenGate::ProviderUnsupported)
    );
    assert_eq!(snapshot_directory(&created.directory), before);
    // No terminal exists. A typed refusal still survives the close helper's error context.
    for gate in [
        ReopenGate::ReopenConflict,
        ReopenGate::ReopenVerificationFailed,
    ] {
        let missing = root.join("session-missing");
        let error = close_surface_after_reopen_verification_failure(
            &missing,
            "session-missing",
            reopen_refusal(gate, "original refusal".into()),
            Instant::now(),
        );
        assert_eq!(reopen_refusal_gate(&error), Some(gate));
        assert!(format!("{error:#}").contains("original refusal"));
    }
}

#[cfg(not(windows))]
#[test]
fn reopened_source_gates_keep_provenance_and_refusal_on_unsupported_platform() {
    use crate::native::session_start::InitialSource;
    for (gate, check) in [
        (delivery::Gate::AfterLaunch, ResumedHolderCheck::AfterLaunch),
        (
            delivery::Gate::BeforeDelivery,
            ResumedHolderCheck::BeforeInitialDelivery,
        ),
    ] {
        let base = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir_in(base.path()).unwrap();
        let mut adapter = attempt_fixture(root.path());
        let resumed = ResumedFrom {
            session: adapter.source_id.clone(),
            provider_session_id: REOPEN_TEST_CONVERSATION.into(),
            event_id: "event-1-1.json".into(),
        };
        adapter.resumed_from = resumed.clone();
        let directory = root.path().join("session-new");
        fs::create_dir(&directory).unwrap();
        let deadline = Instant::now();
        let expected = verify_reopened_conversation_exclusive(
            FirstPartyCli::Claude,
            &directory,
            Some(&resumed),
            deadline,
            check,
        )
        .unwrap_err();
        let error = adapter.gate(&directory, gate, deadline).unwrap_err();
        assert_eq!(format!("{error:#}"), format!("{expected:#}"));
        assert_eq!(
            reopen_refusal_gate(&error),
            Some(ReopenGate::ReopenVerificationFailed)
        );
        assert_eq!(
            read_reopen_refusal_gate(&directory),
            Some(ReopenGate::ReopenVerificationFailed)
        );
    }
}

// Launch admission (#216) refuses a source whose workspace is the Codex memory workspace
// before the new session exists: no marker, no refusal record, no new session, and the
// source's bytes unchanged. Where Claude reopen is unsupported (macOS and Linux), that
// earlier gate still refuses first; it is not evidence that admission passed. Linux selects
// tmux without opening it (#389), so no supported platform refuses at selection before either
// gate. Any other platform does, with an error that names no gate.
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
#[test]
fn a_memory_workspace_source_is_refused_before_creation_without_touching_the_source() {
    const CHILD: &str = "TABCLI_REOPEN_ADMISSION_CHILD";
    const TEST: &str = "native::reopen::reservation::tests::a_memory_workspace_source_is_refused_before_creation_without_touching_the_source";
    if std::env::var_os(CHILD).is_none() {
        let base = tempfile::tempdir().unwrap();
        let codex_home = base.path().join("codex");
        // The state root, and so the source's recorded workspace, is the memory workspace.
        let root = codex_home.join("memories");
        fs::create_dir_all(&root).unwrap();
        let out = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", TEST, "--nocapture", "--test-threads=1"])
            .env(CHILD, "1")
            .env(STATE_DIR_ENV, &root)
            // This fixture has its own home and no Herdr Core. Exercise workspace admission
            // independently of the terminal running the test harness.
            .env_remove("HC_TERMINAL_ID")
            .env("HOME", base.path())
            .env("CODEX_HOME", &codex_home)
            .output()
            .unwrap();
        crate::native::tests::assert_child_ran_this_test(&out);
        return;
    }
    let root = Reader::state_root().unwrap();
    let registry = root.parent().unwrap().join("claude-sessions");
    fs::create_dir_all(&registry).unwrap();
    provider::claude::override_session_registry_for_test(Some(registry));
    let fixture = start_source_fixture(&root);
    let directory = fixture.source_directory;
    let before = snapshot_directory(&directory);
    let request = ReopenRequest {
        id: fixture.source_id,
        prompt: "new prompt".into(),
        title: None,
        model: None,
        effort: None,
        terminal: None,
        yolo: false,
        timeout: Duration::from_secs(30),
        detach: false,
        json: false,
    };
    let error = ResolvedReopen::resolve(request, Instant::now() + Duration::from_secs(30))
        .err()
        .expect("reopen must be refused");
    provider::claude::override_session_registry_for_test(None);
    if cfg!(windows) {
        assert_eq!(
            reopen_refusal_gate(&error),
            Some(ReopenGate::WorkspaceRefused)
        );
        let detail = format!("{error:#}");
        assert!(
            detail.starts_with("reopen refused (workspace-refused): launch refused: workspace "),
            "{detail}"
        );
        assert!(
            detail.contains("codex-memory-workspace is refuse"),
            "{detail}"
        );
    } else {
        assert_eq!(
            reopen_refusal_gate(&error),
            Some(ReopenGate::ProviderUnsupported)
        );
    }
    assert_eq!(snapshot_directory(&directory), before);
    assert!(!directory.join(CoreRecord::ReopenMarker.name()).exists());
    let sessions: Vec<_> = fs::read_dir(&root)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert_eq!(
        sessions,
        vec![std::ffi::OsString::from("session-start-source")]
    );
}

// A follow-up refused before anything was sent settles as the receipt's failed event, so
// the reopen receipt gate accepts the closed session and resumes the older completed turn's
// conversation; the refusal carries no provider identity and erases none.
#[test]
fn a_refused_follow_up_is_a_recorded_failure_that_reopen_accepts() {
    let root = tempfile::tempdir().unwrap();
    let id = "session-reopenrefused";
    let directory = root.path().join(id);
    fs::create_dir(&directory).unwrap();
    fs::create_dir(directory.join("events")).unwrap();
    write_reopen_test_manifest(
        &directory,
        id,
        "claude",
        PathBuf::from("/opt/provider"),
        root.path().to_owned(),
        true,
    );
    write_json_atomic(
        &directory.join(TERMINAL_HANDLE_FILE),
        &reopen_test_terminal(id),
    )
    .unwrap();
    update_status(&directory, SessionState::Running, None, None).unwrap();
    let store = Store::open_unchecked(&directory);
    let first = turn::claim(&store, &[]).unwrap();
    let first_token = first.token().to_owned();
    first.retain();
    turn::Report::for_claim(&store, FirstPartyCli::Claude, Some(&first_token))
        .complete(
            "done",
            Some(REOPEN_TEST_CONVERSATION.to_owned()),
            Some("turn-1".to_owned()),
        )
        .unwrap();
    let completed_event = requests::for_claim(&store, &first_token)
        .unwrap()
        .unwrap()
        .event_file;
    let (mut follow_up, _) = turn::claim_ready(&store, id, &[]).unwrap();
    let refused_request = follow_up.receipt().request_id.clone();
    let refused_event = follow_up.receipt().event_file.clone();
    follow_up.begin_delivery().unwrap();
    follow_up
        .settle_delivery(turn::Delivery::NotSent(&anyhow::anyhow!(
            "follow-up refused before delivery"
        )))
        .unwrap();
    drop(follow_up);
    assert_eq!(store.status().unwrap().state, SessionState::Ready);
    session_close::close(
        &store,
        None,
        session_close::budget::close_deadline(),
        |_| Ok(terminal::CloseOutcome::Closed.into()),
    )
    .unwrap();
    let refused = store.event_strict(&refused_event).unwrap();
    assert_eq!(
        refused.error.as_deref(),
        Some("follow-up refused before delivery")
    );
    assert_eq!(
        refused.provenance.as_deref(),
        Some(turn::DELIVERY_NOT_SENT_PROVENANCE)
    );
    let result = query::request_result(&store, &refused_request).unwrap();
    assert_eq!(result["request_state"], "failed");
    let source = inspect_reopen_source(&directory, id).unwrap();
    assert_eq!(source.provider, FirstPartyCli::Claude);
    assert_eq!(source.provider_session_id, REOPEN_TEST_CONVERSATION);
    assert_eq!(source.event_id, completed_event);
    assert_ne!(source.event_id, refused_event);
}

// A consent failure after a reopened launch ends the child's initial Request as not sent,
// but it is no launch refusal: the source marker stays with the child, whose provider can
// still hold the resumed conversation.
#[test]
fn consent_failure_after_a_reopened_launch_keeps_the_source_reservation() {
    let root = tempfile::tempdir().unwrap();
    let source_id = "session-consent-source";
    let child_id = "session-consent-child";
    let source = write_closed_reopen_source(
        root.path(),
        source_id,
        "claude",
        Some(REOPEN_TEST_CONVERSATION),
        true,
    );
    let child = write_reopen_launch_session(root.path(), child_id, Path::new("claude"));
    Reservation::claim(&source, source_id, REOPEN_TEST_CONVERSATION)
        .unwrap()
        .finalize(child_id)
        .unwrap();
    let marker = fs::read(source.join(REOPEN_MARKER_FILE)).unwrap();
    let store = Store::open_unchecked(&child);
    let mut claim = turn::claim(&store, &[]).unwrap();
    claim.fence_launch();
    update_status(&child, SessionState::AwaitingInitialInput, None, None).unwrap();
    let request = claim.receipt().request_id.clone();
    let consent = "workspace consent changed before trust dialog response; no response sent";
    let error = crate::native::session_start::settle_consent_failure(
        &child,
        &mut claim,
        anyhow::anyhow!(consent),
    );
    drop(claim);
    let result = query::request_result(&store, &request).unwrap();
    assert_eq!(result["request_state"], "failed");
    assert_eq!(result["error"], consent);
    let (outcome, gate) = settle_reopen_outcome(&source, &child, Err(error));
    assert_eq!(gate, None);
    assert_eq!(format!("{:#}", outcome.unwrap_err()), consent);
    assert_eq!(fs::read(source.join(REOPEN_MARKER_FILE)).unwrap(), marker);
    assert!(!child.join(REOPEN_REFUSAL_FILE).exists());
    assert!(
        Reservation::claim(&source, source_id, REOPEN_TEST_CONVERSATION).is_err(),
        "a second reopen was admitted"
    );
}

// The three reopen cases of the seventh review of #413, each with 0.4.49's outcome. A reopen
// checks an automatic Herdr choice against its caller before it reads its source, settles an
// interrupted launch failure of the source's last child, and then judges the source's
// marker, all before its version probe, which reads the request's clock before it starts;
// only then is the workspace-consent store written. Each case runs in a child process with
// its own state root, a Claude stand-in on PATH, and an hc terminal whose core is absent;
// Claude reopen is let past its platform gate (`allow_reopen_for_test`), as on native Windows.
// They run on macOS, Linux and Windows, as the launch-surface tests do: on any other OS the
// selection refuses before the caller check or the recovery.
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
fn in_review_case(test: &str, case: impl FnOnce(&Path)) {
    const CHILD_PROCESS: &str = "TABCLI_REOPEN_REVIEW_CASE_CHILD";
    if std::env::var_os(CHILD_PROCESS).is_none() {
        let base = tempfile::tempdir().unwrap();
        let root = base.path().join("state");
        fs::create_dir_all(&root).unwrap();
        let bin = base.path().join("bin");
        fs::create_dir_all(&bin).unwrap();
        // A Claude whose `--version` succeeds; once `claude.slow` exists beside it, it first
        // leaves `claude.started` there and then takes 2 s.
        #[cfg(windows)]
        fs::write(
            bin.join("claude.cmd"),
            "@echo off\r\nif exist \"%~dpn0.slow\" (type nul > \"%~dpn0.started\" & ping -n 3 127.0.0.1 >nul)\r\necho 2.1.302\r\n",
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let claude = bin.join("claude");
            fs::write(
                &claude,
                "#!/bin/sh\nif [ -f \"$0.slow\" ]; then : > \"$0.started\"; sleep 2; fi\necho 2.1.302\n",
            )
            .unwrap();
            fs::set_permissions(&claude, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let mut path = vec![bin];
        #[cfg(windows)]
        path.push(PathBuf::from(std::env::var_os("SystemRoot").unwrap()).join("System32"));
        #[cfg(unix)]
        path.extend([PathBuf::from("/usr/bin"), PathBuf::from("/bin")]);
        #[cfg(windows)]
        let absent_core = format!(r"\\.\pipe\tabcli-reopen-review-{}", std::process::id());
        #[cfg(unix)]
        let absent_core = base.path().join("absent.sock").display().to_string();
        let out = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                &format!("native::reopen::reservation::tests::{test}"),
                "--nocapture",
                "--test-threads=1",
            ])
            .env(CHILD_PROCESS, "1")
            .env(STATE_DIR_ENV, &root)
            .env("HOME", base.path())
            .env("USERPROFILE", base.path())
            .env("CODEX_HOME", base.path().join("codex"))
            .env("CLAUDE_CONFIG_DIR", base.path().join("claude"))
            .env("PATH", std::env::join_paths(path).unwrap())
            .env("HC_TERMINAL_ID", "t7")
            .env("TERM_PROGRAM", "ghostty")
            .env("HC_SOCKET", absent_core)
            .env_remove("HC_SESSION")
            .output()
            .unwrap();
        crate::native::tests::assert_child_ran_this_test(&out);
        return;
    }
    let root = Reader::state_root().unwrap();
    let registry = root.parent().unwrap().join("claude-sessions");
    fs::create_dir_all(&registry).unwrap();
    provider::claude::override_session_registry_for_test(Some(registry));
    provider::claude::allow_reopen_for_test(true);
    case(&root);
    provider::claude::allow_reopen_for_test(false);
    provider::claude::override_session_registry_for_test(None);
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[test]
fn herdr_ask_and_reopen_open_the_admitted_endpoint() {
    use crate::native::context;
    use crate::native::terminal::scripted_herdr_core::ScriptedHerdrCore;

    enum Launch {
        Ask(session_start::Prepared),
        Reopen(ReopenAttempt),
    }

    in_review_case("herdr_ask_and_reopen_open_the_admitted_endpoint", |root| {
        let admitted = ScriptedHerdrCore::start_in(Path::new("/tmp"));
        let other = ScriptedHerdrCore::start_in(Path::new("/tmp"));
        // The test process is the caller terminal's program. The child fixture enables
        // the existing test-only Claude reopen seam, which is Windows-only in production.
        admitted.hold_launch(
            &root.join("session-caller"),
            "live",
            serde_json::json!({"pid": std::process::id()}),
        );
        for reopen in [false, true] {
            for explicit in [false, true] {
                let case = format!("reopen={reopen}, explicit={explicit}");
                let start = session_start::Start::new(session_start::StartOptions {
                    timeout: Duration::from_secs(45),
                    detach: false,
                    json: false,
                })
                .unwrap();
                let requested = explicit.then_some(terminal::TerminalKind::Herdr);
                let source = format!("session-source-{explicit}");
                if reopen {
                    write_closed_reopen_source(
                        root,
                        &source,
                        "claude",
                        Some(REOPEN_TEST_CONVERSATION),
                        true,
                    );
                }
                let launch = admitted.reached_by(|| {
                    // The serial child fixture owns its environment. reached_by restores
                    // the marker and socket once admission returns, even on a panic.
                    unsafe { std::env::set_var("HC_TERMINAL_ID", "t7") };
                    preparation_budget::during(start.deadline(), || {
                        if reopen {
                            let attempt = ResolvedReopen::resolve(
                                review_request(&source, requested),
                                start.deadline(),
                            )
                            .and_then(ResolvedReopen::create)
                            .unwrap_or_else(|error| panic!("{case}: {error:#}"));
                            Launch::Reopen(attempt)
                        } else {
                            let NativeCommand::Ask(mut request) = parse_args([
                                "ask",
                                "claude",
                                "--workspace",
                                root.to_str().unwrap(),
                                "--prompt",
                                "endpoint fixture",
                            ])
                            .unwrap() else {
                                unreachable!()
                            };
                            request.terminal = requested;
                            let (surface, caller) = session_start::choose_launch_surface(
                                request.terminal,
                                Some(request.provider),
                            )
                            .unwrap();
                            assert_eq!(
                                matches!(surface, terminal::Selection::Herdr { .. }),
                                !explicit
                            );
                            let resolution = session_start::fresh_resolution(
                                &request,
                                context::resolve(&[]).unwrap(),
                                surface,
                                caller,
                            );
                            let (prepared, ()) =
                                session_start::resolve(resolution, start.deadline())
                                    .and_then(|resolved| {
                                        resolved.create_with(|spec, consent| {
                                            session_start::create_with_consent(spec, consent)
                                                .map(|created| (created, ()))
                                        })
                                    })
                                    .unwrap_or_else(|error| panic!("{case}: {error:#}"));
                            Launch::Ask(prepared)
                        }
                    })
                });

                let before = admitted.runs();
                let mut report = TurnReport::new(false, serde_json::Map::new());
                let error = other
                    .reached_by(|| {
                        unsafe { std::env::set_var("HC_TERMINAL_ID", "t7") };
                        match launch {
                            Launch::Ask(prepared) => {
                                start.run(&prepared, &session_start::FreshSource, &mut report)
                            }
                            Launch::Reopen(attempt) => attempt.run(&start, &mut report).0,
                        }
                    })
                    .unwrap_err();
                assert_eq!(admitted.runs(), before + 1, "{case}: {error:#}");
                assert_eq!(other.runs(), 0, "{case}: {error:#}");
                assert!(
                    format!("{error:#}").contains("spawn_failed by the scripted core"),
                    "{case}: {error:#}"
                );
            }
        }
    });
}

// A closed source whose last reopen's launch failed before that failure was settled: its child
// still launches under the refused launch's Claim.
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
fn interrupted_reopen(root: &Path, source_id: &str, child_id: &str) -> (PathBuf, PathBuf) {
    let source = write_closed_reopen_source(
        root,
        source_id,
        "claude",
        Some(REOPEN_TEST_CONVERSATION),
        true,
    );
    let child = write_reopen_launch_session(root, child_id, Path::new("claude"));
    Reservation::claim(&source, source_id, REOPEN_TEST_CONVERSATION)
        .unwrap()
        .finalize(child_id)
        .unwrap();
    let store = Store::open_unchecked(&child);
    let claim = turn::claim(&store, &[]).unwrap();
    let token = claim.token().to_owned();
    claim.retain();
    launch::begin(&store, &token, Instant::now() + Duration::from_secs(30)).unwrap();
    store
        .record(CoreRecord::ReopenRefusal)
        .write_json(
            &serde_json::json!({"schema":3,"phase":"launch","gate":"launch-failed",
            "detail":"interrupted launch failure","created_unix_ms":1,"claim_token":token}),
        )
        .unwrap();
    (source, child)
}

#[cfg(any(target_os = "macos", target_os = "linux", windows))]
fn review_request(id: &str, terminal: Option<terminal::TerminalKind>) -> ReopenRequest {
    ReopenRequest {
        id: id.into(),
        prompt: "new prompt".into(),
        title: None,
        model: None,
        effort: None,
        terminal,
        yolo: false,
        timeout: Duration::from_secs(30),
        detach: false,
        json: false,
    }
}

// The terminal this platform chooses outside Herdr, named explicitly: no caller check.
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
fn review_explicit_terminal() -> terminal::TerminalKind {
    if cfg!(target_os = "macos") {
        terminal::TerminalKind::Ghostty
    } else if cfg!(windows) {
        terminal::TerminalKind::WindowsConsole
    } else {
        terminal::TerminalKind::Tmux
    }
}

// 1. A recovery that is slow (each sync of the child waits 1 s) with 650 ms left: the child is
//    settled, the probe does not start, and no consent is written (0.4.49: the same).
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
#[test]
fn a_slow_recovery_leaves_the_probe_no_time_and_writes_no_consent() {
    in_review_case(
        "a_slow_recovery_leaves_the_probe_no_time_and_writes_no_consent",
        |root| {
            use crate::native::failure_kind::{FailureKind, classify};
            let (_, child) = interrupted_reopen(
                root,
                "session-review-slow-source",
                "session-review-slow-child",
            );
            let deadline = Instant::now() + Duration::from_millis(650);
            let error = crate::native::session::test_support::with_sync_delay(
                &child,
                Duration::from_secs(1),
                || {
                    ResolvedReopen::resolve(
                        review_request(
                            "session-review-slow-source",
                            Some(review_explicit_terminal()),
                        ),
                        deadline,
                    )
                },
            )
            .err()
            .expect("the slow recovery leaves the probe no time");
            assert_eq!(classify(&error), Some(FailureKind::TimedOut), "{error:#}");
            assert_eq!(
                Reader::open_unchecked(&child).status().unwrap().state,
                SessionState::Failed,
                "{error:#}"
            );
            assert!(
                !root.join("workspace-consent").exists(),
                "consent was written"
            );
        },
    );
}

// 2. The child's lifecycle lock held until the provider's probe has started (so for the whole
//    reopen where nothing probes with the lock held): the settlement does not wait for the
//    lock, the marker still names a launching child, and the reopen is refused as already
//    reopened before the probe; the child stays launching and nothing is written (0.4.49: the
//    same). A build that probes before the recovery is caught by the `claude.started` file its
//    probe leaves, whether or not the holder has let the lock go by the time that probe
//    returns. A build whose recovery waits for the lock before any probe would wait for ever,
//    since neither release signal can come: after `WATCHDOG` the holder lets go of the lock
//    and the case fails, reporting that the holder saw neither the probe marker nor the
//    reopen-return signal. A healthy reopen returns within milliseconds and is
//    released through `release`, far inside that bound, so the bound decides nothing there.
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
#[test]
fn a_busy_child_lock_refuses_the_reopen_as_already_reopened() {
    const WATCHDOG: Duration = Duration::from_secs(120);
    in_review_case(
        "a_busy_child_lock_refuses_the_reopen_as_already_reopened",
        |root| {
            let (_, child) = interrupted_reopen(
                root,
                "session-review-busy-source",
                "session-review-busy-child",
            );
            let slow = std::env::split_paths(&std::env::var_os("PATH").unwrap())
                .next()
                .unwrap()
                .join("claude.slow");
            fs::write(&slow, b"").unwrap();
            let started = slow.with_extension("started");
            let (held, wait) = std::sync::mpsc::channel();
            let (release, released) = std::sync::mpsc::channel::<()>();
            let holder = {
                let child = child.clone();
                let started = started.clone();
                thread::spawn(move || {
                    let lock = Store::open_unchecked(&child).lock().unwrap();
                    held.send(()).unwrap();
                    let watchdog = Instant::now() + WATCHDOG;
                    let mut expired = false;
                    while !started.exists()
                        && released.recv_timeout(Duration::from_millis(10)).is_err()
                    {
                        if Instant::now() >= watchdog {
                            expired = true;
                            break;
                        }
                    }
                    drop(lock);
                    expired
                })
            };
            wait.recv().unwrap();
            let outcome = ResolvedReopen::resolve(
                review_request(
                    "session-review-busy-source",
                    Some(review_explicit_terminal()),
                ),
                Instant::now() + Duration::from_secs(30),
            );
            // The holder may already have exited, so a failed send is harmless.
            let _ = release.send(());
            let expired = holder.join().unwrap();
            assert!(
                !expired,
                "the test's watchdog released the child's lock after {WATCHDOG:?}, before the holder saw either the probe marker or the reopen-return signal; the reopen then returned {}",
                match &outcome {
                    Ok(_) => "a resolution".to_owned(),
                    Err(error) => format!("{error:#}"),
                }
            );
            assert!(!started.exists(), "the provider was probed");
            fs::remove_file(&slow).unwrap();
            let error = outcome.err().expect("the busy child refuses the reopen");
            assert_eq!(
                reopen_refusal_gate(&error),
                Some(ReopenGate::AlreadyReopened),
                "{error:#}"
            );
            assert_eq!(
                Reader::open_unchecked(&child).status().unwrap().state,
                SessionState::Launching,
                "{error:#}"
            );
            assert!(
                !root.join("workspace-consent").exists(),
                "consent was written"
            );
        },
    );
}

// 3. An already failed child without its lock file, an expired deadline and no core: the
//    caller check refuses first, and the lock file is not created, on all three platforms.
//    0.4.49 did the same on macOS and Linux only: on Windows its selector chose the managed
//    console without a caller check, and the lock file was created before the expired
//    version probe refused.
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
#[test]
fn a_refused_caller_creates_no_lock_file_on_a_failed_child() {
    in_review_case(
        "a_refused_caller_creates_no_lock_file_on_a_failed_child",
        |root| {
            let (source, child) = interrupted_reopen(
                root,
                "session-review-failed-source",
                "session-review-failed-child",
            );
            update_status(&child, SessionState::Failed, None, None).unwrap();
            let lock = child.join(crate::native::session::test_support::TURN_CLAIM_LOCK_FILE);
            fs::remove_file(&lock).unwrap();
            let before_source = snapshot_directory(&source);
            let before_child = snapshot_directory(&child);
            let error = ResolvedReopen::resolve(
                review_request("session-review-failed-source", None),
                Instant::now(),
            )
            .err()
            .expect("the caller check refuses");
            assert!(
                format!("{error:#}").contains("the automatic choice of Herdr was refused"),
                "{error:#}"
            );
            assert!(!lock.exists(), "the child's lock file was created");
            assert_eq!(snapshot_directory(&child), before_child);
            assert_eq!(snapshot_directory(&source), before_source);
            assert!(
                !root.join("workspace-consent").exists(),
                "consent was written"
            );
        },
    );
}

fn open_failure_fixture(root: &Path) -> (PathBuf, CreatedSession, turn::Claim) {
    let source = write_closed_reopen_source(
        root,
        "session-source",
        "claude",
        Some(REOPEN_TEST_CONVERSATION),
        true,
    );
    let child = write_reopen_launch_session(root, "session-child", Path::new("claude"));
    Reservation::claim(&source, "session-source", REOPEN_TEST_CONVERSATION)
        .unwrap()
        .finalize("session-child")
        .unwrap();
    let store = Store::open_unchecked(&child);
    let claim = turn::claim(&store, &[]).unwrap();
    let token = claim.token().to_owned();

    launch::begin(&store, &token, Instant::now() + Duration::from_secs(30)).unwrap();
    (
        source,
        CreatedSession {
            id: "session-child".into(),
            manifest: store.manifest().unwrap(),
            directory: child,
        },
        claim,
    )
}

#[test]
fn open_failure_fence_leaves_the_published_refusal_for_the_next_reopen() {
    use crate::native::session::primitives::close_io_test::{Point, during};
    use std::sync::mpsc;
    let root = tempfile::tempdir().unwrap();
    let (source, created, mut claim) = open_failure_fixture(root.path());
    let reason = "surface could not open";
    let child = created.directory.clone();
    let token = claim.token().to_owned();
    let store = Store::open_unchecked(&child);
    let (finished, result) = mpsc::channel();
    let (enter, published) = mpsc::channel();
    let (resume, held) = mpsc::channel();
    let worker_source = source.clone();
    let worker = thread::spawn(move || {
        let error = during(
            move |point| {
                if point == Point::BeforeLock("failed launch fence") {
                    enter.send(()).unwrap();
                    held.recv_timeout(Duration::from_secs(10)).unwrap();
                }
            },
            || {
                fail_reopen_launch(
                    &created,
                    &mut claim,
                    session::launch::StartFailure::launcher(anyhow::anyhow!(reason)),
                    Instant::now(),
                )
            },
        );
        let outcome = settle_reopen_outcome(&worker_source, &created.directory, Err(error));
        finished.send(outcome).unwrap();
    });
    published.recv_timeout(Duration::from_secs(10)).unwrap();
    let lock = store.lock().unwrap();
    resume.send(()).unwrap();
    let outcome = result.recv_timeout(Duration::from_secs(3));
    drop(lock);
    worker.join().unwrap();
    let (result, gate) = outcome.expect("fence waited for the held lock past the deadline");
    assert_eq!(gate, Some(ReopenGate::LaunchFailed));
    let error = result.unwrap_err();
    let diagnostic = format!("{error:#}");
    assert!(diagnostic.contains("the failed launch could not be fenced: the request deadline passed waiting for the child's lifecycle lock"), "{diagnostic}");
    assert!(
        diagnostic.contains("provider startup holds the lifecycle lock"),
        "{diagnostic}"
    );
    let refusal = read_reopen_launch_refusal(&child).unwrap();
    assert_eq!(refusal.claim_token.as_deref(), Some(token.as_str()));
    assert_eq!(refusal.detail, reason);
    assert_eq!(store.status().unwrap().state, SessionState::Launching);
    retry_interrupted_launch_fence(&source).unwrap();
    assert_eq!(store.status().unwrap().error.as_deref(), Some(reason));
    assert!(turn::current_claim_token(&store).unwrap().is_none());
    assert!(
        verify_reopen_source_is_closed(&source, "session-source")
            .unwrap()
            .is_some()
    );
}

#[test]
fn open_failure_refusal_publication_waits_even_after_the_deadline() {
    use crate::native::session::primitives::close_io_test::{Point, during};
    use std::sync::mpsc;
    let root = tempfile::tempdir().unwrap();
    let (source, created, mut claim) = open_failure_fixture(root.path());
    let child = created.directory.clone();
    let lock = Store::open_unchecked(&child).lock().unwrap();
    let (enter, waiting) = mpsc::channel();

    let worker = thread::spawn(move || {
        during(
            move |point| {
                if point == Point::BlockingLock {
                    let _ = enter.send(());
                }
            },
            || {
                fail_reopen_launch(
                    &created,
                    &mut claim,
                    session::launch::StartFailure::launcher(anyhow::anyhow!("open failed")),
                    Instant::now(),
                )
            },
        )
    });
    waiting.recv_timeout(Duration::from_secs(10)).unwrap();
    assert!(read_reopen_launch_refusal(&child).is_none());
    drop(lock);
    let error = worker.join().unwrap();
    assert_eq!(reopen_refusal_gate(&error), Some(ReopenGate::LaunchFailed));
    assert_eq!(
        read_reopen_launch_refusal(&child).unwrap().detail,
        "open failed"
    );
    assert!(
        verify_reopen_source_is_closed(&source, "session-source")
            .unwrap()
            .is_some()
    );
}

#[cfg(any(target_os = "macos", target_os = "linux", windows))]
#[test]
fn copied_refused_launch_uses_no_spawn_proof_but_never_checks_a_recorded_pid() {
    let root = tempfile::tempdir().unwrap();
    let id = "session-copy-refused";
    let dir = write_reopen_launch_session(root.path(), id, Path::new("/opt/claude"));
    update_status(&dir, SessionState::Failed, None, None).unwrap();
    let store = Store::open_unchecked(&dir);
    store
        .write_owner(&session::test_support::copied_owner(id))
        .unwrap();
    let refusal = test_launch_refusal(ReopenGate::ProviderUnsupported);
    for has_pid in [false, true] {
        if has_pid {
            store
                .record(CoreRecord::ProviderProcess)
                .write_json(&ProviderProcessRecord {
                    schema: 1,
                    managed_session_id: id.into(),
                    pid: 7,
                    spawned_unix_ms: 1,
                    windows_process_identity: None,
                })
                .unwrap();
        }
        let before = snapshot_directory(&dir);
        let cleanup = refused_launch_cleanup_with::<()>(
            &dir,
            &refusal,
            || panic!("specific refusal did not need a lifecycle lock"),
            |_| panic!("copy probed provider"),
        )
        .unwrap();
        assert_eq!(cleanup.releases_marker(), !has_pid);
        assert_eq!(snapshot_directory(&dir), before);
    }
}

#[cfg(any(target_os = "macos", target_os = "linux", windows))]
#[test]
fn reopen_retries_the_child_fence_before_returning_a_manifest_error() {
    in_review_case(
        "reopen_retries_the_child_fence_before_returning_a_manifest_error",
        |root| {
            let (source, child) = interrupted_reopen(root, "session-source", "session-child");
            fs::write(source.join("manifest.json"), b"{").unwrap();
            let before = snapshot_directory(&source);
            let expected = Reader::open_unchecked(&source).manifest().unwrap_err();
            let error = ResolvedReopen::resolve(
                review_request("session-source", Some(review_explicit_terminal())),
                Instant::now() + Duration::from_secs(30),
            )
            .err()
            .unwrap();
            assert_eq!(format!("{error:#}"), format!("{expected:#}"));
            assert_eq!(snapshot_directory(&source), before);
            let status = Reader::open_unchecked(&child).status().unwrap();
            assert_eq!(status.state, SessionState::Failed);
            assert_eq!(status.error.as_deref(), Some("interrupted launch failure"));
            assert!(!child.join(TURN_CLAIM_FILE).exists());
        },
    );
}

#[cfg(target_os = "linux")]
#[test]
fn reopen_preserves_the_source_and_child_on_a_non_unicode_workspace() {
    use std::os::unix::{ffi::OsStrExt, fs::symlink};
    in_review_case(
        "reopen_preserves_the_source_and_child_on_a_non_unicode_workspace",
        |root| {
            let (source, child) = interrupted_reopen(root, "session-source", "session-child");
            let workspace = root.join(std::ffi::OsStr::from_bytes(b"workspace-\xff"));
            fs::create_dir(&workspace).unwrap();
            let alias = root.join("workspace-alias");
            symlink(&workspace, &alias).unwrap();
            let mut manifest = read_manifest(&source).unwrap();
            manifest.workspace = alias;
            Store::open_unchecked(&source)
                .write_manifest(&manifest)
                .unwrap();
            let before = (snapshot_directory(&source), snapshot_directory(&child));
            let error = ResolvedReopen::resolve(
                review_request("session-source", Some(review_explicit_terminal())),
                Instant::now() + Duration::from_secs(30),
            )
            .err()
            .expect("the source workspace is refused");
            assert_eq!(format!("{error:#}"), "workspace path is not Unicode text");
            assert_eq!(
                (snapshot_directory(&source), snapshot_directory(&child)),
                before
            );
        },
    );
}
