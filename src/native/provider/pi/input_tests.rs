use super::startup_ready::{STARTUP_READY_FILE, StartupReady};
#[cfg(windows)]
use super::test_support::InputScenario;
use super::turn::*;
use super::*;
use crate::native::session::Store;
use crate::native::session::{CoreRecord, SessionState, update_status};
use std::fs;

#[test]
fn pending_turn_without_windows_input_preserves_the_legacy_schema() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::open_unchecked(directory.path());
    let pending = super::test_support::claim_pending_turn(directory.path());
    let expected = serde_json::json!({
        "schema": 1,
        "claim_token": pending.claim_token,
        "marker": format!("<!-- agent-bridge-pi-turn:{} -->", pending.claim_token),
    });
    let written: serde_json::Value = store.private(PENDING_TURN_FILE).json().unwrap();
    assert_eq!(written, expected);
    assert!(pending.windows_input.is_none());

    store
        .private(PENDING_TURN_FILE)
        .write_json(&expected)
        .unwrap();
    let read = read_pending_turn(directory.path()).unwrap().unwrap();
    assert_eq!(read.schema, 1);
    assert_eq!(read.claim_token, pending.claim_token);
    assert_eq!(read.marker, pending.marker);
    assert!(read.windows_input.is_none());
}

#[test]
fn pending_turn_windows_fingerprint_round_trips_without_changing_core_or_legacy_fields() {
    #[derive(serde::Deserialize)]
    struct LegacyPendingPiTurn {
        schema: u32,
        claim_token: String,
        marker: String,
    }

    let directory = tempfile::tempdir().unwrap();
    let store = Store::open_unchecked(directory.path());
    let pending = super::test_support::claim_pending_turn(directory.path());
    super::test_support::stored_state(directory.path(), &SessionState::Working);
    let claim_before = fs::read(store.record(CoreRecord::TurnClaim).path()).unwrap();
    let status_before = fs::read(store.record(CoreRecord::Status).path()).unwrap();
    let surface = serde_json::from_value(
        serde_json::json!({"terminal":"windows-console", "session_id":"surface"}),
    )
    .unwrap();
    let mut context = super::super::transport_test_context(
        directory.path(),
        &surface,
        delivery::TurnKind::Initial,
    );
    context.claim_token = &pending.claim_token;
    context.prompt = "synthetic 한글 😀\t\nrequest";
    let framed = input::prepare_windows(&context, true).unwrap();
    let fingerprint = input::Fingerprint::of(&framed);
    let written: serde_json::Value = store.private(PENDING_TURN_FILE).json().unwrap();
    assert_eq!(
        written,
        serde_json::json!({
            "schema": 1,
            "claim_token": pending.claim_token,
            "marker": pending.marker,
            "windows_input": fingerprint,
        })
    );
    assert!(
        fs::metadata(store.private(PENDING_TURN_FILE).path())
            .unwrap()
            .len()
            <= 4096
    );
    let read = read_pending_turn(directory.path()).unwrap().unwrap();
    assert_eq!(read.windows_input.as_ref(), Some(&fingerprint));
    let legacy: LegacyPendingPiTurn = store.private(PENDING_TURN_FILE).json().unwrap();
    assert_eq!(legacy.schema, 1);
    assert_eq!(legacy.claim_token, pending.claim_token);
    assert_eq!(legacy.marker, pending.marker);
    assert_eq!(
        fs::read(store.record(CoreRecord::TurnClaim).path()).unwrap(),
        claim_before
    );
    assert_eq!(
        fs::read(store.record(CoreRecord::Status).path()).unwrap(),
        status_before
    );
}

#[test]
fn pending_turn_reader_rejects_invalid_identity_in_legacy_and_extended_records() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::open_unchecked(directory.path());
    let pending = super::test_support::claim_pending_turn(directory.path());
    for fingerprint in [
        None,
        Some(input::Fingerprint::of("synthetic framed prompt")),
    ] {
        install_pending_turn_bound(directory.path(), &pending.claim_token, fingerprint).unwrap();
        let valid: serde_json::Value = store.private(PENDING_TURN_FILE).json().unwrap();
        assert!(read_pending_turn(directory.path()).unwrap().is_some());
        for (field, replacement) in [
            ("schema", serde_json::json!(0)),
            ("schema", serde_json::json!(2)),
            ("claim_token", serde_json::json!("../invalid")),
            ("claim_token", serde_json::json!("1".repeat(161))),
            ("claim_token", serde_json::json!("1-2-3")),
            ("marker", serde_json::json!("unrelated marker")),
        ] {
            let mut invalid = valid.clone();
            invalid[field] = replacement;
            store
                .private(PENDING_TURN_FILE)
                .write_json(&invalid)
                .unwrap();
            assert!(read_pending_turn(directory.path()).is_err(), "{invalid}");
        }
    }
}

#[test]
fn pending_turn_reader_bounds_and_validates_the_optional_windows_fingerprint() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::open_unchecked(directory.path());
    let pending = super::test_support::claim_pending_turn(directory.path());
    install_pending_turn_bound(
        directory.path(),
        &pending.claim_token,
        Some(input::Fingerprint::of("synthetic framed prompt")),
    )
    .unwrap();
    let valid: serde_json::Value = store.private(PENDING_TURN_FILE).json().unwrap();
    for (field, replacement) in [
        ("sha256", serde_json::json!("a".repeat(63))),
        ("sha256", serde_json::json!("A".repeat(64))),
        ("utf8_bytes", serde_json::json!(0)),
        ("utf8_bytes", serde_json::json!(9_007_199_254_740_992_u64)),
        ("utf8_bytes", serde_json::json!("1")),
        ("extra", serde_json::json!(true)),
    ] {
        let mut invalid = valid.clone();
        invalid["windows_input"][field] = replacement;
        store
            .private(PENDING_TURN_FILE)
            .write_json(&invalid)
            .unwrap();
        assert!(read_pending_turn(directory.path()).is_err(), "{invalid}");
    }
    let mut oversized = serde_json::to_vec(&valid).unwrap();
    oversized.resize(4097, b' ');
    store.private(PENDING_TURN_FILE).remove().unwrap();
    store
        .private(PENDING_TURN_FILE)
        .write_private(&oversized)
        .unwrap();
    assert!(read_pending_turn(directory.path()).is_err());
}

#[cfg(windows)]
fn delivery_without_pi_event(initial: bool) {
    use crate::native::delivery::test_support::Fixture;
    let fixture = Fixture::new();
    let claim = fixture.claim(initial);
    let token = claim.token().to_owned();
    install_pending_turn(fixture.store.directory(), &token).unwrap();
    fixture
        .store
        .private(STARTUP_READY_FILE)
        .write_json(&serde_json::json!({
            "schema": 2, "claim_token": token, "session_id": "pi-input",
            "input_ack_schema": 1,
        }))
        .unwrap();
    let expected = terminal_correlated_prompt(
        if initial {
            "prompt"
        } else {
            "synthetic request"
        },
        &read_pending_turn(fixture.store.directory())
            .unwrap()
            .unwrap(),
        true,
    )
    .unwrap();
    let mut scenario = InputScenario::new(move |path| {
        let frame = fs::read_to_string(path).unwrap();
        assert_eq!(frame, expected);
        assert!(frame.contains("agent-bridge-pi-turn:"));
        assert!(!frame.contains('\n'));
        Ok(())
    });
    scenario
        .clock
        .shared()
        .set(scenario.deadline - Duration::from_millis(100));
    let result = deliver_pi(&fixture, claim, initial, &mut scenario);
    assert_eq!(
        scenario.sends, 1,
        "the missing-receipt path requires console dispatch"
    );
    assert_eq!(scenario.clock.slept, Duration::from_millis(100));
    assert!(
        result.is_err(),
        "console batch success alone must remain Uncertain, got {result:?}"
    );
    assert_eq!(
        session_turn::current_claim_token(&fixture.store)
            .unwrap()
            .as_deref(),
        Some(token.as_str())
    );
    let status = fixture.store.status().unwrap();
    assert_eq!(status.state, SessionState::Working);
    let error = status.error.unwrap();
    assert!(
        error.contains("Pi input submission is uncertain"),
        "{error}"
    );
    assert!(error.contains("deadline"), "{error}");
    assert!(fixture.store.private(PENDING_TURN_FILE).path().exists());
    assert_eq!(
        fixture
            .store
            .record(CoreRecord::InitialPrompt)
            .path()
            .exists(),
        initial
    );
}

#[test]
#[cfg(windows)]
fn input_ack_initial_console_success_without_pi_event_is_uncertain() {
    delivery_without_pi_event(true);
}

#[test]
#[cfg(windows)]
fn input_ack_followup_console_success_without_pi_event_is_uncertain() {
    delivery_without_pi_event(false);
}

#[test]
fn input_ack_capability_survives_two_followups_and_rollback() {
    // The 0.4.51 extension (schema 2) and the current one (schema 3) both declare the
    // capability; carry-forward keeps it and keeps the schema each wrote.
    for schema in [2, 3] {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::open_unchecked(directory.path());
        let pending = super::test_support::claim_pending_turn(directory.path());
        store
            .private(STARTUP_READY_FILE)
            .write_json(&serde_json::json!({
                "schema": schema, "claim_token": pending.claim_token, "session_id": "pi-input",
                "input_ack_schema": 1,
            }))
            .unwrap();
        for _ in 0..2 {
            store.record(CoreRecord::TurnClaim).remove().unwrap();
            let next = session_turn::claim(&store, &[]).unwrap();
            let token = next.token().to_owned();
            next.retain();
            install_pending_turn(directory.path(), &token).unwrap();
            cancel_pending_turn(directory.path(), &token).unwrap();
            let ready: serde_json::Value = store.private(STARTUP_READY_FILE).json().unwrap();
            assert_eq!(
                ready["input_ack_schema"], 1,
                "carry-forward must retain the extension's declared capability"
            );
            assert_eq!(ready["schema"], schema);
            assert_eq!(ready["claim_token"], token);
            assert_eq!(ready["session_id"], "pi-input");
        }
    }
}

#[test]
fn input_ack_custom_event_clears_old_result_and_usage_correlation() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    fs::write(root.join("extension.js"), bridge_extension()).unwrap();
    fs::write(root.join("test.mjs"), include_str!("../pi_custom_test.mjs")).unwrap();
    let mut inputs = Vec::new();
    for _ in 0..2 {
        let store = Store::open_unchecked(root);
        store.record(CoreRecord::TurnClaim).remove().unwrap();
        update_status(root, SessionState::Working, None, None).unwrap();
        let pending = super::test_support::claim_pending_turn(root);
        inputs.push(serde_json::json!({
            "pending": fs::read_to_string(store.private(PENDING_TURN_FILE).path()).unwrap(),
            "token": pending.claim_token,
            "prompt": correlated_prompt("synthetic input", &pending),
        }));
    }
    Store::open_unchecked(root)
        .private("inputs.json")
        .write_json(&inputs)
        .unwrap();
    let output = std::process::Command::new("node")
        .arg(root.join("test.mjs"))
        .arg(root)
        .output()
        .expect("Node on PATH is required to execute the Pi extension tests");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// Runs the input harness with `extension` over one working session per case, each with two
/// real Claims whose pending turns bind the frame the current Windows writer prepares, and
/// returns the harness inputs. `mode` selects the harness's handling of an older extension.
fn run_input_harness(
    root: &Path,
    extension: &str,
    cases: &[&str],
    mode: Option<&str>,
) -> serde_json::Map<String, serde_json::Value> {
    fs::write(root.join("extension.mjs"), extension).unwrap();
    fs::write(root.join("test.mjs"), include_str!("../pi_input_test.mjs")).unwrap();
    let mut inputs = serde_json::Map::new();
    for name in cases {
        let path = root.join(name);
        fs::create_dir(&path).unwrap();
        fs::create_dir(path.join("events")).unwrap();
        let store = Store::open_unchecked(&path);
        update_status(&path, SessionState::Working, None, None).unwrap();
        let surface = serde_json::from_value(
            serde_json::json!({"terminal":"windows-console", "session_id":"surface"}),
        )
        .unwrap();
        let mut records = Vec::new();
        for _ in 0..2 {
            store.record(CoreRecord::TurnClaim).remove().unwrap();
            let pending = super::test_support::claim_pending_turn(&path);
            let mut turn =
                super::super::transport_test_context(&path, &surface, delivery::TurnKind::Initial);
            turn.claim_token = &pending.claim_token;
            turn.prompt = "synthetic 한글 😀\t\n\\t\\n\"request\"";
            let prompt = input::prepare_windows(&turn, true).unwrap();
            records.push(serde_json::json!({
                "token": pending.claim_token, "marker": pending.marker, "prompt": prompt,
                "pending": fs::read_to_string(store.private(PENDING_TURN_FILE).path()).unwrap(),
                "claim": fs::read_to_string(store.record(CoreRecord::TurnClaim).path()).unwrap(),
            }));
        }
        inputs.insert((*name).to_owned(), serde_json::json!(records));
    }
    Store::open_unchecked(root)
        .private("inputs.json")
        .write_json(&inputs)
        .unwrap();
    let mut command = std::process::Command::new("node");
    command.arg(root.join("test.mjs")).arg(root);
    if let Some(mode) = mode {
        command.arg(mode);
    }
    let output = command
        .output()
        .expect("Node on PATH is required to execute the Pi extension tests");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    inputs
}

// The extension shipped with 0.4.51 stays in a session launched by it. On native Windows
// that extension must still acknowledge the frame the current writer prepares, and the
// current reader must accept its receipt and its startup capability.
#[test]
fn input_ack_schema_two_extension_acknowledges_the_current_writers_frame() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let inputs = run_input_harness(
        root,
        include_str!("../pi_extension_schema2_fixture.js"),
        &["exact"],
        Some("schema2"),
    );
    let path = root.join("exact");
    let record = &inputs["exact"][0];
    let token = record["token"].as_str().unwrap();
    let fingerprint = input::Fingerprint::of(record["prompt"].as_str().unwrap());
    assert!(input::read_accepted(&path, token, &fingerprint).unwrap());
    let ready =
        match super::startup_ready::read(&crate::native::session::Reader::open_unchecked(&path)) {
            super::startup_ready::StartupReadiness::Present(ready) => ready,
            other => panic!("startup record is not usable: {other:?}"),
        };
    assert_eq!(ready.schema, 2);
    assert_eq!(ready.input_ack_schema, Some(1));
    assert!(ready.acknowledges_windows_input_for(token));
}

#[test]
fn input_ack_shipping_extension_round_trips_real_pending_records() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let cases = [
        "shipping",
        "exact",
        "legacy",
        "repeat",
        "retry",
        "manual",
        "marker",
        "altered",
        "other_claim",
        "images",
        "invalid_images",
        "custom",
        "missing",
        "unknown",
        "replaced",
        "retired",
        "retired_after_read",
        "publication_failure",
        "write_failure",
        "post_rename_failure",
        "conversation",
        "bad_binding",
        "large_pending",
        "undelivered",
        "macos",
    ];
    let inputs = run_input_harness(root, bridge_extension(), &cases, None);
    let outputs: Vec<serde_json::Value> = Store::open_unchecked(root)
        .private("outputs.json")
        .json()
        .unwrap();
    for case in outputs {
        let name = case["name"].as_str().unwrap();
        let path = root.join(name);
        let records = inputs[name].as_array().unwrap();
        for (record, accepted) in records.iter().zip(case["receipts"].as_array().unwrap()) {
            let token = record["token"].as_str().unwrap();
            let fingerprint = input::Fingerprint::of(record["prompt"].as_str().unwrap());
            assert_eq!(
                input::read_accepted(&path, token, &fingerprint).unwrap(),
                accepted.as_bool().unwrap(),
                "{name}"
            );
        }
        let ready: StartupReady = Store::open_unchecked(&path)
            .private(STARTUP_READY_FILE)
            .json()
            .unwrap();
        let expected = if name == "macos" || (name == "shipping" && !cfg!(windows)) {
            None
        } else {
            Some(1)
        };
        assert_eq!(ready.input_ack_schema, expected);
    }
}

#[cfg(windows)]
fn deliver_pi(
    fixture: &delivery::test_support::Fixture,
    claim: session_turn::Claim,
    initial: bool,
    scenario: &mut InputScenario,
) -> Result<delivery::Delivered> {
    let mut gate = |_| Ok(());
    let deadline = scenario.deadline;
    let transport: Box<dyn Transport + '_> = if initial {
        Box::new(PiInitialPaste {
            input: RefCell::new(scenario),
        })
    } else {
        Box::new(PiPaste {
            input: RefCell::new(scenario),
        })
    };
    delivery::deliver_with(
        claim,
        if initial {
            delivery::Turn::Initial { gate: &mut gate }
        } else {
            delivery::Turn::FollowUp {
                prompt: "synthetic request",
            }
        },
        delivery::DeliveryContext {
            deadline,
            ..fixture.context()
        },
        transport.as_ref(),
        &fixture.checks,
    )
}

#[cfg(windows)]
fn write_ready(store: &Store, token: &str, schema: u32, capability: Option<u32>) {
    store
        .private(STARTUP_READY_FILE)
        .write_json(&StartupReady {
            schema,
            claim_token: token.into(),
            session_id: "pi-input".into(),
            input_ack_schema: capability,
        })
        .unwrap();
}

#[cfg(windows)]
fn receipt_value(token: &str, prompt: &str) -> serde_json::Value {
    use sha2::{Digest, Sha256};
    serde_json::json!({ "schema":1, "signal":"agent_start", "claim_token":token,
        "prompt_sha256": format!("{:x}", Sha256::digest(prompt.as_bytes())),
        "prompt_utf8_bytes":prompt.len(), "session_id":"pi-input" })
}

#[cfg(windows)]
fn publish_receipt(directory: &Path, token: &str, prompt: &str) {
    Store::open_unchecked(directory)
        .private(&format!("pi-input-accepted-{token}.json"))
        .write_json(&receipt_value(token, prompt))
        .unwrap();
}

#[test]
#[cfg(windows)]
fn initial_transport_rechecks_startup_before_input_receipt_delivery() {
    let fixture = delivery::test_support::Fixture::new();
    let claim = fixture.claim(true);
    let token = claim.token().to_owned();
    install_pending_turn(fixture.store.directory(), &token).unwrap();
    write_ready(&fixture.store, &token, 2, Some(1));
    let directory = fixture.store.directory().to_owned();
    // Preparation succeeds, then its startup correlation disappears before the
    // actual PiInitialPaste::send. The input capability alone must not skip the
    // initial readiness gate, even though the core Claim and startup receipt match.
    *fixture.checks.before_begin.borrow_mut() = Some(Box::new(move || {
        Store::open_unchecked(&directory)
            .private(PENDING_TURN_FILE)
            .remove()
            .unwrap();
    }));
    let mut scenario = InputScenario::new(|_| panic!("initial readiness was bypassed"));
    let error = deliver_pi(&fixture, claim, true, &mut scenario).unwrap_err();
    assert!(format!("{error:#}").contains("Pi initial turn is missing"));
    assert_eq!(scenario.sends, 0);
    assert_eq!(scenario.reads, 0);
    assert!(
        session_turn::current_claim_token(&fixture.store)
            .unwrap()
            .is_none()
    );
}

#[test]
#[cfg(windows)]
fn input_ack_legacy_or_unknown_capability_refuses_both_transports_before_input() {
    for initial in [true, false] {
        // An absent record holds the initial paste at its startup gate instead.
        let records: &[Option<(u32, Option<u32>)>] = if initial {
            &[
                Some((1, None)),
                Some((2, None)),
                Some((2, Some(2))),
                Some((3, None)),
                Some((3, Some(2))),
            ]
        } else {
            &[
                Some((1, None)),
                Some((2, None)),
                Some((2, Some(2))),
                Some((3, None)),
                Some((3, Some(2))),
                None,
            ]
        };
        for record in records {
            let fixture = delivery::test_support::Fixture::new();
            let claim = fixture.claim(initial);
            let token = claim.token().to_owned();
            install_pending_turn(fixture.store.directory(), &token).unwrap();
            if let Some((schema, capability)) = record {
                write_ready(&fixture.store, &token, *schema, *capability);
            }
            // inspect's follow-up observation refuses from the same record, with the
            // preflight's own text as the innermost cause of the delivery error.
            let observed = super::windows_follow_up_static(&fixture.store);
            let mut scenario = InputScenario::new(|_| Ok(()));
            let error = deliver_pi(&fixture, claim, initial, &mut scenario).unwrap_err();
            assert!(format!("{error:#}").contains("start a new TAB session"));
            match observed {
                crate::native::provider::FollowUpStatic::Refused { reason, detail } => {
                    assert_eq!(reason, "pi_input_ack_unsupported");
                    assert!(format!("{error:#}").ends_with(&detail), "{error:#}");
                }
                other => panic!("{record:?} was observed as {other:?}"),
            }
            assert_eq!(scenario.sends, 0);
            assert!(
                session_turn::current_claim_token(&fixture.store)
                    .unwrap()
                    .is_none()
            );
        }
    }
}

#[test]
#[cfg(windows)]
fn input_ack_proven_prewrite_refusal_rolls_back_without_waiting() {
    // Both schemas that declare the capability pass the preflight to the one console attempt.
    for (initial, schema) in [(true, 2), (false, 2), (true, 3), (false, 3)] {
        let fixture = delivery::test_support::Fixture::new();
        // The schema 3 extension is the one this version installs, which its launch records.
        if schema == 3 {
            super::test_support::launched_with_this_extension(fixture.store.directory());
        }
        let claim = fixture.claim(initial);
        let token = claim.token().to_owned();
        install_pending_turn(fixture.store.directory(), &token).unwrap();
        write_ready(&fixture.store, &token, schema, Some(1));
        let mut scenario = InputScenario::new(|_| {
            Err(terminal::TerminalSendFailure::not_sent(anyhow::anyhow!(
                "prewrite refusal"
            )))
        });
        let error = deliver_pi(&fixture, claim, initial, &mut scenario).unwrap_err();
        assert!(format!("{error:#}").contains("prewrite refusal"));
        assert_eq!(scenario.sends, 1);
        assert_eq!(scenario.reads, 0);
        assert_eq!(scenario.clock.slept, Duration::ZERO);
        assert!(
            session_turn::current_claim_token(&fixture.store)
                .unwrap()
                .is_none()
        );
        // The refusal settles through the release every Claim takes. A follow-up's
        // rollback has already removed its pending turn. An initial turn's is retired
        // with the Claim in a session this version launched (schema 3) and kept in a
        // session of the 0.4.51 extension (schema 2), which has no launch record and
        // whose records keep their old lifecycle.
        assert_eq!(
            fixture.store.private(PENDING_TURN_FILE).path().exists(),
            initial && schema == 2,
            "initial={initial} schema={schema}"
        );
    }
}

#[test]
#[cfg(windows)]
fn input_ack_fast_completion_and_next_claim_preserve_the_first_senders_receipt() {
    for initial in [true, false] {
        let fixture = delivery::test_support::Fixture::new();
        let claim = fixture.claim(initial);
        let token = claim.token().to_owned();
        install_pending_turn(fixture.store.directory(), &token).unwrap();
        write_ready(&fixture.store, &token, 2, Some(1));
        let directory = fixture.store.directory().to_owned();
        let first = token.clone();
        let mut scenario = InputScenario::new(move |path| {
            let prompt = fs::read_to_string(path).unwrap();
            publish_receipt(&directory, &first, &prompt);
            let store = Store::open_unchecked(&directory);
            session_turn::Report::for_claim(&store, FirstPartyCli::Pi, Some(&first))
                .complete("done", None, None)
                .unwrap();
            let next = session_turn::claim_ready(&store, "session-test", &[])
                .unwrap()
                .0;
            let surface = serde_json::from_value(
                serde_json::json!({"terminal":"windows-console", "session_id":"surface"}),
            )
            .unwrap();
            let mut turn = super::super::transport_test_context(
                &directory,
                &surface,
                delivery::TurnKind::FollowUp,
            );
            turn.claim_token = next.token();
            input::prepare_windows(&turn, false).unwrap();
            next.retain();
            Ok(())
        });
        deliver_pi(&fixture, claim, initial, &mut scenario).unwrap();
        assert_eq!(scenario.sends, 1);
        assert_eq!(scenario.reads, 1);
        let next = session_turn::current_claim_token(&fixture.store)
            .unwrap()
            .unwrap();
        assert_ne!(next, token);
        assert_eq!(
            read_pending_turn(fixture.store.directory())
                .unwrap()
                .unwrap()
                .claim_token,
            next
        );
        assert!(fixture.store.status().unwrap().error.is_none());
        assert_eq!(fixture.store.status().unwrap().state, SessionState::Claimed);
        assert_eq!(
            crate::native::session::primitives::event_paths(fixture.store.directory())
                .unwrap()
                .len(),
            1
        );
        cancel_pending_turn(fixture.store.directory(), &token).unwrap();
        assert_eq!(
            read_pending_turn(fixture.store.directory())
                .unwrap()
                .unwrap()
                .claim_token,
            next
        );
        assert!(install_pending_turn(fixture.store.directory(), &token).is_err());
        assert!(
            fixture
                .store
                .private(&format!("pi-input-accepted-{token}.json"))
                .path()
                .exists()
        );
    }
}

#[test]
#[cfg(windows)]
fn input_ack_close_rechecks_the_receipt_once_before_reporting_uncertainty() {
    for late_receipt in [false, true] {
        let fixture = delivery::test_support::Fixture::new();
        let claim = fixture.claim(false);
        let token = claim.token().to_owned();
        write_ready(&fixture.store, &token, 2, Some(1));
        let directory = fixture.store.directory().to_owned();
        let closed_directory = directory.clone();
        let receipt_directory = directory.clone();
        let receipt_token = token.clone();
        let mut scenario = InputScenario::new(move |_| {
            update_status(&closed_directory, SessionState::Closed, None, None).unwrap();
            Ok(())
        });
        scenario.current = Some(Box::new(move |turn| {
            let observation = input::current(turn);
            if observation.is_err() && late_receipt {
                let pending = read_pending_turn(&receipt_directory).unwrap().unwrap();
                let prompt =
                    terminal_correlated_prompt("synthetic request", &pending, true).unwrap();
                publish_receipt(&receipt_directory, &receipt_token, &prompt);
            }
            observation
        }));
        let result = deliver_pi(&fixture, claim, false, &mut scenario);
        assert_eq!(result.is_ok(), late_receipt);
        assert_eq!(
            scenario.reads, 2,
            "read once before observing close and once after"
        );
        assert_eq!(scenario.sends, 1);
        assert_eq!(fixture.store.status().unwrap().state, SessionState::Closed);
    }
}

#[test]
#[cfg(windows)]
fn input_ack_invalid_receipts_are_uncertain_and_never_roll_back_dispatched_input() {
    for kind in [
        "wrong_digest",
        "wrong_claim",
        "wrong_length",
        "wrong_signal",
        "wrong_schema",
        "unknown_field",
        "bad_id",
        "bad_id_type",
        "bad_length_type",
        "json",
        "utf8",
        "oversized",
        "directory",
        "uncertain_write",
    ] {
        let fixture = delivery::test_support::Fixture::new();
        let claim = fixture.claim(false);
        let token = claim.token().to_owned();
        write_ready(&fixture.store, &token, 2, Some(1));
        let directory = fixture.store.directory().to_owned();
        let receipt_token = token.clone();
        let mut scenario = InputScenario::new(move |path| {
            let prompt = fs::read_to_string(path).unwrap();
            let store = Store::open_unchecked(&directory);
            let record = store.private(&format!("pi-input-accepted-{receipt_token}.json"));
            let mut value = receipt_value(&receipt_token, &prompt);
            match kind {
                "wrong_digest" => value["prompt_sha256"] = serde_json::json!("0".repeat(64)),
                "wrong_claim" => value["claim_token"] = serde_json::json!("1-2-3"),
                "wrong_length" => value["prompt_utf8_bytes"] = serde_json::json!(1),
                "wrong_signal" => value["signal"] = serde_json::json!("before_agent_start"),
                "wrong_schema" => value["schema"] = serde_json::json!(2),
                "unknown_field" => value["extra"] = serde_json::json!(true),
                "bad_id" => value["session_id"] = serde_json::json!("pi\n"),
                "bad_id_type" => value["session_id"] = serde_json::json!(7),
                "bad_length_type" => value["prompt_utf8_bytes"] = serde_json::json!("100"),
                "json" => {
                    record.write_private(b"{").unwrap();
                    return Ok(());
                }
                "utf8" => {
                    record.write_private(&[0xff]).unwrap();
                    return Ok(());
                }
                "oversized" => {
                    record.write_private(&[b' '; 4097]).unwrap();
                    return Ok(());
                }
                "directory" => {
                    fs::create_dir(record.path()).unwrap();
                    return Ok(());
                }
                _ => {}
            }
            record.write_json(&value).unwrap();
            if kind == "uncertain_write" {
                Err(terminal::TerminalSendFailure::delivery_uncertain(
                    anyhow::anyhow!("write outcome unknown"),
                ))
            } else {
                Ok(())
            }
        });
        let outcome = deliver_pi(&fixture, claim, false, &mut scenario);
        assert_eq!(outcome.is_ok(), kind == "uncertain_write", "{kind}");
        assert_eq!(scenario.sends, 1);
        assert_eq!(
            session_turn::current_claim_token(&fixture.store)
                .unwrap()
                .as_deref(),
            Some(token.as_str())
        );
        assert!(
            read_pending_turn(fixture.store.directory())
                .unwrap()
                .is_some()
        );
        assert_eq!(fixture.store.status().unwrap().state, SessionState::Working);
        assert!(
            crate::native::session::primitives::event_paths(fixture.store.directory())
                .unwrap()
                .is_empty()
        );
    }
}

#[test]
#[cfg(windows)]
fn input_ack_receipt_observed_after_the_original_deadline_cannot_report_sent() {
    let fixture = delivery::test_support::Fixture::new();
    let claim = fixture.claim(false);
    let token = claim.token().to_owned();
    write_ready(&fixture.store, &token, 2, Some(1));
    let directory = fixture.store.directory().to_owned();
    let expected = terminal_correlated_prompt(
        "synthetic request",
        &PendingPiTurn::new(&token).unwrap(),
        true,
    )
    .unwrap();
    let receipt_token = token.clone();
    let mut scenario = InputScenario::new(move |path| {
        let frame = fs::read_to_string(path).unwrap();
        assert_eq!(frame, expected);
        publish_receipt(&directory, &receipt_token, &frame);
        Ok(())
    });
    let now = scenario.clock.shared();
    let deadline = scenario.deadline;
    scenario.receipt = Some(Box::new(move |turn, fingerprint| {
        let receipt = input::read_accepted(turn.directory, turn.claim_token, fingerprint);
        now.set(deadline + Duration::from_millis(1));
        receipt
    }));
    let result = deliver_pi(&fixture, claim, false, &mut scenario);
    assert_eq!(
        scenario.sends, 1,
        "the late-receipt path requires console dispatch"
    );
    assert_eq!(
        scenario.reads, 1,
        "the matching receipt crosses the deadline while read"
    );
    assert!(
        result.is_err(),
        "a receipt observed after the original deadline cannot be Sent"
    );
    assert_eq!(
        session_turn::current_claim_token(&fixture.store)
            .unwrap()
            .as_deref(),
        Some(token.as_str())
    );
    let pending = read_pending_turn(fixture.store.directory())
        .unwrap()
        .unwrap();
    assert_eq!(pending.claim_token, token);
    assert!(
        input::read_accepted(
            fixture.store.directory(),
            &token,
            pending.windows_input.as_ref().unwrap(),
        )
        .unwrap()
    );
    let status = fixture.store.status().unwrap();
    assert_eq!(status.state, SessionState::Working);
    let error = status.error.unwrap();
    assert!(
        error.contains("Pi input submission is uncertain"),
        "{error}"
    );
    assert!(error.contains("deadline"), "{error}");
}

#[test]
fn input_claim_pi_withholds_surface_handoff_after_replacement() {
    struct RecordingInput<'a> {
        writes: &'a std::cell::Cell<usize>,
        #[cfg(windows)]
        clock: crate::native::clock::FakeClock,
    }
    impl input::Runtime for RecordingInput<'_> {
        #[cfg(windows)]
        fn clock(&mut self) -> &mut dyn crate::native::clock::Clock {
            &mut self.clock
        }
        #[cfg(windows)]
        fn accepted(&mut self, _: &TurnContext<'_>, _: &input::Fingerprint) -> Result<bool> {
            panic!("a refused input has no receipt to check")
        }
        #[cfg(windows)]
        fn current(&mut self, turn: &TurnContext<'_>) -> Result<()> {
            input::Runtime::current(&mut input::Console::default(), turn)
        }
        fn send(&mut self, _: &TurnContext<'_>, _: &Path) -> terminal::TerminalSendResult {
            self.writes.set(self.writes.get() + 1);
            Err(terminal::TerminalSendFailure::not_sent(anyhow::anyhow!(
                "the preflight let the frame reach the Surface"
            )))
        }
    }

    let native = if cfg!(windows) {
        ("windows-console", "surface")
    } else {
        ("tmux", "pane")
    };
    for (kind, surface_id) in [("herdr", "t7"), native] {
        for initial in [false, true] {
            let directory = tempfile::tempdir().unwrap();
            let pending = super::test_support::claim_pending_turn(directory.path());
            let store = Store::open_unchecked(directory.path());
            super::test_support::stored_state(directory.path(), &SessionState::Working);
            let surface = serde_json::from_value(serde_json::json!({
                "terminal": kind, "session_id": surface_id,
            }))
            .unwrap();
            let mut turn = super::super::transport_test_context(
                directory.path(),
                &surface,
                if initial {
                    delivery::TurnKind::Initial
                } else {
                    delivery::TurnKind::FollowUp
                },
            );
            turn.claim_token = &pending.claim_token;
            #[cfg(windows)]
            write_ready(&store, turn.claim_token, 3, Some(1));
            let writes = std::cell::Cell::new(0);
            let input = RefCell::new(RecordingInput {
                writes: &writes,
                #[cfg(windows)]
                clock: crate::native::clock::FakeClock::new(std::time::Instant::now()),
            });
            let transport: Box<dyn Transport + '_> = if initial {
                Box::new(PiInitialPaste { input })
            } else {
                Box::new(PiPaste { input })
            };
            let prepared = transport.prepare(&turn).unwrap();
            let path = directory.path().join("prompt.txt");
            fs::write(&path, &prepared.prompt).unwrap();
            let record = store.record(CoreRecord::TurnClaim);
            record.remove().unwrap();
            record.write_private(b"successor").unwrap();
            let outcome = transport.send(&turn, &prepared, Some(&path));
            assert_eq!(
                writes.get(),
                0,
                "{kind}, initial={initial}: stale Claim reached the Surface"
            );
            let Outcome::NotSent(error) = outcome else {
                panic!("{outcome:?}")
            };
            let expected = if initial && cfg!(windows) {
                "Pi initial turn is no longer claimed; no initial console input was sent"
            } else {
                "Pi turn claim retired or changed"
            };
            assert_eq!(error.to_string(), expected);
            assert_eq!(fs::read(record.path()).unwrap(), b"successor");
        }
    }
}

#[cfg(windows)]
#[test]
fn round_two_pi_console_send_preserves_the_delivery_claim_through_the_helper() {
    crate::native::console_control::verify_provider_console_send(
        "native::provider::pi::input_tests::round_two_pi_console_send_preserves_the_delivery_claim_through_the_helper",
        FirstPartyCli::Pi,
        crate::native::console_control::ConsoleClaimRace::BeforeWriter,
        |turn, path| input::Runtime::send(&mut input::Console::default(), turn, path),
    );
}

#[test]
fn round_two_pi_preparation_rejects_a_foreign_pending_frame() {
    let directory = tempfile::tempdir().unwrap();
    let pending = super::test_support::claim_pending_turn(directory.path());
    let store = Store::open_unchecked(directory.path());
    store
        .private(PENDING_TURN_FILE)
        .write_json(&PendingPiTurn::new("9-8-7").unwrap())
        .unwrap();
    let surface = serde_json::from_value(
        serde_json::json!({"terminal":"windows-console", "session_id":"surface"}),
    )
    .unwrap();
    let mut turn = super::super::transport_test_context(
        directory.path(),
        &surface,
        delivery::TurnKind::Initial,
    );
    turn.claim_token = &pending.claim_token;
    assert!(
        super::terminal_initial_prompt(&turn)
            .unwrap_err()
            .to_string()
            .contains("does not identify")
    );
    assert!(
        input::prepare_windows(&turn, true)
            .unwrap_err()
            .to_string()
            .contains("does not identify")
    );
}

#[test]
fn round_two_pi_posix_handoff_rechecks_close_and_original_claim() {
    struct RefuseSend;
    impl input::Runtime for RefuseSend {
        #[cfg(windows)]
        fn clock(&mut self) -> &mut dyn crate::native::clock::Clock {
            unreachable!()
        }
        #[cfg(windows)]
        fn accepted(&mut self, _: &TurnContext<'_>, _: &input::Fingerprint) -> Result<bool> {
            unreachable!()
        }
        #[cfg(windows)]
        fn current(&mut self, _: &TurnContext<'_>) -> Result<()> {
            unreachable!()
        }
        fn send(&mut self, _: &TurnContext<'_>, _: &Path) -> terminal::TerminalSendResult {
            panic!("stale Pi handoff reached the POSIX Surface")
        }
    }
    for case in ["replaced", "closed", "expired"] {
        let directory = tempfile::tempdir().unwrap();
        let pending = super::test_support::claim_pending_turn(directory.path());
        let store = Store::open_unchecked(directory.path());
        let surface =
            serde_json::from_value(serde_json::json!({"terminal":"herdr", "session_id":"t7"}))
                .unwrap();
        let mut turn = super::super::transport_test_context(
            directory.path(),
            &surface,
            delivery::TurnKind::FollowUp,
        );
        turn.claim_token = &pending.claim_token;
        if case == "closed" {
            let mut status = store.status().unwrap();
            status.state = SessionState::Closed;
            store.write_closed(&status).unwrap();
        } else if case == "replaced" {
            store.record(CoreRecord::TurnClaim).remove().unwrap();
        } else {
            turn.deadline = std::time::Instant::now();
        }
        let failure = input::send_posix(&turn, Path::new("prompt"), &mut RefuseSend).unwrap_err();
        assert!(!failure.delivery_may_have_occurred());
        let reason = match case {
            "closed" => "Pi session ended",
            "expired" => "delivery refused: the input deadline expired",
            _ => "Pi turn claim retired or changed",
        };
        assert_eq!(failure.error().to_string(), reason);
    }
}

#[test]
#[cfg(windows)]
fn round_two_pi_rejects_foreign_capability_even_with_the_current_claim() {
    let fixture = delivery::test_support::Fixture::new();
    let claim = fixture.claim(false);
    install_pending_turn(fixture.store.directory(), claim.token()).unwrap();
    write_ready(&fixture.store, "9-8-7", 3, Some(1));
    let mut scenario = InputScenario::new(|_| panic!("foreign capability authorized input"));
    let mut turn = super::super::transport_test_context(
        fixture.store.directory(),
        &fixture.surface,
        delivery::TurnKind::FollowUp,
    );
    turn.claim_token = claim.token();
    let prepared = Prepared {
        prompt: "prompt".into(),
        correlation_id: None,
    };
    let error =
        input::send_windows(&turn, &prepared, Path::new("unused"), &mut &mut scenario).unwrap_err();
    assert!(format!("{:#}", error.error()).contains("start a new TAB session"));
    assert_eq!(scenario.sends, 0);
}

#[cfg(windows)]
#[test]
fn round_two_pi_initial_transport_forwards_the_claim_to_startup() {
    let fixture = delivery::test_support::Fixture::new();
    let claim = fixture.claim(true);
    install_pending_turn(fixture.store.directory(), claim.token()).unwrap();
    write_ready(&fixture.store, claim.token(), 3, Some(1));
    let mut scenario = InputScenario::new(|_| {
        Err(terminal::TerminalSendFailure::not_sent(anyhow::anyhow!(
            "reached the expected writer"
        )))
    });
    let error = deliver_pi(&fixture, claim, true, &mut scenario).unwrap_err();
    assert!(
        format!("{error:#}").contains("reached the expected writer"),
        "{error:#}"
    );
    assert_eq!(scenario.sends, 1);
}

#[cfg(windows)]
#[test]
fn round_three_pi_windows_herdr_withholds_current_claim_at_deadline() {
    let fixture = delivery::test_support::Fixture::new();
    let claim = fixture.claim(false);
    write_ready(&fixture.store, claim.token(), 3, Some(1));
    let surface =
        serde_json::from_value(serde_json::json!({"terminal":"herdr","session_id":"t7"})).unwrap();
    let mut turn = super::super::transport_test_context(
        fixture.store.directory(),
        &surface,
        delivery::TurnKind::FollowUp,
    );
    turn.claim_token = claim.token();
    let mut scenario = InputScenario::new(|_| panic!("expired Pi input reached Herdr"));
    scenario.current = Some(Box::new(|turn| {
        input::Runtime::current(&mut input::Console::default(), turn)
    }));
    turn.deadline = scenario.deadline;
    scenario.clock.shared().set(turn.deadline);
    let prepared = Prepared {
        prompt: "prompt".into(),
        correlation_id: None,
    };
    let failure =
        input::send_windows(&turn, &prepared, Path::new("unused"), &mut &mut scenario).unwrap_err();
    assert!(!failure.delivery_may_have_occurred());
    assert_eq!(
        failure.error().to_string(),
        "Pi input deadline expired before console input; nothing was sent"
    );
    assert_eq!(scenario.sends, 0);
    assert_eq!(scenario.reads, 0);
}

#[cfg(windows)]
#[test]
fn round_three_pi_startup_uses_the_unextended_delivery_deadline() {
    let fixture = delivery::test_support::Fixture::new();
    let claim = fixture.claim(true);
    install_pending_turn(fixture.store.directory(), claim.token()).unwrap();
    write_ready(&fixture.store, claim.token(), 3, Some(1));
    let mut turn = super::super::transport_test_context(
        fixture.store.directory(),
        &fixture.surface,
        delivery::TurnKind::Initial,
    );
    turn.claim_token = claim.token();
    turn.deadline = std::time::Instant::now();
    let prepared = Prepared {
        prompt: "prompt".into(),
        correlation_id: None,
    };
    let mut runtime = InputScenario::new(|_| panic!("expired startup reached the writer"));
    let failure = super::startup::send_initial_prompt(
        &turn,
        &prepared,
        Path::new("unused"),
        &mut &mut runtime,
    )
    .unwrap_err();
    assert!(!failure.delivery_may_have_occurred());
    assert!(
        failure
            .error()
            .to_string()
            .starts_with("Pi startup has not confirmed"),
        "{failure:?}"
    );
}
