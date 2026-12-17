use super::support::*;
use super::*;
use crate::native::session::close as session_close;
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
use crate::native::session::launch;
use crate::native::session::primitives::{event_paths, read_json, write_json_atomic};
#[cfg(not(any(target_os = "macos", target_os = "linux")))]
use crate::native::session::test_support::TERMINAL_CLOSING_FILE;
use crate::native::session::test_support::{
    CLOSED_STATUS_FILE, SESSION_OWNER_FILE, TERMINAL_HANDLE_FILE, TERMINAL_TOMBSTONE_FILE,
    TURN_CLAIM_FILE, TURN_COMPLETION_FILE,
};
use crate::native::session::turn::{JournaledEventState, recover_pending_completion};
use crate::native::session::{SessionState, SessionStatus, update_status};
use crate::native::terminal;
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
use crate::native::terminal::close_authority::{
    TerminalCloseAuthority, test_support::TestObservation,
};
use crate::native::terminal::ownership::NativeSessionOwner;
use anyhow::Result;
use std::fs;
use std::time::{Duration, Instant};

#[test]
fn explicit_close_repairs_failed_launch_without_terminal_record() {
    let directory = tempfile::tempdir().unwrap();
    fs::create_dir(directory.path().join("events")).unwrap();
    update_status(
        directory.path(),
        SessionState::Failed,
        None,
        Some("launch failed".to_owned()),
    )
    .unwrap();
    let claim = turn::claim(&Store::open_unchecked(directory.path()), &[]).unwrap();
    claim.retain();
    let mut close_was_called = false;

    session_close::close(
        &Store::open_unchecked(directory.path()),
        None,
        session_close::budget::close_deadline(),
        |_| {
            close_was_called = true;
            Ok(terminal::CloseOutcome::Closed.into())
        },
    )
    .unwrap();

    assert!(!close_was_called);
    assert!(!directory.path().join(TURN_CLAIM_FILE).exists());
    let status: SessionStatus = read_json(&directory.path().join("status.json")).unwrap();
    assert_eq!(status.state.as_str(), "closed");
    assert!(
        status.error.is_none(),
        "ordinary launch errors are not retained by handle-less close"
    );
}

#[test]
fn explicit_close_remains_available_with_a_corrupt_completion_journal() {
    let directory = tempfile::tempdir().unwrap();
    fs::create_dir(directory.path().join("events")).unwrap();
    update_status(directory.path(), SessionState::Working, None, None).unwrap();
    let claim = turn::claim(&Store::open_unchecked(directory.path()), &[]).unwrap();
    claim.retain();
    fs::write(directory.path().join(TURN_COMPLETION_FILE), "not-json").unwrap();

    {
        let closer = &mut |_: &terminal::TerminalSession| -> Result<terminal::CloseOutcome> {
            panic!("a missing terminal handle must not call the adapter")
        };
        session_close::close(
            &Store::open_unchecked(directory.path()),
            None,
            session_close::budget::close_deadline(),
            |surface| closer(surface).map(Into::into),
        )
    }
    .map(|_| ())
    .unwrap();

    assert!(!directory.path().join(TURN_COMPLETION_FILE).exists());
    assert!(!directory.path().join(TURN_CLAIM_FILE).exists());
    let status: SessionStatus = read_json(&directory.path().join("status.json")).unwrap();
    assert_eq!(status.state.as_str(), "closed");
    assert!(
        status
            .error
            .as_deref()
            .is_some_and(|error| error.contains("invalid pending native turn completion"))
    );
}

#[test]
fn already_closed_session_never_reuses_a_stale_terminal_handle() {
    let directory = tempfile::tempdir().unwrap();
    fs::create_dir(directory.path().join("events")).unwrap();
    write_json_atomic(
        &directory.path().join("terminal.json"),
        &terminal::TerminalSession::new(
            terminal::TerminalKind::Iterm2,
            "stale-iterm-session".to_owned(),
        ),
    )
    .unwrap();
    update_status(directory.path(), SessionState::Closed, None, None).unwrap();
    let mut close_calls = 0;

    session_close::close(
        &Store::open_unchecked(directory.path()),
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
        read_json::<SessionStatus>(&directory.path().join("status.json"))
            .unwrap()
            .state
            .as_str(),
        "closed"
    );
}

#[test]
fn explicit_close_routes_using_the_recorded_terminal_kind() {
    let directory = tempfile::tempdir().unwrap();
    fs::create_dir(directory.path().join("events")).unwrap();
    write_json_atomic(
        &directory.path().join("terminal.json"),
        &terminal::TerminalSession::new(
            terminal::TerminalKind::Ghostty,
            "ghostty-terminal".to_owned(),
        )
        .with_location(
            Some("ghostty-tab".to_owned()),
            Some("ghostty-window".to_owned()),
        ),
    )
    .unwrap();
    update_status(directory.path(), SessionState::Working, None, None).unwrap();

    session_close::close(
        &Store::open_unchecked(directory.path()),
        None,
        session_close::budget::close_deadline(),
        |session| {
            assert_eq!(session.kind, terminal::TerminalKind::Ghostty);
            assert_eq!(session.id, "ghostty-terminal");
            assert_eq!(session.tab_id.as_deref(), Some("ghostty-tab"));
            assert_eq!(session.window_id.as_deref(), Some("ghostty-window"));
            Ok(terminal::CloseOutcome::Closed.into())
        },
    )
    .unwrap();
}

#[test]
fn explicit_close_is_terminal_against_late_native_wrapper_updates() {
    let directory = tempfile::tempdir().unwrap();
    fs::create_dir(directory.path().join("events")).unwrap();
    write_json_atomic(
        &directory.path().join("terminal.json"),
        &terminal::TerminalSession::new(
            terminal::TerminalKind::Iterm2,
            "closing-iterm-session".to_owned(),
        ),
    )
    .unwrap();
    update_status(directory.path(), SessionState::Running, None, None).unwrap();

    session_close::close(
        &Store::open_unchecked(directory.path()),
        None,
        session_close::budget::close_deadline(),
        |_| Ok(terminal::CloseOutcome::Closed.into()),
    )
    .unwrap();
    update_status(directory.path(), SessionState::Exited, Some(1), None).unwrap();
    update_status(
        directory.path(),
        SessionState::Failed,
        None,
        Some("provider exited after close".to_owned()),
    )
    .unwrap();

    let status: SessionStatus = read_json(&directory.path().join("status.json")).unwrap();
    assert_eq!(status.state.as_str(), "closed");
    assert_eq!(status.exit_code, None);
    assert_eq!(status.error, None);
}

#[test]
fn internal_session_ids_cannot_escape_the_state_root() {
    assert!(valid_session_id("session-abCD_123-xyz"));
    assert!(!valid_session_id("../outside"));
    assert!(!valid_session_id("session/child"));
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn assert_dead_terminal_owner_close_converges(state: &str) {
    let directory = tempfile::tempdir().unwrap();
    write_owned_terminal_state(directory.path(), state, reaped_child_pid());
    let mut adapter_calls = 0;

    assert!(session_close::repair_dead_owner(&Store::open_unchecked(directory.path())).unwrap());
    session_close::close(
        &Store::open_unchecked(directory.path()),
        None,
        session_close::budget::close_deadline(),
        |_| {
            adapter_calls += 1;
            Ok(terminal::CloseOutcome::Closed.into())
        },
    )
    .unwrap();
    assert!(!session_close::repair_dead_owner(&Store::open_unchecked(directory.path())).unwrap());
    session_close::close(
        &Store::open_unchecked(directory.path()),
        None,
        session_close::budget::close_deadline(),
        |_| {
            adapter_calls += 1;
            Ok(terminal::CloseOutcome::Closed.into())
        },
    )
    .unwrap();

    assert_eq!(adapter_calls, 0);
    assert!(!directory.path().join(TERMINAL_HANDLE_FILE).exists());
    assert!(!directory.path().join(TERMINAL_CLOSING_FILE).exists());
    assert!(directory.path().join(TERMINAL_TOMBSTONE_FILE).exists());
    assert!(!directory.path().join(TURN_CLAIM_FILE).exists());
    let status: SessionStatus = read_json(&directory.path().join("status.json")).unwrap();
    assert_eq!(status.state.as_str(), "closed");
}

#[test]
#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn exited_dead_native_owner_consumes_terminal_without_adapter_calls() {
    assert_dead_terminal_owner_close_converges("exited");
}

#[test]
#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn failed_dead_native_owner_consumes_terminal_without_adapter_calls() {
    assert_dead_terminal_owner_close_converges("failed");
}

#[test]
fn exited_and_failed_live_native_owners_are_not_repaired() {
    for state in ["exited", "failed"] {
        let directory = tempfile::tempdir().unwrap();
        write_owned_terminal_state(directory.path(), state, std::process::id());

        assert!(
            !session_close::repair_dead_owner(&Store::open_unchecked(directory.path())).unwrap()
        );
        assert!(directory.path().join(TERMINAL_HANDLE_FILE).exists());
        assert!(!directory.path().join(TERMINAL_TOMBSTONE_FILE).exists());
        assert!(directory.path().join(TURN_CLAIM_FILE).exists());
        let status: SessionStatus = read_json(&directory.path().join("status.json")).unwrap();
        assert_eq!(status.state.as_str(), state);
    }
}

#[test]
fn live_native_session_owner_is_not_repaired() {
    let directory = tempfile::tempdir().unwrap();
    fs::create_dir(directory.path().join("events")).unwrap();
    update_status(directory.path(), SessionState::Working, None, None).unwrap();
    let claim = turn::claim(&Store::open_unchecked(directory.path()), &[]).unwrap();
    claim.retain();
    write_json_atomic(
        &directory.path().join(SESSION_OWNER_FILE),
        &NativeSessionOwner {
            pid: std::process::id(),
            windows_process_identity: test_windows_process_identity(std::process::id()),
            ..NativeSessionOwner::default()
        },
    )
    .unwrap();

    assert!(!session_close::repair_dead_owner(&Store::open_unchecked(directory.path())).unwrap());
    assert!(directory.path().join(TURN_CLAIM_FILE).exists());
    let status: SessionStatus = read_json(&directory.path().join("status.json")).unwrap();
    assert_eq!(status.state.as_str(), "working");
}

#[test]
fn dead_native_session_owner_releases_the_turn_and_closes_state() {
    let directory = tempfile::tempdir().unwrap();
    fs::create_dir(directory.path().join("events")).unwrap();
    update_status(directory.path(), SessionState::Working, None, None).unwrap();
    let claim = turn::claim(&Store::open_unchecked(directory.path()), &[]).unwrap();
    claim.retain();
    write_json_atomic(
        &directory.path().join(SESSION_OWNER_FILE),
        &NativeSessionOwner {
            pid: reaped_child_pid(),
            ..NativeSessionOwner::default()
        },
    )
    .unwrap();

    assert!(session_close::repair_dead_owner(&Store::open_unchecked(directory.path())).unwrap());
    assert!(!directory.path().join(TURN_CLAIM_FILE).exists());
    let status: SessionStatus = read_json(&directory.path().join("status.json")).unwrap();
    assert_eq!(status.state.as_str(), "closed");
    assert!(
        status
            .error
            .as_deref()
            .is_some_and(|error| error.contains("no longer running"))
    );
    assert!(directory.path().join("events").is_dir());
}

#[test]
fn terminal_close_transaction_preserves_its_terminal_reason() {
    let directory = tempfile::tempdir().unwrap();
    update_status(directory.path(), SessionState::Working, None, None).unwrap();
    let claim = turn::claim(&Store::open_unchecked(directory.path()), &[]).unwrap();
    claim.retain();

    session_close::close(
        &Store::open_unchecked(directory.path()),
        Some("native session process stopped".to_owned()),
        crate::native::session::close::budget::close_deadline(),
        |_| panic!("a missing terminal handle must not call the adapter"),
    )
    .unwrap();

    let status: SessionStatus = read_json(&directory.path().join("status.json")).unwrap();
    assert_eq!(status.state.as_str(), "closed");
    assert_eq!(
        status.error.as_deref(),
        Some("native session process stopped")
    );
    assert!(!directory.path().join(TURN_CLAIM_FILE).exists());
}

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
#[test]
fn explicit_close_without_an_owner_grants_surface_close_only_to_a_bound_launch_failure() {
    let session = terminal::TerminalSession::new(
        if cfg!(windows) {
            terminal::TerminalKind::WindowsConsole
        } else {
            terminal::TerminalKind::Iterm2
        },
        "launch-surface".to_owned(),
    )
    .with_binding(Some("session-owner123".to_owned()));

    let directory = tempfile::tempdir().unwrap();
    update_status(
        directory.path(),
        SessionState::Failed,
        None,
        Some("startup failed".to_owned()),
    )
    .unwrap();
    assert!(
        {
            let deadline = crate::native::session::close::budget::close_deadline();
            TestObservation::on_records(directory.path(), "session-owner123", &session, deadline)
                .decide("session-owner123", &session, deadline)
        }
        .unwrap()
            == TerminalCloseAuthority::SurfaceOnly
    );

    let ready_directory = tempfile::tempdir().unwrap();
    update_status(ready_directory.path(), SessionState::Ready, None, None).unwrap();
    for present in [false, true] {
        let deadline = session_close::budget::close_deadline();
        let authority = TestObservation::on_records(
            ready_directory.path(),
            "session-owner123",
            &session,
            deadline,
        )
        .with_presence(|| Ok(present))
        .decide("session-owner123", &session, deadline);
        if present {
            assert_eq!(
                authority.unwrap_err().to_string(),
                format!(
                    "The recorded {} surface is still present. End it, then run `tabcli close-session session-owner123 --explicit` again.",
                    session.kind.display_name()
                )
            );
        } else {
            assert_eq!(authority.unwrap(), TerminalCloseAuthority::Absent);
        }
    }

    let launching_directory = tempfile::tempdir().unwrap();
    update_status(
        launching_directory.path(),
        SessionState::Launching,
        None,
        None,
    )
    .unwrap();
    assert!(
        {
            let deadline = crate::native::session::close::budget::close_deadline();
            TestObservation::on_records(
                launching_directory.path(),
                "session-different456",
                &session,
                deadline,
            )
            .decide("session-different456", &session, deadline)
        }
        .is_err()
    );
}

#[test]
fn interrupted_close_converges_when_recovery_runs() {
    // A close that stopped after writing the tombstone and status but before releasing the
    // claim and the journal must converge on the next lifecycle-lock holder.
    let directory = tempfile::tempdir().unwrap();
    fs::create_dir(directory.path().join("events")).unwrap();
    update_status(directory.path(), SessionState::Working, None, None).unwrap();
    let claim = turn::claim(&Store::open_unchecked(directory.path()), &[]).unwrap();
    let claim_token = claim.token().to_owned();
    claim.retain();
    let pending = sample_completion(&claim_token, "late result");
    write_json_atomic(&directory.path().join(TURN_COMPLETION_FILE), &pending).unwrap();
    update_status(
        directory.path(),
        SessionState::Closed,
        None,
        Some("closed by the maintainer".to_owned()),
    )
    .unwrap();
    let tombstone: SessionStatus = read_json(&directory.path().join(CLOSED_STATUS_FILE)).unwrap();

    assert!(recover_pending_completion(directory.path()).unwrap());

    assert!(!directory.path().join(TURN_CLAIM_FILE).exists());
    assert!(!directory.path().join(TURN_COMPLETION_FILE).exists());
    assert!(event_paths(directory.path()).unwrap().is_empty());
    let status: SessionStatus = read_json(&directory.path().join("status.json")).unwrap();
    assert_eq!(status.state.as_str(), "closed");
    assert_eq!(status.generation, tombstone.generation);
    assert_eq!(status.error.as_deref(), Some("closed by the maintainer"));
    let preserved: SessionStatus = read_json(&directory.path().join(CLOSED_STATUS_FILE)).unwrap();
    assert_eq!(preserved.generation, tombstone.generation);
    assert_eq!(preserved.updated_unix_ms, tombstone.updated_unix_ms);
    assert!(!recover_pending_completion(directory.path()).unwrap());
}

#[test]
fn legacy_owner_without_process_identity_is_repaired_only_when_its_pid_is_dead() {
    for (pid, expect_repair) in [(std::process::id(), false), (reaped_child_pid(), true)] {
        let directory = tempfile::tempdir().unwrap();
        fs::create_dir(directory.path().join("events")).unwrap();
        update_status(directory.path(), SessionState::Working, None, None).unwrap();
        let claim = turn::claim(&Store::open_unchecked(directory.path()), &[]).unwrap();
        claim.retain();
        // Pre-identity owner records carry only a PID on every platform.
        write_json_atomic(
            &directory.path().join(SESSION_OWNER_FILE),
            &serde_json::json!({ "pid": pid }),
        )
        .unwrap();

        assert_eq!(
            session_close::repair_dead_owner(&Store::open_unchecked(directory.path())).unwrap(),
            expect_repair
        );
        assert_eq!(
            directory.path().join(TURN_CLAIM_FILE).exists(),
            !expect_repair
        );
        let status: SessionStatus = read_json(&directory.path().join("status.json")).unwrap();
        assert_eq!(
            status.state.as_str(),
            if expect_repair { "closed" } else { "working" }
        );
    }
}

#[test]
fn result_wait_repairs_a_dead_owner_and_ends_the_wait() {
    let directory = tempfile::tempdir().unwrap();
    fs::create_dir(directory.path().join("events")).unwrap();
    update_status(directory.path(), SessionState::Working, None, None).unwrap();
    let claim = turn::claim(&Store::open_unchecked(directory.path()), &[]).unwrap();
    let claim_token = claim.token().to_owned();
    claim.retain();
    write_json_atomic(
        &directory.path().join(SESSION_OWNER_FILE),
        &NativeSessionOwner {
            pid: reaped_child_pid(),
            ..NativeSessionOwner::default()
        },
    )
    .unwrap();

    let started = Instant::now();
    let error = turn::wait(
        &Store::open_unchecked(directory.path()),
        0,
        None,
        Some(&claim_token),
        agent_bridge::checked_deadline_from(std::time::Instant::now(), Duration::from_secs(30))
            .unwrap(),
        Duration::from_secs(30),
        &mut || None,
    )
    .unwrap_err();

    assert!(started.elapsed() < Duration::from_secs(10));
    assert!(
        format!("{error:#}").contains("no longer running"),
        "{error:#}"
    );
    assert!(!directory.path().join(TURN_CLAIM_FILE).exists());
    let status: SessionStatus = read_json(&directory.path().join("status.json")).unwrap();
    assert_eq!(status.state.as_str(), "closed");
}

#[test]
fn a_live_owner_keeps_unrecoverable_journal_damage_as_a_repair_error() {
    // The same damage under a live owner is not repaired away: the error is reported and
    // the claim, the journal, and the status stay exactly as they were.
    let fixture = seed_close_fixture(JournaledEventState::Committed);
    let pid = std::process::id();
    write_json_atomic(
        &fixture.directory.join(SESSION_OWNER_FILE),
        &NativeSessionOwner {
            pid,
            managed_session_id: Some("session-close123".to_owned()),
            windows_process_identity: test_windows_process_identity(pid),
            ..NativeSessionOwner::default()
        },
    )
    .unwrap();
    fs::remove_dir_all(fixture.directory.join("events")).unwrap();

    let error =
        session_close::repair_dead_owner(&Store::open_unchecked(&fixture.directory)).unwrap_err();
    assert!(
        format!("{error:#}").contains("events directory is missing"),
        "{error:#}"
    );
    let listing = cli_sessions(fixture.root.path());
    assert_eq!(listing[0]["state"], "working", "{listing:?}");
    assert!(fixture.directory.join(TURN_CLAIM_FILE).exists());
    assert!(fixture.directory.join(TURN_COMPLETION_FILE).exists());
    assert!(!fixture.directory.join(CLOSED_STATUS_FILE).exists());
    assert!(fixture.directory.join(TERMINAL_HANDLE_FILE).exists());
}

// An explicit close after a failed startup whose wrapper recorded itself and ended.
// The bound stable-ID startup grant takes precedence. Other surfaces can settle
// only from read-only absence evidence when the recorded owner cannot be verified.
// Close authority is terminal-kind policy, so this test lives at the native boundary and
// not in `session::launch`, which must know nothing about terminal kinds.
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
#[test]
fn a_failed_startup_closes_by_stable_id_or_settles_on_proven_absence() {
    // The launch fixture: a launching session whose claim the launcher retains and whose
    // launch receipt `begin` wrote, as in `session::launch`'s own tests.
    let directory = tempfile::Builder::new()
        .prefix("session-")
        .tempdir()
        .unwrap();
    fs::create_dir(directory.path().join("events")).unwrap();
    update_status(directory.path(), SessionState::Launching, None, None).unwrap();
    let claim = turn::claim(&Store::open_unchecked(directory.path()), &[]).unwrap();
    let token = claim.token().to_owned();
    claim.retain();
    launch::begin(
        &Store::open_unchecked(directory.path()),
        &token,
        Instant::now() + Duration::from_secs(30),
    )
    .unwrap();
    let id = directory.path().file_name().unwrap().to_str().unwrap();
    let mut record = launch::read(&Reader::open_unchecked(directory.path()))
        .unwrap()
        .unwrap();
    record.phase = launch::Phase::Spawning;
    write_json_atomic(&directory.path().join(launch::FILE), &record).unwrap();
    update_status(
        directory.path(),
        SessionState::Failed,
        None,
        Some("spawn uncertain".to_owned()),
    )
    .unwrap();
    write_json_atomic(
        &directory.path().join(SESSION_OWNER_FILE),
        &NativeSessionOwner {
            pid: u32::MAX,
            managed_session_id: Some(id.to_owned()),
            ..NativeSessionOwner::default()
        },
    )
    .unwrap();
    let stable_kind = if cfg!(windows) {
        terminal::TerminalKind::WindowsConsole
    } else {
        terminal::TerminalKind::Iterm2
    };
    let stable = |binding: &str| {
        let surface = terminal::TerminalSession::new(stable_kind, "startup-id".into())
            .with_binding(Some(binding.to_owned()));
        let deadline = session_close::budget::close_deadline();
        TestObservation::on_records(directory.path(), id, &surface, deadline)
            .with_presence(|| panic!("stable startup identity needs no presence probe"))
            .decide(id, &surface, deadline)
    };
    assert_eq!(stable(id).unwrap(), TerminalCloseAuthority::SurfaceOnly);
    assert_eq!(
        stable("session-foreign").unwrap_err().to_string(),
        format!("terminal handle belongs to managed session session-foreign, not {id}")
    );
    #[cfg(unix)]
    for kind in [
        terminal::TerminalKind::AppleTerminal,
        terminal::TerminalKind::Warp,
        terminal::TerminalKind::WezTerm,
    ] {
        let surface = terminal::TerminalSession::new(kind, "startup-id".into())
            .with_binding(Some(id.to_owned()));
        let path = directory.path().join(TERMINAL_HANDLE_FILE);
        write_json_atomic(&path, &surface).unwrap();
        let before = fs::read(&path).unwrap();
        for presence in [Some(false), Some(true), None] {
            #[cfg(target_os = "macos")]
            let apple = terminal::macos::apple_terminal::close_evidence::with_observations(
                |_| panic!("PID-only owner supplied an app birth"),
                || Ok(vec![]),
            );
            let deadline = session_close::budget::close_deadline();
            let observation = TestObservation::on_records(directory.path(), id, &surface, deadline)
                .with_presence(|| presence.ok_or_else(|| anyhow::anyhow!("surface read failed")));
            #[cfg(target_os = "macos")]
            let observation =
                observation.with_evidence(if kind == terminal::TerminalKind::AppleTerminal {
                    &apple
                } else {
                    terminal::close_evidence(kind)
                });
            let result = observation.decide(id, &surface, deadline);
            match presence {
                Some(false) => assert_eq!(result.unwrap(), TerminalCloseAuthority::Absent),
                Some(true) => assert_eq!(
                    result.unwrap_err().to_string(),
                    format!(
                        "The recorded {} surface is still present. End it, then run `tabcli close-session {id} --explicit` again.",
                        kind.display_name()
                    )
                ),
                None => assert_eq!(
                    result.unwrap_err().root_cause().to_string(),
                    "surface read failed"
                ),
            }
            assert_eq!(
                observation.calls(),
                [
                    "teardown-intent",
                    "owner-present",
                    "launch",
                    "resumable",
                    "owner",
                    "presence"
                ]
            );
            assert_eq!(fs::read(&path).unwrap(), before);
        }
    }
    assert!(directory.path().join(TURN_CLAIM_FILE).exists());
}
