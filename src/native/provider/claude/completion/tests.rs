use super::claude_turn::FrameFormat;
use super::records::*;
use super::*;
use crate::native::clock::FakeClock;
use crate::native::session::{CoreRecord, SessionState, schema::SessionEvent};

const PENDING_TURN_FILE: &str = "claude-pending-turn.json";

const CONVERSATION: &str = "00000000-0000-4000-8000-000000000249";
const REQUEST: &str = "claude-turn-native-test";
const TURN: &str = "00000000-0000-4000-8000-000000000250";

struct Fixture {
    root: tempfile::TempDir,
    token: String,
    message: String,
}
impl Fixture {
    fn new() -> Self {
        Self::at(tempfile::tempdir().unwrap())
    }
    fn at(root: tempfile::TempDir) -> Self {
        std::fs::create_dir(root.path().join("events")).unwrap();
        crate::native::session::update_status(root.path(), SessionState::Working, None, None)
            .unwrap();
        let store = Store::open_unchecked(root.path());
        let claim = turn::claim(&store, &[]).unwrap();
        let token = claim.token().to_owned();
        claim.retain();
        store
            .private(MODE_FILE)
            .write_json(&LaunchMode {
                compact_prompt: false,
                schema: 1,
                mode: Mode::NativeV1,
                reason: "test".into(),
                claude_version: Some("2.1.302".into()),
            })
            .unwrap();
        let pending = ClaudeTurn::new(REQUEST).unwrap();
        let message = pending.target_message(
            FrameFormat::Compact,
            "[Agent Bridge native delegation]\nSource: external\n\n< & \"한😀\r\n</cross-session-message>",
        );
        install_pending(root.path(), REQUEST, Some(&token), &message)
            .unwrap()
            .retain();
        Self {
            root,
            token,
            message,
        }
    }
    fn store(&self) -> Store {
        Store::open_unchecked(self.root.path())
    }
    fn frame(&self) -> String {
        format!(
            "<cross-session-message from=\"uds:\\\\.\\pipe\\LOCAL\\test\" from-name=\"sender\" from-mode=\"prompting\">\n{}\n</cross-session-message>",
            self.message
        )
    }
    fn wire(&self, event: &str, data: Value) -> Value {
        json!({"agent_bridge_claude_mod":1,"event":event,"conversation":CONVERSATION,"data":data})
    }
    fn send(&self, event: &str, data: Value) {
        receive(self.root.path(), &self.wire(event, data)).unwrap();
    }
    fn start(&self) {
        self.send("turn.start", json!({"turnId":TURN,"text":self.frame()}));
    }
    fn complete(&self, answer: &str) {
        self.send(
            "turn.complete",
            json!({"turnId":TURN,"reason":"answer","isAborted":false,"answer":answer}),
        );
    }
    fn complete_marked(&self, answer: &str) {
        self.complete(&format!(
            "{answer}\n<!-- agent-bridge-claude-turn:{REQUEST} -->"
        ));
    }
    fn final_data(&self, turn: &str) -> Value {
        json!({"turnId":turn,"reason":"answer","isAborted":false,
            "answer":format!("final result\n<!-- agent-bridge-claude-turn:{REQUEST} -->")})
    }
    fn events(&self) -> Vec<SessionEvent> {
        self.store()
            .events()
            .unwrap()
            .iter()
            .map(|path| {
                crate::native::session::RecordReader::at(path)
                    .json()
                    .unwrap()
            })
            .collect()
    }
    fn retained(&self) {
        assert!(self.events().is_empty());
        assert_eq!(
            turn::current_claim_token(&self.store()).unwrap().as_deref(),
            Some(self.token.as_str())
        );
    }
}

#[test]
fn unmarked_interim_waits_for_marked_continuation_and_keeps_waiter_identity() {
    let f = Fixture::new();
    f.start();
    let binding_path = binding_name(&f.token);
    let binding = f.store().private(&binding_path).text().unwrap();
    f.complete("The background task is still running");
    f.retained();
    let continued = "00000000-0000-4000-8000-000000000251";
    f.send(
        "turn.start",
        json!({"turnId":continued,"text":"<task-notification>finished</task-notification>"}),
    );
    let final_data = json!({"turnId":continued,"reason":"answer","isAborted":false,
        "answer":format!("final result\n<!-- agent-bridge-claude-turn:{REQUEST} -->")});
    f.send("turn.complete", final_data.clone());
    f.send("turn.complete", final_data);
    let events = f.events();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].message, "final result");
    assert_eq!(events[0].turn_id.as_deref(), Some(REQUEST));
    assert_eq!(
        events[0].provenance.as_deref(),
        Some("claude_mod_marked_continuation")
    );
    assert_eq!(f.store().private(&binding_path).text().unwrap(), binding);
    let result = turn::wait(
        &f.store(),
        0,
        Some(REQUEST),
        Some(&f.token),
        Instant::now() + Duration::from_secs(1),
        Duration::from_secs(1),
        &mut || None,
    )
    .unwrap();
    assert_eq!(result.message, "final result");
}

#[test]
fn queued_start_needs_no_submission_scope_and_duplicate_events_publish_once() {
    let f = Fixture::new();
    f.start();
    f.start();
    super::super::handle_hook(f.root.path(), &json!({"hook_event_name":"Stop","last_assistant_message":format!("draft\n<!-- agent-bridge-claude-turn:{REQUEST} -->")})).unwrap();
    super::super::handle_hook(
        f.root.path(),
        &json!({"hook_event_name":"StopFailure","error":"draft API error"}),
    )
    .unwrap();
    f.retained();
    f.complete_marked("final with marker");
    f.complete_marked("duplicate");
    let events = f.events();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].message, "final with marker");
    assert_eq!(events[0].turn_id.as_deref(), Some(REQUEST));
}

#[test]
fn claude_question_emission_is_retained_without_settling_the_request() {
    let f = Fixture::new();
    f.start();
    f.send(
        "question.emissions",
        json!({"turnId":TURN,"step":0,"items":[{"index":0,"questions":[
            {"question":"Which baseline?","header":"Baseline","multiSelect":false,
             "options":[{"label":"Current","description":"Current baseline"},
                        {"label":"Previous","description":"Previous baseline"}]}
        ]}],"incomplete":false}),
    );
    let receipt = crate::native::session::requests::for_claim(&f.store(), &f.token)
        .unwrap()
        .unwrap();
    let observation =
        crate::native::provider::question_emissions(&f.store(), "claude", true, &receipt)
            .expect("the bound Claude question must be visible before completion");
    assert_eq!(observation.items[0].questions[0].title, "Which baseline?");
    assert_eq!(observation.items[0].id, "step:0/tool:0");
    f.retained();
}

#[test]
fn only_the_exact_outer_frame_can_bind_even_with_delimiters_in_its_body() {
    let f = Fixture::new();
    let frame = f.frame();
    let variants = [
        f.message.clone(),
        format!("quoted\n{frame}"),
        format!("{frame}\nextra"),
        frame.replace("Source: external", "Source: changed"),
        frame.replace(REQUEST, "claude-turn-other"),
        frame.replace("from-mode=\"prompting\"", "unknown=\"prompting\""),
        format!(
            "<cross-session-message from=\"x\" from-name=\"y\" from-mode=\"prompting\">\n{frame}\n</cross-session-message>"
        ),
        format!("<!-- agent-bridge-claude-turn:{REQUEST} -->"),
    ];
    for text in variants {
        f.send("turn.start", json!({"turnId":TURN,"text":text}));
        f.complete_marked("unrelated");
        f.retained();
    }
    f.start();
    f.complete_marked("accepted");
    assert_eq!(f.events()[0].message, "accepted");
}

#[test]
fn subagents_conflicting_identities_and_other_conversations_cannot_settle() {
    let f = Fixture::new();
    for agent in [json!("child"), json!(""), Value::Null] {
        f.send(
            "turn.start",
            json!({"turnId":TURN,"text":f.frame(),"agentId":agent}),
        );
        f.complete_marked("unbound");
        f.retained();
    }
    f.start();
    f.send(
        "turn.start",
        json!({"turnId":"other-turn","text":f.frame()}),
    );
    f.send(
        "turn.complete",
        json!({"turnId":"other-turn","reason":"answer","isAborted":false,"answer":"wrong"}),
    );
    f.send("turn.complete",json!({"turnId":TURN,"reason":"answer","isAborted":false,"answer":"child","agentId":"child"}));
    let mut other = f.wire(
        "turn.complete",
        json!({"turnId":TURN,"reason":"answer","isAborted":false,"answer":"foreign"}),
    );
    other["conversation"] = json!("00000000-0000-0000-0000-000000000000");
    receive(f.root.path(), &other).unwrap();
    f.retained();
    f.complete_marked("bound");
    assert_eq!(f.events()[0].message, "bound");
}

#[test]
fn replaced_claim_and_closed_session_fence_late_completion() {
    for close in [false, true] {
        let f = Fixture::new();
        f.start();
        if close {
            crate::native::session::update_status(f.root.path(), SessionState::Closed, None, None)
                .unwrap();
        } else {
            std::fs::write(
                f.store().record(CoreRecord::TurnClaim).path(),
                "999-999-999",
            )
            .unwrap();
        }
        f.complete_marked("late");
        assert!(f.events().is_empty());
        if !close {
            assert_eq!(
                turn::current_claim_token(&f.store()).unwrap().as_deref(),
                Some("999-999-999")
            );
        }
    }
}

#[test]
fn late_old_frames_and_markers_cannot_settle_a_successor_claim() {
    let f = Fixture::new();
    f.start();
    f.complete_marked("first result");
    let first_event = f.events()[0].message.clone();
    let store = f.store();
    let first_event_path = store.events().unwrap().remove(0);
    let first_event_bytes = std::fs::read(&first_event_path).unwrap();
    let mut successor = turn::claim(&store, &[]).unwrap();
    crate::native::session::update_status(f.root.path(), SessionState::Claimed, None, None)
        .unwrap();
    successor.begin_delivery().unwrap();
    let token = successor.token().to_owned();
    assert_ne!(token, f.token);
    let pending = ClaudeTurn::new("claude-turn-successor").unwrap();
    let message = pending.target_message(
        FrameFormat::Compact,
        "[Agent Bridge native delegation]\nSource: external\n\nSuccessor input",
    );
    install_pending(f.root.path(), pending.id(), Some(&token), &message)
        .unwrap()
        .retain();
    successor.retain();
    let protected = [
        "turn.claim".to_owned(),
        "status.json".to_owned(),
        PENDING_TURN_FILE.to_owned(),
        format!("requests/{token}.json"),
        format!("requests/{}.json", f.token),
        binding_name(&f.token),
    ]
    .map(|name| {
        let path = f.root.path().join(name);
        let bytes = std::fs::read(&path).unwrap();
        (path, bytes)
    });

    // An old exact frame is now nonmatching, even if a later answer copies the new marker.
    f.start();
    f.complete_marked("late first answer");
    f.send(
        "turn.complete",
        json!({"turnId":TURN,"reason":"answer","isAborted":false,
            "answer":format!("unrelated answer\n{}",pending.marker())}),
    );
    assert_eq!(f.events().len(), 1);
    assert_eq!(f.events()[0].message, first_event);
    assert_eq!(std::fs::read(&first_event_path).unwrap(), first_event_bytes);
    for (path, bytes) in protected {
        assert_eq!(std::fs::read(&path).unwrap(), bytes, "{}", path.display());
    }
    for name in [
        binding_name(&token),
        candidate_name(&token),
        continuation_name(&token),
    ] {
        assert!(!f.root.path().join(name).exists());
    }

    let successor_turn = "00000000-0000-4000-8000-000000000251";
    f.send(
        "turn.start",
        json!({"turnId":successor_turn,"text":f.frame().replacen(&f.message,&message,1)}),
    );
    f.send(
        "turn.complete",
        json!({"turnId":successor_turn,"reason":"answer","isAborted":false,
            "answer":format!("successor result\n{}",pending.marker())}),
    );
    let events = f.events();
    assert_eq!(events.len(), 2);
    assert_eq!(events[0].message, first_event);
    assert_eq!(std::fs::read(first_event_path).unwrap(), first_event_bytes);
    assert_eq!(events[1].message, "successor result");
    assert_eq!(events[1].turn_id.as_deref(), Some(pending.id()));
    assert_eq!(
        events[1].provenance.as_deref(),
        Some("claude_mod_turn_complete")
    );
    assert!(turn::current_claim_token(&store).unwrap().is_none());
}

#[test]
fn old_pending_cleanup_cannot_delete_a_new_request() {
    let f = Fixture::new();
    let old = install_pending(f.root.path(), REQUEST, Some(&f.token), &f.message).unwrap();
    let next = ClaudeTurn::new("claude-turn-next").unwrap();
    let message = next.target_message(
        FrameFormat::Compact,
        "[Agent Bridge native delegation]\nSource: external\n\nnext",
    );
    install_pending(f.root.path(), next.id(), Some(&f.token), &message)
        .unwrap()
        .retain();
    drop(old);
    let pending: ClaudeTurn = f.store().private(PENDING_TURN_FILE).json().unwrap();
    assert_eq!(pending.id(), next.id());
}

#[test]
fn readiness_is_runtime_evidence_and_never_replaces_the_claim_or_deadline() {
    for windows in [false, true] {
        let f = Fixture::new();
        let now = Instant::now();
        let mut clock = FakeClock::new(now);
        let error = admit(
            f.root.path(),
            &f.token,
            now + Duration::from_millis(150),
            windows,
            &mut clock,
        )
        .unwrap_err();
        assert!(error.to_string().contains("readiness was not observed"));
        f.send("session.start", json!({}));
        let mut clock = FakeClock::new(now);
        admit(
            f.root.path(),
            &f.token,
            now + Duration::from_secs(1),
            windows,
            &mut clock,
        )
        .unwrap();
        assert!(admit(f.root.path(), &f.token, now, windows, &mut clock).is_err());
        assert!(
            admit(
                f.root.path(),
                "999-999-999",
                now + Duration::from_secs(1),
                windows,
                &mut clock
            )
            .is_err()
        );
        f.store()
            .private(READY_FILE)
            .write_json(&json!({"schema":1,"revision":2,"conversation":CONVERSATION}))
            .unwrap();
        assert!(
            admit(
                f.root.path(),
                &f.token,
                now + Duration::from_secs(1),
                windows,
                &mut clock
            )
            .is_err()
        );
        crate::native::session::update_status(f.root.path(), SessionState::Closed, None, None)
            .unwrap();
        assert!(
            admit(
                f.root.path(),
                &f.token,
                now + Duration::from_secs(1),
                windows,
                &mut clock
            )
            .is_err()
        );
    }
}

#[test]
fn legacy_sessions_refuse_new_input_with_platform_specific_recovery() {
    let f = Fixture::new();
    f.store().private(MODE_FILE).remove().unwrap();
    for explicit in [false, true] {
        if explicit {
            f.store()
                .private(MODE_FILE)
                .write_json(&LaunchMode {
                    compact_prompt: false,
                    schema: 1,
                    mode: Mode::LegacyStop,
                    reason: "platform_legacy".into(),
                    claude_version: None,
                })
                .unwrap();
        }
        for windows in [false, true] {
            let now = Instant::now();
            let mut clock = FakeClock::new(now);
            let error = admit(
                f.root.path(),
                &f.token,
                now + Duration::from_secs(1),
                windows,
                &mut clock,
            )
            .unwrap_err()
            .to_string();
            if windows {
                assert_eq!(
                    error,
                    "Claude session was launched before native per-turn completion; close and reopen it before sending a new request"
                );
            } else {
                assert_eq!(
                    error,
                    "Claude session was launched before native per-turn completion; inspect its result and terminal, close it when appropriate, then start a fresh ask with the needed context; no message was sent"
                );
            }
            assert_eq!(clock.now(), now);
            f.retained();
            // The inspect observation decides from the same function and reports this text.
            assert_eq!(
                follow_up_static(f.root.path(), windows),
                crate::native::provider::FollowUpStatic::Refused {
                    reason: "claude_legacy_completion",
                    detail: error,
                }
            );
            assert_eq!(
                emission_observation(f.root.path()),
                crate::native::provider::EmissionObservation::Unavailable("legacy_completion_mode")
            );
        }
    }
}

#[test]
fn the_follow_up_observation_shares_admits_mode_gate_and_reads_only() {
    use crate::native::provider::{EmissionObservation, FollowUpStatic};
    let f = Fixture::new();
    let before = std::fs::read(f.root.path().join(MODE_FILE)).unwrap();
    for windows in [false, true] {
        assert_eq!(
            follow_up_static(f.root.path(), windows),
            FollowUpStatic::Ok {
                unevaluated: &["claude_native_readiness"],
            }
        );
    }
    // Native mode without the prepared question plugin is a v0.4.25 launch: no observer.
    assert_eq!(
        emission_observation(f.root.path()),
        EmissionObservation::Unavailable("question_plugin_not_prepared")
    );
    std::fs::create_dir_all(f.root.path().join("claude-question-mod/.claude-plugin")).unwrap();
    f.store()
        .private(QUESTION_PLUGIN_MANIFEST)
        .write_json(&json!({"name": "agent-bridge-questions"}))
        .unwrap();
    assert_eq!(
        emission_observation(f.root.path()),
        EmissionObservation::Configured("plugin_configured_unverified")
    );
    // Only the manifest prepare writes counts: an empty, truncated or foreign one is
    // unreadable evidence, with the reason as its detail, never a configuration.
    for (bytes, reason) in [
        (&b""[..], "not valid JSON"),
        (&b"{\"name\":\"agent-bridge-que"[..], "not valid JSON"),
        (
            &br#"{"name":"another-plugin"}"#[..],
            "does not name agent-bridge-questions",
        ),
    ] {
        std::fs::write(f.root.path().join(QUESTION_PLUGIN_MANIFEST), bytes).unwrap();
        match emission_observation(f.root.path()) {
            EmissionObservation::Unknown(detail) => {
                assert!(detail.contains(reason), "{detail}");
            }
            other => panic!("{bytes:?} was observed as {other:?}"),
        }
    }
    // A manifest path that is not a regular file is unreadable evidence, not a plugin.
    std::fs::remove_file(f.root.path().join(QUESTION_PLUGIN_MANIFEST)).unwrap();
    std::fs::create_dir(f.root.path().join(QUESTION_PLUGIN_MANIFEST)).unwrap();
    assert!(matches!(
        emission_observation(f.root.path()),
        EmissionObservation::Unknown(_)
    ));
    // Readiness is admit's later wait: the observation neither waits for nor writes it.
    assert!(!f.root.path().join(READY_FILE).exists());
    assert_eq!(
        std::fs::read(f.root.path().join(MODE_FILE)).unwrap(),
        before
    );
    // An unreadable or unsupported mode record is an error for admit and unknown here,
    // never a refusal.
    let unsupported = br#"{"schema":2,"mode":"native_v1","reason":"x","claude_version":null}"#;
    for record in [&b"{"[..], &unsupported[..]] {
        f.store().private(MODE_FILE).remove().unwrap();
        f.store().private(MODE_FILE).write_private(record).unwrap();
        for windows in [false, true] {
            let now = Instant::now();
            let error = admit(
                f.root.path(),
                &f.token,
                now + Duration::from_secs(1),
                windows,
                &mut FakeClock::new(now),
            )
            .unwrap_err();
            assert_eq!(
                follow_up_static(f.root.path(), windows),
                FollowUpStatic::Unknown(format!("{error:#}"))
            );
        }
        assert!(matches!(
            emission_observation(f.root.path()),
            EmissionObservation::Unknown(_)
        ));
    }
    f.retained();
}

#[test]
fn only_exact_suffix_markers_complete_answers_and_empty_answers_still_fail() {
    for answer in [
        "final".to_owned(),
        format!("middle <!-- agent-bridge-claude-turn:{REQUEST} --> end"),
        "final\n<!-- agent-bridge-claude-turn:claude-turn-other -->".into(),
    ] {
        let f = Fixture::new();
        f.start();
        f.complete(&answer);
        f.retained();
        let candidate: Candidate = f.store().private(&candidate_name(&f.token)).json().unwrap();
        assert_eq!(candidate.answer_preview, answer);
    }
    let f = Fixture::new();
    f.start();
    f.complete(&format!(
        "final\n<!-- agent-bridge-claude-turn:{REQUEST} -->\n"
    ));
    assert_eq!(f.events()[0].message, "final");
    for answer in [
        "".to_owned(),
        " \n".into(),
        format!("<!-- agent-bridge-claude-turn:{REQUEST} -->"),
    ] {
        let f = Fixture::new();
        f.start();
        f.complete(&answer);
        assert!(
            f.events()[0]
                .error
                .as_deref()
                .unwrap()
                .contains("no answer text")
        );
        assert!(
            f.store()
                .private(&candidate_name(&f.token))
                .text()
                .unwrap()
                .is_none()
        );
    }
}

#[test]
fn provider_terminal_failures_are_explicit_and_malformed_outcomes_retain_authority() {
    for (data, error) in [
        (
            json!({"reason":"aborted","isAborted":true,"answer":"partial"}),
            "interrupted",
        ),
        (
            json!({"reason":"error","isAborted":false,"answer":"rate limited"}),
            "API error: rate limited",
        ),
        (
            json!({"reason":"refusal","isAborted":false,"answer":"","refusal":{"category":"policy","explanation":"declined"}}),
            "policy: declined",
        ),
    ] {
        let f = Fixture::new();
        f.start();
        let mut data = data;
        data["turnId"] = json!(TURN);
        f.send("turn.complete", data);
        let event = f.events().remove(0);
        assert!(event.error.unwrap().contains(error));
        assert!(!event.cancelled);
    }
    for data in [
        json!({"reason":"aborted","isAborted":false,"answer":"x"}),
        json!({"reason":"answer","isAborted":true,"answer":"x"}),
        json!({"reason":"unknown","isAborted":false,"answer":"x"}),
        json!({"reason":"answer","isAborted":false,"answer":null}),
        json!({"reason":"refusal","isAborted":false,"answer":"x","refusal":{"category":1,"explanation":null}}),
        json!({"reason":"answer","isAborted":false,"answer":"x","refusal":null}),
    ] {
        let f = Fixture::new();
        f.start();
        let mut data = data;
        data["turnId"] = json!(TURN);
        f.send("turn.complete", data);
        f.retained();
        assert!(f.store().private(DIAGNOSTIC_FILE).text().unwrap().is_some());
    }
}

#[test]
fn clear_can_change_conversation_without_revoking_module_capability() {
    let f = Fixture::new();
    let mut ready = f.wire("session.start", json!({}));
    ready["conversation"] = json!("00000000-0000-0000-0000-000000000000");
    receive(f.root.path(), &ready).unwrap();
    f.start();
    f.complete_marked("new conversation");
    assert_eq!(f.events()[0].message, "new conversation");
}

#[test]
fn wire_admission_counts_json_escaping_and_oversize_requires_the_bound_identity() {
    let f = Fixture::new();
    let overhead = start_wire_size("").unwrap();
    assert_eq!(
        start_wire_size(&"x".repeat(MAX_WIRE_BYTES - overhead)).unwrap(),
        MAX_WIRE_BYTES
    );
    assert!(
        install_pending(
            f.root.path(),
            REQUEST,
            Some(&f.token),
            &"x".repeat(MAX_WIRE_BYTES - overhead + 1)
        )
        .is_err()
    );
    assert_eq!(
        start_wire_size("\n\"\\한😀").unwrap() - overhead,
        2 + 2 + 2 + 3 + 4
    );
    f.send(
        "oversize",
        json!({"turnId":TURN,"utf8_len":MAX_WIRE_BYTES+1}),
    );
    f.retained();
    f.start();
    f.send("oversize", json!({"turnId":TURN,"utf8_len":MAX_WIRE_BYTES}));
    f.retained();
    f.send(
        "oversize",
        json!({"turnId":TURN,"utf8_len":MAX_WIRE_BYTES+1}),
    );
    assert!(
        f.events()[0]
            .error
            .as_deref()
            .unwrap()
            .contains("not truncated")
    );
}

#[test]
fn both_platforms_select_native_mode_from_the_recorded_stable_version_only() {
    for windows in [false, true] {
        for version in [
            "",
            "2.1.301",
            "2.1.302-beta.1",
            "2.1.309-beta.1",
            "unknown",
            "2.1.302",
            "2.1.302 (Claude Code)",
            "2.2.0",
        ] {
            let root = tempfile::tempdir().unwrap();
            let directory = root.path().join("session-floor");
            std::fs::create_dir(&directory).unwrap();
            let store = Store::open_unchecked(&directory);
            store
                .write_manifest(&crate::native::session::schema::SessionManifest {
                    schema: 1,
                    id: "session-floor".into(),
                    provider: "claude".into(),
                    provider_path: "unused".into(),
                    provider_version: version.into(),
                    workspace: root.path().into(),
                    title: "version fixture".into(),
                    model: None,
                    effort: None,
                    yolo: true,
                    created_unix_ms: 1,
                })
                .unwrap();
            let eligible = ["2.1.302", "2.1.302 (Claude Code)", "2.2.0"].contains(&version);
            let prepared = prepare(&directory, windows);
            assert_eq!(
                prepared.is_ok(),
                eligible,
                "windows={windows} version={version}"
            );
            assert_eq!(native_mode(&directory).unwrap(), eligible);
            if eligible {
                assert_eq!(
                    prepared.unwrap(),
                    vec![
                        OsString::from("--plugin-dir"),
                        directory.join("claude-mod").into_os_string(),
                        OsString::from("--plugin-dir"),
                        directory.join("claude-question-mod").into_os_string()
                    ]
                );
                let mode: LaunchMode = store.private(MODE_FILE).json().unwrap();
                assert_eq!(mode.schema, 1);
                assert_eq!(mode.claude_version.as_deref(), Some(version));
                assert_eq!(
                    mode.reason,
                    if windows {
                        "windows_stable_2_1_302_or_newer"
                    } else {
                        "macos_stable_2_1_302_or_newer"
                    }
                );
                for (plugin, module) in [
                    ("claude-mod", MODULE),
                    ("claude-question-mod", include_str!("../questions.js")),
                ] {
                    assert_eq!(
                        store
                            .private(&format!("{plugin}/hooks/hooks.json"))
                            .json::<Value>()
                            .unwrap(),
                        json!({"modules":["./register.js"]})
                    );
                    for (name, expected) in [
                        ("register.js", module),
                        ("report.js", include_str!("../report.js")),
                    ] {
                        assert_eq!(
                            std::fs::read_to_string(
                                directory.join(plugin).join("hooks").join(name)
                            )
                            .unwrap(),
                            expected
                        );
                    }
                }
                assert!(prepare(&directory, !windows).is_err());
            } else {
                assert!(!directory.join("claude-mod").exists());
                assert!(!directory.join(MODE_FILE).exists());
            }
        }
    }
}

#[test]
fn prepare_records_question_deflection_from_the_setting_at_launch() {
    use crate::native::provider::{NO_ADDRESSED_ANSWER_PATH, QuestionResponse};
    let root = tempfile::tempdir().unwrap();
    let launch = |id: &str| {
        let directory = root.path().join(id);
        std::fs::create_dir(&directory).unwrap();
        Store::open_unchecked(&directory)
            .write_manifest(&crate::native::session::schema::SessionManifest {
                schema: 1,
                id: id.into(),
                provider: "claude".into(),
                provider_path: "unused".into(),
                provider_version: "2.1.318".into(),
                workspace: root.path().into(),
                title: "deflection fixture".into(),
                model: None,
                effort: None,
                yolo: true,
                created_unix_ms: 1,
            })
            .unwrap();
        prepare(&directory, false).unwrap();
        directory
    };
    let switch = |directory: &Path| {
        std::fs::read_to_string(directory.join("claude-question-mod/hooks/config.js")).unwrap()
    };
    let record = |directory: &Path| {
        Store::open_unchecked(directory)
            .private(QUESTION_MODE_FILE)
            .json::<Value>()
            .unwrap()
    };
    let settings = root.path().join("settings.json");
    // Without a settings record the default is on.
    let on = launch("session-on");
    assert_eq!(switch(&on), "export const deflect = true;\n");
    assert_eq!(record(&on), json!({"schema": 1, "deflection": "on"}));
    assert_eq!(
        question_response(&on),
        QuestionResponse::DeflectedToResult("plugin_configured_unverified")
    );
    std::fs::write(
        &settings,
        r#"{"schema":1,"claude_question_deflection":"off"}"#,
    )
    .unwrap();
    let off = launch("session-off");
    assert_eq!(switch(&off), "export const deflect = false;\n");
    assert_eq!(record(&off), json!({"schema": 1, "deflection": "off"}));
    assert_eq!(
        question_response(&off),
        QuestionResponse::Unsupported(NO_ADDRESSED_ANSWER_PATH)
    );
    // Each session keeps its own launch decision; a later setting changes neither.
    assert_eq!(
        question_response(&on),
        QuestionResponse::DeflectedToResult("plugin_configured_unverified")
    );
    // An unreadable settings record keeps the default and says so in the launch log.
    std::fs::write(&settings, "{").unwrap();
    let unreadable = launch("session-unreadable");
    assert_eq!(switch(&unreadable), "export const deflect = true;\n");
    assert_eq!(
        record(&unreadable),
        json!({"schema": 1, "deflection": "on"})
    );
    let log = Reader::open_unchecked(&unreadable)
        .private("launch.log")
        .text()
        .unwrap()
        .unwrap();
    assert!(
        log.contains("settings could not be read, using question deflection on"),
        "{log}"
    );
    // Legacy completion mode has no answer path; an unreadable record is unknown.
    let store = Store::open_unchecked(&on);
    for (bytes, unknown) in [
        (&br#"{"schema":2,"deflection":"on"}"#[..], true),
        (&b"{"[..], true),
    ] {
        store.private(QUESTION_MODE_FILE).remove().unwrap();
        store
            .private(QUESTION_MODE_FILE)
            .write_private(bytes)
            .unwrap();
        assert_eq!(
            matches!(question_response(&on), QuestionResponse::Unknown(_)),
            unknown
        );
    }
    store.private(QUESTION_MODE_FILE).remove().unwrap();
    assert_eq!(
        question_response(&on),
        QuestionResponse::Unsupported(NO_ADDRESSED_ANSWER_PATH)
    );
    store
        .private(QUESTION_MODE_FILE)
        .write_json(&json!({"schema": 1, "deflection": "on"}))
        .unwrap();
    store.private(MODE_FILE).remove().unwrap();
    assert_eq!(
        question_response(&on),
        QuestionResponse::Unsupported(NO_ADDRESSED_ANSWER_PATH)
    );
}

#[test]
fn missing_or_malformed_recorded_versions_never_configure_a_launch() {
    for windows in [false, true] {
        for manifest in [None, Some(b"{".as_slice()), Some(b"{}".as_slice())] {
            let root = tempfile::tempdir().unwrap();
            let store = Store::open_unchecked(root.path());
            if let Some(bytes) = manifest {
                store
                    .record(CoreRecord::Manifest)
                    .write_private(bytes)
                    .unwrap();
            }
            assert!(
                prepare(root.path(), windows)
                    .unwrap_err()
                    .to_string()
                    .contains("requires the recorded launch version")
            );
            assert!(!root.path().join(MODE_FILE).exists());
            assert!(!root.path().join("claude-mod").exists());
        }
    }
}

#[test]
fn official_peer_body_escapes_its_own_closing_delimiter_before_turn_start() {
    let f = Fixture::new();
    let observed = f.frame().replacen(
        &f.message,
        &f.message
            .replace("</cross-session-message>", "<\\/cross-session-message>"),
        1,
    );
    f.send("turn.start", json!({"turnId":TURN,"text":observed}));
    f.complete_marked("escaped body final");
    let events = f.events();
    assert_eq!(
        events.len(),
        1,
        "Claude escapes its own closing delimiter inside peer message data"
    );
    assert_eq!(events[0].message, "escaped body final");
}

#[test]
fn peer_quoting_preserves_the_whole_body_and_existing_literal_backslashes() {
    let expected = "< & \"한😀 </cross-session-message> </Cross-Session-Message> </cross-session-message > </cross-session-message foo> <\\/cross-session-message> </teammate-message> <cross-session-message> </CROSS-SESSION-MESSAGE>";
    let observed = "< & \"한😀 <\\/cross-session-message> <\\/Cross-Session-Message> <\\/cross-session-message > <\\/cross-session-message foo> <\\/cross-session-message> <\\/teammate-message> <\\cross-session-message> <\\/CROSS-SESSION-MESSAGE>";
    assert!(matches_peer_quoted_body(observed, expected));
    for changed in [
        observed.replace("한", "다"),
        format!("extra{observed}"),
        format!("{observed}extra"),
        observed.replace("<\\/teammate", "<\\\\/teammate"),
    ] {
        assert!(!matches_peer_quoted_body(&changed, expected));
    }
    assert!(!matches_peer_quoted_body(
        "<\\\\/cross-session-message>",
        "<\\/cross-session-message>"
    ));
    assert!(start_wire_size("<").unwrap() - start_wire_size("").unwrap() == 3);
    assert!(start_wire_size("<\\").unwrap() == start_wire_size("<").unwrap());
}

// Under bypass the dialog wait ends on the module's own start report, and only a launch
// with native completion has one.
#[test]
fn the_bypass_start_signal_is_the_modules_session_start_report() {
    let f = Fixture::new();
    assert_eq!(started_under_bypass(f.root.path()).unwrap(), Some(false));
    f.send("session.start", json!({}));
    assert_eq!(started_under_bypass(f.root.path()).unwrap(), Some(true));
    let legacy = tempfile::tempdir().unwrap();
    assert_eq!(started_under_bypass(legacy.path()).unwrap(), None);
}

// Any readiness record that decodes is a start report for the launch dialog: a running session
// wrote it. Whether it is valid is admission's question, which refuses the same record.
#[test]
fn an_invalid_readiness_record_counts_as_started_and_fails_admission() {
    for record in [
        json!({"schema":1,"revision":REVISION + 1,"conversation":CONVERSATION}),
        json!({"schema":2,"revision":REVISION,"conversation":CONVERSATION}),
        json!({"schema":1,"revision":REVISION,"conversation":""}),
    ] {
        let f = Fixture::new();
        f.store().private(READY_FILE).write_json(&record).unwrap();
        assert_eq!(
            started_under_bypass(f.root.path()).unwrap(),
            Some(true),
            "{record}"
        );
        let now = Instant::now();
        let error = admit(
            f.root.path(),
            &f.token,
            now + Duration::from_secs(1),
            false,
            &mut FakeClock::new(now),
        )
        .unwrap_err();
        assert_eq!(
            error.to_string(),
            "Claude completion module readiness record is invalid; no message was sent",
            "{record}"
        );
    }
}

// The timeout names Claude's workspace trust dialog only from Claude's own store, and only
// as a possibility: a trusted workspace or a session without a manifest adds nothing.
#[test]
fn the_readiness_timeout_names_the_trust_dialog_only_when_claudes_store_has_no_trust() {
    use crate::native::session::primitives::write_json_atomic;
    use crate::native::session::schema::{SESSION_SCHEMA, SessionManifest};
    let home = tempfile::tempdir().unwrap();
    let home_path = home.path().canonicalize().unwrap();
    let workspace = home_path.join("workspace");
    std::fs::create_dir(&workspace).unwrap();
    let env = crate::native::consent::Environment::at_home(&home_path);
    let root = tempfile::tempdir().unwrap();
    let directory = root.path().join("session-readiness");
    std::fs::create_dir(&directory).unwrap();
    let base = "readiness was not observed before the delivery deadline; inspect module load, plugin trust and provider policy; no message was sent";
    assert!(readiness_timeout_with(&directory, &env).ends_with(base));
    write_json_atomic(
        &directory.join("manifest.json"),
        &SessionManifest {
            schema: SESSION_SCHEMA,
            id: "session-readiness".to_owned(),
            provider: "claude".to_owned(),
            provider_path: "claude".into(),
            provider_version: "2.1.321 (Claude Code)".to_owned(),
            workspace: workspace.clone(),
            title: "readiness".to_owned(),
            model: None,
            effort: None,
            yolo: true,
            created_unix_ms: 1,
        },
    )
    .unwrap();
    let message = readiness_timeout_with(&directory, &env);
    assert!(message.contains(base), "{message}");
    assert!(
        message.ends_with("may be waiting at Claude's workspace trust dialog: read it with `tabcli screen session-readiness` and answer it in the managed terminal"),
        "{message}"
    );
    assert!(message.contains(&*workspace.to_string_lossy()), "{message}");
    let key = crate::native::consent::native_key(&workspace).unwrap();
    crate::native::session::primitives::write_private(
        &home_path.join(".claude.json"),
        json!({"projects": {key: {"hasTrustDialogAccepted": true}}})
            .to_string()
            .as_bytes(),
    )
    .unwrap();
    assert!(readiness_timeout_with(&directory, &env).ends_with(base));

    let worktree = crate::native::consent::registered(&home_path);
    let mut manifest = Reader::open_unchecked(&directory).manifest().unwrap();
    manifest.workspace = worktree.worktree;
    write_json_atomic(&directory.join("manifest.json"), &manifest).unwrap();
    let key = crate::native::consent::native_key(&worktree.repository).unwrap();
    write_json_atomic(
        &home_path.join(".claude.json"),
        &json!({"projects": {key: {"hasTrustDialogAccepted": true}}}),
    )
    .unwrap();
    assert!(readiness_timeout_with(&directory, &env).ends_with(base));
    std::fs::remove_file(manifest.workspace.join(".git")).unwrap();
    assert!(readiness_timeout_with(&directory, &env).contains("may be waiting at Claude"));
}

#[path = "continuation_tests.rs"]
mod continuation_tests;

mod claim_floor_tests;
mod claim_record_tests;
mod doctor_tests;
mod question_tests;
mod record_tests;
