use super::super::startup_ready::{STARTUP_READY_FILE, StartupReady};
use super::super::test_support::claim_pending_turn;
use super::*;
use crate::native::session::primitives::write_json_atomic;
use crate::native::session::test_support::TURN_CLAIM_FILE;
use std::fs;

#[test]
fn unresolved_project_trust_never_receives_the_initial_console_paste() {
    let directory = tempfile::tempdir().unwrap();
    let pending = claim_pending_turn(directory.path());
    let sent = std::cell::Cell::new(false);
    let result = send_initial_prompt_after_startup(
        InputClaim {
            directory: directory.path(),
            token: &pending.claim_token,
        },
        Instant::now(),
        || {
            sent.set(true);
            Ok(())
        },
    );
    assert!(
        !sent.get(),
        "initial input could press Enter on the unresolved trust dialog"
    );
    let failure = result.unwrap_err();
    assert!(!failure.delivery_may_have_occurred());
}

#[test]
fn startup_receipt_allows_one_paste_and_preserves_the_transport_outcome() {
    for schema in [1, 2, 3] {
        let directory = tempfile::tempdir().unwrap();
        let pending = claim_pending_turn(directory.path());
        write_json_atomic(
            &directory.path().join(STARTUP_READY_FILE),
            &StartupReady {
                input_ack_schema: None,
                schema,
                claim_token: pending.claim_token.clone(),
                session_id: "pi-native-session".to_owned(),
            },
        )
        .unwrap();
        let sends = std::cell::Cell::new(0);
        let failure = send_initial_prompt_after_startup(
            InputClaim {
                directory: directory.path(),
                token: &pending.claim_token,
            },
            Instant::now() + Duration::from_secs(1),
            || {
                sends.set(sends.get() + 1);
                Err(terminal::TerminalSendFailure::delivery_uncertain(
                    anyhow::anyhow!("transport uncertain"),
                ))
            },
        )
        .unwrap_err();
        assert_eq!(sends.get(), 1);
        assert!(failure.delivery_may_have_occurred());
        assert!(
            failure
                .into_error()
                .to_string()
                .contains("transport uncertain")
        );
    }
}

#[test]
fn stale_malformed_or_cancelled_startup_never_pastes() {
    let directory = tempfile::tempdir().unwrap();
    let pending = claim_pending_turn(directory.path());
    let valid = serde_json::json!({"schema": 1, "claim_token": pending.claim_token, "session_id": "native"});
    for receipt in [
        "not-json".to_owned(),
        serde_json::json!({"schema": 1, "claim_token": "1-2-3", "session_id": "native"}).to_string(),
        serde_json::json!({"schema": 3, "claim_token": "1-2-3", "session_id": "native"}).to_string(),
        serde_json::json!({"schema": 4, "claim_token": pending.claim_token, "session_id": "native"}).to_string(),
        serde_json::json!({"schema": 1, "claim_token": pending.claim_token, "session_id": ""}).to_string(),
    ] {
        fs::write(directory.path().join(STARTUP_READY_FILE), receipt).unwrap();
        let failure = send_initial_prompt_after_startup(InputClaim { directory: directory.path(), token: &pending.claim_token }, Instant::now() + Duration::from_secs(1), || panic!("unexpected paste")).unwrap_err();
        assert!(!failure.delivery_may_have_occurred());
    }
    fs::write(directory.path().join(STARTUP_READY_FILE), valid.to_string()).unwrap();
    fs::remove_file(directory.path().join(TURN_CLAIM_FILE)).unwrap();
    let failure = send_initial_prompt_after_startup(
        InputClaim {
            directory: directory.path(),
            token: &pending.claim_token,
        },
        Instant::now() + Duration::from_secs(1),
        || panic!("cancelled turn pasted"),
    )
    .unwrap_err();
    assert!(!failure.delivery_may_have_occurred());
}

#[test]
fn ended_session_or_tombstone_refuses_the_initial_console_paste_at_once() {
    use super::super::test_support::stored_state;
    use crate::native::session::{CoreRecord, SessionState, Store};
    for case in ["exited", "failed", "closed", "tombstone", "replaced claim"] {
        let directory = tempfile::tempdir().unwrap();
        let pending = claim_pending_turn(directory.path());
        let store = Store::open_unchecked(directory.path());
        let state = match case {
            "exited" => SessionState::Exited,
            "failed" => SessionState::Failed,
            "closed" => SessionState::Closed,
            _ => SessionState::Working,
        };
        stored_state(directory.path(), &state);
        if case == "tombstone" {
            fs::write(
                store.record(CoreRecord::Closed).path(),
                b"{\"state\":\"closed\",\"updated_unix_ms\":1}",
            )
            .unwrap();
        }
        if case == "replaced claim" {
            fs::write(directory.path().join(TURN_CLAIM_FILE), b"999-999-999").unwrap();
        }
        let sent = std::cell::Cell::new(false);
        // The exact error below distinguishes the Claim or session refusal from deadline expiry.
        let failure = send_initial_prompt_after_startup(
            InputClaim {
                directory: directory.path(),
                token: &pending.claim_token,
            },
            Instant::now() + Duration::from_secs(1),
            || {
                sent.set(true);
                Ok(())
            },
        )
        .unwrap_err();
        assert!(!sent.get(), "{case}: no initial console input may be sent");
        assert!(!failure.delivery_may_have_occurred(), "{case}");
        let expected = if case == "replaced claim" {
            "Pi initial turn is no longer claimed; no initial console input was sent"
        } else {
            "Pi session ended; no initial console input was sent"
        };
        assert_eq!(failure.into_error().to_string(), expected, "{case}");
    }
}

#[test]
fn input_claim_pi_startup_refuses_a_successor_record_and_receipt() {
    let directory = tempfile::tempdir().unwrap();
    let pending = claim_pending_turn(directory.path());
    let successor = "999-999-999";
    fs::write(directory.path().join(TURN_CLAIM_FILE), successor).unwrap();
    super::super::turn::install_pending_turn(directory.path(), successor).unwrap();
    write_json_atomic(
        &directory.path().join(STARTUP_READY_FILE),
        &StartupReady {
            input_ack_schema: Some(1),
            schema: 3,
            claim_token: successor.into(),
            session_id: "pi-native-session".into(),
        },
    )
    .unwrap();
    let failure = send_initial_prompt_after_startup(
        InputClaim {
            directory: directory.path(),
            token: &pending.claim_token,
        },
        Instant::now() + Duration::from_secs(1),
        || panic!("a successor's startup receipt reached the Surface"),
    )
    .unwrap_err();
    assert!(!failure.delivery_may_have_occurred());
    assert_eq!(
        failure.error().to_string(),
        "Pi initial turn is no longer claimed; no initial console input was sent"
    );
}

#[test]
fn round_two_pi_startup_independently_rejects_a_foreign_pending_frame() {
    use super::super::turn::{PENDING_TURN_FILE, PendingPiTurn};
    use crate::native::session::Store;
    let directory = tempfile::tempdir().unwrap();
    let pending = claim_pending_turn(directory.path());
    let store = Store::open_unchecked(directory.path());
    store
        .private(PENDING_TURN_FILE)
        .write_json(&PendingPiTurn::new("9-8-7").unwrap())
        .unwrap();
    write_json_atomic(
        &directory.path().join(STARTUP_READY_FILE),
        &StartupReady {
            input_ack_schema: Some(1),
            schema: 3,
            claim_token: pending.claim_token.clone(),
            session_id: "pi-native-session".into(),
        },
    )
    .unwrap();
    let failure = send_initial_prompt_after_startup(
        InputClaim {
            directory: directory.path(),
            token: &pending.claim_token,
        },
        Instant::now() + Duration::from_secs(1),
        || panic!("startup accepted a foreign pending frame"),
    )
    .unwrap_err();
    assert!(failure.error().to_string().contains("no longer claimed"));
}

#[test]
fn round_two_pi_rechecks_the_claim_after_reading_startup() {
    use crate::native::session::{CoreRecord, Store};
    let directory = tempfile::tempdir().unwrap();
    let pending = claim_pending_turn(directory.path());
    let store = Store::open_unchecked(directory.path());
    let failure = send_initial_prompt_after_startup_with(
        InputClaim {
            directory: directory.path(),
            token: &pending.claim_token,
        },
        Instant::now() + Duration::from_millis(500),
        |_| {
            let _lock = store.lock().unwrap();
            store.record(CoreRecord::TurnClaim).remove().unwrap();
            StartupReadiness::Present(StartupReady {
                schema: 3,
                claim_token: pending.claim_token.clone(),
                input_ack_schema: Some(1),
                session_id: "pi-native-session".into(),
            })
        },
        || panic!("Pi sent after losing its Claim during the startup read"),
    )
    .unwrap_err();
    assert!(!failure.delivery_may_have_occurred());
    assert!(failure.error().to_string().contains("no longer claimed"));
}
