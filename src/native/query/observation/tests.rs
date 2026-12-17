use super::*;
use crate::native::query::test_support::entries;
use crate::native::session::{Reader, Store, turn};
use crate::native::{doctor, session, tests::seed_close_fixture};

fn doctor_records(reader: &Reader) -> (Value, Value) {
    let mut checks = Vec::new();
    let mut observations = json!({});
    let mut clock = crate::native::clock::SystemClock;
    doctor::record_checks(
        reader,
        "session-fault",
        std::time::Instant::now() + std::time::Duration::from_secs(5),
        &mut checks,
        &mut observations,
        &mut crate::native::session::origin::OriginEnvironment::production(&mut clock),
    );
    (serde_json::to_value(checks).unwrap(), observations)
}

fn reason<'a>(checks: &'a Value, id: &str) -> &'a str {
    checks
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["id"] == id)
        .unwrap()["reason_code"]
        .as_str()
        .unwrap()
}

#[test]
fn partial_observation_releases_cancel_lock_before_reading_hold_and_manifest() {
    let fixture = seed_close_fixture(JournaledEventState::Committed);
    let reader = Reader::open_unchecked(&fixture.directory);
    let store = Store::open_unchecked(&fixture.directory);
    store
        .record(CoreRecord::Cancel)
        .write_json(&json!({
            "schema":1, "request_id":"request-exact", "claim_token":"123-456-0", "created_unix_ms":1
        }))
        .unwrap();
    let mut attempts = 0;
    let observed = PartialObservation::read_with_lock(&reader, "session-fault", || {
        attempts += 1;
        let writer = File::open(fixture.directory.join("turn.claim.lock")).unwrap();
        writer.try_lock().unwrap();
        drop(writer);
        if attempts == 2 {
            store
                .record(CoreRecord::Cancel)
                .write_json(&json!({}))
                .unwrap();
            store
                .record(CoreRecord::Hold)
                .write_json(&json!({"held":true, "created_unix_ms":1}))
                .unwrap();
            let mut manifest = reader.manifest().unwrap();
            manifest.title = "after cancel observation".into();
            store
                .record(CoreRecord::Manifest)
                .write_json(&manifest)
                .unwrap();
        }
        reader.lock_shared()
    });
    assert_eq!(attempts, 2);
    assert_eq!(observed.cancel, judgment::Cancel::Recorded(None));
    assert!(matches!(observed.hold, judgment::Hold::Held { .. }));
    assert_eq!(observed.manifest.unwrap().title, "after cancel observation");
    assert!(observed.evidence.owner_judgment.get().is_none());
    assert!(observed.evidence.surface_presence.get().is_none());
    File::open(fixture.directory.join("turn.claim.lock"))
        .unwrap()
        .try_lock()
        .unwrap();
}

#[test]
fn partial_observation_keeps_lock_failures_local_and_tombstone_reads_lazy() {
    for failed_attempt in [1, 2] {
        let fixture = seed_close_fixture(JournaledEventState::Committed);
        let reader = Reader::open_unchecked(&fixture.directory);
        let mut attempts = 0;
        let before = entries(&fixture.directory);
        let observed = PartialObservation::read_with_lock(&reader, "session-fault", || {
            attempts += 1;
            if attempts == failed_attempt {
                bail!("lock attempt {attempts}");
            }
            reader.lock_shared()
        });
        assert_eq!(attempts, 2);
        if failed_attempt == 1 {
            assert_eq!(
                observed.cancel,
                judgment::Cancel::Unreadable("lock attempt 1".into())
            );
            assert_eq!(observed.hold, judgment::Hold::NotHeld);
        } else {
            assert_eq!(observed.cancel, judgment::Cancel::Absent);
            assert_eq!(
                observed.hold,
                judgment::Hold::Unreadable("lock attempt 2".into())
            );
        }
        assert!(!observed.evidence.owner.record.unreadable());
        assert!(!matches!(
            observed.surface,
            judgment::Surface::Unreadable { .. }
        ));
        assert!(observed.manifest.is_some());
        assert_eq!(entries(&fixture.directory), before);
    }
    let fixture = seed_close_fixture(JournaledEventState::Committed);
    let reader = Reader::open_unchecked(&fixture.directory);
    let store = Store::open_unchecked(&fixture.directory);
    store
        .record(CoreRecord::Closed)
        .write_private(b"{")
        .unwrap();
    assert!(
        PartialObservation::read(&reader, "session-fault")
            .evidence
            .close_tombstone
            .is_none()
    );
    store
        .record(CoreRecord::Hold)
        .write_json(&json!({"held":true, "created_unix_ms":1}))
        .unwrap();
    assert!(matches!(
        PartialObservation::read(&reader, "session-fault")
            .evidence
            .close_tombstone,
        Some(Err(_))
    ));
}

#[test]
fn damage_keeps_inspect_and_doctor_failure_scopes() {
    for part in [
        "status",
        "journal",
        "event",
        "resumed_from",
        "receipt",
        "owner",
        "surface",
    ] {
        let fixture = seed_close_fixture(JournaledEventState::Committed);
        let directory = &fixture.directory;
        // Retain the event as an ordinary published result to isolate its decode failure.
        session::turn::recover_pending_completion(directory).unwrap();
        // Keep the original observation fixture: a published result while the provider works.
        session::update_status(directory, SessionState::Claimed, None, None).unwrap();
        session::update_status(directory, SessionState::Working, None, None).unwrap();
        let reader = Reader::open_unchecked(directory);
        let initial = Observation::read(&reader).unwrap();
        let receipt = &initial.records.receipts[0];
        let path = match part {
            "status" => directory.join("status.json"),
            "journal" => directory.join("turn.completion.json"),
            "event" => directory.join("events").join(&receipt.event_file),
            "receipt" => directory
                .join("requests")
                .join(format!("{}.json", receipt.claim_token)),
            "owner" => directory.join("native-session.json"),
            "surface" => directory.join("terminal.json"),
            "resumed_from" => directory.join("manifest.json"),
            _ => unreachable!(),
        };
        if part == "resumed_from" {
            let mut manifest: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
            manifest["resumed_from"] = json!({"session": 42});
            crate::native::session::primitives::write_json_atomic(&path, &manifest).unwrap();
        } else {
            if path.exists() {
                fs::remove_file(&path).unwrap();
            }
            crate::native::session::primitives::write_private(&path, b"{").unwrap();
        }
        let before = entries(directory);
        let (observation, observation_reads) = with_event_read_count(|| Observation::read(&reader));
        let inspect = super::super::inspect_value(&reader, "session-fault");
        let ((checks, observed), doctor_reads) = with_event_read_count(|| doctor_records(&reader));
        if matches!(part, "status" | "journal") {
            assert!(observation.is_err(), "{part}");
            assert!(inspect.is_err(), "{part}");
            assert_eq!(reason(&checks, "session_records"), "records_unreadable");
            for id in ["session_state", "turn", "completion"] {
                assert_eq!(reason(&checks, id), "records_unreadable");
            }
            assert_eq!(observed, json!({}));
            assert_eq!(reason(&checks, "owner"), "owner_unverified");
            assert!(
                checks
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|c| c["id"] == "terminal_record")
            );
        } else {
            let observation = observation.unwrap();
            assert_eq!(reason(&checks, "session_records"), "records_read");
            assert_eq!(observed["stored_state"], "working");
            assert_eq!(observed["active_request_id"], Value::Null);
            assert_eq!(observed["recovery_required"], false);
            match part {
                "event" => {
                    assert_eq!(observation_reads, 0);
                    assert_eq!(doctor_reads, 0);
                    assert!(ResultReference::latest(&observation.records, &reader).is_err());
                    assert!(inspect.is_err());
                }
                "resumed_from" => {
                    assert!(observation.resumed_from.is_err());
                    assert!(inspect.is_err());
                }
                "receipt" => {
                    assert_eq!(observation.records.unreadable_requests, 1);
                    assert_eq!(reason(&checks, "request_index"), "request_index_incomplete");
                    let inspect = inspect.unwrap();
                    assert_eq!(inspect["unreadable_requests"], 1);
                    assert_eq!(inspect["requests"], json!([]));
                    assert_eq!(inspect["latest_result"]["request_state"], "completed");
                }
                "owner" => {
                    assert!(observation.evidence.owner.record.unreadable());
                    assert!(inspect.is_ok());
                    assert_eq!(reason(&checks, "owner"), "owner_unreadable");
                }
                "surface" => {
                    assert!(matches!(
                        observation.evidence.surface,
                        SurfaceRecord::Active(Err(_))
                    ));
                    assert!(inspect.is_ok());
                    assert_eq!(
                        reason(&checks, "terminal_record"),
                        "terminal_record_unreadable"
                    );
                }
                _ => unreachable!(),
            }
        }
        assert_eq!(entries(directory), before, "{part}");
    }
}

#[test]
fn observation_is_read_only_and_releases_its_lock() {
    let fixture = seed_close_fixture(JournaledEventState::Committed);
    let reader = Reader::open_unchecked(&fixture.directory);
    crate::native::session::primitives::write_json_atomic(
        &fixture.directory.join("native-session.json"),
        &json!({"pid":0, "managed_session_id":"session-fault"}),
    )
    .unwrap();
    // The crate-internal snapshot must also retain empty directories.
    let original = entries(&fixture.directory);
    let empty = fixture.directory.join("empty");
    fs::create_dir(&empty).unwrap();
    let with_empty = entries(&fixture.directory);
    assert_ne!(with_empty, original);
    assert!(with_empty.contains(&(empty.clone(), None)));
    fs::remove_dir(&empty).unwrap();
    assert_ne!(entries(&fixture.directory), with_empty);
    assert_eq!(entries(&fixture.directory), original);
    let before = entries(&fixture.directory);
    for owner in [false, true] {
        let observation = Observation::read(&reader).unwrap();
        assert!(observation.evidence.owner_judgment.get().is_none());
        if owner {
            observation.evidence.judge_owner();
            assert!(observation.evidence.owner_judgment.get().unwrap().gone());
        }
        assert!(observation.evidence.surface_presence.get().is_none());
        // Compare bytes before taking the writer lock: Windows refuses to read a file
        // another handle holds exclusively, and the lock file is part of the directory.
        assert_eq!(entries(&fixture.directory), before);
        let writer = File::open(fixture.directory.join("turn.claim.lock")).unwrap();
        writer.try_lock().unwrap();
        drop(writer);
    }
    fs::remove_file(fixture.directory.join("turn.claim.lock")).unwrap();
    let before = entries(&fixture.directory);
    Observation::read(&reader).unwrap();
    assert_eq!(entries(&fixture.directory), before);
}

#[test]
fn unlocked_turn_facts_cannot_guard_later_adapter_reads() {
    // Q8: retained facts cannot detect release or replacement between their read and
    // the adapter's log read. Agy must keep its existing shared lock over both reads.
    for replace in [false, true] {
        let fixture = seed_close_fixture(JournaledEventState::Absent);
        let directory = &fixture.directory;
        fs::remove_file(directory.join("turn.completion.json")).unwrap();
        let reader = Reader::open_unchecked(directory);
        let facts = Observation::read(&reader).unwrap();
        let pending_token = facts.records.claim.clone().unwrap();
        assert_eq!(facts.records.status.state, SessionState::Working);
        assert!(facts.records.status.error.is_none());
        assert!(facts.records.pending.is_none());
        assert!(facts.active_request().is_some());

        // A real lifecycle writer can finish before the adapter examines its evidence.
        session::turn::Report::for_claim(
            &session::Store::open_unchecked(directory),
            agent_bridge::FirstPartyCli::Codex,
            Some(&pending_token),
        )
        .complete("completed", None, None)
        .unwrap();
        if replace {
            turn::claim(&Store::open_unchecked(directory), &[])
                .unwrap()
                .retain();
        }
        assert_eq!(facts.records.claim.as_deref(), Some(pending_token.as_str()));
        let current = observe_snapshot(&reader).unwrap();
        assert_ne!(current.claim.as_deref(), Some(pending_token.as_str()));
        // The existing adapter therefore takes its None path for the old pending token.
        // While it reads the pending record, log and transcript, a writer cannot pass.
        let writer = File::open(directory.join("turn.claim.lock")).unwrap();
        assert!(matches!(
            writer.try_lock(),
            Err(std::fs::TryLockError::WouldBlock)
        ));
        drop(current);
        writer.try_lock().unwrap();
    }
}

#[test]
fn inspect_rejects_provenance_before_reading_latest_event() {
    let fixture = seed_close_fixture(JournaledEventState::Committed);
    let directory = &fixture.directory;
    session::turn::recover_pending_completion(directory).unwrap();
    let reader = Reader::open_unchecked(directory);
    let event_path = reader.events().unwrap().remove(0);
    fs::write(&event_path, b"{").unwrap();
    let manifest_path = directory.join("manifest.json");
    let mut manifest: Value = serde_json::from_slice(&fs::read(&manifest_path).unwrap()).unwrap();
    manifest["resumed_from"] = json!({"session": 42});
    crate::native::session::primitives::write_json_atomic(&manifest_path, &manifest).unwrap();
    let expected_error = format!("{:#}", read_resumed_from(directory).unwrap_err());
    let (inspect, reads) =
        with_event_read_count(|| super::super::inspect_value(&reader, "session-fault"));
    assert_eq!(format!("{:#}", inspect.unwrap_err()), expected_error);
    assert_eq!(reads, 0);

    manifest.as_object_mut().unwrap().remove("resumed_from");
    crate::native::session::primitives::write_json_atomic(&manifest_path, &manifest).unwrap();
    let (inspect, reads) =
        with_event_read_count(|| super::super::inspect_value(&reader, "session-fault"));
    assert!(inspect.is_err());
    assert_eq!(reads, 1);
}

#[test]
fn an_active_result_damaged_after_publication_is_an_unreadable_active_state() {
    let fixture = seed_close_fixture(JournaledEventState::Committed);
    let reader = Reader::open_unchecked(&fixture.directory);
    let event_path = reader.events().unwrap().remove(0);
    // Damage the active event after its publication comparison, while retaining the
    // claim and valid journal. This isolates the active Request's decode error from the
    // turn judgment, which still sees the claim.
    let damaged = event_path.clone();
    with_snapshot_hook(
        move |_| fs::write(&damaged, b"{").unwrap(),
        || {
            let observation = Observation::read(&reader).unwrap();
            assert!(observation.records.claim.is_some());
            assert!(
                observation
                    .judgments
                    .active_state
                    .as_ref()
                    .unwrap()
                    .is_err()
            );
            assert_eq!(observation.judgments.turn, judgment::Turn::TurnInProgress);
            assert!(!observation.judgments.claim_without_receipt);
        },
    );
}

#[test]
fn each_damaged_auxiliary_record_is_its_unreadable_part() {
    use judgment::UnreadablePart;
    for (part, expected) in [
        ("owner", UnreadablePart::Owner),
        ("surface", UnreadablePart::SurfaceRecord),
        ("tombstone", UnreadablePart::UnconsumedCloseTombstone),
        ("hold", UnreadablePart::Hold),
        ("resumed_from", UnreadablePart::ResumedFrom),
        ("receipt", UnreadablePart::RequestIndex),
        ("request_index", UnreadablePart::RequestIndex),
    ] {
        let fixture = seed_close_fixture(JournaledEventState::Committed);
        let directory = &fixture.directory;
        session::turn::recover_pending_completion(directory).unwrap();
        session::update_status(directory, SessionState::Claimed, None, None).unwrap();
        session::update_status(directory, SessionState::Working, None, None).unwrap();
        let reader = Reader::open_unchecked(directory);
        let observation = Observation::read(&reader).unwrap();
        assert!(observation.judgments.unreadable.is_empty(), "{part}");
        let receipt = &observation.records.receipts[0];
        let path = match part {
            "owner" => directory.join("native-session.json"),
            "surface" => directory.join("terminal.json"),
            "tombstone" => directory.join("terminal.closed.json"),
            "hold" => directory.join("hold.json"),
            "resumed_from" => directory.join("manifest.json"),
            "receipt" => directory
                .join("requests")
                .join(format!("{}.json", receipt.claim_token)),
            "request_index" => directory.join("requests"),
            _ => unreachable!(),
        };
        match part {
            "resumed_from" => {
                let mut manifest: Value =
                    serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
                manifest["resumed_from"] = json!({"session": 42});
                crate::native::session::primitives::write_json_atomic(&path, &manifest).unwrap();
            }
            "tombstone" => crate::native::session::primitives::write_json_atomic(
                &path,
                &json!({"terminal": "iterm"}),
            )
            .unwrap(),
            _ => {
                if path.is_dir() {
                    fs::remove_dir_all(&path).unwrap();
                } else if path.exists() {
                    fs::remove_file(&path).unwrap();
                }
                crate::native::session::primitives::write_private(&path, b"{").unwrap();
            }
        }
        let observation = Observation::read(&reader).unwrap();
        assert_eq!(observation.judgments.unreadable, vec![expected], "{part}");
        assert_eq!(observation.records.status.state, SessionState::Working);
        if part == "tombstone" {
            assert_eq!(
                observation.judgments.surface,
                judgment::Surface::Closed { consumed: false }
            );
        }
    }
}

#[test]
fn surface_presence_is_judged_once_per_observation() {
    let fixture = seed_close_fixture(JournaledEventState::Committed);
    crate::native::session::primitives::write_json_atomic(
        &fixture.directory.join("terminal.json"),
        &json!({"terminal": "herdr", "session_id": "surface-1", "managed_session_id": "session-fault"}),
    )
    .unwrap();
    let reader = Reader::open_unchecked(&fixture.directory);
    let observation = Observation::read(&reader).unwrap();
    assert!(observation.evidence.surface_presence.get().is_none());
    let calls = std::cell::Cell::new(0);
    let probe = |directory: &Path, handle: &terminal::TerminalSession, budget: Duration| {
        calls.set(calls.get() + 1);
        assert_eq!(directory, fixture.directory.as_path());
        assert_eq!(handle.id, "surface-1");
        assert!(budget <= Duration::from_secs(2));
        Ok(false)
    };
    let deadline = Instant::now() + Duration::from_secs(5);
    for _ in 0..3 {
        let presence = observation
            .evidence
            .judge_surface_presence_with(&reader, deadline, &probe);
        assert_eq!(*presence, judgment::SurfacePresence::Missing);
    }
    assert_eq!(calls.get(), 1);
    // The memoized judgment is the one every renderer of this Observation reads.
    assert_eq!(
        *observation
            .evidence
            .judge_surface_presence(&reader, deadline),
        judgment::SurfacePresence::Missing
    );
    assert_eq!(calls.get(), 1);
    // Without a bound active handle the probe is never asked (D18: the current read).
    let unbound = Observation::read(&reader).unwrap();
    fs::remove_file(fixture.directory.join("terminal.json")).unwrap();
    let presence = unbound
        .evidence
        .judge_surface_presence_with(&reader, deadline, &|_, _, _| panic!("no handle to probe"));
    assert_eq!(
        *presence,
        judgment::SurfacePresence::Unverified("no active terminal handle is recorded".into())
    );
    let expired = Observation::read(&reader).unwrap();
    crate::native::session::primitives::write_json_atomic(
        &fixture.directory.join("terminal.json"),
        &json!({"terminal": "herdr", "session_id": "surface-1", "managed_session_id": "session-fault"}),
    )
    .unwrap();
    let presence =
        expired
            .evidence
            .judge_surface_presence_with(&reader, Instant::now(), &|_, _, _| {
                panic!("no budget to probe")
            });
    assert_eq!(
        *presence,
        judgment::SurfacePresence::Unverified("diagnostic probe deadline exhausted".into())
    );
}

#[test]
fn inspect_holds_the_lifecycle_lock_through_its_historical_elapsed_reads() {
    let fixture = seed_close_fixture(JournaledEventState::Committed);
    let directory = &fixture.directory;
    // Two historical requests beside the active one.
    for (claim, event) in [("1-1-1", "event-000.json"), ("1-1-2", "event-001.json")] {
        crate::native::session::primitives::write_json_atomic(
            &directory.join("events").join(event),
            &json!({"provider":"codex","message":"earlier result","error":null,
                "provider_session_id":null,"turn_id":null,"created_unix_ms":1}),
        )
        .unwrap();
        crate::native::session::primitives::write_json_atomic(
            &directory.join(format!("requests/{claim}.json")),
            &json!({"schema":1,"request_id":format!("request-earlier{}", &claim[4..]),
                "claim_token":claim,"event_file":event,"created_unix_ms":0}),
        )
        .unwrap();
    }
    // A cancel of the first historical request: its event is decoded for the cancel, and
    // the second one only for its elapsed time.
    crate::native::session::primitives::write_json_atomic(
        &directory.join("cancel.json"),
        &json!({"schema":1,"request_id":"request-earlier1","claim_token":"1-1-1",
            "created_unix_ms":0}),
    )
    .unwrap();
    let reader = Reader::open_unchecked(directory);
    let receipts = observe_snapshot(&reader).unwrap().receipts.len();
    assert_eq!(receipts, 3);
    let lock_path = directory.join("turn.claim.lock");
    let held = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen = held.clone();
    let inspect = with_event_read_hook(
        move |path| {
            let writer = File::open(&lock_path).unwrap();
            seen.lock().unwrap().push((
                path.file_name().unwrap().to_owned(),
                matches!(writer.try_lock(), Err(std::fs::TryLockError::WouldBlock)),
            ));
        },
        || super::super::inspect_value(&reader, "session-fault").unwrap(),
    );
    // The active Request's state, the cancel, the latest Result and the elapsed time of
    // each receipt read three distinct events: each is decoded once, under the lock, and
    // the uncancelled historical one last, by the elapsed reads.
    let held = held.lock().unwrap();
    assert!(held.iter().all(|(_, locked)| *locked), "{held:?}");
    let mut names: Vec<_> = held.iter().map(|(name, _)| name.clone()).collect();
    assert_eq!(names.last().unwrap(), "event-001.json");
    names.sort();
    names.dedup();
    assert_eq!((names.len(), held.len()), (receipts, receipts), "{held:?}");
    assert_eq!(inspect["requests"].as_array().unwrap().len(), receipts);
    assert_eq!(inspect["cancel"]["state"], "not_applied");
    File::open(directory.join("turn.claim.lock"))
        .unwrap()
        .try_lock()
        .unwrap();
}

#[test]
fn result_reference_omits_only_the_body_key() {
    let fixture = seed_close_fixture(JournaledEventState::Committed);
    let reader = Reader::open_unchecked(&fixture.directory);
    let observation = Observation::read_locked(&reader).unwrap();
    let mut result = observation
        .records
        .result(&reader, &Selector::Latest)
        .unwrap();
    assert_eq!(
        result.as_object_mut().unwrap().remove("result"),
        Some(json!("late result"))
    );
    let reference = ResultReference::latest(&observation.records, &reader)
        .unwrap()
        .value();
    assert!(reference.get("result").is_none());
    assert_eq!(reference, result);
}

#[test]
fn doctor_reads_the_origin_within_its_own_deadline() {
    use crate::native::session::test_support::{LAUNCH_FILE, REQUESTS_DIRECTORY, TURN_CLAIM_FILE};
    let fixture = seed_close_fixture(JournaledEventState::Committed);
    let directory = &fixture.directory;
    // The initial request names a managed origin, so observing it reads its records.
    let token = fs::read_to_string(directory.join(TURN_CLAIM_FILE)).unwrap();
    let token = token.trim();
    crate::native::session::primitives::write_json_atomic(
        &directory.join(LAUNCH_FILE),
        &json!({"schema": 1, "claim_token": token, "deadline_unix_ms": 1, "phase": "spawned"}),
    )
    .unwrap();
    let receipt_path = directory
        .join(REQUESTS_DIRECTORY)
        .join(format!("{token}.json"));
    let mut receipt: Value = serde_json::from_slice(&fs::read(&receipt_path).unwrap()).unwrap();
    receipt["source"] = json!("session-origin");
    crate::native::session::primitives::write_json_atomic(&receipt_path, &receipt).unwrap();
    // The origin's directory exists, so observing it reads its manifest.
    fs::create_dir(directory.parent().unwrap().join("session-origin")).unwrap();
    let reader = Reader::open_unchecked(directory);
    let run = |deadline| {
        let mut checks = Vec::new();
        let mut observations = json!({});
        let mut clock = crate::native::clock::SystemClock;
        doctor::record_checks(
            &reader,
            "session-fault",
            deadline,
            &mut checks,
            &mut observations,
            &mut crate::native::session::origin::OriginEnvironment::production(&mut clock),
        );
        observations
    };
    // With time left its records are read: it has no manifest.
    let observations = run(std::time::Instant::now() + std::time::Duration::from_secs(5));
    assert_eq!(observations["origin"], "session-origin");
    assert_eq!(
        observations["origin_observation"]["reason"],
        "origin_unreadable"
    );
    // An expired doctor deadline reads nothing of the origin.
    let observations = run(std::time::Instant::now());
    assert_eq!(
        observations["origin_observation"]["reason"],
        "origin_budget_exhausted"
    );
    assert!(observations["origin_observation"]["ended"].is_null());
}

#[test]
fn owner_judgment_is_made_once_per_observation() {
    use crate::native::process_identity::{Attested, ProcessObservation};
    use crate::native::session::owner::ControlAttestation;
    use judgment::tests::attestation;
    let fixture = seed_close_fixture(JournaledEventState::Committed);
    crate::native::session::primitives::write_json_atomic(
        &fixture.directory.join("native-session.json"),
        &json!({"pid": 4242, "managed_session_id": "session-fault"}),
    )
    .unwrap();
    let observation = Observation::read(&Reader::open_unchecked(&fixture.directory)).unwrap();
    let calls = std::cell::Cell::new(0);
    let observers = judgment::Observers {
        attest: &|owner| {
            calls.set(calls.get() + 1);
            assert_eq!(owner.pid, 4242);
            attestation(
                ProcessObservation::Live(Attested::PidOnly),
                ControlAttestation::NotRecorded,
                Some(true),
            )
        },
    };
    for _ in 0..3 {
        let owner = observation.evidence.judge_owner_with(&observers);
        assert_eq!(owner.observation().process_alive, Some(true));
    }
    assert_eq!(calls.get(), 1);
    // The memoized judgment is the one every renderer of this Observation reads.
    assert_eq!(
        observation
            .evidence
            .judge_owner()
            .observation()
            .process_alive,
        Some(true)
    );
    assert_eq!(calls.get(), 1);
}

#[cfg(any(target_os = "macos", target_os = "linux", windows))]
#[test]
fn copied_inspect_and_partial_doctor_keep_the_hidden_active_handle_as_evidence() {
    let fixture = seed_close_fixture(JournaledEventState::Committed);
    let id = "session-fault";
    let store = Store::open_unchecked(&fixture.directory);
    session::turn::recover_pending_completion(&fixture.directory).unwrap();
    let kind = if cfg!(windows) {
        terminal::TerminalKind::Tmux
    } else {
        terminal::TerminalKind::WindowsConsole
    };
    store
        .write_terminal(
            &terminal::TerminalSession::new(kind, "bound".into()).with_binding(Some(id.into())),
        )
        .unwrap();
    store
        .record(CoreRecord::TerminalClosing)
        .write_json(
            &terminal::TerminalSession::new(terminal::TerminalKind::Herdr, "claimed".into())
                .with_binding(Some(id.into())),
        )
        .unwrap();
    store
        .write_owner(&terminal::ownership::NativeSessionOwner {
            pid: std::process::id(),
            managed_session_id: Some(id.into()),
            ..Default::default()
        })
        .unwrap();
    for damaged in [false, true] {
        if damaged {
            std::fs::write(store.record(CoreRecord::Status).path(), "{").unwrap();
        }
        let before = entries(&fixture.directory);
        let (checks, _) = doctor_records(&store);
        let row = checks
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["id"] == "owner")
            .unwrap();
        assert_eq!(row["reason_code"], "owner_unverified");
        assert_eq!(row["evidence"].get("process_alive"), Some(&Value::Null));
        let evidence = PartialObservation::read(&store, id).evidence;
        let owner = evidence.judge_owner_with(&judgment::Observers {
            attest: &|_| panic!("copy consulted local owner"),
        });
        assert_eq!(owner.observation().process_alive, None);

        if !damaged {
            let value = super::super::inspect_value(&store, id).unwrap();
            assert_eq!(value["owner_process_alive"], Value::Null);
            assert_eq!(value["capabilities"]["tell"]["reason"], "surface_closed");
        }
        assert_eq!(entries(&fixture.directory), before);
    }
}

#[cfg(any(target_os = "macos", target_os = "linux", windows))]
#[test]
fn copied_doctor_probe_classifies_the_current_owner_after_the_snapshot() {
    let fixture = seed_close_fixture(JournaledEventState::Committed);
    let store = Store::open_unchecked(&fixture.directory);
    let id = "session-fault";
    store
        .write_terminal(
            &terminal::TerminalSession::new(terminal::TerminalKind::Herdr, "bound".into())
                .with_binding(Some(id.into())),
        )
        .unwrap();
    store.record(CoreRecord::Owner).remove().unwrap();
    let observation = Observation::read(&store).unwrap();
    store
        .write_owner(&session::test_support::copied_owner(id))
        .unwrap();
    let before = entries(&fixture.directory);
    let answer = observation.evidence.judge_surface_presence_with(
        &store,
        Instant::now() + Duration::from_secs(2),
        &|_, _, _| panic!("copy probed local terminal"),
    );
    assert!(matches!(answer, SurfacePresence::Unverified(_)));
    assert_eq!(entries(&fixture.directory), before);
}

#[cfg(any(target_os = "macos", target_os = "linux", windows))]
#[test]
fn a_copied_ready_session_refuses_predicted_and_actual_delivery_on_a_native_kind() {
    let fixture = seed_close_fixture(JournaledEventState::Committed);
    let id = "session-fault";
    let store = Store::open_unchecked(&fixture.directory);
    session::turn::recover_pending_completion(&fixture.directory).unwrap();
    let selected = terminal::TerminalSession::new(terminal::TerminalKind::Herdr, "bound".into())
        .with_binding(Some(id.into()));
    store.write_terminal(&selected).unwrap();
    // The handle from admission remains the same, but the owner for the delivery proof changed.
    store
        .write_owner(&session::test_support::copied_owner(id))
        .unwrap();
    let before = entries(&fixture.directory);
    let inspected = super::super::inspect_value(&store, id).unwrap();
    let refusal = crate::native::delivery::verify_terminal_surface_ownership_until(
        &fixture.directory,
        id,
        &selected,
        Instant::now() + Duration::from_secs(2),
        Duration::from_secs(2),
    )
    .unwrap_err();
    let origin = if cfg!(windows) { "macOS" } else { "Windows" };
    let expected = format!(
        "This session was recorded on {origin}. Its processes and terminal cannot be verified on this system."
    );
    assert_eq!(
        (&inspected["capabilities"]["tell"], refusal.to_string()),
        (
            &json!({"state":"refused","reason":"surface_unsupported","detail":expected}),
            expected
        )
    );
    assert_eq!(
        crate::native::failure_kind::classify(&refusal),
        Some(crate::native::failure_kind::FailureKind::Unsupported)
    );
    assert_eq!(entries(&fixture.directory), before);
}

// inspect offers the attach command of this session's own handle only: not of a handle
// bound to another session, and not of a Copy's.
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
#[test]
fn inspect_offers_an_attach_command_only_for_its_own_handle() {
    let (socket, birth) = if cfg!(windows) {
        (
            r"\\.\pipe\herdr-core-tester-default.sock",
            json!({"host_creation_time": 1}),
        )
    } else if cfg!(target_os = "macos") {
        (
            "/state/herdr-core/default/default.sock",
            json!({"host_start_seconds": 1, "host_start_microseconds": 0}),
        )
    } else {
        (
            "/state/herdr-core/default/default.sock",
            json!({"linux_birth": {"boot_id": "00112233-4455-6677-8899-aabbccddeeff",
                "starttime_ticks": 1}}),
        )
    };
    let id = "session-fault";
    let herdr = |binding: &str| {
        let mut handle = json!({"terminal": "herdr", "session_id": "t7",
            "managed_session_id": binding,
            "herdr_core": {"socket": socket, "core_id": "core-a", "created_ms": 1, "host_pid": 4}});
        for (field, value) in birth.as_object().unwrap() {
            handle["herdr_core"][field] = value.clone();
        }
        handle
    };
    let mut rows = vec![
        ("own handle", herdr(id), false, true),
        (
            "another session's handle",
            herdr("session-other"),
            false,
            false,
        ),
        ("a copy's handle", herdr(id), true, false),
    ];
    // tmux formats a command from the socket alone, so only the binding judgment withholds
    // it for a handle without a pane id.
    if cfg!(target_os = "linux") {
        let tmux = |pane: &str| {
            json!({"terminal": "tmux", "session_id": pane, "managed_session_id": id,
                "tmux_socket": "/state/tmux/default"})
        };
        rows.push(("own tmux handle", tmux("%1"), false, true));
        rows.push(("a tmux handle without a pane id", tmux(""), false, false));
    }
    for (name, handle, copied, offered) in rows {
        let fixture = seed_close_fixture(JournaledEventState::Committed);
        let store = Store::open_unchecked(&fixture.directory);
        crate::native::session::primitives::write_json_atomic(
            &fixture.directory.join("terminal.json"),
            &handle,
        )
        .unwrap();
        let owner = if copied {
            session::test_support::copied_owner(id)
        } else {
            terminal::ownership::NativeSessionOwner {
                pid: std::process::id(),
                managed_session_id: Some(id.into()),
                ..Default::default()
            }
        };
        store.write_owner(&owner).unwrap();
        let value = super::super::inspect_value(&store, id).unwrap();
        assert_eq!(
            value["attach_command"]
                .as_str()
                .is_some_and(|attach| attach.contains(" attach")),
            offered,
            "{name}: {value}"
        );
        assert_eq!(value.get("attach_command").is_some(), offered, "{name}");
    }
}

// status, inspect and the waits render the Observation's one owner Judgment of a copy,
// whatever its Owner record holds: `result --wait` at its timeout while the session is open,
// and `result --wait` and `wait`'s `ended` when the ended session leaves the request
// unresolved. doctor keeps its diagnosis of the record's binding. Every renderer is compared
// before the first mismatch is reported, so one run names each one that differs.
#[cfg(any(windows, target_os = "macos", target_os = "linux"))]
#[test]
fn every_renderer_maps_one_owner_judgment_of_a_copy() {
    use crate::native::terminal::foreign::CopyEvidence;
    use crate::native::terminal::ownership::NativeSessionOwner;
    let id = "session-fault";
    let foreign_kind = if cfg!(windows) {
        terminal::TerminalKind::Tmux
    } else {
        terminal::TerminalKind::WindowsConsole
    };
    let origin = if cfg!(windows) { "macOS" } else { "Windows" };
    let pid_only = |binding: Option<&str>| NativeSessionOwner {
        pid: 4242,
        managed_session_id: binding.map(str::to_owned),
        ..Default::default()
    };
    let mut mismatches = Vec::new();
    for (shape, doctor_reason, ended) in [
        ("copied owner", "owner_unverified"),
        ("no owner record", "owner_unverified"),
        ("unbound", "owner_unbound_legacy"),
        ("another session", "owner_session_mismatch"),
        ("unreadable", "owner_unreadable"),
    ]
    .into_iter()
    .flat_map(|(shape, reason)| [(shape, reason, false), (shape, reason, true)])
    {
        let case = format!("{shape}, {}", if ended { "ended" } else { "open" });
        let fixture = seed_close_fixture(JournaledEventState::Absent);
        let directory = &fixture.directory;
        fs::remove_file(directory.join("turn.completion.json")).unwrap();
        let store = Store::open_unchecked(directory);
        // The copied owner is the only evidence beside a handle of a kind this OS runs.
        let kind = if shape == "copied owner" {
            terminal::TerminalKind::Herdr
        } else {
            foreign_kind
        };
        store
            .write_terminal(
                &terminal::TerminalSession::new(kind, "bound".into()).with_binding(Some(id.into())),
            )
            .unwrap();
        let kind_refusal = || {
            json!(
                CopyEvidence::Kind(foreign_kind)
                    .observation_refusal()
                    .to_string()
            )
        };
        let error = match shape {
            "copied owner" => {
                store
                    .write_owner(&session::test_support::copied_owner(id))
                    .unwrap();
                json!(format!(
                    "This session was recorded on {origin}. Its processes and terminal cannot be verified on this system."
                ))
            }
            "no owner record" => Value::Null,
            "unbound" => {
                store.write_owner(&pid_only(None)).unwrap();
                kind_refusal()
            }
            "another session" => {
                store.write_owner(&pid_only(Some("session-other"))).unwrap();
                kind_refusal()
            }
            _ => {
                fs::create_dir(store.record(CoreRecord::Owner).path()).unwrap();
                let session::owner::OwnerRecord::Unreadable(error) =
                    session::owner::observe(&store)
                else {
                    panic!("a directory is an unreadable Owner record");
                };
                json!(format!("{error:#}"))
            }
        };
        if ended {
            session::update_status(directory, SessionState::Exited, None, None).unwrap();
        }
        let reader = Reader::open_unchecked(directory);
        let root = directory.parent().unwrap();
        let request = reader.snapshot().unwrap().receipts[0].request_id.clone();
        let address = format!("{id}/{request}");
        let before = entries(directory);
        let inspected = super::super::inspect_value(&reader, id).unwrap();
        // `result --wait` and `wait`: an open session times out, an ended one returns at once.
        let result_wait = super::super::wait::one(root, id, &request, Duration::ZERO).unwrap();
        let wait = super::super::wait::test_value_in(root, &[&address], Duration::ZERO).unwrap();
        let status = super::super::status::test_value_in(root)["sessions"][0].clone();
        let (checks, _) = doctor_records(&reader);
        assert_eq!(entries(directory), before, "{case}");
        let owner = json!({"process_alive": null, "identity_matches": null, "error": error});
        let mut renderers = vec![
            ("inspect", &inspected["owner"]),
            ("result --wait", &result_wait["owner"]),
            ("status", &status["owner"]),
        ];
        if ended {
            assert_eq!(result_wait["request_state"], "unresolved", "{case}");
            assert!(result_wait["timed_out"].is_null(), "{case}");
            assert_eq!(wait["ended"]["request_state"], "unresolved", "{case}");
            renderers.push(("wait ended", &wait["ended"]["owner"]));
        } else {
            assert_eq!(result_wait["request_state"], "pending", "{case}");
            assert_eq!(result_wait["timed_out"], true, "{case}");
            // The multi-address timeout carries no owner object.
            assert!(
                wait["ended"].is_null() && wait.get("owner").is_none(),
                "{case}"
            );
        }
        for (renderer, value) in renderers {
            if *value != owner {
                mismatches.push(format!("{case}: {renderer} {value}, expected {owner}"));
            }
        }
        assert!(inspected["owner_process_alive"].is_null(), "{case}");
        assert!(result_wait["owner_process_alive"].is_null(), "{case}");
        assert!(
            status["attention"]
                .as_array()
                .unwrap()
                .contains(&json!("owner_unverified")),
            "{case}"
        );
        assert_eq!(reason(&checks, "owner"), doctor_reason, "{case}");
    }
    assert!(mismatches.is_empty(), "{}", mismatches.join("\n"));
}
