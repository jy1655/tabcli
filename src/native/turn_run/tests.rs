//! The Turn run at its own interface: a real session directory and Claim, the fake
//! Transport and fake Checks of Delivery. Delivery's settlement is proven in
//! `delivery/tests.rs`; these tests prove what the run adds: the report address, whether
//! the wait and the emission happen, the delivery-error hook selection and the extras.
use super::super::delivery::test_support::Fixture;
use super::super::reopen::{
    ReopenGate, ResumedFrom, refuse_follow_up_to_shared_conversation, reopen_refusal_gate,
};
use super::super::session::{CoreRecord, Store, hold};
use super::*;
use crate::native::session::{Reader, SessionState, requests, turn};
use crate::native::turn_report::TurnReport;
use agent_bridge::{FirstPartyCli, PUBLIC_COMMAND};
use anyhow::Result;
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::time::{Duration, Instant};

const SESSION: &str = "session-test";

fn report() -> TurnReport {
    TurnReport::new(true, serde_json::Map::new())
}

fn run_fixture<'a>(
    f: &'a Fixture,
    timing: Timing,
    output: Output,
    extra: &'a ResultExtra,
    // The Claim's event count, which the run does not read.
    _baseline: usize,
) -> TurnRun<'a> {
    TurnRun {
        facts: SessionFacts {
            id: SESSION,
            directory: f.store.directory(),
            provider: FirstPartyCli::Pi,
            provider_path: Path::new("provider"),
            surface: &f.surface,
        },
        timing,
        output,
        extra,
    }
}

fn timing() -> Timing {
    Timing {
        deadline: Instant::now() + Duration::from_secs(30),
        requested: Duration::from_secs(30),
    }
}

fn waiting_json() -> Output {
    Output {
        detach: false,
        json: true,
    }
}

/// Runs this test binary again with `child` set and returns the labelled stdout sections.
fn capture(test: &str, child: &str) -> BTreeMap<String, String> {
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            &format!("native::turn_run::tests::{test}"),
            "--nocapture",
            "--test-threads=1",
        ])
        .env(child, "1")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let text = String::from_utf8(output.stdout).unwrap();
    let mut sections = BTreeMap::new();
    let mut rest = text.as_str();
    while let Some(start) = rest.find("SECTION_BEGIN ") {
        let after = &rest[start + "SECTION_BEGIN ".len()..];
        let (label, body) = after.split_once('\n').unwrap();
        let (body, tail) = body.split_once("SECTION_END\n").unwrap();
        sections.insert(label.to_owned(), body.to_owned());
        rest = tail;
    }
    sections
}

fn section_json(sections: &BTreeMap<String, String>, label: &str) -> serde_json::Value {
    serde_json::from_str(&sections[label]).unwrap()
}

fn resumed_from() -> ResumedFrom {
    ResumedFrom {
        session: "session-source".into(),
        provider_session_id: "conversation-1".into(),
        event_id: "event-1-1.json".into(),
    }
}

fn reopen_extra() -> ResultExtra {
    let mut extra = ResultExtra::new();
    extra.insert(
        "source_session".to_owned(),
        serde_json::Value::String("session-source".into()),
    );
    extra.insert(
        "resumed_from".to_owned(),
        serde_json::to_value(resumed_from()).unwrap(),
    );
    extra
}

/// Publishes a result for the Claim under `turn_id` when the fake sends.
fn publish_on_send(f: &Fixture, token: String, message: &'static str, turn_id: &'static str) {
    let dir = f.store.directory().to_owned();
    *f.fake.on_send.borrow_mut() = Some(Box::new(move || {
        turn::Report::for_claim(
            &Store::open_unchecked(&dir),
            FirstPartyCli::Pi,
            Some(&token),
        )
        .complete(message, Some("pi-session".into()), Some(turn_id.into()))
        .unwrap();
    }));
}

/// A follow-up Claim taken after one delivered and completed turn, so the baseline is
/// nonzero and an old event cannot satisfy a miswired wait. The earlier turn has its own
/// turn id: a completion repeating an earlier event's provider session and turn id is
/// dropped as a duplicate.
fn claim_after_one_completed_turn(f: &Fixture) -> (turn::Claim, usize) {
    let (earlier, _) = f.claim_ready();
    publish_on_send(f, earlier.token().to_owned(), "earlier", "earlier-turn");
    f.follow(earlier).unwrap();
    f.fake.calls.borrow_mut().clear();
    let (claim, baseline) = f.claim_ready();
    assert_eq!(baseline, 1);
    (claim, baseline)
}

#[test]
fn detached_json_follows_delivery_settlement() {
    const CHILD: &str = "AGENT_BRIDGE_TURN_RUN_DETACHED_FIXTURE";
    if std::env::var_os(CHILD).is_some() {
        for initial in [true, false] {
            let f = Fixture::new();
            let (claim, baseline) = if initial {
                (f.claim(true), 0)
            } else {
                f.claim_ready()
            };
            let request_id = claim.receipt().request_id.clone();
            let extra = ResultExtra::new();
            let run = run_fixture(
                &f,
                timing(),
                Output {
                    detach: true,
                    json: true,
                },
                &extra,
                baseline,
            );
            let mut report = report();
            let mut gate = |_| Ok(());
            println!(
                "SECTION_BEGIN {}",
                if initial { "initial" } else { "follow" }
            );
            if initial {
                run_with(
                    &mut report,
                    claim,
                    Turn::Initial { gate: &mut gate },
                    &run,
                    |_| unreachable!("delivery succeeded"),
                    &f.fake,
                    &f.checks,
                )
            } else {
                run_with(
                    &mut report,
                    claim,
                    Turn::FollowUp { prompt: "prompt" },
                    &run,
                    |_| unreachable!("delivery succeeded"),
                    &f.fake,
                    &f.checks,
                )
            }
            .unwrap();
            println!("SECTION_END");
            assert_eq!(report.address(), Some((SESSION, request_id.as_str())));
            assert_eq!(f.store.status().unwrap().state, SessionState::Working);
            assert!(turn::current_claim_token(&f.store).unwrap().is_some());
            assert!(f.calls().contains(&"send"));
        }
        return;
    }
    let sections = capture("detached_json_follows_delivery_settlement", CHILD);
    assert_eq!(sections.len(), 2);
    for label in ["initial", "follow"] {
        let value = section_json(&sections, label);
        assert_eq!(value["ok"], true);
        assert_eq!(value["schema_version"], 1);
        assert_eq!(value["request_state"], "accepted");
        assert_eq!(value["session"], SESSION);
        assert!(
            value["request_id"]
                .as_str()
                .unwrap()
                .starts_with("request-")
        );
        for field in ["result", "turn_id", "provider_session_id"] {
            assert!(value[field].is_null());
        }
        assert_eq!(value["terminal"], "windows-console");
        assert_eq!(value["provider"], "pi");
    }
}

#[test]
fn completed_result_is_waited_for_past_the_claim_ready_baseline() {
    const CHILD: &str = "AGENT_BRIDGE_TURN_RUN_COMPLETED_FIXTURE";
    if std::env::var_os(CHILD).is_some() {
        for (label, json, extra) in [
            ("completed", true, ResultExtra::new()),
            ("reopen", true, reopen_extra()),
            ("reopen_plain", false, reopen_extra()),
        ] {
            let f = Fixture::new();
            let (claim, baseline) = claim_after_one_completed_turn(&f);
            let request_id = claim.receipt().request_id.clone();
            publish_on_send(&f, claim.token().to_owned(), "done\nnext", "correlation");
            let run = run_fixture(
                &f,
                timing(),
                Output {
                    detach: false,
                    json,
                },
                &extra,
                baseline,
            );
            let mut report = report();
            println!("SECTION_BEGIN {label}");
            run_with(
                &mut report,
                claim,
                Turn::FollowUp { prompt: "prompt" },
                &run,
                |_| unreachable!("delivery succeeded"),
                &f.fake,
                &f.checks,
            )
            .unwrap();
            println!("SECTION_END");
            assert_eq!(report.address(), Some((SESSION, request_id.as_str())));
            assert!(turn::current_claim_token(&f.store).unwrap().is_none());
        }
        return;
    }
    let sections = capture(
        "completed_result_is_waited_for_past_the_claim_ready_baseline",
        CHILD,
    );
    assert_eq!(sections.len(), 3);
    let completed = section_json(&sections, "completed");
    assert_eq!(completed["ok"], true);
    assert_eq!(completed["request_state"], "completed");
    assert_eq!(completed["result"], "done\nnext");
    assert_eq!(completed["turn_id"], "correlation");
    assert_eq!(completed["provider_session_id"], "pi-session");
    assert_eq!(completed["session"], SESSION);
    assert!(completed.get("source_session").is_none());
    let reopen = section_json(&sections, "reopen");
    assert_eq!(reopen["request_state"], "completed");
    assert_eq!(reopen["result"], "done\nnext");
    assert_eq!(reopen["source_session"], "session-source");
    assert_eq!(
        reopen["resumed_from"],
        serde_json::to_value(resumed_from()).unwrap()
    );
    assert!(
        reopen["request_id"]
            .as_str()
            .unwrap()
            .starts_with("request-")
    );
    let plain = &sections["reopen_plain"];
    let request_id = plain
        .lines()
        .nth(1)
        .and_then(|line| line.strip_prefix("request: "))
        .unwrap();
    assert!(request_id.starts_with("request-"));
    assert_eq!(
        plain.as_str(),
        format!(
            "session: {SESSION}\nrequest: {request_id}\nsource_session: session-source\n\ndone\nnext\n"
        )
    );
}

#[test]
fn finished_output_counts_retained_question_emissions() {
    const CHILD: &str = "AGENT_BRIDGE_TURN_RUN_QUESTION_FIXTURE";
    if std::env::var_os(CHILD).is_some() {
        for (label, json) in [("json", true), ("plain", false)] {
            let f = Fixture::new();
            let (claim, baseline) = claim_after_one_completed_turn(&f);
            let receipt = claim.receipt();
            // The fixture's manifest names Codex, whose adapter owns this record.
            std::fs::write(
                f.store
                    .directory()
                    .join(format!("codex-questions-{}.json", receipt.claim_token)),
                serde_json::to_vec(&serde_json::json!({
                    "schema": 1, "request_id": receipt.request_id,
                    "claim_token": receipt.claim_token, "incomplete": false,
                    "items": [{"id": "call_a", "questions": [{"title": "Which path?"}]}]
                }))
                .unwrap(),
            )
            .unwrap();
            publish_on_send(&f, claim.token().to_owned(), "done", "correlation");
            let extra = ResultExtra::new();
            let run = run_fixture(
                &f,
                timing(),
                Output {
                    detach: false,
                    json,
                },
                &extra,
                baseline,
            );
            let mut report = report();
            println!("SECTION_BEGIN {label}");
            run_with(
                &mut report,
                claim,
                Turn::FollowUp { prompt: "prompt" },
                &run,
                |_| unreachable!("delivery succeeded"),
                &f.fake,
                &f.checks,
            )
            .unwrap();
            println!("SECTION_END");
        }
        return;
    }
    let sections = capture("finished_output_counts_retained_question_emissions", CHILD);
    let value = section_json(&sections, "json");
    assert_eq!(value["ok"], true);
    assert_eq!(value["request_state"], "completed");
    assert_eq!(value["result"], "done");
    assert_eq!(value["question_emitted"], true);
    assert_eq!(value["question_emission_count"], 1);
    assert!(value.get("question_emissions").is_none());
    assert!(value.get("question_observation").is_none());
    let plain = &sections["plain"];
    let request_id = plain
        .lines()
        .nth(1)
        .and_then(|line| line.strip_prefix("request: "))
        .unwrap();
    assert_eq!(
        plain.as_str(),
        format!(
            "session: {SESSION}\nrequest: {request_id}\nquestion emissions retained: 1\n  show them: {PUBLIC_COMMAND} result {SESSION} --request {request_id} --json\n\ndone\n"
        )
    );
}

#[test]
fn detached_reopen_extra_is_rendered_without_a_result() {
    const CHILD: &str = "AGENT_BRIDGE_TURN_RUN_DETACHED_REOPEN_FIXTURE";
    if std::env::var_os(CHILD).is_some() {
        let f = Fixture::new();
        let claim = f.claim(true);
        let extra = reopen_extra();
        let run = run_fixture(
            &f,
            timing(),
            Output {
                detach: true,
                json: true,
            },
            &extra,
            0,
        );
        let mut gate = |_| Ok(());
        println!("SECTION_BEGIN detached");
        run_with(
            &mut report(),
            claim,
            Turn::Initial { gate: &mut gate },
            &run,
            |_| unreachable!("delivery succeeded"),
            &f.fake,
            &f.checks,
        )
        .unwrap();
        println!("SECTION_END");
        return;
    }
    let sections = capture("detached_reopen_extra_is_rendered_without_a_result", CHILD);
    let value = section_json(&sections, "detached");
    assert_eq!(value["request_state"], "accepted");
    assert!(value["result"].is_null());
    assert_eq!(value["source_session"], "session-source");
    assert_eq!(
        value["resumed_from"],
        serde_json::to_value(resumed_from()).unwrap()
    );
}

#[test]
fn hold_written_after_the_claim_refuses_before_send_with_the_addressed_error() {
    let f = Fixture::new();
    let (claim, baseline) = f.claim_ready();
    let request_id = claim.receipt().request_id.clone();
    let dir = f.store.directory().to_owned();
    *f.checks.before_begin.borrow_mut() = Some(Box::new(move || {
        hold::change(&Store::open_unchecked(&dir), false).unwrap();
    }));
    let extra = ResultExtra::new();
    let run = run_fixture(&f, timing(), waiting_json(), &extra, baseline);
    let mut report = report();
    let hooked = RefCell::new(Vec::new());
    let error = run_with(
        &mut report,
        claim,
        Turn::FollowUp { prompt: "prompt" },
        &run,
        |undelivered| {
            assert!(!undelivered.uncertain);
            hooked.borrow_mut().push(format!("{:#}", undelivered.error));
            undelivered.error
        },
        &f.fake,
        &f.checks,
    )
    .unwrap_err();
    assert!(format!("{error:#}").contains("is held"), "{error:#}");
    assert!(!f.calls().contains(&"send"));
    assert_eq!(hooked.borrow().as_slice(), [format!("{error:#}")]);
    assert_eq!(report.address(), Some((SESSION, request_id.as_str())));
    assert!(hold::read(&Reader::open_unchecked(f.store.directory())).unwrap());
    assert!(turn::current_claim_token(&f.store).unwrap().is_none());
}

#[test]
fn result_wait_timeout_keeps_the_inspect_context_and_skips_the_delivery_hook() {
    let f = Fixture::new();
    let (claim, baseline) = f.claim_ready();
    let extra = ResultExtra::new();
    let run = run_fixture(
        &f,
        Timing {
            deadline: Instant::now().checked_sub(Duration::from_secs(1)).unwrap(),
            requested: Duration::from_secs(7),
        },
        waiting_json(),
        &extra,
        baseline,
    );
    let error = run_with(
        &mut report(),
        claim,
        Turn::FollowUp { prompt: "prompt" },
        &run,
        |_| unreachable!("the delivery hook must not see a result timeout"),
        &f.fake,
        &f.checks,
    )
    .unwrap_err();
    assert_eq!(
        format!("{error:#}"),
        format!(
            "session {SESSION} in Windows Console did not return a successful result; use `{PUBLIC_COMMAND} inspect {SESSION}` to inspect its recorded state: timed out after 7 seconds"
        )
    );
    // The event wait's own deadline below the run's plain context.
    assert_eq!(
        crate::native::failure_kind::classify(&error),
        Some(crate::native::failure_kind::FailureKind::TimedOut)
    );
    assert!(f.calls().contains(&"send"));
    assert_eq!(f.store.status().unwrap().state, SessionState::Working);
    assert!(turn::current_claim_token(&f.store).unwrap().is_some());
    assert!(
        f.store
            .record(CoreRecord::Events)
            .path()
            .read_dir()
            .unwrap()
            .next()
            .is_none()
    );
}

#[test]
fn result_failure_keeps_the_inspect_context_and_skips_the_delivery_hook() {
    let f = Fixture::new();
    let (claim, baseline) = claim_after_one_completed_turn(&f);
    let token = claim.token().to_owned();
    let dir = f.store.directory().to_owned();
    *f.fake.on_send.borrow_mut() = Some(Box::new(move || {
        turn::Report::for_claim(
            &Store::open_unchecked(&dir),
            FirstPartyCli::Pi,
            Some(&token),
        )
        .fail("provider gave up", None, Some("correlation".into()))
        .unwrap();
    }));
    let extra = ResultExtra::new();
    let run = run_fixture(&f, timing(), waiting_json(), &extra, baseline);
    let error = run_with(
        &mut report(),
        claim,
        Turn::FollowUp { prompt: "prompt" },
        &run,
        |_| unreachable!("the delivery hook must not see a result failure"),
        &f.fake,
        &f.checks,
    )
    .unwrap_err();
    assert_eq!(
        format!("{error:#}"),
        format!(
            "session {SESSION} in Windows Console did not return a successful result; use `{PUBLIC_COMMAND} inspect {SESSION}` to inspect its recorded state: provider gave up"
        )
    );
}

#[test]
fn delivery_error_hook_receives_the_unwrapped_error_once() {
    #[derive(Debug)]
    struct Hooked;
    impl std::fmt::Display for Hooked {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("hooked")
        }
    }
    impl std::error::Error for Hooked {}
    for (initial, result) in [
        (false, "not sent"),
        (false, "uncertain"),
        (true, "not sent"),
    ] {
        let mut f = Fixture::new();
        f.fake.result = result;
        let (claim, baseline) = if initial {
            (f.claim(true), 0)
        } else {
            f.claim_ready()
        };
        let request_id = claim.receipt().request_id.clone();
        let extra = ResultExtra::new();
        let run = run_fixture(&f, timing(), waiting_json(), &extra, baseline);
        let seen = RefCell::new(Vec::new());
        let uncertain = RefCell::new(Vec::new());
        let hook = |undelivered: delivery::Undelivered| {
            let error = undelivered.error;
            seen.borrow_mut().push(format!("{error:#}"));
            uncertain.borrow_mut().push(undelivered.uncertain);
            error.context(Hooked)
        };
        let mut report = report();
        let mut gate = |_| Ok(());
        let error = if initial {
            run_with(
                &mut report,
                claim,
                Turn::Initial { gate: &mut gate },
                &run,
                hook,
                &f.fake,
                &f.checks,
            )
        } else {
            run_with(
                &mut report,
                claim,
                Turn::FollowUp { prompt: "prompt" },
                &run,
                hook,
                &f.fake,
                &f.checks,
            )
        }
        .unwrap_err();
        // Delivery's own wording, settled before the hook sees it (delivery/tests.rs pins it).
        let expected = if initial {
            "send cause"
        } else {
            "provider follow-up transport fake failed: failed to type into visible Windows Console session session-test: send cause"
        };
        assert_eq!(seen.borrow().as_slice(), [expected], "{initial} {result}");
        // The bit is Delivery's own settlement, not a reading of the text.
        assert_eq!(
            uncertain.borrow().as_slice(),
            [result == "uncertain"],
            "{initial} {result}"
        );
        assert!(error.downcast_ref::<Hooked>().is_some());
        assert_eq!(format!("{error:#}"), format!("hooked: {expected}"));
        assert_eq!(report.address(), Some((SESSION, request_id.as_str())));
        assert_eq!(
            turn::current_claim_token(&f.store).unwrap().is_some(),
            result == "uncertain",
            "{initial} {result}"
        );
    }
}

// The caller boundary tell keeps outside the Turn run: the report is addressed right
// after the Claim, so a refusal of the follow-up to a reopened conversation still
// carries the request id, and `run_tell` reads the gate from the typed refusal.
#[test]
fn tell_refusal_after_the_claim_leaves_the_request_id_and_gate_on_the_report() {
    let f = Fixture::new();
    let (mut claim, _) = f.claim_ready();
    let mut report = TurnReport::new(
        true,
        serde_json::Map::from_iter([("session".into(), serde_json::json!(SESSION))]),
    );
    let request_id = claim.receipt().request_id.clone();
    report.addressed(SESSION.to_owned(), request_id.clone());
    let resumed_from = resumed_from();
    let outcome: Result<()> = refuse_follow_up_to_shared_conversation(
        FirstPartyCli::Pi,
        f.store.directory(),
        SESSION,
        Some(&resumed_from),
        Instant::now() + Duration::from_secs(5),
        &mut claim,
        &SessionState::Ready,
    );
    drop(claim);
    let gate = outcome.as_ref().err().and_then(reopen_refusal_gate);
    assert_eq!(gate, Some(ReopenGate::ReopenVerificationFailed));
    assert_eq!(report.address(), Some((SESSION, request_id.as_str())));
    assert!(format!("{:#}", outcome.unwrap_err()).starts_with(&format!(
        "follow-up to reopened session {SESSION} was refused before delivery"
    )));
    assert!(!f.calls().contains(&"send"));
    assert!(turn::current_claim_token(&f.store).unwrap().is_none());
    assert_eq!(f.store.status().unwrap().state, SessionState::Ready);
}

// Read with `tabcli screen` on 2026-12-17 from Codex signed out (an empty CODEX_HOME):
// codex-cli 0.178.0 in tmux on Linux and codex-cli 0.175.0 in Herdr on macOS.
fn sign_in(fixture: &str) -> String {
    serde_json::from_str(fixture).unwrap()
}
const SIGN_IN_TMUX: &str =
    include_str!("../provider/codex/launch/paste/fixtures/codex-0.178.0/sign-in-menu-tmux.txt");
const SIGN_IN_HERDR: &str =
    include_str!("../provider/codex/launch/paste/fixtures/codex-0.175.0/sign-in-menu-herdr.txt");
const COMPOSER: &str = "› Ask Codex to do anything\n\n  gpt-6.2-astra high · ~/ws\n";
// Longer than the wait's 200 ms between rounds, so that the interval decides when a look is due.
const LOOK: Duration = Duration::from_millis(250);
// Not the first delay, so that a test tells the two apart.
const EVERY: Duration = Duration::from_millis(500);

/// Each read's directory, session id, surface, deadline and start.
type Reads = std::rc::Rc<
    RefCell<
        Vec<(
            std::path::PathBuf,
            String,
            crate::native::terminal::TerminalSession,
            Instant,
            Instant,
        )>,
    >,
>;

/// A Codex session on a `kind` surface whose looks are due every `EVERY` from `LOOK` until
/// `until`, whose screen is `screen`, and the reads that reached it.
fn signed_out_fixture(
    kind: &str,
    until: Duration,
    screen: impl Fn(&Path) -> Result<String> + 'static,
) -> (Fixture, Reads) {
    let mut f = Fixture::new();
    f.surface =
        serde_json::from_value(serde_json::json!({"terminal": kind, "session_id": "surface"}))
            .unwrap();
    let reads = Reads::default();
    let seen = reads.clone();
    *f.checks.initial_wait.borrow_mut() =
        Some(crate::native::delivery::test_support::InitialWaitFake {
            times: (LOOK, EVERY, until),
            screen: Box::new(move |context, deadline| {
                seen.borrow_mut().push((
                    context.directory.to_owned(),
                    context.session_id.to_owned(),
                    context.surface.clone(),
                    deadline,
                    Instant::now(),
                ));
                screen(context.directory)
            }),
        });
    (f, reads)
}

fn codex_run<'a>(
    f: &'a Fixture,
    deadline: Instant,
    detach: bool,
    extra: &'a ResultExtra,
) -> TurnRun<'a> {
    let mut run = run_fixture(
        f,
        Timing {
            deadline,
            requested: Duration::from_secs(9),
        },
        Output { detach, json: true },
        extra,
        0,
    );
    run.facts.provider = FirstPartyCli::Codex;
    run
}

fn run_launch_argument(f: &Fixture, claim: turn::Claim, run: &TurnRun<'_>) -> Result<()> {
    run_with(
        &mut report(),
        claim,
        Turn::Initial {
            gate: &mut |_| Ok(()),
        },
        run,
        |_| unreachable!("a launch argument is sent"),
        &crate::native::delivery::LAUNCH_ARGUMENT,
        &f.checks,
    )
}

/// The initial Claim as the wrapper leaves it once Codex runs with its prompt argument.
fn launched_claim(f: &Fixture) -> turn::Claim {
    let claim = f.claim(true);
    let mut status = f.store.status().unwrap();
    status.state = SessionState::Running;
    f.store
        .record(CoreRecord::Status)
        .write_json(&status)
        .unwrap();
    claim
}

fn no_events(f: &Fixture) -> bool {
    f.store
        .record(CoreRecord::Events)
        .path()
        .read_dir()
        .unwrap()
        .next()
        .is_none()
}

/// The record Codex's `UserPromptSubmit` hook leaves when it binds a turn to the Claim.
fn write_binding(directory: &Path, token: &str) {
    std::fs::write(
        directory.join(format!("codex-turn-{token}.json")),
        serde_json::to_vec(&serde_json::json!({
            "schema": 1,
            "claim_token": token,
            "thread_id": "019b2a4e-0000-7000-8000-000000000000",
            "turn_id": "turn-1",
            "transcript_path": "/rollout.jsonl",
            "bound_unix_ms": 1,
        }))
        .unwrap(),
    )
    .unwrap();
}

/// The current Claim token of the session at `directory`.
fn claim_token(directory: &Path) -> String {
    turn::current_claim_token(&Store::open_unchecked(directory))
        .unwrap()
        .unwrap()
}

#[test]
fn a_waiting_ask_ends_when_codex_shows_its_sign_in_menu_and_the_request_stays_pending() {
    for (kind, menu) in [
        ("tmux", sign_in(SIGN_IN_TMUX)),
        ("herdr", sign_in(SIGN_IN_HERDR)),
    ] {
        let count = std::cell::Cell::new(0);
        // A failed read and another screen come first, and change nothing.
        let (f, reads) = signed_out_fixture(kind, Duration::from_secs(60), move |_| {
            count.set(count.get() + 1);
            match count.get() {
                1 => anyhow::bail!("the terminal did not answer"),
                2 => Ok(COMPOSER.to_owned()),
                _ => Ok(menu.clone()),
            }
        });
        let claim = launched_claim(&f);
        let token = claim.token().to_owned();
        let extra = ResultExtra::new();
        let started = Instant::now();
        let deadline = started + Duration::from_secs(20);
        let error =
            run_launch_argument(&f, claim, &codex_run(&f, deadline, false, &extra)).unwrap_err();
        let rendered = format!("{error:#}");
        assert!(
            rendered.contains("Codex shows its sign-in screen"),
            "{kind}: {rendered}"
        );
        assert!(rendered.contains("codex login"), "{rendered}");
        assert!(!rendered.contains("timed out"), "{rendered}");
        assert_eq!(crate::native::failure_kind::classify(&error), None);
        assert!(started.elapsed() < Duration::from_secs(5));
        // Three looks: the first after the first-look delay, each next one an interval later,
        // each read with a budget of 2 s, never past the request deadline.
        let reads = reads.borrow().clone();
        assert_eq!(reads.len(), 3);
        let mut earliest = started + LOOK;
        for (directory, id, surface, read_deadline, at) in reads {
            assert_eq!(
                (directory.as_path(), id.as_str(), &surface),
                (f.store.directory(), SESSION, &f.surface)
            );
            assert!(read_deadline <= deadline.min(at + Duration::from_secs(2)));
            assert!(read_deadline >= at + Duration::from_millis(1500));
            assert!(at >= earliest, "{kind}: {:?}", earliest - at);
            earliest = at + EVERY;
        }
        // Not failed and not released: Codex goes on with the prompt after a sign-in.
        assert_eq!(claim_token(f.store.directory()), token);
        assert!(no_events(&f));
    }
}

#[test]
fn no_look_starts_in_the_last_seconds_before_the_request_deadline() {
    let (f, reads) =
        signed_out_fixture("tmux", Duration::from_secs(60), |_| Ok(COMPOSER.to_owned()));
    let claim = launched_claim(&f);
    let extra = ResultExtra::new();
    let started = Instant::now();
    // Written out, so that a longer margin, which leaves no time for the look, fails here.
    let deadline = started + Duration::from_secs(4);
    let error =
        run_launch_argument(&f, claim, &codex_run(&f, deadline, false, &extra)).unwrap_err();
    assert!(format!("{error:#}").contains("timed out"), "{error:#}");
    let reads = reads.borrow();
    assert!(!reads.is_empty());
    // A read lasts 2 s at most, so every one leaves the wait a second.
    for read in reads.iter() {
        assert!(read.3 + Duration::from_millis(900) <= deadline);
    }
}

#[test]
fn a_waiting_ask_reads_no_screen_once_codex_bound_the_turn() {
    crate::native::delivery::test_support::bound_checks();
    let (f, reads) = signed_out_fixture("tmux", Duration::from_secs(60), |_| {
        Ok(sign_in(SIGN_IN_TMUX))
    });
    let claim = launched_claim(&f);
    write_binding(f.store.directory(), claim.token());
    let extra = ResultExtra::new();
    let error = run_launch_argument(
        &f,
        claim,
        &codex_run(
            &f,
            Instant::now() + NO_READ_BEFORE_DEADLINE + LOOK * 8,
            false,
            &extra,
        ),
    )
    .unwrap_err();
    assert!(format!("{error:#}").contains("timed out"), "{error:#}");
    assert!(reads.borrow().is_empty());
    // Asked once an interval in the two seconds in which a look may start, not in every round.
    let checks = crate::native::delivery::test_support::bound_checks();
    assert!((1..=5).contains(&checks), "{checks}");
}

#[test]
fn looks_stop_at_the_declared_end_of_looking() {
    // An ordinary request that runs longer reads nothing more.
    let until = LOOK * 8;
    let (f, reads) = signed_out_fixture("tmux", until, |_| Ok(COMPOSER.to_owned()));
    let claim = launched_claim(&f);
    let extra = ResultExtra::new();
    let started = Instant::now();
    let error = run_launch_argument(
        &f,
        claim,
        &codex_run(
            &f,
            started + NO_READ_BEFORE_DEADLINE + LOOK * 14,
            false,
            &extra,
        ),
    )
    .unwrap_err();
    assert!(format!("{error:#}").contains("timed out"), "{error:#}");
    let reads = reads.borrow();
    assert!(reads.len() >= 2, "{}", reads.len());
    let last = reads.last().unwrap().4;
    assert!(
        last < started + until + Duration::from_millis(50),
        "{:?}",
        last - started
    );
}

#[test]
fn a_result_published_while_codex_shows_the_menu_is_the_answer() {
    // The result is published during the read that shows the menu: the next round finds it.
    let (f, reads) = signed_out_fixture("tmux", Duration::from_secs(60), |directory| {
        let token = claim_token(directory);
        turn::Report::for_claim(
            &Store::open_unchecked(directory),
            FirstPartyCli::Codex,
            Some(&token),
        )
        .complete("answer", None, None)
        .unwrap();
        Ok(sign_in(SIGN_IN_TMUX))
    });
    let claim = launched_claim(&f);
    let extra = ResultExtra::new();
    run_launch_argument(
        &f,
        claim,
        &codex_run(&f, Instant::now() + Duration::from_secs(20), false, &extra),
    )
    .unwrap();
    assert_eq!(reads.borrow().len(), 1);
}

#[test]
fn a_result_published_during_the_slowest_last_read_is_returned() {
    let extra = ResultExtra::new();
    let (f, reads) = signed_out_fixture("tmux", Duration::from_secs(60), move |directory| {
        let token = claim_token(directory);
        turn::Report::for_claim(
            &Store::open_unchecked(directory),
            FirstPartyCli::Codex,
            Some(&token),
        )
        .complete("answer", None, None)
        .unwrap();
        std::thread::sleep(SCREEN_READ_LIMIT);
        anyhow::bail!("the terminal did not answer")
    });
    let claim = launched_claim(&f);
    // The first look is due just before no look may start.
    let deadline = Instant::now() + NO_READ_BEFORE_DEADLINE + LOOK * 2;
    run_launch_argument(&f, claim, &codex_run(&f, deadline, false, &extra)).unwrap();
    assert_eq!(reads.borrow().len(), 1);
}

#[test]
fn a_menu_read_after_the_claim_changed_ends_nothing() {
    // During the read that shows the menu, Codex binds its turn (someone signed in), a binding
    // record appears that cannot be read, or the Claim becomes another request's: the request
    // is not shown to be an unbound one of this caller, and no further screen is read.
    // Looks may start until the deadline, so that later looks stay due without the margin's wait.
    super::NO_READ_MARGIN.set(Duration::ZERO);
    for change in ["bound", "unreadable binding", "other claim"] {
        let (f, reads) = signed_out_fixture("tmux", Duration::from_secs(60), move |directory| {
            let token = claim_token(directory);
            match change {
                "bound" => write_binding(directory, &token),
                "unreadable binding" => {
                    std::fs::write(directory.join(format!("codex-turn-{token}.json")), b"{}")
                        .unwrap()
                }
                _ => std::fs::write(
                    Store::open_unchecked(directory)
                        .record(CoreRecord::TurnClaim)
                        .path(),
                    b"1-2-0",
                )
                .unwrap(),
            }
            Ok(sign_in(SIGN_IN_TMUX))
        });
        let claim = launched_claim(&f);
        let extra = ResultExtra::new();
        let error = run_launch_argument(
            &f,
            claim,
            &codex_run(&f, Instant::now() + LOOK * 8, false, &extra),
        )
        .unwrap_err();
        assert!(
            format!("{error:#}").contains("timed out"),
            "{change}: {error:#}"
        );
        assert_eq!(reads.borrow().len(), 1, "{change}");
    }
}

#[test]
fn no_look_after_the_waiting_command_has_returned() {
    // The session ends during the first read: the wait returns with the Claim retained, and
    // nothing reads the screen after that.
    let (f, reads) = signed_out_fixture("tmux", Duration::from_secs(60), |directory| {
        let store = Store::open_unchecked(directory);
        let mut status = store.status().unwrap();
        status.state = SessionState::Failed;
        status.error = Some("ended".into());
        store
            .record(CoreRecord::Status)
            .write_json(&status)
            .unwrap();
        Ok(COMPOSER.to_owned())
    });
    let claim = launched_claim(&f);
    let extra = ResultExtra::new();
    let error = run_launch_argument(
        &f,
        claim,
        &codex_run(&f, Instant::now() + Duration::from_secs(20), false, &extra),
    )
    .unwrap_err();
    assert!(format!("{error:#}").contains("ended"), "{error:#}");
    std::thread::sleep(LOOK * 4);
    assert_eq!(reads.borrow().len(), 1);
}

#[test]
fn only_a_waiting_launch_argument_on_a_quiet_surface_reads_the_screen() {
    // Terminal.app and iTerm2 read through Apple events; Ghostty and Warp cannot read. No run
    // asks for the observation, which is what any look starts from; looks may start until the
    // deadline, so that a look would be due in each run without the margin's wait.
    super::NO_READ_MARGIN.set(Duration::ZERO);
    crate::native::delivery::test_support::initial_waits();
    for kind in ["apple-terminal", "iterm2", "ghostty", "warp"] {
        let (f, reads) =
            signed_out_fixture(kind, Duration::from_secs(60), |_| Ok(sign_in(SIGN_IN_TMUX)));
        let claim = launched_claim(&f);
        let extra = ResultExtra::new();
        let error = run_launch_argument(
            &f,
            claim,
            &codex_run(&f, Instant::now() + LOOK * 2, false, &extra),
        )
        .unwrap_err();
        assert!(
            format!("{error:#}").contains("timed out"),
            "{kind}: {error:#}"
        );
        assert!(reads.borrow().is_empty(), "{kind}");
        assert_eq!(
            crate::native::delivery::test_support::initial_waits(),
            0,
            "{kind}"
        );
    }
    // A prompt delivered after launch, and a follow-up, passed their own checks.
    let (f, reads) = signed_out_fixture("tmux", Duration::from_secs(60), |_| {
        Ok(sign_in(SIGN_IN_TMUX))
    });
    let extra = ResultExtra::new();
    let run = codex_run(&f, Instant::now() + LOOK * 2, false, &extra);
    let claim = f.claim(true);
    let initial = run_with(
        &mut report(),
        claim,
        Turn::Initial {
            gate: &mut |_| Ok(()),
        },
        &run,
        |_| unreachable!("the fake sends"),
        &f.fake,
        &f.checks,
    );
    assert!(format!("{:#}", initial.unwrap_err()).contains("timed out"));
    let (f, follow_reads) = signed_out_fixture("tmux", Duration::from_secs(60), |_| {
        Ok(sign_in(SIGN_IN_TMUX))
    });
    let (claim, _) = f.claim_ready();
    let run = codex_run(&f, Instant::now() + LOOK * 2, false, &extra);
    let follow = run_with(
        &mut report(),
        claim,
        Turn::FollowUp { prompt: "prompt" },
        &run,
        |_| unreachable!("the fake sends"),
        &f.fake,
        &f.checks,
    );
    assert!(format!("{:#}", follow.unwrap_err()).contains("timed out"));
    assert!(reads.borrow().is_empty());
    assert!(follow_reads.borrow().is_empty());
    assert_eq!(crate::native::delivery::test_support::initial_waits(), 0);
}

#[test]
fn a_detached_ask_reads_no_screen() {
    let (f, reads) = signed_out_fixture("tmux", Duration::from_secs(60), |_| {
        Ok(sign_in(SIGN_IN_TMUX))
    });
    let claim = launched_claim(&f);
    let extra = ResultExtra::new();
    let run = codex_run(&f, Instant::now() + Duration::from_secs(20), true, &extra);
    run_launch_argument(&f, claim, &run).unwrap();
    std::thread::sleep(LOOK * 4);
    assert!(reads.borrow().is_empty());
}

/// The Turn whose send ends uncertain after `on_send` ran, as `ask` (initial) or `tell`
/// runs it: the run's outcome and the uncertain bit of every call of the delivery hook.
fn run_uncertain(
    f: &Fixture,
    initial: bool,
    claim: turn::Claim,
    baseline: usize,
    on_send: impl FnOnce(&Path, &requests::Receipt) + 'static,
) -> (Result<()>, Vec<bool>) {
    assert_eq!(f.fake.result, "uncertain");
    let dir = f.store.directory().to_owned();
    let receipt = claim.receipt().clone();
    *f.fake.on_send.borrow_mut() = Some(Box::new(move || on_send(&dir, &receipt)));
    let extra = ResultExtra::new();
    let run = run_fixture(f, timing(), waiting_json(), &extra, baseline);
    let hooked = RefCell::new(Vec::new());
    let hook = |undelivered: delivery::Undelivered| {
        hooked.borrow_mut().push(undelivered.uncertain);
        undelivered.error
    };
    let mut gate = |_| Ok(());
    let turn = if initial {
        Turn::Initial { gate: &mut gate }
    } else {
        Turn::FollowUp { prompt: "prompt" }
    };
    let outcome = run_with(&mut report(), claim, turn, &run, hook, &f.fake, &f.checks);
    (outcome, hooked.into_inner())
}

/// An initial Claim at baseline zero, or a follow-up Claim after one completed turn.
fn uncertain_claim(f: &Fixture, initial: bool) -> (turn::Claim, usize) {
    if initial {
        (f.claim(true), 0)
    } else {
        claim_after_one_completed_turn(f)
    }
}

fn claim_path(dir: &Path) -> std::path::PathBuf {
    Reader::open_unchecked(dir)
        .record(CoreRecord::TurnClaim)
        .path()
        .to_owned()
}

fn event_path(dir: &Path, receipt: &requests::Receipt) -> std::path::PathBuf {
    Reader::open_unchecked(dir)
        .event(&receipt.event_file)
        .path()
        .to_owned()
}

fn complete_for(dir: &Path, token: &str, message: &str) {
    turn::Report::for_claim(&Store::open_unchecked(dir), FirstPartyCli::Pi, Some(token))
        .complete(
            message,
            Some("pi-session".into()),
            Some("correlation".into()),
        )
        .unwrap();
}

// The adapter could not confirm its send, but the Claim it was sending for was retired by its
// own request's published Result before it returned (#534 review: Codex's injected paste reads
// the binding every 250 ms, and a turn can complete between two reads). That Result is the
// request's answer: the run waits for it and prints it instead of a delivery failure.
#[test]
fn an_uncertain_send_whose_claim_its_own_result_retired_returns_that_result() {
    const CHILD: &str = "AGENT_BRIDGE_TURN_RUN_RETIRED_BY_OWN_RESULT_FIXTURE";
    if std::env::var_os(CHILD).is_some() {
        for initial in [true, false] {
            let mut f = Fixture::new();
            let (claim, baseline) = uncertain_claim(&f, initial);
            f.fake.result = "uncertain";
            println!(
                "SECTION_BEGIN {}",
                if initial { "initial" } else { "follow" }
            );
            let (outcome, hooked) = run_uncertain(&f, initial, claim, baseline, |dir, receipt| {
                complete_for(dir, &receipt.claim_token, "done")
            });
            println!("SECTION_END");
            assert_eq!(hooked, [false; 0], "{initial}");
            outcome.unwrap();
            assert!(turn::current_claim_token(&f.store).unwrap().is_none());
            assert_eq!(f.store.status().unwrap().state, SessionState::Ready);
            assert!(!f.store.record(CoreRecord::InitialPrompt).present().unwrap());
        }
        return;
    }
    let sections = capture(
        "an_uncertain_send_whose_claim_its_own_result_retired_returns_that_result",
        CHILD,
    );
    assert_eq!(sections.len(), 2);
    for label in ["initial", "follow"] {
        let value = section_json(&sections, label);
        assert_eq!(value["ok"], true, "{label}");
        assert_eq!(value["request_state"], "completed", "{label}");
        assert_eq!(value["result"], "done", "{label}");
        assert_eq!(value["turn_id"], "correlation", "{label}");
    }
}

// The same retirement by a Result that carries the provider's error: the wait reports that
// error as the request's failure, and the delivery hook is not called.
#[test]
fn an_uncertain_send_whose_own_failed_result_retired_its_claim_reports_that_failure() {
    // A turn failure as Pi records it, and as Agy records a turn it gives up on (its
    // conversation id, no turn id); neither carries a provenance.
    type Fail = fn(&Path, &requests::Receipt);
    let shapes: [(&str, Fail); 2] = [
        ("pi", |dir, receipt| {
            turn::Report::for_claim(
                &Store::open_unchecked(dir),
                FirstPartyCli::Pi,
                Some(&receipt.claim_token),
            )
            .fail("provider gave up", None, Some("correlation".into()))
            .unwrap()
        }),
        ("agy", |dir, receipt| {
            turn::Report::for_claim(
                &Store::open_unchecked(dir),
                FirstPartyCli::Agy,
                Some(&receipt.claim_token),
            )
            .fail("provider gave up", Some("conversation".into()), None)
            .unwrap()
        }),
    ];
    for (initial, (shape, fail)) in [true, false]
        .into_iter()
        .flat_map(|i| shapes.map(|s| (i, s)))
    {
        let initial_label = format!("{initial} {shape}");
        let mut f = Fixture::new();
        let (claim, baseline) = uncertain_claim(&f, initial);
        f.fake.result = "uncertain";
        let (outcome, hooked) = run_uncertain(&f, initial, claim, baseline, fail);
        let initial = initial_label;
        assert_eq!(hooked, [false; 0], "{initial}");
        assert_eq!(
            format!("{:#}", outcome.unwrap_err()),
            format!(
                "session {SESSION} in Windows Console did not return a successful result; use `{PUBLIC_COMMAND} inspect {SESSION}` to inspect its recorded state: provider gave up"
            ),
            "{initial}"
        );
    }
}

// Every other way the Claim can be gone or replaced while the send was uncertain leaves the
// delivery failure exactly as before: the hook sees the uncertain send's own error.
#[test]
fn an_uncertain_send_stays_a_delivery_failure_unless_its_own_result_retired_the_claim() {
    type Change = fn(&Path, &requests::Receipt);
    let cases: [(&str, Change); 8] = [
        ("released without a result", |dir, _| {
            fs::remove_file(claim_path(dir)).unwrap()
        }),
        ("another request's claim", |dir, _| {
            fs::write(claim_path(dir), "1-2-3").unwrap()
        }),
        ("closed after its result", |dir, receipt| {
            complete_for(dir, &receipt.claim_token, "done");
            let store = Store::open_unchecked(dir);
            let mut closed = store.status().unwrap();
            closed.state = SessionState::Closed;
            store.write_closed(&closed).unwrap();
        }),
        ("unreadable receipt", |dir, receipt| {
            complete_for(dir, &receipt.claim_token, "done");
            let reader = Reader::open_unchecked(dir);
            fs::write(
                requests::receipt_record(&reader, &receipt.claim_token).path(),
                "{",
            )
            .unwrap();
        }),
        ("missing result", |dir, receipt| {
            complete_for(dir, &receipt.claim_token, "done");
            fs::remove_file(event_path(dir, receipt)).unwrap();
        }),
        ("unreadable result", |dir, receipt| {
            complete_for(dir, &receipt.claim_token, "done");
            fs::write(event_path(dir, receipt), "{").unwrap();
        }),
        (
            "result committed while the claim is still held",
            |dir, receipt| {
                complete_for(dir, &receipt.claim_token, "done");
                let store = Store::open_unchecked(dir);
                let event = store.event_strict(&receipt.event_file).unwrap();
                let mut pending =
                    turn::PendingTurnCompletion::new(&receipt.claim_token, event, None).unwrap();
                pending.event_file = receipt.event_file.clone();
                store.write_completion(&pending).unwrap();
                fs::write(claim_path(dir), &receipt.claim_token).unwrap();
            },
        ),
        ("result that its journal does not match", |dir, receipt| {
            complete_for(dir, &receipt.claim_token, "done");
            let store = Store::open_unchecked(dir);
            let event = store.event_strict(&receipt.event_file).unwrap();
            let mut pending =
                turn::PendingTurnCompletion::new(&receipt.claim_token, event, None).unwrap();
            pending.event_file = receipt.event_file.clone();
            pending.event.message = "other".into();
            store.write_completion(&pending).unwrap();
        }),
    ];
    for (label, change) in cases {
        let mut f = Fixture::new();
        let (claim, baseline) = uncertain_claim(&f, false);
        f.fake.result = "uncertain";
        let (outcome, hooked) = run_uncertain(&f, false, claim, baseline, change);
        assert_eq!(hooked, [true], "{label}");
        assert_eq!(
            format!("{:#}", outcome.unwrap_err()),
            "provider follow-up transport fake failed: failed to type into visible Windows Console session session-test: send cause",
            "{label}"
        );
    }
}

/// A follow-up whose send is uncertain after `change` ran: the delivery hook's uncertain bits
/// and the run's error text.
fn uncertain_follow_up(
    change: impl FnOnce(&Path, &requests::Receipt) + 'static,
) -> (Vec<bool>, String) {
    let mut f = Fixture::new();
    let (claim, baseline) = uncertain_claim(&f, false);
    f.fake.result = "uncertain";
    let (outcome, hooked) = run_uncertain(&f, false, claim, baseline, change);
    (hooked, format!("{:#}", outcome.unwrap_err()))
}

const SEND_CAUSE: &str = "provider follow-up transport fake failed: failed to type into visible Windows Console session session-test: send cause";

// A monitor that failed about itself publishes a failure for the current request without
// knowing whether the provider got the prompt; that is no evidence that the send arrived.
#[test]
fn a_monitor_failure_about_itself_leaves_the_send_uncertain() {
    let (hooked, error) = uncertain_follow_up(|dir, _| {
        turn::Report::monitor_failure(
            &Store::open_unchecked(dir),
            FirstPartyCli::Pi,
            "Pi result recovery monitor failed: boom",
        )
        .unwrap()
    });
    assert_eq!(hooked, [true]);
    assert_eq!(error, SEND_CAUSE);
}

// Event names follow the wall clock. After it moved back, an earlier request's answer sorts
// after this request's own failed Result: the run must report this request's own Result.
#[test]
fn a_converted_send_reads_its_own_result_and_not_an_answer_sorted_after_it() {
    let mut f = Fixture::new();
    let (earlier, _) = f.claim_ready();
    let earlier_event = earlier.receipt().event_file.clone();
    publish_on_send(
        &f,
        earlier.token().to_owned(),
        "earlier answer",
        "correlation",
    );
    f.follow(earlier).unwrap();
    let (claim, baseline) = f.claim_ready();
    assert_eq!(baseline, 1);
    f.fake.result = "uncertain";
    let (outcome, hooked) = run_uncertain(&f, false, claim, baseline, move |dir, receipt| {
        turn::Report::for_claim(
            &Store::open_unchecked(dir),
            FirstPartyCli::Pi,
            Some(&receipt.claim_token),
        )
        .fail("provider gave up", None, Some("correlation".into()))
        .unwrap();
        let events = Reader::open_unchecked(dir)
            .record(CoreRecord::Events)
            .path()
            .to_owned();
        let later = "event-99999999999999999999-1.json";
        assert!(later > receipt.event_file.as_str());
        fs::rename(events.join(&earlier_event), events.join(later)).unwrap();
    });
    assert_eq!(hooked, [false; 0]);
    assert!(
        format!("{:#}", outcome.unwrap_err()).ends_with(": provider gave up"),
        "the earlier answer was returned"
    );
}

// The stored receipt must be the one the Claim holds: one redirected to the earlier
// request's event, or naming another request, proves nothing about this request.
#[test]
fn a_stored_receipt_that_differs_from_the_held_one_leaves_the_send_uncertain() {
    let (hooked, error) = uncertain_follow_up(|dir, receipt| {
        let reader = Reader::open_unchecked(dir);
        let earlier = requests::list(&reader)
            .unwrap()
            .receipts
            .into_iter()
            .find(|r| r.claim_token != receipt.claim_token)
            .unwrap();
        let mut redirected = receipt.clone();
        redirected.event_file = earlier.event_file;
        fs::write(
            requests::receipt_record(&reader, &receipt.claim_token).path(),
            serde_json::to_vec(&redirected).unwrap(),
        )
        .unwrap();
        // The wrapper ends without completing this request.
        fs::remove_file(claim_path(dir)).unwrap();
        crate::native::session::update_status(
            dir,
            SessionState::Failed,
            None,
            Some("wrapper exited".into()),
        )
        .unwrap();
    });
    assert_eq!(hooked, [true], "redirected event: {error}");
    assert_eq!(error, SEND_CAUSE);
    let (hooked, error) = uncertain_follow_up(|dir, receipt| {
        complete_for(dir, &receipt.claim_token, "done");
        let reader = Reader::open_unchecked(dir);
        let mut renamed = receipt.clone();
        renamed.request_id = "request-1-2-3".into();
        fs::write(
            requests::receipt_record(&reader, &receipt.claim_token).path(),
            serde_json::to_vec(&renamed).unwrap(),
        )
        .unwrap();
    });
    assert_eq!(hooked, [true], "another request id: {error}");
    assert_eq!(error, SEND_CAUSE);
}

// A linked `events/` would carry the publication read outside the session directory.
#[test]
fn a_linked_events_directory_leaves_the_send_uncertain() {
    let (hooked, error) = uncertain_follow_up(|dir, receipt| {
        complete_for(dir, &receipt.claim_token, "done");
        let events = Reader::open_unchecked(dir)
            .record(CoreRecord::Events)
            .path()
            .to_owned();
        let real = dir.join("events-elsewhere");
        fs::rename(&events, &real).unwrap();
        assert!(crate::native::tests::link_directory(&real, &events));
    });
    assert_eq!(hooked, [true], "{error}");
    assert_eq!(error, SEND_CAUSE);
}

// The run reads the converted Result by name after Delivery released the lock, so the read
// checks `events/` again: a link planted after Delivery's check is refused, not followed.
#[test]
fn reading_a_published_result_by_name_refuses_a_linked_events_directory() {
    let f = Fixture::new();
    let (mut claim, _) = f.claim_ready();
    claim.begin_delivery().unwrap();
    let receipt = claim.receipt().clone();
    let dir = f.store.directory().to_owned();
    complete_for(&dir, &receipt.claim_token, "done");
    drop(claim);
    assert_eq!(
        turn::published_result(
            &f.store,
            &receipt.event_file,
            Instant::now() + Duration::from_secs(5)
        )
        .unwrap()
        .message,
        "done"
    );
    let events = f.store.record(CoreRecord::Events).path().to_owned();
    let real = dir.join("events-elsewhere");
    fs::rename(&events, &real).unwrap();
    assert!(crate::native::tests::link_directory(&real, &events));
    let error = turn::published_result(
        &f.store,
        &receipt.event_file,
        Instant::now() + Duration::from_secs(5),
    )
    .unwrap_err();
    assert!(
        format!("{error:#}").contains("events directory"),
        "{error:#}"
    );
}

// The Result read by name goes through the wait's convergence first: a completion journal
// left after the claim was released is recovered and removed, as the wait does.
#[test]
fn a_converted_send_converges_a_journal_left_behind_before_reading_its_result() {
    let mut f = Fixture::new();
    let (claim, baseline) = uncertain_claim(&f, false);
    f.fake.result = "uncertain";
    let (outcome, hooked) = run_uncertain(&f, false, claim, baseline, |dir, receipt| {
        complete_for(dir, &receipt.claim_token, "done");
        let store = Store::open_unchecked(dir);
        let event = store.event_strict(&receipt.event_file).unwrap();
        let mut pending =
            turn::PendingTurnCompletion::new(&receipt.claim_token, event, None).unwrap();
        pending.event_file = receipt.event_file.clone();
        store.write_completion(&pending).unwrap();
    });
    assert_eq!(hooked, [false; 0]);
    outcome.unwrap();
    assert!(!f.store.record(CoreRecord::Completion).present().unwrap());
}

/// Another process's hold on the session's lifecycle lock, or with `status` its status lock,
/// taken on request from a thread of its own. A wait that cannot return while the lock is held
/// gets it back after a minute.
struct Holder {
    take: std::sync::mpsc::Sender<()>,
    held: std::sync::mpsc::Receiver<()>,
    release: std::sync::mpsc::Sender<()>,
    released: std::sync::mpsc::Receiver<()>,
    thread: std::thread::JoinHandle<bool>,
}

impl Holder {
    fn new(dir: &Path) -> std::rc::Rc<Self> {
        Self::holding(dir, false)
    }
    fn holding(dir: &Path, status: bool) -> std::rc::Rc<Self> {
        use std::sync::mpsc::channel;
        let dir = dir.to_owned();
        let (take, take_asked) = channel();
        let (now_held, held) = channel();
        let (release, release_asked) = channel();
        let (now_released, released) = channel();
        let thread = std::thread::spawn(move || {
            if take_asked.recv().is_err() {
                return false;
            }
            let store = Store::open_unchecked(&dir);
            let lock: Box<dyn std::any::Any> = if status {
                Box::new(store.lock_status().unwrap())
            } else {
                Box::new(store.lock().unwrap())
            };
            now_held.send(()).unwrap();
            let asked = release_asked.recv_timeout(Duration::from_secs(60)).is_ok();
            drop(lock);
            let _ = now_released.send(());
            asked
        });
        std::rc::Rc::new(Self {
            take,
            held,
            release,
            released,
            thread,
        })
    }
    fn take(&self) {
        self.take.send(()).unwrap();
        self.held.recv().unwrap();
    }
    fn release(&self) {
        let _ = self.release.send(());
        let _ = self.released.recv();
    }
    /// Whether the lock was released on request, not by the watchdog.
    fn join(self: std::rc::Rc<Self>) -> bool {
        let _ = self.release.send(());
        let this = std::rc::Rc::into_inner(self).expect("the holder is shared no more");
        this.thread.join().unwrap()
    }
}

/// When the fake sends: journal the Claim's completion as "new" without publishing it, as a
/// completer that stopped before recovery leaves it, and let `holder` take the lifecycle lock.
fn journal_and_hold_on_send(
    f: &Fixture,
    receipt: &requests::Receipt,
    holder: &std::rc::Rc<Holder>,
) {
    let dir = f.store.directory().to_owned();
    let receipt = receipt.clone();
    let holder = holder.clone();
    *f.fake.on_send.borrow_mut() = Some(Box::new(move || {
        let event = crate::native::session::schema::SessionEvent {
            cancelled: false,
            provider: "pi".into(),
            message: "new".into(),
            error: None,
            provider_session_id: Some("pi-session".into()),
            turn_id: Some("correlation".into()),
            created_unix_ms: Some(1),
            provenance: None,
            usage: None,
            usage_error: None,
        };
        let mut pending =
            turn::PendingTurnCompletion::new(&receipt.claim_token, event, None).unwrap();
        pending.event_file = receipt.event_file.clone();
        Store::open_unchecked(&dir)
            .write_completion(&pending)
            .unwrap();
        holder.take();
    }));
}

fn follow_up_run(f: &Fixture, claim: turn::Claim, run: &TurnRun<'_>) -> Result<()> {
    run_with(
        &mut report(),
        claim,
        Turn::FollowUp { prompt: "prompt" },
        run,
        |_| unreachable!("delivery succeeded"),
        &f.fake,
        &f.checks,
    )
}

// The attached wait's convergence waits for a lifecycle lock only until the request's
// deadline: a holder that keeps it longer ends the wait as a timeout, with the Claim, the
// journal and the status as they were.
#[test]
fn an_attached_wait_ends_at_its_deadline_while_another_holder_keeps_the_lifecycle_lock() {
    let f = Fixture::new();
    let (claim, baseline) = f.claim_ready();
    let token = claim.token().to_owned();
    let holder = Holder::new(f.store.directory());
    journal_and_hold_on_send(&f, claim.receipt(), &holder);
    let extra = ResultExtra::new();
    let requested = Duration::from_secs(2);
    let run = run_fixture(
        &f,
        Timing {
            deadline: Instant::now() + requested,
            requested,
        },
        waiting_json(),
        &extra,
        baseline,
    );
    let outcome = follow_up_run(&f, claim, &run);
    assert!(
        holder.join(),
        "the wait returned only once the watchdog released the lock"
    );
    let error = outcome.unwrap_err();
    assert!(
        format!("{error:#}").ends_with(": timed out after 2 seconds"),
        "{error:#}"
    );
    assert_eq!(
        crate::native::failure_kind::classify(&error),
        Some(crate::native::failure_kind::FailureKind::TimedOut)
    );
    assert_eq!(
        turn::current_claim_token(&f.store).unwrap().as_deref(),
        Some(token.as_str())
    );
    assert!(f.store.record(CoreRecord::Completion).present().unwrap());
    assert_eq!(f.store.status().unwrap().state, SessionState::Working);
    assert!(f.store.closed_if_present().unwrap().is_none());
}

// A holder that releases the lock before the deadline: the round that waited for it
// converges the journal and returns its result, without a second round.
#[test]
fn an_attached_wait_converges_in_the_round_whose_lock_the_holder_released() {
    use crate::native::session::primitives::close_io_test::{Point, during};
    const CHILD: &str = "AGENT_BRIDGE_TURN_RUN_RELEASED_LOCK_FIXTURE";
    if std::env::var_os(CHILD).is_some() {
        let f = Fixture::new();
        let (claim, baseline) = f.claim_ready();
        let holder = Holder::new(f.store.directory());
        journal_and_hold_on_send(&f, claim.receipt(), &holder);
        let extra = ResultExtra::new();
        let run = run_fixture(&f, timing(), waiting_json(), &extra, baseline);
        let sent = std::rc::Rc::new(std::cell::Cell::new(false));
        let lifecycle_locks = std::rc::Rc::new(std::cell::Cell::new(0));
        let (hook_holder, hook_sent, hook_locks) =
            (holder.clone(), sent.clone(), lifecycle_locks.clone());
        let hook = move |point| match point {
            Point::BeforeLock("turn claim lifecycle") if hook_sent.get() => {
                hook_locks.set(hook_locks.get() + 1);
            }
            Point::WouldBlock("turn claim lifecycle") => hook_holder.release(),
            Point::LockRetryIn(step) => assert!(
                !step.is_zero() && step <= Duration::from_millis(5),
                "{step:?}"
            ),
            _ => {}
        };
        let calls = f.fake.on_send.borrow_mut().take().unwrap();
        let mark = sent.clone();
        *f.fake.on_send.borrow_mut() = Some(Box::new(move || {
            calls();
            mark.set(true);
        }));
        println!("SECTION_BEGIN released");
        during(hook, || follow_up_run(&f, claim, &run)).unwrap();
        println!("SECTION_END");
        assert!(
            holder.join(),
            "the wait returned only once the watchdog released the lock"
        );
        assert_eq!(lifecycle_locks.get(), 1, "the result took a second round");
        assert!(turn::current_claim_token(&f.store).unwrap().is_none());
        assert!(!f.store.record(CoreRecord::Completion).present().unwrap());
        return;
    }
    let sections = capture(
        "an_attached_wait_converges_in_the_round_whose_lock_the_holder_released",
        CHILD,
    );
    let value = section_json(&sections, "released");
    assert_eq!(value["request_state"], "completed");
    assert_eq!(value["result"], "new");
}

// A recovery lock that stayed busy until the deadline is no journal damage: Repair returns at
// once instead of settling the dead owner's session on it, even when the lock is free again
// by the time Repair would settle.
#[test]
fn a_busy_recovery_lock_grants_the_attached_wait_no_repair() {
    use crate::native::session::primitives::close_io_test::{Point, during};
    use crate::native::terminal::ownership::NativeSessionOwner;
    let f = Fixture::new();
    let (claim, baseline) = f.claim_ready();
    let token = claim.token().to_owned();
    f.store
        .write_owner(&NativeSessionOwner {
            pid: 0,
            ..Default::default()
        })
        .unwrap();
    let holder = Holder::new(f.store.directory());
    journal_and_hold_on_send(&f, claim.receipt(), &holder);
    let extra = ResultExtra::new();
    let run = run_fixture(
        &f,
        Timing {
            deadline: Instant::now().checked_sub(Duration::from_secs(1)).unwrap(),
            requested: Duration::from_secs(7),
        },
        waiting_json(),
        &extra,
        baseline,
    );
    let hook_holder = holder.clone();
    let hook = move |point| {
        if point == Point::WouldBlock("turn claim lifecycle") {
            hook_holder.release();
        }
    };
    let outcome = during(hook, || follow_up_run(&f, claim, &run));
    assert!(
        holder.join(),
        "the wait returned only once the watchdog released the lock"
    );
    assert!(outcome.is_err());
    assert!(f.store.closed_if_present().unwrap().is_none());
    assert_eq!(f.store.status().unwrap().state, SessionState::Working);
    assert_eq!(
        turn::current_claim_token(&f.store).unwrap().as_deref(),
        Some(token.as_str())
    );
    assert!(f.store.record(CoreRecord::Completion).present().unwrap());
}

// No holder: a deadline that passed before the wait still lets each lock be tried once, so
// the journal of a completion is converged and its result returned.
#[test]
fn an_attached_wait_past_its_deadline_still_converges_a_free_lock() {
    let f = Fixture::new();
    let (claim, baseline) = f.claim_ready();
    let token = claim.token().to_owned();
    let receipt = claim.receipt().clone();
    let dir = f.store.directory().to_owned();
    *f.fake.on_send.borrow_mut() = Some(Box::new(move || {
        complete_for(&dir, &token, "new");
        let store = Store::open_unchecked(&dir);
        let event = store.event_strict(&receipt.event_file).unwrap();
        // The completion's journal before its event, status and release.
        fs::remove_file(event_path(&dir, &receipt)).unwrap();
        let mut pending = turn::PendingTurnCompletion::new(&token, event, None).unwrap();
        pending.event_file = receipt.event_file.clone();
        store.write_completion(&pending).unwrap();
        store
            .record(CoreRecord::TurnClaim)
            .write_private(format!("{token}\n").as_bytes())
            .unwrap();
    }));
    let extra = ResultExtra::new();
    let run = run_fixture(
        &f,
        Timing {
            deadline: Instant::now().checked_sub(Duration::from_secs(1)).unwrap(),
            requested: Duration::from_secs(7),
        },
        Output {
            detach: false,
            json: true,
        },
        &extra,
        baseline,
    );
    follow_up_run(&f, claim, &run).unwrap();
    assert!(turn::current_claim_token(&f.store).unwrap().is_none());
    assert!(!f.store.record(CoreRecord::Completion).present().unwrap());
}

/// The fake's delivery without a correlation, as Codex, Pi and Agy follow-ups are sent.
struct Uncorrelated<'a>(&'a crate::native::delivery::test_support::Fake);

impl Transport for Uncorrelated<'_> {
    fn facts(&self) -> delivery::TransportFacts {
        self.0.facts()
    }
    fn prepare(&self, turn: &delivery::TurnContext<'_>) -> Result<delivery::Prepared> {
        let mut prepared = self.0.prepare(turn)?;
        prepared.correlation_id = None;
        Ok(prepared)
    }
    fn send(
        &self,
        turn: &delivery::TurnContext<'_>,
        prepared: &delivery::Prepared,
        file: Option<&Path>,
    ) -> delivery::Outcome {
        self.0.send(turn, prepared, file)
    }
    fn discard_prepared(
        &self,
        turn: &delivery::TurnContext<'_>,
        prepared: Option<&delivery::Prepared>,
    ) {
        self.0.discard_prepared(turn, prepared)
    }
}

// An earlier turn's result written while the wall clock stood later: its name sorts after any
// name this run writes.
const PRIOR: &str = "event-1999999999999999999-111.json";

/// A follow-up run after the earlier result `PRIOR`, whose completion publishes "new"; with
/// `damaged`, the receipt cannot be read by then and the completion names the event itself.
fn follow_up_after_prior(f: &Fixture, correlated: bool, damaged: bool) -> Result<()> {
    let event = crate::native::session::schema::SessionEvent {
        cancelled: false,
        provider: "pi".into(),
        message: "prior".into(),
        error: None,
        provider_session_id: Some("pi-session".into()),
        turn_id: Some("prior-turn".into()),
        created_unix_ms: Some(1),
        provenance: None,
        usage: None,
        usage_error: None,
    };
    fs::write(
        f.store.record(CoreRecord::Events).path().join(PRIOR),
        serde_json::to_vec_pretty(&event).unwrap(),
    )
    .unwrap();
    let (claim, baseline) = f.claim_ready();
    assert_eq!(baseline, 1);
    let token = claim.token().to_owned();
    let dir = f.store.directory().to_owned();
    let receipt = f
        .store
        .record(CoreRecord::Requests)
        .path()
        .join(format!("{token}.json"));
    *f.fake.on_send.borrow_mut() = Some(Box::new(move || {
        if damaged {
            fs::write(&receipt, "invalid").unwrap();
        }
        complete_for(&dir, &token, "new");
    }));
    let extra = ResultExtra::new();
    let requested = Duration::from_secs(5);
    let run = run_fixture(
        f,
        Timing {
            deadline: Instant::now() + requested,
            requested,
        },
        waiting_json(),
        &extra,
        baseline,
    );
    let uncorrelated = Uncorrelated(&f.fake);
    let transport: &dyn Transport = if correlated { &f.fake } else { &uncorrelated };
    run_with(
        &mut report(),
        claim,
        Turn::FollowUp { prompt: "prompt" },
        &run,
        |_| unreachable!("delivery succeeded"),
        transport,
        &f.checks,
    )
}

/// Runs `test` again as a child that waits for a follow-up after `PRIOR`, and returns the
/// JSON it printed.
fn own_result(test: &str, child: &str, correlated: bool) -> serde_json::Value {
    if std::env::var_os(child).is_some() {
        let f = Fixture::new();
        println!("SECTION_BEGIN result");
        follow_up_after_prior(&f, correlated, false).unwrap();
        println!("SECTION_END");
        return serde_json::Value::Null;
    }
    section_json(&capture(test, child), "result")
}

// The answer of a waiting follow-up is the event its receipt named, whatever the order of the
// event names: with a correlation ...
#[test]
fn a_correlated_follow_up_returns_its_own_result_and_never_an_earlier_one() {
    let value = own_result(
        "a_correlated_follow_up_returns_its_own_result_and_never_an_earlier_one",
        "AGENT_BRIDGE_TURN_RUN_HELD_CORRELATED_FIXTURE",
        true,
    );
    if !value.is_null() {
        assert_eq!(value["result"], "new");
        assert_eq!(value["turn_id"], "correlation");
    }
}

// ... and without one.
#[test]
fn an_uncorrelated_follow_up_returns_its_own_result_and_never_an_earlier_one() {
    let value = own_result(
        "an_uncorrelated_follow_up_returns_its_own_result_and_never_an_earlier_one",
        "AGENT_BRIDGE_TURN_RUN_HELD_UNCORRELATED_FIXTURE",
        false,
    );
    if !value.is_null() {
        assert_eq!(value["result"], "new");
        assert_eq!(value["turn_id"], "correlation");
    }
}

// A completion that could not read the receipt published under a name of its own: the wait
// cannot tell its result and says how to read the session's results.
fn assert_unidentified(correlated: bool) {
    let f = Fixture::new();
    let error = format!(
        "{:#}",
        follow_up_after_prior(&f, correlated, true).unwrap_err()
    );
    assert!(
        error.contains(UNIDENTIFIED)
            && error.ends_with(&format!(
                "use `{PUBLIC_COMMAND} result {SESSION} --latest` to read the session's results"
            )),
        "{error}"
    );
}

#[test]
fn a_correlated_result_published_under_another_name_cannot_be_identified() {
    assert_unidentified(true);
}

#[test]
fn an_uncorrelated_result_published_under_another_name_cannot_be_identified() {
    assert_unidentified(false);
}

const UNIDENTIFIED: &str = ": the request's result cannot be identified: its event ";

// The status lock is bounded like the lifecycle lock: a holder that keeps it past the deadline
// ends the wait as a timeout. The recovery already wrote the event, but the Claim and the
// journal stay until a later convergence, once the lock is free, finishes it.
#[test]
fn an_attached_wait_ends_at_its_deadline_while_another_holder_keeps_the_status_lock() {
    let f = Fixture::new();
    let (claim, baseline) = f.claim_ready();
    let token = claim.token().to_owned();
    let receipt = claim.receipt().clone();
    let holder = Holder::holding(f.store.directory(), true);
    journal_and_hold_on_send(&f, &receipt, &holder);
    let extra = ResultExtra::new();
    let requested = Duration::from_secs(2);
    let run = run_fixture(
        &f,
        Timing {
            deadline: Instant::now() + requested,
            requested,
        },
        waiting_json(),
        &extra,
        baseline,
    );
    let outcome = follow_up_run(&f, claim, &run);
    assert!(
        holder.join(),
        "the wait returned only once the watchdog released the lock"
    );
    let error = outcome.unwrap_err();
    assert_eq!(
        crate::native::failure_kind::classify(&error),
        Some(crate::native::failure_kind::FailureKind::TimedOut),
        "{error:#}"
    );
    assert!(event_path(f.store.directory(), &receipt).exists());
    assert_eq!(
        turn::current_claim_token(&f.store).unwrap().as_deref(),
        Some(token.as_str())
    );
    assert!(f.store.record(CoreRecord::Completion).present().unwrap());
    f.store.converge().unwrap();
    assert!(turn::current_claim_token(&f.store).unwrap().is_none());
    assert!(!f.store.record(CoreRecord::Completion).present().unwrap());
}

// The receipt names the request's event: when that event is gone, the wait refuses, even when a
// later request's result is the only event recorded since its Claim.
#[test]
fn a_wait_whose_named_event_is_missing_never_answers_with_the_next_request() {
    let f = Fixture::new();
    let (claim, baseline) = f.claim_ready();
    let dir = f.store.directory().to_owned();
    let receipt = claim.receipt().clone();
    *f.fake.on_send.borrow_mut() = Some(Box::new(move || {
        complete_for(&dir, &receipt.claim_token, "new");
        let store = Store::open_unchecked(&dir);
        let (next, _) = turn::claim_ready(&store, "session-test", &[]).unwrap();
        // The next request's delivery began.
        crate::native::session::update_status(&dir, SessionState::Working, None, None).unwrap();
        turn::Report::for_claim(&store, FirstPartyCli::Pi, Some(next.token()))
            .complete("next", Some("pi-session".into()), Some("next-turn".into()))
            .unwrap();
        assert!(turn::current_claim_token(&store).unwrap().is_none());
        assert_eq!(Reader::open_unchecked(&dir).events().unwrap().len(), 2);
        drop(next);
        fs::remove_file(event_path(&dir, &receipt)).unwrap();
    }));
    let extra = ResultExtra::new();
    let run = run_fixture(&f, timing(), waiting_json(), &extra, baseline);
    let error = run_with(
        &mut report(),
        claim,
        Turn::FollowUp { prompt: "prompt" },
        &run,
        |_| unreachable!("delivery succeeded"),
        &Uncorrelated(&f.fake),
        &f.checks,
    )
    .unwrap_err();
    assert!(format!("{error:#}").contains(UNIDENTIFIED), "{error:#}");
}

// A correlated wait takes its named event only for its own turn.
#[test]
fn a_correlated_wait_refuses_its_named_event_of_another_turn() {
    let f = Fixture::new();
    let (claim, baseline) = f.claim_ready();
    let dir = f.store.directory().to_owned();
    let receipt = claim.receipt().clone();
    *f.fake.on_send.borrow_mut() = Some(Box::new(move || {
        complete_for(&dir, &receipt.claim_token, "new");
        let path = event_path(&dir, &receipt);
        let text = String::from_utf8(fs::read(&path).unwrap()).unwrap();
        fs::write(&path, text.replace("\"correlation\"", "\"other\"")).unwrap();
    }));
    let extra = ResultExtra::new();
    let run = run_fixture(&f, timing(), waiting_json(), &extra, baseline);
    let error = follow_up_run(&f, claim, &run).unwrap_err();
    assert!(format!("{error:#}").contains(UNIDENTIFIED), "{error:#}");
}

// An argument-delivered initial prompt can complete before the run starts: its named event is
// the answer.
#[test]
fn a_launch_argument_result_completed_before_the_run_is_its_answer() {
    let f = Fixture::new();
    let claim = launched_claim(&f);
    complete_for(f.store.directory(), claim.token(), "new");
    assert!(event_path(f.store.directory(), claim.receipt()).exists());
    let extra = ResultExtra::new();
    let run = codex_run(&f, Instant::now() + Duration::from_secs(5), false, &extra);
    run_launch_argument(&f, claim, &run).unwrap();
}

// Inside the close budget of a Windows Repair the budget's own lock error stands: the wait
// does not take it for its own deadline.
#[cfg(windows)]
#[test]
fn a_status_lock_held_through_a_windows_repair_ends_the_wait_with_the_close_error() {
    use crate::native::terminal::ownership::NativeSessionOwner;
    let f = Fixture::new();
    let (claim, baseline) = f.claim_ready();
    f.store
        .write_owner(&NativeSessionOwner {
            pid: 0,
            ..Default::default()
        })
        .unwrap();
    let holder = Holder::holding(f.store.directory(), true);
    let hold = holder.clone();
    *f.fake.on_send.borrow_mut() = Some(Box::new(move || hold.take()));
    let extra = ResultExtra::new();
    let requested = Duration::from_secs(2);
    let run = run_fixture(
        &f,
        Timing {
            deadline: Instant::now() + requested,
            requested,
        },
        waiting_json(),
        &extra,
        baseline,
    );
    let outcome = follow_up_run(&f, claim, &run);
    assert!(
        holder.join(),
        "the wait returned only once the watchdog released the lock"
    );
    let error = format!("{:#}", outcome.unwrap_err());
    assert!(
        error.contains("another close or turn holds the session's status lock"),
        "{error}"
    );
}

// A session that ended without the request's event leaves the answer to its status.
#[test]
fn a_wait_whose_session_ended_without_its_event_reports_the_end() {
    let f = Fixture::new();
    let (claim, baseline) = f.claim_ready();
    let dir = f.store.directory().to_owned();
    *f.fake.on_send.borrow_mut() = Some(Box::new(move || {
        let store = Store::open_unchecked(&dir);
        crate::native::session::update_status(
            &dir,
            SessionState::Exited,
            None,
            Some("provider exited".into()),
        )
        .unwrap();
        fs::remove_file(store.record(CoreRecord::TurnClaim).path()).unwrap();
    }));
    let extra = ResultExtra::new();
    let run = run_fixture(&f, timing(), waiting_json(), &extra, baseline);
    let error = follow_up_run(&f, claim, &run).unwrap_err();
    assert!(
        format!("{error:#}").ends_with(": provider exited"),
        "{error:#}"
    );
}

/// When the fake sends: publish "new" for the Claim, journal `journal` for the same event when
/// given, as a completer that stopped before removing its journal leaves it, and let `holder`
/// take the lifecycle lock.
fn publish_and_hold_on_send(
    f: &Fixture,
    receipt: &requests::Receipt,
    journal: Option<&'static str>,
    holder: &std::rc::Rc<Holder>,
) {
    let dir = f.store.directory().to_owned();
    let receipt = receipt.clone();
    let holder = holder.clone();
    *f.fake.on_send.borrow_mut() = Some(Box::new(move || {
        complete_for(&dir, &receipt.claim_token, "new");
        if let Some(message) = journal {
            let store = Store::open_unchecked(&dir);
            let mut event = store.event_strict(&receipt.event_file).unwrap();
            event.message = message.into();
            let mut pending =
                turn::PendingTurnCompletion::new(&receipt.claim_token, event, None).unwrap();
            pending.event_file = receipt.event_file.clone();
            store.write_completion(&pending).unwrap();
        }
        holder.take();
    }));
}

// A round whose convergence a busy lock skipped answers nothing while a completion journal
// is in place: its event may be one the journal contradicts. Without a journal, the released
// result is the answer even while the lock stays busy.
#[test]
fn a_busy_round_answers_only_without_a_completion_journal() {
    const CHILD: &str = "AGENT_BRIDGE_TURN_RUN_BUSY_JOURNAL_FIXTURE";
    if std::env::var_os(CHILD).is_some() {
        let f = Fixture::new();
        let (claim, baseline) = f.claim_ready();
        let holder = Holder::new(f.store.directory());
        publish_and_hold_on_send(&f, claim.receipt(), None, &holder);
        let extra = ResultExtra::new();
        let run = run_fixture(
            &f,
            Timing {
                deadline: Instant::now().checked_sub(Duration::from_secs(1)).unwrap(),
                requested: Duration::from_secs(7),
            },
            waiting_json(),
            &extra,
            baseline,
        );
        println!("SECTION_BEGIN released");
        let outcome = follow_up_run(&f, claim, &run);
        println!("SECTION_END");
        assert!(
            holder.join(),
            "the wait returned only once the watchdog released the lock"
        );
        outcome.unwrap();
        return;
    }
    let sections = capture(
        "a_busy_round_answers_only_without_a_completion_journal",
        CHILD,
    );
    assert_eq!(section_json(&sections, "released")["result"], "new");

    let f = Fixture::new();
    let (claim, baseline) = f.claim_ready();
    let holder = Holder::new(f.store.directory());
    publish_and_hold_on_send(&f, claim.receipt(), Some("old"), &holder);
    let extra = ResultExtra::new();
    let requested = Duration::from_secs(2);
    let run = run_fixture(
        &f,
        Timing {
            deadline: Instant::now() + requested,
            requested,
        },
        waiting_json(),
        &extra,
        baseline,
    );
    let outcome = follow_up_run(&f, claim, &run);
    assert!(
        holder.join(),
        "the wait returned only once the watchdog released the lock"
    );
    let error = outcome.unwrap_err();
    assert_eq!(
        crate::native::failure_kind::classify(&error),
        Some(crate::native::failure_kind::FailureKind::TimedOut),
        "{error:#}"
    );
}

// A Claim released between the check of its file and the read of it is released: the wait
// returns the answer instead of failing on the vanished file.
#[test]
fn a_claim_released_while_the_wait_reads_it_leaves_the_answer() {
    use crate::native::session::primitives::record_check_test;
    let f = Fixture::new();
    let (claim, baseline) = f.claim_ready();
    let token = claim.token().to_owned();
    let dir = f.store.directory().to_owned();
    let claim_file = f.store.record(CoreRecord::TurnClaim).path().to_owned();
    let sent = std::rc::Rc::new(std::cell::Cell::new(false));
    let mark = sent.clone();
    *f.fake.on_send.borrow_mut() = Some(Box::new(move || mark.set(true)));
    let completed = std::rc::Rc::new(std::cell::Cell::new(false));
    let done = completed.clone();
    let hook = move |path: &Path| {
        // Once, at a read of the Claim outside the lifecycle lock after the send.
        if sent.get()
            && !done.get()
            && path == claim_file
            && Store::open_unchecked(&dir).try_lock().unwrap().is_some()
        {
            done.set(true);
            complete_for(&dir, &token, "new");
        }
    };
    let extra = ResultExtra::new();
    let run = run_fixture(&f, timing(), waiting_json(), &extra, baseline);
    record_check_test::during(hook, || follow_up_run(&f, claim, &run)).unwrap();
    assert!(completed.get());
}

// An ended session whose events directory is missing reports its end.
#[test]
fn a_wait_whose_session_ended_without_an_events_directory_reports_the_end() {
    let f = Fixture::new();
    let (claim, baseline) = f.claim_ready();
    let dir = f.store.directory().to_owned();
    *f.fake.on_send.borrow_mut() = Some(Box::new(move || {
        let store = Store::open_unchecked(&dir);
        crate::native::session::update_status(
            &dir,
            SessionState::Exited,
            None,
            Some("provider exited".into()),
        )
        .unwrap();
        fs::remove_file(store.record(CoreRecord::TurnClaim).path()).unwrap();
        fs::remove_dir(store.record(CoreRecord::Events).path()).unwrap();
    }));
    let extra = ResultExtra::new();
    let run = run_fixture(&f, timing(), waiting_json(), &extra, baseline);
    let error = follow_up_run(&f, claim, &run).unwrap_err();
    assert!(
        format!("{error:#}").ends_with(": provider exited"),
        "{error:#}"
    );
}

// An events path that is not a directory is refused while the Claim is still installed.
#[test]
fn a_wait_refuses_an_events_path_that_is_not_a_directory() {
    let f = Fixture::new();
    let (claim, baseline) = f.claim_ready();
    let events = f.store.record(CoreRecord::Events).path().to_owned();
    *f.fake.on_send.borrow_mut() = Some(Box::new(move || {
        fs::remove_dir(&events).unwrap();
        fs::write(&events, "not a directory").unwrap();
    }));
    let extra = ResultExtra::new();
    let requested = Duration::from_secs(2);
    let run = run_fixture(
        &f,
        Timing {
            deadline: Instant::now() + requested,
            requested,
        },
        waiting_json(),
        &extra,
        baseline,
    );
    let error = follow_up_run(&f, claim, &run).unwrap_err();
    assert!(
        format!("{error:#}").ends_with(": events is not a directory"),
        "{error:#}"
    );
}
