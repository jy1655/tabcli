use super::super::test_support::claim_pending_turn;
use super::super::turn::HookFailureSignal;
use super::*;
use crate::native::session::SessionState;
use crate::native::session::primitives::{read_json, write_json_atomic};
use crate::native::session::test_support::TURN_CLAIM_FILE;
use crate::native::session::{SessionStatus, update_status};
use std::fs;

#[test]
fn hook_transport_failure_signal_recovers_the_bridge_turn() {
    let directory = tempfile::tempdir().unwrap();
    fs::create_dir(directory.path().join("events")).unwrap();
    update_status(directory.path(), SessionState::Working, None, None).unwrap();
    let pending = claim_pending_turn(directory.path());
    write_json_atomic(
        &directory.path().join(HOOK_FAILURE_FILE),
        &HookFailureSignal {
            error: "native hook exited with status 1".to_owned(),
            provider_session_id: Some("provider-session".to_owned()),
            turn_id: Some("provider-turn".to_owned()),
            claim_token: Some(pending.claim_token),
            usage: Some(serde_json::json!({"coverage": "uncertain", "runs": 2,
                "assistant_messages": 3, "input_tokens": 11, "output_tokens": 7,
                "cache_read_tokens": 0, "cache_write_tokens": 0, "total_tokens": 18})),
            usage_error: None,
        },
    )
    .unwrap();

    assert!(consume_hook_failure(directory.path()).unwrap());
    // The failure record keeps what Pi reported before delivery failed.
    let events = crate::native::session::primitives::event_paths(directory.path()).unwrap();
    let event: crate::native::session::schema::SessionEvent = read_json(&events[0]).unwrap();
    let usage = event.usage.unwrap();
    assert_eq!(
        (usage.runs, usage.total_tokens, usage.coverage.as_str()),
        (2, 18, "uncertain")
    );
    assert_eq!(event.usage_error, None);
    assert!(!directory.path().join(TURN_CLAIM_FILE).exists());
    assert!(!directory.path().join(HOOK_FAILURE_FILE).exists());
    let error = turn::wait(
        &Store::open_unchecked(directory.path()),
        0,
        None,
        None,
        agent_bridge::checked_deadline_from(std::time::Instant::now(), Duration::from_secs(1))
            .unwrap(),
        Duration::from_secs(1),
        &mut || None,
    )
    .unwrap_err();
    assert!(format!("{error:#}").contains("native hook exited with status 1"));
    let status: SessionStatus = read_json(&directory.path().join("status.json")).unwrap();
    assert_eq!(status.state.as_str(), "ready");
}

// A malformed usage field is bounded after the claim is checked, never before: the signal
// is parsed with both usage fields raw, so a stale signal with a non-string `usage_error`
// is ignored like any stale signal, and a current one records the bounded error.
#[test]
fn non_string_usage_error_is_bounded_after_the_claim_is_checked() {
    let directory = tempfile::tempdir().unwrap();
    fs::create_dir(directory.path().join("events")).unwrap();
    update_status(directory.path(), SessionState::Working, None, None).unwrap();
    let pending = claim_pending_turn(directory.path());
    let signal = directory.path().join(HOOK_FAILURE_FILE);

    // Stale claim: consumed and ignored; the monitor goes on, the pending turn is untouched.
    fs::write(
        &signal,
        r#"{"error":"native hook exited with status 1","claim_token":"0-0-0","usage_error":5}"#,
    )
    .unwrap();
    assert!(consume_hook_failure(directory.path()).unwrap());
    assert!(!signal.exists());
    assert!(directory.path().join(TURN_CLAIM_FILE).exists());
    assert!(
        crate::native::session::primitives::event_paths(directory.path())
            .unwrap()
            .is_empty()
    );
    assert!(!consume_hook_failure(directory.path()).unwrap());

    // Current claim: the correlated failure is recorded with the bounded usage error.
    fs::write(
        &signal,
        format!(
            r#"{{"error":"native hook exited with status 1","claim_token":"{}","usage_error":5}}"#,
            pending.claim_token
        ),
    )
    .unwrap();
    assert!(consume_hook_failure(directory.path()).unwrap());
    let events = crate::native::session::primitives::event_paths(directory.path()).unwrap();
    let event: crate::native::session::schema::SessionEvent = read_json(&events[0]).unwrap();
    assert_eq!(event.usage, None);
    assert_eq!(event.usage_error.as_deref(), Some("malformed usage_error"));
    assert!(
        event
            .error
            .as_deref()
            .unwrap()
            .contains("native hook exited with status 1")
    );
    assert!(!directory.path().join(TURN_CLAIM_FILE).exists());
}

// A Claim released by a monitor failure while Pi may still run: the release retires every
// record the extension reads as that Claim or as its cancel authority, so a run that is
// still alive can neither abort for it nor report a result for it. Two paths: the Report a
// failing monitor makes, and the monitor's own error path, where the started monitor
// consumes a malformed failure signal. The cancel request comes from a real `cancel` in a
// session whose extension declared schema 3; only the extension writes the acceptance
// record, so that one is written here.
#[test]
fn a_monitor_failure_releases_the_claim_and_retires_every_record_the_extension_reads() {
    use super::super::cancel_request::CANCEL_REQUEST_FILE;
    use super::super::startup_ready::{STARTUP_READY_FILE, StartupReady};
    use super::super::turn::{CANCEL_ACCEPTED_FILE, PENDING_TURN_FILE};
    use crate::native::session::cancel;
    let records = [PENDING_TURN_FILE, CANCEL_REQUEST_FILE, CANCEL_ACCEPTED_FILE];
    for path in ["report", "monitor_error"] {
        let root = tempfile::tempdir().unwrap();
        let directory = root.path().join("session");
        let pending = super::super::test_support::working_pi_session(&directory, "session");
        super::super::test_support::launched_with_this_extension(&directory);
        let store = Store::open_unchecked(&directory);
        store
            .private(STARTUP_READY_FILE)
            .write_json(&StartupReady {
                schema: 3,
                claim_token: pending.claim_token.clone(),
                session_id: "pi-native".to_owned(),
                input_ack_schema: None,
            })
            .unwrap();
        cancel::request(&store, "session").unwrap();
        store
            .private(CANCEL_ACCEPTED_FILE)
            .write_json(&serde_json::json!({"schema": 1, "claim_token": pending.claim_token}))
            .unwrap();
        for record in records {
            assert!(directory.join(record).is_file(), "{path}: {record}");
        }
        match path {
            "report" => turn::Report::monitor_failure(
                &store,
                FirstPartyCli::Pi,
                "Pi result recovery monitor failed: injected",
            )
            .unwrap(),
            _ => {
                fs::write(directory.join(HOOK_FAILURE_FILE), "not-json").unwrap();
                let monitor = PiFailureMonitor::start(&directory).unwrap();
                // The monitor's first pass fails and its thread reports before returning;
                // stopping joins it and hands back that error.
                let error = monitor.stop().unwrap_err();
                assert!(
                    format!("{error:#}").contains("invalid Pi hook failure recovery signal"),
                    "{error:#}"
                );
            }
        }
        assert!(
            turn::current_claim_token(&store).unwrap().is_none(),
            "{path}: the Claim is still installed"
        );
        for record in records {
            assert!(!directory.join(record).exists(), "{path}: {record}");
        }
        let events = crate::native::session::primitives::event_paths(&directory).unwrap();
        assert_eq!(events.len(), 1, "{path}");
        let event: crate::native::session::schema::SessionEvent = read_json(&events[0]).unwrap();
        assert!(!event.cancelled, "{path}");
        assert!(
            event
                .error
                .as_deref()
                .unwrap()
                .contains("Pi result recovery monitor failed"),
            "{path}: {:?}",
            event.error
        );
        let status: SessionStatus = read_json(&directory.join("status.json")).unwrap();
        assert_eq!(status.state, SessionState::Failed, "{path}");
    }
}

// A release retires the pending turn under the lifecycle lock. The monitor reads that
// record only under the same lock: here another holder has the lock while the record is
// unreadable, as it is to an unlocked reader in the middle of a release, and the monitor
// waits for the lock instead of reporting a read error as a failure of the whole session.
#[test]
fn the_monitor_reads_the_pending_turn_only_under_the_lifecycle_lock() {
    use super::super::turn::{PENDING_TURN_FILE, retire};
    use crate::native::session::CoreRecord;
    use crate::native::session::primitives::close_io_test::{self, Point};
    let directory = tempfile::tempdir().unwrap();
    fs::create_dir(directory.path().join("events")).unwrap();
    update_status(directory.path(), SessionState::Working, None, None).unwrap();
    let pending = claim_pending_turn(directory.path());
    super::super::test_support::launched_with_this_extension(directory.path());
    write_json_atomic(
        &directory.path().join(HOOK_FAILURE_FILE),
        &HookFailureSignal {
            error: "native hook exited with status 1".to_owned(),
            provider_session_id: None,
            turn_id: None,
            claim_token: Some(pending.claim_token),
            usage: None,
            usage_error: None,
        },
    )
    .unwrap();
    let store = Store::open_unchecked(directory.path());
    let release = store.lock().unwrap();
    fs::write(directory.path().join(PENDING_TURN_FILE), "mid-release").unwrap();
    let (waiting, waited) = std::sync::mpsc::channel();
    let path = directory.path().to_owned();
    let monitor = std::thread::spawn(move || {
        close_io_test::during(
            move |point| {
                if point == Point::BlockingLock {
                    let _ = waiting.send(());
                }
            },
            || consume_hook_failure(&path),
        )
    });
    // An unlocked read would already have failed on the unreadable record and ended the
    // thread, which closes the channel.
    waited
        .recv()
        .expect("the monitor must wait for the lifecycle lock before it reads the pending turn");
    // The other holder finishes its release, then lets the monitor in.
    retire(&store).unwrap();
    store.record(CoreRecord::TurnClaim).remove().unwrap();
    drop(release);
    assert!(monitor.join().unwrap().unwrap());
    assert!(!directory.path().join(HOOK_FAILURE_FILE).exists());
    assert!(
        crate::native::session::primitives::event_paths(directory.path())
            .unwrap()
            .is_empty()
    );
    let status: SessionStatus = read_json(&directory.path().join("status.json")).unwrap();
    assert_eq!(status.state.as_str(), "working");
}
