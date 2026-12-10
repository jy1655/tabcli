use super::delivery::{Clock, Io, Runtime};
use super::test_support::{claim_pending_turn, receipt_line};
use super::turn::*;
use super::*;
use crate::native::clock::FakeClock;
use crate::native::consent::{Environment, native_key};
use crate::native::delivery::TurnKind;
use crate::native::session::Store;
use crate::native::session::primitives::{read_json, write_json_atomic, write_private};
use crate::native::session::schema::SessionManifest;
use crate::native::session::{SessionState, update_status};
use std::cell::Cell;
use std::rc::Rc;
use std::time::Instant;

const TRUSTED_STARTUP: &str = "I0924 16:42:24.081497     200 hooks_manager.go:53] loaded 0 named hooks from 0 hooks.json file(s)\nI0924 16:42:24.080467       1 analytics.go:187] CLI startup completed (took 230.2044ms)\n";
const REDRAW: &str = "I0924 16:42:24.127839     402 manager.go:934] Full redraw completed (rerenderAll) for conversation  (epoch 0, items 1)\n";

struct FakeRuntime {
    clock: FakeClock,
    io: FakeIo,
}
impl Runtime for FakeRuntime {
    type Clock = FakeClock;
    type Io = FakeIo;
    fn split(&mut self) -> (&mut Self::Clock, &mut Self::Io) {
        (&mut self.clock, &mut self.io)
    }
}
struct FakeIo {
    directory: PathBuf,
    home: PathBuf,
    pending: PendingAgyTurn,
    before: Option<Vec<u8>>,
    after: Option<Vec<u8>>,
    order: Vec<&'static str>,
    sent: bool,
    refuse: bool,
    now: Rc<Cell<Instant>>,
    send_finishes_at: Option<Instant>,
    expected_surface: serde_json::Value,
    expected_deadline: Instant,
    // Runs at every read of the log before the paste, to change the world at that point.
    on_offset: Option<Box<dyn FnMut()>>,
    on_receipt: Option<Box<dyn FnOnce()>>,
    on_dispatch_trust: Option<Box<dyn FnOnce()>>,
}
impl Io for FakeIo {
    fn environment(&mut self) -> Environment {
        self.order.push("environment");
        Environment::at_home(&self.home)
    }
    fn trust_at_dispatch(&mut self, directory: &Path, env: &Environment) -> Result<()> {
        super::trust::trust_at_dispatch(directory, env)?;
        if let Some(change) = self.on_dispatch_trust.take() {
            change();
        }
        Ok(())
    }
    fn read_log(&mut self, path: &Path) -> Result<Option<Vec<u8>>> {
        assert_eq!(path, self.directory.join(AGY_LOG_FILE));
        self.order
            .push(if self.sent { "receipt" } else { "offset" });
        if !self.sent
            && let Some(hook) = &mut self.on_offset
        {
            hook();
        }
        if self.sent
            && let Some(hook) = self.on_receipt.take()
        {
            hook();
        }
        Ok(if self.sent { &self.after } else { &self.before }.clone())
    }
    fn send(
        &mut self,
        turn: &crate::native::delivery::TurnContext<'_>,
        prompt: &Path,
    ) -> terminal::TerminalSendResult {
        assert!(!self.sent, "one paste only");
        assert_eq!(
            serde_json::to_value(turn.surface).unwrap(),
            self.expected_surface
        );
        assert_eq!(turn.deadline, self.expected_deadline);
        assert_eq!(turn.input_claim().directory, self.directory);
        assert_eq!(turn.input_claim().token, self.pending.claim_token);
        assert_eq!(prompt, self.directory.join("prompt.txt"));
        let trace = trace(&self.directory, &self.pending);
        assert_eq!(trace["outcome"], "prepared");
        assert!(trace["paste_returned_unix_ms"].is_null());
        self.order.push("send");
        self.sent = true;
        if let Some(now) = self.send_finishes_at {
            self.now.set(now);
        }
        if self.refuse {
            Err(terminal::TerminalSendFailure::not_sent(anyhow::anyhow!(
                "known pre-write refusal"
            )))
        } else {
            Ok(())
        }
    }
}

fn trace(directory: &Path, pending: &PendingAgyTurn) -> serde_json::Value {
    read_json(&directory.join(format!("agy-input-{}.json", pending.claim_token))).unwrap()
}

struct Fixture {
    root: tempfile::TempDir,
    directory: PathBuf,
    pending: PendingAgyTurn,
    start: Instant,
}
impl Fixture {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let directory = root.path().join("session-transport");
        std::fs::create_dir_all(directory.join("events")).unwrap();
        Store::open_unchecked(&directory)
            .write_manifest(&SessionManifest {
                schema: 1,
                id: "session-transport".into(),
                provider: "agy".into(),
                provider_path: "agy".into(),
                provider_version: "fixture".into(),
                workspace: directory.clone(),
                title: "runtime fixture".into(),
                model: None,
                effort: None,
                yolo: false,
                created_unix_ms: 1,
            })
            .unwrap();
        update_status(&directory, SessionState::Working, None, None).unwrap();
        let pending = claim_pending_turn(&directory);
        let settings = root.path().join(".gemini/antigravity-cli/settings.json");
        std::fs::create_dir_all(settings.parent().unwrap()).unwrap();
        write_json_atomic(
            &settings,
            &serde_json::json!({"trustedWorkspaces":[native_key(&directory).unwrap()]}),
        )
        .unwrap();
        write_private(&directory.join(AGY_LOG_FILE), TRUSTED_STARTUP.as_bytes()).unwrap();
        write_private(&directory.join("prompt.txt"), b"fixture prompt").unwrap();
        Self {
            root,
            directory,
            pending,
            start: Instant::now(),
        }
    }
    fn runtime(&self) -> FakeRuntime {
        let clock = FakeClock::new(self.start);
        // Native Windows initial needs redraw; the non-Windows follow-up proves
        // readiness without one. Windows follow-ups need neither marker.
        let before = if cfg!(windows) {
            format!("{TRUSTED_STARTUP}{REDRAW}")
        } else {
            TRUSTED_STARTUP.to_owned()
        };
        let receipt = receipt_line(
            &serde_json::to_string(&format!(
                "[Agent Bridge Agy turn protocol] {}",
                self.pending.marker
            ))
            .unwrap(),
        );
        let after = format!("{before}{receipt}");
        let io = FakeIo {
            directory: self.directory.clone(),
            home: self.root.path().to_owned(),
            pending: self.pending.clone(),
            before: Some(before.into_bytes()),
            after: Some(after.into_bytes()),
            order: Vec::new(),
            sent: false,
            refuse: false,
            now: clock.shared(),
            send_finishes_at: None,
            expected_surface: serde_json::json!({"terminal":"windows-console", "session_id":"surface"}),
            expected_deadline: self.start + Duration::from_secs(20),
            on_offset: None,
            on_receipt: None,
            on_dispatch_trust: None,
        };
        FakeRuntime { clock, io }
    }
    fn send(&self, runtime: FakeRuntime, initial: bool) -> (Outcome, FakeRuntime) {
        let surface = serde_json::from_value(runtime.io.expected_surface.clone()).unwrap();
        let turn = self.context(&surface, initial);
        let prepared = Prepared {
            prompt: "fixture prompt".into(),
            correlation_id: None,
        };
        let file = self.directory.join("prompt.txt");
        if initial {
            let transport = AgyInitialPaste {
                runtime: RefCell::new(runtime),
            };
            let outcome = Transport::send(&transport, &turn, &prepared, Some(&file));
            (outcome, transport.runtime.into_inner())
        } else {
            let transport = AgyPaste {
                runtime: RefCell::new(runtime),
            };
            let outcome = Transport::send(&transport, &turn, &prepared, Some(&file));
            (outcome, transport.runtime.into_inner())
        }
    }
    fn context<'a>(
        &'a self,
        surface: &'a terminal::TerminalSession,
        initial: bool,
    ) -> crate::native::delivery::TurnContext<'a> {
        let mut turn = super::super::transport_test_context(
            &self.directory,
            surface,
            if initial {
                TurnKind::Initial
            } else {
                TurnKind::FollowUp
            },
        );
        turn.claim_token = &self.pending.claim_token;
        turn.deadline = self.start + Duration::from_secs(20);
        turn
    }
    fn assert_retained(&self) {
        assert_eq!(
            session_turn::current_claim_token(&Reader::open_unchecked(&self.directory))
                .unwrap()
                .as_deref(),
            Some(self.pending.claim_token.as_str())
        );
        assert_eq!(
            read_pending_turn(&self.directory).unwrap().unwrap().marker,
            self.pending.marker
        );
    }
}

#[test]
fn native_transport_success_preserves_read_environment_and_send_order() {
    let fixture = Fixture::new();
    let runtime = fixture.runtime();
    let offset = runtime.io.before.as_ref().unwrap().len();
    // Windows initial / macOS follow-up, through the actual transport.
    let (outcome, runtime) = fixture.send(runtime, cfg!(windows));
    assert!(matches!(outcome, Outcome::Sent));
    let mut expected = vec!["environment"];
    expected.extend(std::iter::repeat_n("offset", 36));
    expected.extend(["send", "receipt"]);
    assert_eq!(runtime.io.order, expected);
    assert_eq!(runtime.clock.slept, Duration::from_millis(3500));
    let trace = trace(&fixture.directory, &fixture.pending);
    assert_eq!(trace["pre_paste_offset"], offset);
    assert_eq!(trace["outcome"], "confirmed");
    for key in [
        "prepared_unix_ms",
        "paste_started_unix_ms",
        "paste_returned_unix_ms",
        "receipt_finished_unix_ms",
    ] {
        assert!(trace[key].is_number());
    }
}

// Runs on the Windows CI runner only.
#[cfg(windows)]
#[test]
fn windows_follow_up_waits_for_trust_but_not_readiness_and_reads_offset_once() {
    let fixture = Fixture::new();
    let mut runtime = fixture.runtime();
    runtime.io.before = Some(TRUSTED_STARTUP.as_bytes().to_vec());
    runtime.io.after = Some(
        [
            runtime.io.before.clone().unwrap(),
            receipt_line(
                &serde_json::to_string(&format!(
                    "[Agent Bridge Agy turn protocol] {}",
                    fixture.pending.marker
                ))
                .unwrap(),
            )
            .into_bytes(),
        ]
        .concat(),
    );
    let (outcome, runtime) = fixture.send(runtime, false);
    assert!(matches!(outcome, Outcome::Sent));
    assert_eq!(
        runtime.io.order,
        ["environment", "offset", "send", "receipt"]
    );
    assert_eq!(runtime.clock.slept, Duration::ZERO);
    assert_eq!(
        trace(&fixture.directory, &fixture.pending)["pre_paste_offset"],
        TRUSTED_STARTUP.len()
    );
}

#[cfg(windows)]
#[test]
fn windows_initial_withholds_paste_without_redraw() {
    let fixture = Fixture::new();
    let mut runtime = fixture.runtime();
    runtime.io.before = Some(TRUSTED_STARTUP.as_bytes().to_vec());
    let (outcome, runtime) = fixture.send(runtime, true);
    let Outcome::NotSent(error) = outcome else {
        panic!("{outcome:?}")
    };
    assert!(
        error
            .to_string()
            .contains("`Full redraw completed` after `CLI startup completed`")
    );
    assert!(!runtime.io.sent);
    assert_eq!(&runtime.io.order[..1], &["environment"]);
    assert!(runtime.io.order[1..].iter().all(|&event| event == "offset"));
    assert_eq!(runtime.clock.shared().get(), runtime.io.expected_deadline);
}

#[test]
fn stale_receipt_is_ignored_and_uncertain_delivery_keeps_claim_pending_and_trace() {
    let fixture = Fixture::new();
    let mut runtime = fixture.runtime();
    runtime.io.before = runtime.io.after.clone();
    let (outcome, runtime) = fixture.send(runtime, false);
    let Outcome::Uncertain(error) = outcome else {
        panic!("{outcome:?}")
    };
    assert!(
        error
            .to_string()
            .contains("no HandleUserInput receipt in the 0 bytes appended")
    );
    assert_eq!(
        runtime
            .io
            .order
            .iter()
            .filter(|&&event| event == "send")
            .count(),
        1
    );
    fixture.assert_retained();
    let trace = trace(&fixture.directory, &fixture.pending);
    assert_eq!(trace["outcome"], "delivery-uncertain");
    assert_eq!(trace["error"], error.to_string());
}

#[test]
fn missing_log_is_not_sent() {
    let fixture = Fixture::new();
    let mut runtime = fixture.runtime();
    runtime.io.before = None;
    let (outcome, runtime) = fixture.send(runtime, false);
    assert!(matches!(outcome, Outcome::NotSent(_)));
    assert!(!runtime.io.sent);
    if cfg!(windows) {
        assert_eq!(runtime.io.order, ["environment", "offset"]);
    }
}

#[test]
fn trust_failure_precedes_pending_and_readiness() {
    let fixture = Fixture::new();
    // No pending record either: the reported failure must still be trust.
    std::fs::remove_file(fixture.directory.join(PENDING_TURN_FILE)).unwrap();
    std::fs::remove_file(fixture.directory.join(AGY_LOG_FILE)).unwrap();
    write_private(
        &fixture.directory.join(AGY_LOG_FILE),
        b"no per-process trust evidence\n",
    )
    .unwrap();
    let (outcome, runtime) = fixture.send(fixture.runtime(), cfg!(windows));
    let Outcome::NotSent(error) = outcome else {
        panic!("{outcome:?}")
    };
    assert!(
        error
            .to_string()
            .contains("this session's agy.log does not show")
    );
    assert_eq!(runtime.io.order, ["environment"]);
    assert_eq!(runtime.clock.shared().get(), runtime.io.expected_deadline);
}

#[test]
fn missing_pending_stops_after_trust_before_readiness() {
    let fixture = Fixture::new();
    std::fs::remove_file(fixture.directory.join(PENDING_TURN_FILE)).unwrap();
    let (outcome, runtime) = fixture.send(fixture.runtime(), cfg!(windows));
    let Outcome::NotSent(error) = outcome else {
        panic!("{outcome:?}")
    };
    assert_eq!(error.to_string(), "Agy turn correlation state is missing");
    assert_eq!(runtime.io.order, ["environment"]);
    assert_eq!(runtime.clock.slept, Duration::ZERO);
}

#[test]
fn pre_write_refusal_skips_receipt_confirmation() {
    let fixture = Fixture::new();
    let mut runtime = fixture.runtime();
    runtime.io.refuse = true;
    let (outcome, runtime) = fixture.send(runtime, false);
    assert!(matches!(outcome, Outcome::NotSent(_)));
    assert_eq!(runtime.io.order.last(), Some(&"send"));
    assert!(!runtime.io.order.contains(&"receipt"));
    let trace = trace(&fixture.directory, &fixture.pending);
    assert_eq!(trace["outcome"], "not-sent");
    assert_eq!(trace["error"], "known pre-write refusal");
}

#[test]
fn receipt_window_starts_after_send_advances_time() {
    let fixture = Fixture::new();
    let mut runtime = fixture.runtime();
    runtime.io.after = runtime.io.before.clone();
    runtime.io.send_finishes_at = Some(fixture.start + Duration::from_secs(18));
    let (outcome, mut runtime) = fixture.send(runtime, false);
    let Outcome::Uncertain(error) = outcome else {
        panic!("{outcome:?}")
    };
    assert!(
        error
            .to_string()
            .contains("deadline ended the receipt window after 2 of the 60 second window")
    );
    assert_eq!(runtime.clock.now(), fixture.start + Duration::from_secs(20));
    assert_eq!(
        runtime
            .io
            .order
            .iter()
            .filter(|&&event| event == "send")
            .count(),
        1
    );
    fixture.assert_retained();
    assert_eq!(
        trace(&fixture.directory, &fixture.pending)["outcome"],
        "delivery-uncertain"
    );
}

// A paste without a startup readiness wait, which is how a Windows follow-up
// is delivered after its session's initial paste, still waits for this process's own trust
// evidence, as every paste does. The shared path runs on every platform.
#[test]
fn a_paste_without_readiness_still_waits_for_the_trust_evidence() {
    let fixture = Fixture::new();
    let surface: terminal::TerminalSession = serde_json::from_value(
        serde_json::json!({"terminal":"windows-console", "session_id":"surface"}),
    )
    .unwrap();
    let prompt = fixture.directory.join("prompt.txt");
    let turn = fixture.context(&surface, false);
    // A log that has lost, or never had, the customization load line.
    std::fs::remove_file(fixture.directory.join(AGY_LOG_FILE)).unwrap();
    write_private(&fixture.directory.join(AGY_LOG_FILE), b"ordinary log\n").unwrap();
    let mut runtime = fixture.runtime();
    let error =
        super::delivery::deliver_terminal_turn(&turn, &prompt, None, &mut runtime).unwrap_err();
    assert!(!error.delivery_may_have_occurred());
    assert!(
        error
            .error()
            .to_string()
            .contains("this session's agy.log does not show"),
        "{}",
        error.error()
    );
    assert!(!runtime.io.sent);
    assert_eq!(runtime.io.order, ["environment"]);

    // With the line, the same paste goes ahead at once: no readiness wait.
    std::fs::remove_file(fixture.directory.join(AGY_LOG_FILE)).unwrap();
    write_private(
        &fixture.directory.join(AGY_LOG_FILE),
        TRUSTED_STARTUP.as_bytes(),
    )
    .unwrap();
    let mut runtime = fixture.runtime();
    super::delivery::deliver_terminal_turn(&turn, &prompt, None, &mut runtime).unwrap();
    assert_eq!(
        runtime.io.order,
        ["environment", "offset", "send", "receipt"]
    );
    assert_eq!(runtime.clock.slept, Duration::ZERO);
}

// The trust is consumed after every readiness wait, immediately
// before the paste. Agy's store entry withdrawn while the paste waited for a quiet log sends
// nothing, through the gated path and through the one without readiness.
#[test]
fn trust_is_consumed_immediately_before_the_paste() {
    for gated in [true, false] {
        let fixture = Fixture::new();
        let store = fixture
            .root
            .path()
            .join(".gemini/antigravity-cli/settings.json");
        let mut runtime = fixture.runtime();
        runtime.io.on_offset = Some(Box::new(move || {
            let _ = std::fs::remove_file(&store);
        }));
        let result = if gated {
            let (outcome, runtime) = fixture.send(runtime, cfg!(windows));
            assert!(!runtime.io.sent, "gated");
            match outcome {
                Outcome::NotSent(error) => Err(error.to_string()),
                other => panic!("{other:?}"),
            }
        } else {
            let surface: terminal::TerminalSession = serde_json::from_value(
                serde_json::json!({"terminal":"windows-console", "session_id":"surface"}),
            )
            .unwrap();
            let result = super::delivery::deliver_terminal_turn(
                &fixture.context(&surface, false),
                &fixture.directory.join("prompt.txt"),
                None,
                &mut runtime,
            )
            .map_err(|error| error.error().to_string());
            assert!(!runtime.io.sent, "without readiness");
            result
        };
        let error = result.unwrap_err();
        assert!(
            error.starts_with("Agy workspace trust did not hold immediately before the paste"),
            "{error}"
        );
        assert!(
            trace(&fixture.directory, &fixture.pending)["outcome"] == "not-sent",
            "{gated}"
        );
    }
}

// The load line must be in the very log contents that supply the
// receipt offset. A log replaced after the trust wait, which passes readiness without the
// line, supplies no offset and nothing is pasted.
#[test]
fn a_qualifying_log_without_the_load_line_supplies_no_offset() {
    let fixture = Fixture::new();
    let mut runtime = fixture.runtime();
    let startup =
        "I0924 16:42:24.080467       1 analytics.go:187] CLI startup completed (took 230.2044ms)\n";
    runtime.io.before = Some(
        if cfg!(windows) {
            format!("{startup}{REDRAW}")
        } else {
            startup.to_owned()
        }
        .into_bytes(),
    );
    let (outcome, runtime) = fixture.send(runtime, cfg!(windows));
    let Outcome::NotSent(error) = outcome else {
        panic!("{outcome:?}")
    };
    assert!(
        error
            .to_string()
            .contains("do not show this session's workspace customization load"),
        "{error}"
    );
    assert!(!runtime.io.sent);
}

#[test]
fn input_claim_agy_refuses_replacement_in_the_qualifying_read() {
    refuse_replacement_in_qualifying_read(false, if cfg!(windows) { 0 } else { 3500 });
}

#[cfg(windows)]
#[test]
fn input_claim_agy_refuses_replacement_in_the_qualifying_startup_read() {
    refuse_replacement_in_qualifying_read(true, 3500);
}

fn refuse_replacement_in_qualifying_read(initial: bool, ready_after_ms: u64) {
    use crate::native::session::CoreRecord;
    let fixture = Fixture::new();
    let mut runtime = fixture.runtime();
    let directory = fixture.directory.clone();
    let now = runtime.clock.shared();
    let replace_at = fixture.start + Duration::from_millis(ready_after_ms);
    runtime.io.on_offset = Some(Box::new(move || {
        if now.get() == replace_at {
            let store = Store::open_unchecked(&directory);
            let _lock = store.lock().unwrap();
            let claim = store.record(CoreRecord::TurnClaim);
            claim.remove().unwrap();
            claim.write_private(b"successor").unwrap();
        }
    }));
    let (outcome, runtime) = fixture.send(runtime, initial);
    assert!(!runtime.io.sent, "a replaced Claim reached the Surface");
    if initial {
        assert!(
            !fixture
                .directory
                .join(format!("agy-input-{}.json", fixture.pending.claim_token))
                .exists()
        );
    }
    let Outcome::NotSent(error) = outcome else {
        panic!("{outcome:?}")
    };
    assert_eq!(
        error.to_string(),
        "Agy turn claim changed or retired; the prompt was not pasted"
    );
    assert_eq!(
        session_turn::current_claim_token(&Reader::open_unchecked(&fixture.directory))
            .unwrap()
            .as_deref(),
        Some("successor"),
    );
}

#[test]
fn input_claim_agy_close_with_live_status_withholds_the_herdr_paste() {
    let fixture = Fixture::new();
    let store = Store::open_unchecked(&fixture.directory);
    let mut closed = store.status().unwrap();
    closed.state = SessionState::Closed;
    store.write_closed(&closed).unwrap();
    let mut runtime = fixture.runtime();
    runtime.io.expected_surface = serde_json::json!({"terminal":"herdr","session_id":"t7"});
    let (outcome, runtime) = fixture.send(runtime, false);
    let Outcome::NotSent(error) = outcome else {
        panic!("{outcome:?}")
    };
    assert_eq!(
        error.to_string(),
        "Agy session ended; the prompt was not pasted"
    );
    assert!(!runtime.io.sent);
    assert_eq!(runtime.io.order, ["environment"]);
    fixture.assert_retained();
    assert_eq!(store.status().unwrap().state, SessionState::Working);
}

#[test]
fn input_claim_agy_receipt_after_retirement_confirms_the_one_paste() {
    use crate::native::session::CoreRecord;
    let fixture = Fixture::new();
    let mut runtime = fixture.runtime();
    let directory = fixture.directory.clone();
    runtime.io.on_receipt = Some(Box::new(move || {
        let store = Store::open_unchecked(&directory);
        let _lock = store.lock().unwrap();
        store.record(CoreRecord::TurnClaim).remove().unwrap();
    }));
    let (outcome, runtime) = fixture.send(runtime, cfg!(windows));
    assert!(matches!(outcome, Outcome::Sent));
    assert_eq!(
        runtime
            .io
            .order
            .iter()
            .filter(|&&event| event == "send")
            .count(),
        1
    );
    assert!(
        session_turn::current_claim_token(&Reader::open_unchecked(&fixture.directory))
            .unwrap()
            .is_none()
    );
}

#[test]
fn round_one_agy_stale_discard_leaves_the_successor_and_pending_slot_alone() {
    use crate::native::session::CoreRecord;
    let fixture = Fixture::new();
    let runtime = fixture.runtime();
    let surface = serde_json::from_value(runtime.io.expected_surface.clone()).unwrap();
    let delivery = fixture.context(&surface, false);
    let transport = AgyPaste {
        runtime: RefCell::new(runtime),
    };
    let prepared = transport.prepare(&delivery).unwrap();
    let store = Store::open_unchecked(&fixture.directory);
    let claim = store.record(CoreRecord::TurnClaim);
    {
        let _lock = store.lock().unwrap();
        claim.remove().unwrap();
        claim.write_private(b"9-8-7").unwrap();
    }
    let outcome = transport.send(
        &delivery,
        &prepared,
        Some(&fixture.directory.join("prompt.txt")),
    );
    assert!(matches!(outcome, Outcome::NotSent(_)));
    assert!(!transport.runtime.borrow().io.sent);
    // The successor holds the Claim but has not installed its pending turn yet.
    transport.discard_prepared(&delivery, Some(&prepared));
    assert_eq!(
        read_pending_turn(&fixture.directory)
            .unwrap()
            .unwrap()
            .claim_token,
        fixture.pending.claim_token,
        "the stale rollback entered the pending-record removal before the successor installed"
    );
    let successor = install_pending_turn(&fixture.directory, "9-8-7").unwrap();
    transport.discard_prepared(&delivery, Some(&prepared));
    assert_eq!(
        session_turn::current_claim_token(&store)
            .unwrap()
            .as_deref(),
        Some("9-8-7")
    );
    assert_eq!(
        read_pending_turn(&fixture.directory)
            .unwrap()
            .unwrap()
            .marker,
        successor.marker
    );
}

#[test]
fn round_one_agy_rechecks_claim_after_dispatch_trust() {
    use crate::native::session::CoreRecord;
    let fixture = Fixture::new();
    let mut runtime = fixture.runtime();
    runtime.io.expected_surface = serde_json::json!({"terminal":"herdr","session_id":"t7"});
    let directory = fixture.directory.clone();
    runtime.io.on_dispatch_trust = Some(Box::new(move || {
        let store = Store::open_unchecked(&directory);
        let _lock = store.lock().unwrap();
        let claim = store.record(CoreRecord::TurnClaim);
        claim.remove().unwrap();
        claim.write_private(b"9-8-7").unwrap();
    }));
    let (outcome, runtime) = fixture.send(runtime, false);
    assert!(
        !runtime.io.sent,
        "replacement during dispatch trust reached the Surface"
    );
    let Outcome::NotSent(error) = outcome else {
        panic!("{outcome:?}")
    };
    assert_eq!(
        error.to_string(),
        "Agy turn claim changed or retired; the prompt was not pasted"
    );
    assert!(trace(&fixture.directory, &fixture.pending)["paste_started_unix_ms"].is_null());
}

#[cfg(windows)]
#[test]
fn round_two_agy_console_send_preserves_the_delivery_claim_through_the_helper() {
    crate::native::console_control::verify_provider_console_send(
        "native::provider::agy::transport_tests::round_two_agy_console_send_preserves_the_delivery_claim_through_the_helper",
        FirstPartyCli::Agy,
        crate::native::console_control::ConsoleClaimRace::BeforeWriter,
        |turn, path| super::delivery::ConsoleIo.send(turn, path),
    );
}

#[test]
fn round_two_agy_compares_pending_claim_at_framing_and_at_dispatch() {
    let fixture = Fixture::new();
    let runtime = fixture.runtime();
    let surface = serde_json::from_value(runtime.io.expected_surface.clone()).unwrap();
    let turn = fixture.context(&surface, true);
    let other = install_pending_turn(&fixture.directory, "9-8-7").unwrap();
    let prepare = AgyInitialPaste::new().prepare(&turn);
    let error = prepare
        .err()
        .expect("framing accepted another pending Claim");
    assert!(error.to_string().contains("does not identify"));
    let (outcome, runtime) = fixture.send(runtime, false);
    assert!(!runtime.io.sent);
    let Outcome::NotSent(error) = outcome else {
        panic!("{outcome:?}")
    };
    assert!(error.to_string().contains("does not identify"));
    assert_eq!(
        read_pending_turn(&fixture.directory)
            .unwrap()
            .unwrap()
            .marker,
        other.marker
    );
}

#[test]
fn round_two_agy_checks_claim_before_the_next_readiness_read() {
    use crate::native::session::CoreRecord;
    let fixture = Fixture::new();
    let mut runtime = fixture.runtime();
    let directory = fixture.directory.clone();
    let mut first = true;
    runtime.io.on_offset = Some(Box::new(move || {
        if std::mem::take(&mut first) {
            Store::open_unchecked(&directory)
                .record(CoreRecord::TurnClaim)
                .remove()
                .unwrap();
        }
    }));
    let (outcome, runtime) = fixture.send(runtime, cfg!(windows));
    assert!(matches!(outcome, Outcome::NotSent(_)));
    assert_eq!(
        runtime
            .io
            .order
            .iter()
            .filter(|&&call| call == "offset")
            .count(),
        1
    );
}

#[test]
fn round_two_agy_followup_installs_the_claim_given_to_prepare() {
    let fixture = Fixture::new();
    let runtime = fixture.runtime();
    let surface = serde_json::from_value(runtime.io.expected_surface.clone()).unwrap();
    let mut delivery = fixture.context(&surface, false);
    delivery.claim_token = "7-8-9";
    let transport = AgyPaste {
        runtime: RefCell::new(runtime),
    };
    transport.prepare(&delivery).unwrap();
    assert_eq!(
        read_pending_turn(&fixture.directory)
            .unwrap()
            .unwrap()
            .claim_token,
        delivery.claim_token
    );
}

#[test]
fn round_three_agy_withholds_current_claim_when_dispatch_trust_expires() {
    let fixture = Fixture::new();
    let mut runtime = fixture.runtime();
    runtime.io.expected_surface = serde_json::json!({"terminal":"herdr","session_id":"t7"});
    let now = runtime.clock.shared();
    let deadline = runtime.io.expected_deadline;
    runtime.io.on_dispatch_trust = Some(Box::new(move || now.set(deadline)));
    let (outcome, runtime) = fixture.send(runtime, false);
    assert!(!runtime.io.sent, "expired Agy input reached the Surface");
    let Outcome::NotSent(error) = outcome else {
        panic!("{outcome:?}")
    };
    assert_eq!(
        error.to_string(),
        "delivery refused: the input deadline expired"
    );
    assert_eq!(
        session_turn::current_claim_token(&Reader::open_unchecked(&fixture.directory))
            .unwrap()
            .as_deref(),
        Some(fixture.pending.claim_token.as_str())
    );
    assert!(trace(&fixture.directory, &fixture.pending)["paste_started_unix_ms"].is_null());
}
