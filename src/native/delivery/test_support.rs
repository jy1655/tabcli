//! The second Delivery adapter: a fake Transport and fake Checks over a real Store and
//! Claim, shared by the Delivery tests and the Turn-run tests.
use super::super::session::{CoreRecord, Store, update_status};
use super::*;
use std::{cell::RefCell, fs, rc::Rc};
pub(in crate::native) type Calls = Rc<RefCell<Vec<&'static str>>>;
pub(in crate::native) struct Fake {
    pub(in crate::native) calls: Calls,
    pub(in crate::native) surface: bool,
    pub(in crate::native) result: &'static str,
    pub(in crate::native) prepare_fails: bool,
    pub(in crate::native) on_send: RefCell<Option<Box<dyn FnOnce()>>>,
    pub(in crate::native) observed_claims: RefCell<Vec<(std::path::PathBuf, String, Instant)>>,
    pub(in crate::native) files_at_discard: RefCell<Vec<bool>>,
}
impl Fake {
    fn observe_claim(&self, turn: &TurnContext<'_>) {
        let claim = turn.input_claim();
        self.observed_claims.borrow_mut().push((
            claim.directory.to_owned(),
            claim.token.to_owned(),
            turn.deadline,
        ));
    }
}
impl Transport for Fake {
    fn facts(&self) -> TransportFacts {
        TransportFacts {
            name: "fake",
            readiness: Readiness::AfterLaunch {
                ready_delay: Duration::ZERO,
            },
            surface: self.surface.then_some(SurfaceInput {
                submit_count: 2,
                newline: terminal::ConsoleNewline::LineFeed,
            }),
        }
    }
    fn prepare(&self, turn: &TurnContext<'_>) -> Result<Prepared> {
        self.observe_claim(turn);
        self.calls.borrow_mut().push("prepare");
        if self.prepare_fails {
            anyhow::bail!("prepare cause");
        }
        Ok(Prepared {
            prompt: turn.prompt.into(),
            correlation_id: Some("correlation".into()),
        })
    }
    fn send(&self, turn: &TurnContext<'_>, _: &Prepared, file: Option<&Path>) -> Outcome {
        self.observe_claim(turn);
        self.calls.borrow_mut().push("send");
        if let Some(f) = self.on_send.borrow_mut().take() {
            f();
        }
        assert_eq!(file.is_some(), self.surface);
        if let Some(file) = file {
            assert!(file.is_file());
        }
        match self.result {
            "sent" => Outcome::Sent,
            "not sent" => Outcome::NotSent(anyhow::anyhow!("send cause")),
            // An uncertain send whose cause is the production deadline leaf.
            "uncertain timeout" => Outcome::Uncertain(
                remaining_turn_timeout(Instant::now(), Duration::from_secs(30)).unwrap_err(),
            ),
            _ => Outcome::Uncertain(anyhow::anyhow!("send cause")),
        }
    }
    fn discard_prepared(&self, turn: &TurnContext<'_>, prepared: Option<&Prepared>) {
        self.observe_claim(turn);
        self.files_at_discard
            .borrow_mut()
            .push(fs::read_dir(turn.directory).unwrap().any(|entry| {
                entry
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .starts_with("pending-prompt-")
            }));
        self.calls.borrow_mut().push(if prepared.is_some() {
            "discard some"
        } else {
            "discard none"
        });
    }
}
pub(in crate::native) struct Check {
    pub(in crate::native) calls: Calls,
    pub(in crate::native) fail: &'static str,
    pub(in crate::native) before_begin: RefCell<Option<Box<dyn FnOnce()>>>,
    /// The initial-wait observation's times and screen; none by default.
    pub(in crate::native) initial_wait: RefCell<Option<InitialWaitFake>>,
}
thread_local! {
    static BOUND_CHECKS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static INITIAL_WAITS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}
/// How often this test's thread asked whether a Codex turn is bound, since the last call.
pub(in crate::native) fn bound_checks() -> usize {
    BOUND_CHECKS.replace(0)
}
/// How often this test's thread asked for the initial-wait observation, since the last call.
pub(in crate::native) fn initial_waits() -> usize {
    INITIAL_WAITS.replace(0)
}
pub(in crate::native) struct InitialWaitFake {
    /// The first look, the interval and the end of looking.
    pub(in crate::native) times: (Duration, Duration, Duration),
    pub(in crate::native) screen: FakeScreen,
}
pub(in crate::native) type FakeScreen =
    Box<dyn Fn(&DeliveryContext<'_>, Instant) -> Result<String>>;
impl Checks for Check {
    /// The provider's own declaration with this fixture's times.
    fn initial_wait(
        &self,
        provider: agent_bridge::FirstPartyCli,
    ) -> Option<super::super::provider::InitialWaitObservation> {
        INITIAL_WAITS.set(INITIAL_WAITS.get() + 1);
        let fake = self.initial_wait.borrow();
        let fake = fake.as_ref()?;
        let mut observation = super::super::provider::initial_wait_observation(provider)?;
        (observation.after, observation.every, observation.until) = fake.times;
        observation.bound = |reader, token| {
            BOUND_CHECKS.set(BOUND_CHECKS.get() + 1);
            let codex = super::super::provider::initial_wait_observation(
                agent_bridge::FirstPartyCli::Codex,
            );
            (codex.unwrap().bound)(reader, token)
        };
        Some(observation)
    }
    fn screen(&self, context: &DeliveryContext<'_>, deadline: Instant) -> Result<String> {
        let fake = self.initial_wait.borrow();
        (fake
            .as_ref()
            .expect("a screen read without a fake screen")
            .screen)(context, deadline)
    }
    fn ready(&self, _: &DeliveryContext<'_>, _: Duration) -> Result<()> {
        self.calls.borrow_mut().push("ready");
        Ok(())
    }
    fn ownership(&self, _: &DeliveryContext<'_>) -> Result<()> {
        self.calls.borrow_mut().push("ownership");
        if self.fail == "ownership" {
            anyhow::bail!("ownership cause");
        }
        Ok(())
    }
    fn remaining(&self, _: &DeliveryContext<'_>) -> Result<Duration> {
        self.calls.borrow_mut().push("remaining");
        if let Some(f) = self.before_begin.borrow_mut().take() {
            f();
        }
        if self.fail == "timeout" {
            // The production leaf: an expired deadline, with its typed deadline marker.
            return remaining_turn_timeout(Instant::now(), Duration::from_secs(30));
        }
        Ok(Duration::from_secs(20))
    }
    fn budget(&self, _: &DeliveryContext<'_>, _: usize, _: Duration) -> Result<()> {
        self.calls.borrow_mut().push("budget");
        if self.fail == "budget" {
            anyhow::bail!("budget cause");
        }
        Ok(())
    }
}
pub(in crate::native) struct Fixture {
    pub(in crate::native) _dir: tempfile::TempDir,
    pub(in crate::native) store: Store,
    pub(in crate::native) surface: terminal::TerminalSession,
    pub(in crate::native) fake: Fake,
    pub(in crate::native) checks: Check,
}
impl Fixture {
    pub(in crate::native) fn new() -> Self {
        Self::at(tempfile::tempdir().unwrap())
    }
    /// The same fixture as a session of `root`, named by its directory, so the addressed
    /// error output can read its request through the state root.
    pub(in crate::native) fn in_state_root(root: &Path) -> Self {
        Self::at(
            tempfile::Builder::new()
                .prefix("session-")
                .tempdir_in(root)
                .unwrap(),
        )
    }
    pub(in crate::native) fn session_id(&self) -> String {
        self._dir
            .path()
            .file_name()
            .unwrap()
            .to_string_lossy()
            .into_owned()
    }
    fn at(dir: tempfile::TempDir) -> Self {
        let store = Store::open_unchecked(dir.path());
        fs::create_dir(store.record(CoreRecord::Events).path()).unwrap();
        // A refusal event names the session's provider from the manifest.
        crate::native::session::test_support::write_test_manifest(dir.path(), "codex");
        let calls = Calls::default();
        Self {
            _dir: dir,
            store,
            surface: serde_json::from_value(
                serde_json::json!({"terminal":"windows-console", "session_id":"surface"}),
            )
            .unwrap(),
            fake: Fake {
                calls: calls.clone(),
                surface: true,
                result: "sent",
                prepare_fails: false,
                on_send: RefCell::new(None),
                observed_claims: RefCell::default(),
                files_at_discard: RefCell::new(Vec::new()),
            },
            checks: Check {
                calls,
                fail: "",
                before_begin: RefCell::new(None),
                initial_wait: RefCell::new(None),
            },
        }
    }
    /// An initial Claim over a preserved prompt, or a follow-up Claim whose `claim_ready`
    /// baseline is discarded.
    pub(in crate::native) fn claim(&self, initial: bool) -> turn::Claim {
        if initial {
            update_status(
                self.store.directory(),
                SessionState::AwaitingInitialInput,
                None,
                None,
            )
            .unwrap();
            self.store
                .record(CoreRecord::InitialPrompt)
                .write_private(b"prompt")
                .unwrap();
            turn::claim(&self.store, &[]).unwrap()
        } else {
            self.claim_ready().0
        }
    }
    /// A follow-up Claim with its `claim_ready` baseline.
    pub(in crate::native) fn claim_ready(&self) -> (turn::Claim, usize) {
        update_status(self.store.directory(), SessionState::Ready, None, None).unwrap();
        turn::claim_ready(&self.store, "session-test", &[]).unwrap()
    }
    pub(in crate::native) fn context(&self) -> DeliveryContext<'_> {
        DeliveryContext {
            directory: self.store.directory(),
            session_id: "session-test",
            surface: &self.surface,
            provider_path: Path::new("provider"),
            deadline: Instant::now() + Duration::from_secs(30),
            requested: Duration::from_secs(30),
        }
    }
    pub(in crate::native) fn follow(&self, claim: turn::Claim) -> Result<Delivered> {
        deliver_with(
            claim,
            Turn::FollowUp { prompt: "prompt" },
            self.context(),
            &self.fake,
            &self.checks,
        )
    }
    pub(in crate::native) fn calls(&self) -> Vec<&'static str> {
        self.fake.calls.borrow().clone()
    }
}
