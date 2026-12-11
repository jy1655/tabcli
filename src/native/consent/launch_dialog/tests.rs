use super::super::record::{
    RESPONSE_CONFIRMED, RESPONSE_PENDING, SESSION_FILE, assess_with, observe, record,
};
use super::super::store::native_key;
use super::super::tests::{Fixture, session, setup, trust_pi};
use super::*;
use crate::native::clock::FakeClock;
use crate::native::session::primitives::{write_json_atomic, write_private};
use std::cell::{Cell, RefCell};
use std::fs;
use std::path::PathBuf;

const DIALOG: &str = "the provider's workspace dialog";
const NOT_STARTED: &str = "the provider did not report its start";
const UNCONFIRMED: &str = "workspace trust was not confirmed before the deadline; inspect workspace_consent and the managed terminal";
const UNGUARDED: &str = "the workspace trust dialog cannot be answered with a guarded key in";
const UNGUARDED_ADVICE: &str =
    "no key was sent; use the provider's own workspace trust prompt, then launch again";

// A provider policy that a test scripts. It answers `Enter` for `DIALOG` only, and
// records the launch facts it received before spawn and for its policy, how often its start
// report was read and how often it gave its diagnostic.
#[derive(Default)]
struct FakePolicy {
    // `None`: the provider has no start signal. Otherwise the reports in turn, the last
    // one repeated; `Err` is a read error.
    start: Option<Vec<std::result::Result<ProviderStart, &'static str>>>,
    settle: Duration,
    before_spawn: RefCell<Vec<(PathBuf, PathBuf, Bypass)>>,
    received: RefCell<Vec<(PathBuf, PathBuf, Bypass)>>,
    start_reads: Cell<usize>,
    diagnostics: Cell<usize>,
}

impl FakePolicy {
    fn with_start(start: &[std::result::Result<ProviderStart, &'static str>]) -> Self {
        Self {
            start: Some(start.to_vec()),
            ..Self::default()
        }
    }
}

struct FakeLaunch<'a>(&'a FakePolicy);

impl LaunchDialogAnswerer for FakePolicy {
    fn before_spawn(&self, launch: LaunchFacts<'_>) -> Result<()> {
        self.before_spawn.borrow_mut().push((
            launch.directory.to_owned(),
            launch.workspace.to_owned(),
            launch.bypass,
        ));
        Ok(())
    }

    fn policy<'a>(&'a self, launch: LaunchFacts<'a>) -> Box<dyn LaunchDialogPolicy + 'a> {
        self.received.borrow_mut().push((
            launch.directory.to_owned(),
            launch.workspace.to_owned(),
            launch.bypass,
        ));
        Box::new(FakeLaunch(self))
    }
}

impl LaunchDialogPolicy for FakeLaunch<'_> {
    fn dialog_key(&self, screen: &str) -> Option<terminal::DialogKey> {
        (screen == DIALOG).then_some(terminal::DialogKey::Enter)
    }
    fn repository_is_trusted(&self, _env: &Environment) -> bool {
        false
    }
    fn bypass_start(&self) -> Option<&dyn BypassStart> {
        self.0.start.as_ref().map(|_| self as &dyn BypassStart)
    }
    fn settle(&self) -> Duration {
        self.0.settle
    }
}

impl BypassStart for FakeLaunch<'_> {
    fn started(&self) -> Result<ProviderStart> {
        let reports = self.0.start.as_ref().expect("a start signal");
        let read = self.0.start_reads.get();
        self.0.start_reads.set(read + 1);
        reports[read.min(reports.len() - 1)].map_err(anyhow::Error::msg)
    }
    fn not_started(&self) -> String {
        self.0.diagnostics.set(self.0.diagnostics.get() + 1);
        NOT_STARTED.to_owned()
    }
}

// A surface that a test scripts. It may be asked once whether it takes a guarded key,
// and its screen is always read for the manifest's session.
struct Scripted<S, D> {
    guarded_key: GuardedKey,
    asked: Cell<bool>,
    screen: S,
    dispatch: D,
}

fn scripted<S, D>(guarded_key: GuardedKey, screen: S, dispatch: D) -> Scripted<S, D> {
    Scripted {
        guarded_key,
        asked: Cell::new(false),
        screen,
        dispatch,
    }
}

impl<S: FnMut() -> Result<String>, D: FnMut() -> Result<bool>> DialogSurface for Scripted<S, D> {
    fn guarded_key(&self) -> GuardedKey {
        assert!(
            !self.asked.replace(true),
            "the launch asks its surface once"
        );
        self.guarded_key
    }
    fn screen(&mut self, session_id: &str, _: Instant) -> Result<String> {
        assert_eq!(session_id, "session-trustwait");
        (self.screen)()
    }
    fn answer(&mut self, _: &terminal::GuardedDialogInput, _: Instant) -> Result<bool> {
        (self.dispatch)()
    }
}

// A surface that must not be asked anything.
struct Untouched;

impl DialogSurface for Untouched {
    fn guarded_key(&self) -> GuardedKey {
        panic!("guarded key")
    }
    fn screen(&mut self, _: &str, _: Instant) -> Result<String> {
        panic!("screen")
    }
    fn answer(&mut self, _: &terminal::GuardedDialogInput, _: Instant) -> Result<bool> {
        panic!("answer")
    }
}

fn surface_of(kind: &str) -> terminal::TerminalSession {
    serde_json::from_value(serde_json::json!({
        "terminal": kind, "session_id": "1", "managed_session_id": "session-trustwait"
    }))
    .unwrap()
}

fn guarded_key_of(kind: &str) -> GuardedKey {
    TerminalDialogSurface {
        directory: Path::new("unused"),
        session: &surface_of(kind),
    }
    .guarded_key()
}

fn replace_private(path: &Path, bytes: &[u8]) {
    if path.exists() {
        fs::remove_file(path).unwrap();
    }
    write_private(path, bytes).unwrap();
}

// A launching session with verified consent, as a launch that reaches the dialog has.
struct Consented {
    _home: tempfile::TempDir,
    _root: tempfile::TempDir,
    directory: PathBuf,
    workspace: PathBuf,
    stores: Fixture,
}

fn consented(provider: FirstPartyCli, yolo: bool) -> Consented {
    let (home, workspace, stores) = setup();
    let (root, directory) = session(&workspace, "launching");
    trust_pi(&stores, &workspace);
    let assessment = assess_with(root.path(), &workspace, &stores.env).unwrap();
    assert_eq!(assessment.state, "verified");
    record(&directory, &assessment).unwrap();
    let mut manifest = Reader::open_unchecked(&directory).manifest().unwrap();
    manifest.provider = provider.as_str().into();
    manifest.yolo = yolo;
    write_json_atomic(&directory.join("manifest.json"), &manifest).unwrap();
    launch_dialog_before_spawn(&directory, provider, &manifest).unwrap();
    Consented {
        _home: home,
        _root: root,
        directory,
        workspace,
        stores,
    }
}

impl Consented {
    fn complete(
        &self,
        target: FirstPartyCli,
        support: LaunchDialogSupport<'_>,
        clock: &mut impl Clock,
        surface: &mut dyn DialogSurface,
    ) -> Result<()> {
        LaunchDialog {
            directory: &self.directory,
            target,
            expected_claim: "1-2-3",
            deadline: clock.now() + Duration::from_secs(3),
        }
        .complete(support, &self.stores.env, clock, surface)
    }

    fn launch_complete(&self, target: FirstPartyCli) -> Result<()> {
        complete_launch(
            &self.directory,
            target,
            &surface_of("iterm2"),
            "1-2-3",
            Instant::now() + Duration::from_secs(3),
        )
    }
}

fn claude_dialog(workspace: &Path, notice: &str) -> String {
    format!(
        "Accessing workspace:\n{}\nQuick safety check: Is this a project you created or one you trust? (Like your own code, a well-known open source project, or work from your team). If not, take a moment to review what's in this folder first.\nClaude Code'll be able to read, edit, and execute files here.\n{notice}Security guide\n❯ No, exit\nYes, I trust this folder\nEnter to confirm · Esc to cancel\n",
        native_key(workspace).unwrap()
    )
}

fn agy_dialog(workspace: &Path) -> String {
    format!(
        "Accessing workspace:\n{}\nDo you trust the contents of this project?\nAntigravity CLI requires permission to read, edit, and execute files here.\n> Yes, I trust this folder\nNo, exit\n↑/↓ Navigate · enter Confirm",
        native_key(workspace).unwrap()
    )
}

#[cfg(target_os = "macos")]
#[test]
fn unsupported_dialog_response_preserves_consent_without_pending_input() {
    let (temp, workspace, fixture) = setup();
    let assessment = assess_with(temp.path(), &workspace, &fixture.env).unwrap();
    let path = temp.path().join(SESSION_FILE);
    write_json_atomic(&path, &assessment).unwrap();
    let before = fs::read(&path).unwrap();
    for kind in [
        terminal::TerminalKind::WezTerm,
        terminal::TerminalKind::Warp,
        terminal::TerminalKind::Ghostty,
    ] {
        let session = terminal::TerminalSession::new(kind, "unused".into());
        let error = respond_to_workspace_dialog(
            temp.path(),
            TerminalDialogSurface {
                directory: temp.path(),
                session: &session,
            }
            .guarded_key(),
            DialogResponseBase::Absent,
            Instant::now() + Duration::from_secs(3),
            &terminal::GuardedDialogInput {
                expected_claim: None,
                expires_unix_ms: None,
                screen: "verified dialog".into(),
                key: terminal::DialogKey::Enter,
            },
            |_| panic!("unsupported surface must not dispatch"),
        )
        .unwrap_err();
        assert_eq!(fs::read(&path).unwrap(), before, "{kind:?}: {error:#}");
    }
}

// On macOS the production surface answers through the local guarded dialog gate, which reads
// the Claim and the deadline that the step hands on. The launch entry would first read a live
// terminal, so the test enters at the step, with the screen scripted and the production answer.
// The Apple Terminal surface has no window identity: a key that passes the gate fails in the
// adapter before any automation runs, which shows that the gate let it through.
#[cfg(target_os = "macos")]
#[test]
fn macos_dialog_step_hands_its_claim_and_deadline_to_the_local_gate() {
    use crate::native::session::{CoreRecord, Store};
    struct ProductionAnswer<'a> {
        screen: String,
        surface: TerminalDialogSurface<'a>,
    }
    impl DialogSurface for ProductionAnswer<'_> {
        fn guarded_key(&self) -> GuardedKey {
            self.surface.guarded_key()
        }
        fn screen(&mut self, _: &str, _: Instant) -> Result<String> {
            Ok(self.screen.clone())
        }
        fn answer(
            &mut self,
            input: &terminal::GuardedDialogInput,
            deadline: Instant,
        ) -> Result<bool> {
            self.surface.answer(input, deadline)
        }
    }
    let session =
        terminal::TerminalSession::new(terminal::TerminalKind::AppleTerminal, "unused".into());
    for (case, outcome) in [
        ("current", "Terminal window identity missing"),
        (
            "successor",
            "workspace trust response claim changed or retired",
        ),
        ("deadline", "workspace trust response deadline expired"),
    ] {
        let c = consented(FirstPartyCli::Claude, false);
        let store = Store::open_unchecked(&c.directory);
        let token = "6-5-4";
        store
            .record(CoreRecord::TurnClaim)
            .write_private(token.as_bytes())
            .unwrap();
        // The wall clock stays where it is for the whole step, so the expiry the step puts in
        // the key's input cannot pass however long the runner stalls.
        let _wall = crate::native::session::launch::test_support::FixedWall::at(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_millis(),
        );
        // The liveness hook is removed however the step leaves.
        struct ClearLivenessHook;
        impl Drop for ClearLivenessHook {
            fn drop(&mut self) {
                super::during_liveness_check(None);
            }
        }
        let _clear_liveness_hook = ClearLivenessHook;
        let now = Instant::now();
        let (deadline, mut clock) = match case {
            "current" => (now + Duration::from_secs(30), FakeClock::new(now)),
            "successor" => {
                let _lock = store.lock().unwrap();
                let claim = store.record(CoreRecord::TurnClaim);
                claim.remove().unwrap();
                claim.write_private(b"1-2-3").unwrap();
                (now + Duration::from_secs(30), FakeClock::new(now))
            }
            // The Claim stays current. Once the step has written its pending response, the
            // liveness check before the key waits until the system clock reaches the deadline.
            // The step's own clock runs ten seconds behind, so the wall-clock expiry it puts in
            // the key's input is ahead of the pinned wall clock: only the deadline handed on
            // refuses the key.
            _ => {
                let deadline = now + Duration::from_secs(3);
                let directory = c.directory.clone();
                super::during_liveness_check(Some(Box::new(move |_| {
                    if observe(&directory).applied_marker() == Some(RESPONSE_PENDING) {
                        std::thread::sleep(deadline.saturating_duration_since(Instant::now()));
                    }
                })));
                (
                    deadline,
                    FakeClock::new(now.checked_sub(Duration::from_secs(10)).unwrap()),
                )
            }
        };
        let error = LaunchDialog {
            directory: &c.directory,
            target: FirstPartyCli::Claude,
            expected_claim: token,
            deadline,
        }
        .complete(
            provider::launch_dialog(FirstPartyCli::Claude),
            &c.stores.env,
            &mut clock,
            &mut ProductionAnswer {
                screen: claude_dialog(&c.workspace, ""),
                surface: TerminalDialogSurface {
                    directory: &c.directory,
                    session: &session,
                },
            },
        )
        .unwrap_err();
        let detail = format!("{error:#}");
        assert!(detail.contains(outcome), "{case}: {detail}");
        // Only the key that passed the gate may have been sent.
        let passed = case == "current";
        assert_eq!(
            detail.contains("possible response"),
            passed,
            "{case}: {detail}"
        );
        assert_eq!(
            detail.contains("no response sent"),
            !passed,
            "{case}: {detail}"
        );
    }
}

// The refusal names the surface, sends no key and records no pending response.
#[test]
fn the_unguarded_refusal_names_the_surface_and_records_nothing() {
    let c = consented(FirstPartyCli::Agy, false);
    let consent = c.directory.join(SESSION_FILE);
    let before = fs::read(&consent).unwrap();
    for (kind, name) in [
        ("wezterm", "WezTerm"),
        ("warp", "Warp"),
        ("ghostty", "Ghostty"),
    ] {
        let error = respond_to_workspace_dialog(
            &c.directory,
            guarded_key_of(kind),
            DialogResponseBase::Absent,
            Instant::now() + Duration::from_secs(3),
            &terminal::GuardedDialogInput {
                expected_claim: None,
                expires_unix_ms: None,
                screen: "verified dialog".into(),
                key: terminal::DialogKey::Enter,
            },
            |_| panic!("unsupported surface must not dispatch"),
        )
        .unwrap_err();
        assert_eq!(
            format!("{error:#}"),
            format!("{UNGUARDED} {name}; {UNGUARDED_ADVICE}")
        );
        assert_eq!(fs::read(&consent).unwrap(), before, "{kind}");
    }
    for kind in ["iterm2", "apple-terminal", "windows-console"] {
        assert_eq!(guarded_key_of(kind), GuardedKey::Taken, "{kind}");
    }
}

// An adapter that does not answer the launch dialog reads no record for it: not the
// status, the consent record or the manifest, each of which is unreadable here.
#[test]
fn an_adapter_that_does_not_answer_reads_nothing() {
    let c = consented(FirstPartyCli::Codex, true);
    crate::native::session::update_status(
        &c.directory,
        crate::native::session::SessionState::Closed,
        None,
        None,
    )
    .unwrap();
    replace_private(&c.directory.join("status.json"), b"{");
    replace_private(&c.directory.join("manifest.json"), b"{");
    replace_private(&c.directory.join(SESSION_FILE), b"{");
    let mut clock = FakeClock::new(Instant::now());
    c.complete(
        FirstPartyCli::Codex,
        LaunchDialogSupport::NotAnswered,
        &mut clock,
        &mut Untouched,
    )
    .unwrap();
    for target in [FirstPartyCli::Codex, FirstPartyCli::Pi] {
        c.launch_complete(target).unwrap();
    }
}

// The session is checked before consent: an ended or unreadable status fails the step
// with no response sent, whatever the consent record holds.
#[test]
fn complete_launch_checks_the_session_before_consent() {
    for target in [FirstPartyCli::Claude, FirstPartyCli::Agy] {
        let c = consented(target, true);
        replace_private(&c.directory.join("manifest.json"), b"{");
        replace_private(&c.directory.join(SESSION_FILE), b"{");
        crate::native::session::update_status(
            &c.directory,
            crate::native::session::SessionState::Closed,
            None,
            None,
        )
        .unwrap();
        assert_eq!(
            format!("{:#}", c.launch_complete(target).unwrap_err()),
            "the session is closed before the workspace trust response; no response sent",
            "{target:?}"
        );
        replace_private(&c.directory.join("status.json"), b"{");
        let status = Reader::open_unchecked(&c.directory).status().unwrap_err();
        assert_eq!(
            format!("{:#}", c.launch_complete(target).unwrap_err()),
            format!("{status:#}; no response sent"),
            "{target:?}"
        );
    }
}

// Without verified consent the step ends before the manifest; a consent record that
// cannot be read is the launch's error as it is, before the manifest too.
#[test]
fn complete_launch_reads_the_manifest_only_after_verified_consent() {
    for target in [FirstPartyCli::Claude, FirstPartyCli::Agy] {
        let c = consented(target, true);
        replace_private(&c.directory.join("manifest.json"), b"{");
        let consent = c.directory.join(SESSION_FILE);
        fs::remove_file(&consent).unwrap();
        c.launch_complete(target).unwrap();
        replace_private(&consent, b"{");
        let expected = crate::native::consent::authorized(&c.directory, target).unwrap_err();
        assert_eq!(
            format!("{:#}", c.launch_complete(target).unwrap_err()),
            format!("{expected:#}"),
            "{target:?}"
        );
    }
}

// The same order through the entry: an authorization error is the launch's error as it
// is, and neither the manifest, the policy, the start signal nor the surface is reached.
#[test]
fn an_authorization_error_propagates_before_the_manifest() {
    let c = consented(FirstPartyCli::Claude, true);
    replace_private(&c.directory.join("manifest.json"), b"{");
    replace_private(&c.directory.join(SESSION_FILE), b"{");
    let expected =
        super::super::authority::authority(&c.directory, FirstPartyCli::Claude, &c.stores.env)
            .unwrap_err();
    let policy = FakePolicy::with_start(&[Ok(ProviderStart::Started)]);
    let mut clock = FakeClock::new(Instant::now());
    let error = c
        .complete(
            FirstPartyCli::Claude,
            LaunchDialogSupport::Answered(&policy),
            &mut clock,
            &mut Untouched,
        )
        .unwrap_err();
    assert_eq!(format!("{error:#}"), format!("{expected:#}"));
    assert!(policy.received.borrow().is_empty());
    assert_eq!(policy.start_reads.get(), 0);
    // Without consent the step ends there too.
    fs::remove_file(c.directory.join(SESSION_FILE)).unwrap();
    c.complete(
        FirstPartyCli::Claude,
        LaunchDialogSupport::Answered(&policy),
        &mut clock,
        &mut Untouched,
    )
    .unwrap();
    assert!(policy.received.borrow().is_empty());
}

#[test]
fn a_manifest_error_propagates_as_it_is() {
    let c = consented(FirstPartyCli::Claude, true);
    replace_private(&c.directory.join("manifest.json"), b"{");
    let expected = format!(
        "{:#}",
        Reader::open_unchecked(&c.directory).manifest().unwrap_err()
    );
    let policy = FakePolicy::with_start(&[Ok(ProviderStart::Started)]);
    let error = c
        .complete(
            FirstPartyCli::Claude,
            LaunchDialogSupport::Answered(&policy),
            &mut FakeClock::new(Instant::now()),
            &mut Untouched,
        )
        .unwrap_err();
    assert_eq!(format!("{error:#}"), expected);
    assert!(policy.received.borrow().is_empty());
}

// Under bypass the provider's own start report decides: no report for this launch or a
// started provider leaves the dialog alone, and a provider that has not started yet
// reaches the dialog with the signal, so a dialog that is there is answered (Claude
// Code 2.1.321 on macOS shows it under bypass; 2.1.319 did not). Without bypass the
// signal is not read and the dialog is checked as before it existed.
#[test]
fn the_bypass_start_report_decides_before_the_loop() {
    for (yolo, start, error) in [
        (true, ProviderStart::NoSignal, None),
        (true, ProviderStart::Started, None),
        (true, ProviderStart::NotStarted, Some(NOT_STARTED)),
        (false, ProviderStart::NotStarted, Some(UNCONFIRMED)),
    ] {
        let c = consented(FirstPartyCli::Claude, yolo);
        let policy = FakePolicy::with_start(&[Ok(start)]);
        let reads = Cell::new(0);
        let mut clock = FakeClock::new(Instant::now());
        let result = c.complete(
            FirstPartyCli::Claude,
            LaunchDialogSupport::Answered(&policy),
            &mut clock,
            &mut scripted(
                GuardedKey::Taken,
                || {
                    reads.set(reads.get() + 1);
                    Ok("starting".to_owned())
                },
                || panic!("answer"),
            ),
        );
        let case = format!("yolo {yolo}, {start:?}");
        assert_eq!(
            *policy.received.borrow(),
            [(
                c.directory.clone(),
                c.workspace.clone(),
                if yolo { Bypass::On } else { Bypass::Off }
            )],
            "{case}"
        );
        match error {
            None => {
                result.unwrap();
                assert_eq!((policy.start_reads.get(), reads.get()), (1, 0), "{case}");
                assert_eq!(policy.diagnostics.get(), 0, "{case}");
            }
            Some(error) => {
                assert_eq!(
                    format!("{:#}", result.unwrap_err()),
                    format!("{error}; no response sent"),
                    "{case}"
                );
                assert!(reads.get() > 1, "{case}");
                if yolo {
                    assert_eq!(policy.start_reads.get(), reads.get() + 1, "{case}");
                    // The adapter's diagnostic is produced only at the deadline.
                    assert_eq!(policy.diagnostics.get(), 1, "{case}");
                } else {
                    assert_eq!(policy.start_reads.get(), 0, "{case}");
                    assert_eq!(policy.diagnostics.get(), 0, "{case}");
                }
            }
        }
    }
}

// A surface that takes no guarded key cannot answer the dialog, and reading it is
// refused: a launch under bypass there reads no start signal and leaves the step.
#[test]
fn a_surface_without_a_guarded_key_reads_no_start_signal() {
    let c = consented(FirstPartyCli::Claude, true);
    let policy = FakePolicy::with_start(&[Ok(ProviderStart::NotStarted)]);
    c.complete(
        FirstPartyCli::Claude,
        LaunchDialogSupport::Answered(&policy),
        &mut FakeClock::new(Instant::now()),
        &mut scripted(
            guarded_key_of("wezterm"),
            || panic!("screen"),
            || panic!("answer"),
        ),
    )
    .unwrap();
    assert_eq!(policy.received.borrow().len(), 1);
    assert_eq!(policy.start_reads.get(), 0);
}

// Before the loop a start-signal read error is the launch's error as it is; inside the
// loop the same error says that no response was sent.
#[test]
fn a_start_signal_read_error_before_the_loop_propagates_unwrapped() {
    let c = consented(FirstPartyCli::Claude, true);
    let policy = FakePolicy::with_start(&[Err("signal unreadable")]);
    let error = c
        .complete(
            FirstPartyCli::Claude,
            LaunchDialogSupport::Answered(&policy),
            &mut FakeClock::new(Instant::now()),
            &mut scripted(GuardedKey::Taken, || panic!("screen"), || panic!("answer")),
        )
        .unwrap_err();
    assert_eq!(format!("{error:#}"), "signal unreadable");
    assert_eq!(policy.start_reads.get(), 1);
}

#[test]
fn a_start_signal_read_error_inside_the_loop_reports_no_response_sent() {
    let c = consented(FirstPartyCli::Claude, true);
    let policy = FakePolicy::with_start(&[Ok(ProviderStart::NotStarted), Err("signal unreadable")]);
    let error = c
        .complete(
            FirstPartyCli::Claude,
            LaunchDialogSupport::Answered(&policy),
            &mut FakeClock::new(Instant::now()),
            &mut scripted(GuardedKey::Taken, || panic!("screen"), || panic!("answer")),
        )
        .unwrap_err();
    assert_eq!(format!("{error:#}"), "signal unreadable; no response sent");
    assert_eq!(policy.start_reads.get(), 2);
}

// Inside the loop only a started provider ends the wait: a launch whose signal turns
// absent keeps waiting and ends with the adapter's diagnostic.
#[test]
fn an_absent_start_signal_inside_the_loop_does_not_end_the_wait() {
    let c = consented(FirstPartyCli::Claude, true);
    let policy =
        FakePolicy::with_start(&[Ok(ProviderStart::NotStarted), Ok(ProviderStart::NoSignal)]);
    let reads = Cell::new(0);
    let mut clock = FakeClock::new(Instant::now());
    let deadline = clock.now() + Duration::from_secs(3);
    let error = c
        .complete(
            FirstPartyCli::Claude,
            LaunchDialogSupport::Answered(&policy),
            &mut clock,
            &mut scripted(
                GuardedKey::Taken,
                || {
                    reads.set(reads.get() + 1);
                    Ok("starting".to_owned())
                },
                || panic!("answer"),
            ),
        )
        .unwrap_err();
    assert_eq!(
        format!("{error:#}"),
        format!("{NOT_STARTED}; no response sent")
    );
    assert!(reads.get() > 1);
    assert!(clock.now() >= deadline);
}

// The policy's settle window holds the one response until the same screen has been
// seen that long.
#[test]
fn the_policy_settle_window_holds_the_response() {
    let c = consented(FirstPartyCli::Claude, false);
    let policy = FakePolicy {
        settle: Duration::from_millis(600),
        ..FakePolicy::default()
    };
    let start = Instant::now();
    let mut clock = FakeClock::new(start);
    let now = clock.shared();
    let answered = Cell::new(None);
    let error = c
        .complete(
            FirstPartyCli::Claude,
            LaunchDialogSupport::Answered(&policy),
            &mut clock,
            &mut scripted(
                GuardedKey::Taken,
                || Ok(DIALOG.to_owned()),
                || {
                    answered.set(Some(now.get() - start));
                    Ok(true)
                },
            ),
        )
        .unwrap_err();
    assert_eq!(answered.get(), Some(Duration::from_millis(600)));
    assert!(
        format!("{error:#}").contains("trust unconfirmed"),
        "{error:#}"
    );
    assert_eq!(
        observe(&c.directory).applied_marker(),
        Some("workspace-dialog-response-pending")
    );
}

// A launching session whose consent is inherited: its workspace is a verified linked worktree
// of a repository whose main working tree Pi trusts exactly.
fn inherited(provider: FirstPartyCli, yolo: bool) -> Consented {
    let (home, _, stores) = setup();
    let fixture = super::super::worktree::tests::registered(&home.path().canonicalize().unwrap());
    trust_pi(&stores, &fixture.repository);
    let (root, directory) = session(&fixture.worktree, "launching");
    let assessment = assess_with(root.path(), &fixture.worktree, &stores.env).unwrap();
    assert_eq!(assessment.state, "verified");
    assert!(assessment.repository_root.is_some());
    record(&directory, &assessment).unwrap();
    let mut manifest = Reader::open_unchecked(&directory).manifest().unwrap();
    manifest.provider = provider.as_str().into();
    manifest.yolo = yolo;
    write_json_atomic(&directory.join("manifest.json"), &manifest).unwrap();
    Consented {
        _home: home,
        _root: root,
        directory,
        workspace: fixture.worktree,
        stores,
    }
}

// Consent that the launch already applied through the target's own option, and consent
// inherited from a repository's main working tree, take no key on any surface: neither the
// policy, the provider's store nor the surface is consulted. Before, a verified Agy launch
// on a surface without a guarded key (Herdr, tmux, WezTerm) failed with the unguarded refusal,
// and on one whose screen cannot be read (Ghostty, Warp) at the screen read.
#[test]
fn applied_or_inherited_consent_takes_no_key() {
    for target in [FirstPartyCli::Claude, FirstPartyCli::Agy] {
        for yolo in [false, true] {
            let label = format!("{target:?} yolo={yolo}");
            let c = consented(target, yolo);
            super::super::record::applied(&c.directory, "agy-settings-override").unwrap();
            let policy = FakePolicy::with_start(&[Ok(ProviderStart::NotStarted)]);
            let mut clock = FakeClock::new(Instant::now());
            let result = c.complete(
                target,
                LaunchDialogSupport::Answered(&policy),
                &mut clock,
                &mut Untouched,
            );
            // The target's own launch option skips the dialog; another adapter's option in
            // this session's record is neither a reason to skip nor to answer.
            if target == FirstPartyCli::Agy {
                result.unwrap();
            } else {
                assert_eq!(
                    format!("{:#}", result.unwrap_err()),
                    "the session's consent record names another provider's launch option (agy-settings-override); no response sent",
                    "{label}"
                );
            }
            assert!(policy.received.borrow().is_empty(), "{label}");
            assert_eq!(policy.start_reads.get(), 0, "{label}");
            assert_eq!(clock.slept, Duration::ZERO, "{label}");
            assert_eq!(
                observe(&c.directory).applied_marker(),
                Some("agy-settings-override"),
                "{label}"
            );

            let c = inherited(target, yolo);
            let consent = fs::read(c.directory.join(SESSION_FILE)).unwrap();
            let store = fs::read(&c.stores.pi).unwrap();
            for support in [
                LaunchDialogSupport::Answered(&policy),
                provider::launch_dialog(target),
            ] {
                c.complete(
                    target,
                    support,
                    &mut FakeClock::new(Instant::now()),
                    &mut Untouched,
                )
                .unwrap();
            }
            assert!(policy.received.borrow().is_empty(), "{label}");
            assert_eq!(
                fs::read(c.directory.join(SESSION_FILE)).unwrap(),
                consent,
                "{label}"
            );
            assert_eq!(fs::read(&c.stores.pi).unwrap(), store, "{label}");
            for store in [&c.stores.codex, &c.stores.claude, &c.stores.agy] {
                assert!(!store.exists(), "{label}: {}", store.display());
            }
        }
    }
}

// A launch of an Agy positively identified as older than its session-only setting: the one
// Agy launch that keeps the guarded dialog answer for exact consent.
fn older_agy(yolo: bool) -> Consented {
    let c = consented(FirstPartyCli::Agy, yolo);
    super::super::record::option_unavailable(&c.directory).unwrap();
    c
}

#[test]
fn agy_session_consent_applied_states_keep_the_schema_one_bytes() {
    use super::super::record::{apply_option, option_unavailable};
    use super::super::store::identity;
    use serde::Serialize;
    use serde_json::{Value, json};

    #[derive(Serialize)]
    struct LegacyIdentity<'a> {
        path: &'a Path,
        volume: u64,
        file: u64,
        created: u128,
        owner: &'a str,
    }

    #[derive(Serialize)]
    struct LegacySource<'a> {
        provider: &'static str,
        store: &'a Path,
        key: String,
    }

    #[derive(Serialize)]
    struct LegacyAssessment<'a> {
        schema: u32,
        identity: LegacyIdentity<'a>,
        source: LegacySource<'a>,
        state: &'static str,
        detail: &'static str,
        applied: Option<&'a str>,
    }

    let assert_record = |c: &Consented, applied| {
        let identity = identity(&c.workspace).unwrap();
        let (volume, file, created) = identity.filesystem_ids();
        let expected = LegacyAssessment {
            schema: 1,
            identity: LegacyIdentity {
                path: &identity.path,
                volume,
                file,
                created,
                owner: &identity.owner,
            },
            source: LegacySource {
                provider: "pi",
                store: &c.stores.pi,
                key: native_key(&c.workspace).unwrap(),
            },
            state: "verified",
            detail: "Exact provider trust and canonical directory identity verified. Tool permissions are unchanged.",
            applied,
        };
        let bytes = fs::read(c.directory.join(SESSION_FILE)).unwrap();
        let mut parsed: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(parsed["identity"], json!(expected.identity));
        assert_eq!(parsed["source"], json!(expected.source));
        assert_eq!(bytes, serde_json::to_vec_pretty(&expected).unwrap());
        parsed["identity"] = json!("fixture-identity");
        parsed["source"]["store"] = json!("fixture-store");
        parsed["source"]["key"] = json!("fixture-key");
        assert_eq!(
            parsed,
            json!({
                "schema": 1,
                "identity": "fixture-identity",
                "source": {"provider": "pi", "store": "fixture-store", "key": "fixture-key"},
                "state": "verified",
                "detail": "Exact provider trust and canonical directory identity verified. Tool permissions are unchanged.",
                "applied": applied
            })
        );
    };

    let target = FirstPartyCli::Agy;
    let c = consented(target, false);
    assert_record(&c, None);
    let settings = c.directory.join("agy-session-trust-fixture.json");
    let key = native_key(&c.workspace).unwrap();
    let setting = serde_json::to_vec(&json!({"trustedWorkspaces": [key]})).unwrap();
    write_private(&settings, &setting).unwrap();
    apply_option(
        &c.directory,
        target,
        "agy-settings-override",
        &c.workspace,
        Some((&settings, &setting)),
    )
    .unwrap();
    assert_record(&c, Some("agy-settings-override"));

    for sent in [true, false] {
        let c = consented(target, false);
        option_unavailable(&c.directory).unwrap();
        assert_record(&c, Some("launch-option-unavailable"));
        let outcome = c.complete(
            target,
            provider::launch_dialog(target),
            &mut FakeClock::new(Instant::now()),
            &mut scripted(
                GuardedKey::Taken,
                || Ok(agy_dialog(&c.workspace)),
                || {
                    assert_record(&c, Some("workspace-dialog-response-pending"));
                    if sent {
                        write_json_atomic(
                            &c.stores.agy,
                            &json!({"trustedWorkspaces": [native_key(&c.workspace).unwrap()]}),
                        )?;
                        Ok(true)
                    } else {
                        Err(anyhow::Error::new(terminal::StaleDialogClaim))
                    }
                },
            ),
        );
        if sent {
            outcome.unwrap();
            assert_record(&c, Some("provider-workspace-dialog"));
        } else {
            assert!(format!("{:#}", outcome.unwrap_err()).ends_with("no response sent"));
            assert_record(&c, Some("launch-option-unavailable"));
        }
    }
}

// An Agy launch that did not apply its setting and did not record
// it as unavailable (an inconclusive version, a refused or unreadable check) never falls back
// to the guarded key, on any surface. Only a positively older Agy takes it.
#[test]
fn an_inconclusive_agy_launch_never_falls_back_to_the_key() {
    for yolo in [false, true] {
        let c = consented(FirstPartyCli::Agy, yolo);
        c.complete(
            FirstPartyCli::Agy,
            provider::launch_dialog(FirstPartyCli::Agy),
            &mut FakeClock::new(Instant::now()),
            &mut Untouched,
        )
        .unwrap();
        assert_eq!(observe(&c.directory).applied_marker(), None);
    }
}

// A value the step does not know refuses the step.
#[test]
fn an_unknown_launch_value_refuses_the_step() {
    for (target, marker) in [
        (FirstPartyCli::Claude, "some-future-option"),
        (FirstPartyCli::Agy, "some-future-option"),
        (FirstPartyCli::Claude, "launch-option-unavailable"),
    ] {
        let c = consented(target, false);
        super::super::record::applied(&c.directory, marker).unwrap();
        let error = c
            .complete(
                target,
                provider::launch_dialog(target),
                &mut FakeClock::new(Instant::now()),
                &mut Untouched,
            )
            .unwrap_err();
        assert_eq!(
            format!("{error:#}"),
            format!(
                "the session's consent record holds an unknown launch value ({marker}); no response sent"
            )
        );
    }
}

// A clock that runs a hook at one chosen reading after the screen was read: the test places a
// change of the session's consent at an exact point of the step.
struct Hooked<'a> {
    clock: FakeClock,
    armed: &'a Cell<bool>,
    readings: usize,
    at: usize,
    hook: Option<Box<dyn FnOnce() + 'a>>,
}

impl Clock for Hooked<'_> {
    fn now(&mut self) -> Instant {
        if self.armed.get() {
            self.readings += 1;
            if self.readings == self.at
                && let Some(hook) = self.hook.take()
            {
                hook();
            }
        }
        self.clock.now()
    }
    fn sleep(&mut self, duration: Duration) {
        self.clock.sleep(duration)
    }
}

// The pending transition is written only while the record still
// holds what the step assessed, and the dispatch callback asks the authority after that write.
// A launch option recorded just before the write keeps its record and gets no key; consent
// withdrawn just after it gets no key either, and the record returns to what was assessed.
#[test]
fn the_authority_is_consumed_inside_the_dispatch_after_the_pending_write() {
    // Readings after the screen: 1 when it was observed, 2 at the deadline check right before
    // the pending write, 3 at the deadline check inside the dispatch callback.
    for (at, change) in [(2, "launch option"), (3, "withdrawn")] {
        let c = older_agy(false);
        let armed = Cell::new(false);
        let directory = c.directory.clone();
        let pi = c.stores.pi.clone();
        let mut clock = Hooked {
            clock: FakeClock::new(Instant::now()),
            armed: &armed,
            readings: 0,
            at,
            hook: Some(Box::new(move || {
                if change == "withdrawn" {
                    fs::remove_file(&pi).unwrap();
                } else {
                    super::super::record::applied(&directory, "agy-settings-override").unwrap();
                }
            })),
        };
        let deadline = clock.clock.now() + Duration::from_secs(3);
        let error = LaunchDialog {
            directory: &c.directory,
            target: FirstPartyCli::Agy,
            expected_claim: "1-2-3",
            deadline,
        }
        .complete(
            provider::launch_dialog(FirstPartyCli::Agy),
            &c.stores.env,
            &mut clock,
            &mut scripted(
                GuardedKey::Taken,
                || {
                    armed.set(true);
                    Ok(agy_dialog(&c.workspace))
                },
                || panic!("{change}: no key"),
            ),
        )
        .unwrap_err();
        assert_eq!(
            format!("{error:#}"),
            "workspace consent changed before trust dialog response; no response sent",
            "{change}"
        );
        assert_eq!(
            observe(&c.directory).applied_marker(),
            Some(if change == "withdrawn" {
                "launch-option-unavailable"
            } else {
                "agy-settings-override"
            }),
            "{change}"
        );
    }
}

// The step asks the one authority again before the screen read and
// immediately before the one dispatch. Consent withdrawn, or a launch option recorded, after
// the screen was read sends no key.
#[test]
fn consent_is_asked_again_immediately_before_the_dispatch() {
    for change in ["withdrawn", "applied"] {
        let c = older_agy(false);
        let reads = Cell::new(0);
        let error = c
            .complete(
                FirstPartyCli::Agy,
                provider::launch_dialog(FirstPartyCli::Agy),
                &mut FakeClock::new(Instant::now()),
                &mut scripted(
                    GuardedKey::Taken,
                    || {
                        reads.set(reads.get() + 1);
                        if change == "withdrawn" {
                            let _ = fs::remove_file(&c.stores.pi);
                        } else {
                            super::super::record::applied(&c.directory, "agy-settings-override")
                                .unwrap();
                        }
                        Ok(agy_dialog(&c.workspace))
                    },
                    || panic!("{change}: no key after consent changed"),
                ),
            )
            .unwrap_err();
        assert_eq!(
            format!("{error:#}"),
            "workspace consent changed before trust dialog response; no response sent",
            "{change}"
        );
        assert_eq!(reads.get(), 1, "{change}");
    }
}

// Agy's own policy has no start signal: under `--yolo` its dialog is checked and answered
// as without bypass, and a surface without a guarded key refuses it in the loop.
#[test]
fn agy_under_bypass_still_checks_the_dialog() {
    for yolo in [false, true] {
        let c = older_agy(yolo);
        let answers = Cell::new(0);
        c.complete(
            FirstPartyCli::Agy,
            provider::launch_dialog(FirstPartyCli::Agy),
            &mut FakeClock::new(Instant::now()),
            &mut scripted(
                GuardedKey::Taken,
                || Ok(agy_dialog(&c.workspace)),
                || {
                    answers.set(answers.get() + 1);
                    write_json_atomic(
                        &c.stores.agy,
                        &serde_json::json!({"trustedWorkspaces":[native_key(&c.workspace).unwrap()]}),
                    )
                    .unwrap();
                    Ok(true)
                },
            ),
        )
        .unwrap();
        assert_eq!(answers.get(), 1, "yolo {yolo}");
        assert_eq!(
            observe(&c.directory).applied_marker(),
            Some("provider-workspace-dialog")
        );
    }
}

// A dialog on a surface that takes no guarded key fails the step with the refusal and
// no response sent, with or without bypass when the adapter has no start signal.
#[test]
fn a_surface_without_a_guarded_key_refuses_the_dialog_in_the_loop() {
    for yolo in [false, true] {
        let c = older_agy(yolo);
        let reads = Cell::new(0);
        let error = c
            .complete(
                FirstPartyCli::Agy,
                provider::launch_dialog(FirstPartyCli::Agy),
                &mut FakeClock::new(Instant::now()),
                &mut scripted(
                    guarded_key_of("wezterm"),
                    || {
                        reads.set(reads.get() + 1);
                        Ok(agy_dialog(&c.workspace))
                    },
                    || panic!("answer"),
                ),
            )
            .unwrap_err();
        assert_eq!(
            format!("{error:#}"),
            format!("{UNGUARDED} WezTerm; {UNGUARDED_ADVICE}; no response sent")
        );
        assert_eq!(reads.get(), 1);
        // The record still holds what the launch recorded: no pending response.
        assert_eq!(
            observe(&c.directory).applied_marker(),
            Some("launch-option-unavailable")
        );
    }
}

// Claude's pre-approval variant is answered under bypass only: the key match receives
// the session's bypass fact. Claude's own start signal is not started here.
#[cfg(not(windows))]
#[test]
fn the_pre_approval_dialog_is_answered_only_under_bypass() {
    let notice = "⚠ This folder pre-approves 2 tool permissions in .claude/settings.local.json:\nRead(//Users/example/.tool/pending/**) and\nRead(//Users/example/.tool/pending/code/**)\nThese will apply without asking. Only proceed if you trust this configuration.\n";
    for yolo in [true, false] {
        let c = consented(FirstPartyCli::Claude, yolo);
        crate::native::provider::ClaudeCompletionRecordFixture::NATIVE_MODE.write(&c.directory);
        let key = native_key(&c.workspace).unwrap();
        let answers = Cell::new(0);
        let result = c.complete(
            FirstPartyCli::Claude,
            provider::launch_dialog(FirstPartyCli::Claude),
            &mut FakeClock::new(Instant::now()),
            &mut scripted(
                GuardedKey::Taken,
                || Ok(claude_dialog(&c.workspace, notice)),
                || {
                    answers.set(answers.get() + 1);
                    write_json_atomic(
                        &c.stores.claude,
                        &serde_json::json!({"projects": {&key: {"hasTrustDialogAccepted": true}}}),
                    )
                    .unwrap();
                    Ok(true)
                },
            ),
        );
        let marker = observe(&c.directory);
        if yolo {
            result.unwrap();
            assert_eq!(answers.get(), 1);
            assert_eq!(marker.applied_marker(), Some("provider-workspace-dialog"));
        } else {
            assert_eq!(
                format!("{:#}", result.unwrap_err()),
                format!("{UNCONFIRMED}; no response sent")
            );
            assert_eq!(answers.get(), 0);
            assert_eq!(marker.applied_marker(), None);
        }
    }
}

// Claude's own policy with a start signal that a test scripts through a marker file.
#[cfg(target_os = "macos")]
struct ClaudeWithStartMarker;

#[cfg(target_os = "macos")]
struct StartMarker<'a> {
    claude: Box<dyn LaunchDialogPolicy + 'a>,
    directory: &'a Path,
}

#[cfg(target_os = "macos")]
fn claude_answerer() -> &'static dyn LaunchDialogAnswerer {
    let LaunchDialogSupport::Answered(claude) = provider::launch_dialog(FirstPartyCli::Claude)
    else {
        panic!("Claude answers its launch dialog");
    };
    claude
}

#[cfg(target_os = "macos")]
impl LaunchDialogAnswerer for ClaudeWithStartMarker {
    fn before_spawn(&self, launch: LaunchFacts<'_>) -> Result<()> {
        claude_answerer().before_spawn(launch)
    }

    fn policy<'a>(&'a self, launch: LaunchFacts<'a>) -> Box<dyn LaunchDialogPolicy + 'a> {
        Box::new(StartMarker {
            claude: claude_answerer().policy(launch),
            directory: launch.directory,
        })
    }
}

#[cfg(target_os = "macos")]
impl LaunchDialogPolicy for StartMarker<'_> {
    fn dialog_key(&self, screen: &str) -> Option<terminal::DialogKey> {
        self.claude.dialog_key(screen)
    }
    fn repository_is_trusted(&self, env: &Environment) -> bool {
        self.claude.repository_is_trusted(env)
    }
    fn bypass_start(&self) -> Option<&dyn BypassStart> {
        Some(self)
    }
    fn settle(&self) -> Duration {
        self.claude.settle()
    }
}

#[cfg(target_os = "macos")]
impl BypassStart for StartMarker<'_> {
    fn started(&self) -> Result<ProviderStart> {
        Ok(if self.directory.join("started").exists() {
            ProviderStart::Started
        } else {
            ProviderStart::NotStarted
        })
    }
    fn not_started(&self) -> String {
        NOT_STARTED.to_owned()
    }
}

#[cfg(target_os = "macos")]
#[derive(Clone, Copy, PartialEq, Debug)]
enum BypassCase {
    Started,
    StartsAfterTheFirstPoll,
    NeverReports,
    Dialog,
    DialogAnswerUnconfirmed,
}
// The loop under bypass. A provider that reports its start, at once or later, ends the
// wait without a key although its store never shows trust. One that never reports fails
// with the adapter's own diagnostic, not as a trust failure. A dialog that
// is there is answered once, and after the answer only the store confirms trust: the
// start report alone does not.
#[cfg(target_os = "macos")]
#[test]
fn bypass_dialog_loop_follows_the_start_signal_until_it_answers() {
    for case in [
        BypassCase::Started,
        BypassCase::StartsAfterTheFirstPoll,
        BypassCase::NeverReports,
        BypassCase::Dialog,
        BypassCase::DialogAnswerUnconfirmed,
    ] {
        let c = consented(FirstPartyCli::Claude, true);
        let (directory, stores) = (&c.directory, &c.stores);
        let key = native_key(&c.workspace).unwrap();
        let dialog = claude_dialog(&c.workspace, "");
        let shows_dialog = matches!(
            case,
            BypassCase::Dialog | BypassCase::DialogAnswerUnconfirmed
        );
        let (reads, answers) = (Cell::new(0), Cell::new(0));
        let mut clock = FakeClock::new(Instant::now());
        let deadline = clock.now() + Duration::from_secs(3);
        let started = directory.join("started");
        if case == BypassCase::Started {
            fs::write(&started, b"").unwrap();
        }
        let result = c.complete(
            FirstPartyCli::Claude,
            LaunchDialogSupport::Answered(&ClaudeWithStartMarker),
            &mut clock,
            &mut scripted(
                GuardedKey::Taken,
                || {
                    reads.set(reads.get() + 1);
                    if case == BypassCase::StartsAfterTheFirstPoll {
                        fs::write(&started, b"").unwrap();
                    }
                    Ok(if shows_dialog {
                        dialog.clone()
                    } else {
                        "starting".to_owned()
                    })
                },
                || {
                    answers.set(answers.get() + 1);
                    if case == BypassCase::Dialog {
                        write_json_atomic(
                            &stores.claude,
                            &serde_json::json!({"projects": {&key: {"hasTrustDialogAccepted": true}}}),
                        )
                        .unwrap();
                    }
                    fs::write(&started, b"").unwrap();
                    Ok(true)
                },
            ),
        );
        let marker = observe(directory);
        let marker = marker.applied_marker();
        match case {
            BypassCase::Started => {
                result.unwrap();
                assert_eq!((reads.get(), answers.get(), marker), (0, 0, None));
            }
            BypassCase::StartsAfterTheFirstPoll => {
                result.unwrap();
                assert_eq!((reads.get(), answers.get(), marker), (1, 0, None));
            }
            BypassCase::NeverReports => {
                assert_eq!(
                    result.unwrap_err().to_string(),
                    "the provider did not report its start; no response sent"
                );
                assert!(reads.get() > 1, "{case:?}");
                assert_eq!((answers.get(), marker), (0, None));
                assert!(clock.now() >= deadline);
            }
            BypassCase::Dialog => {
                result.unwrap();
                assert_eq!((reads.get(), answers.get()), (1, 1));
                assert_eq!(marker, Some("provider-workspace-dialog"));
            }
            BypassCase::DialogAnswerUnconfirmed => {
                let error = format!("{:#}", result.unwrap_err());
                assert!(error.contains("trust unconfirmed"), "{error}");
                assert_eq!((reads.get(), answers.get()), (1, 1));
                assert_eq!(marker, Some("workspace-dialog-response-pending"));
            }
        }
    }
}

// Claude on native Windows has no start signal: under bypass an authorized launch reaches
// its dialog, and one without verified consent reads neither the manifest nor the screen.
#[cfg(windows)]
#[test]
fn windows_claude_under_bypass_reaches_only_an_authorized_dialog() {
    for authorized in [false, true] {
        let c = consented(FirstPartyCli::Claude, true);
        if !authorized {
            fs::remove_file(c.directory.join(SESSION_FILE)).unwrap();
            replace_private(&c.directory.join("manifest.json"), b"{");
        }
        let dialogs = Cell::new(0);
        let result = c.complete(
            FirstPartyCli::Claude,
            provider::launch_dialog(FirstPartyCli::Claude),
            &mut FakeClock::new(Instant::now()),
            &mut scripted(
                GuardedKey::Taken,
                || {
                    dialogs.set(dialogs.get() + 1);
                    bail!("guarded dialog refused")
                },
                || panic!("answer"),
            ),
        );
        assert_eq!(dialogs.get(), usize::from(authorized));
        if authorized {
            assert_eq!(
                result.unwrap_err().to_string(),
                "guarded dialog refused; no response sent"
            );
        } else {
            result.unwrap();
        }
    }
}

// A pending response in the session record is neither evidence of an older
// Agy nor permission for another attempt. A step that finds one it did not write sends no key
// and leaves the record as it found it.
#[test]
fn an_unowned_pending_response_refuses_the_step() {
    for (target, older) in [
        (FirstPartyCli::Claude, false),
        (FirstPartyCli::Agy, false),
        (FirstPartyCli::Agy, true),
    ] {
        let c = if older {
            older_agy(false)
        } else {
            consented(target, false)
        };
        super::super::record::applied(&c.directory, RESPONSE_PENDING).unwrap();
        let error = c
            .complete(
                target,
                provider::launch_dialog(target),
                &mut FakeClock::new(Instant::now()),
                &mut Untouched,
            )
            .unwrap_err();
        assert_eq!(
            format!("{error:#}"),
            "a trust dialog response is already pending for this session (another attempt owns it, or its key may have been sent); no response sent",
            "{target:?} older: {older}"
        );
        assert_eq!(
            observe(&c.directory).applied_marker(),
            Some(RESPONSE_PENDING)
        );
    }
}

// A clock that returns a reading past every deadline at one chosen reading after the screen
// was read, and can run a hook there first.
struct Jumping<'a> {
    clock: FakeClock,
    armed: &'a Cell<bool>,
    readings: usize,
    at: usize,
    jump: Duration,
    hook: Option<Box<dyn FnOnce() + 'a>>,
}

impl Clock for Jumping<'_> {
    fn now(&mut self) -> Instant {
        if self.armed.get() {
            self.readings += 1;
            if self.readings == self.at {
                if let Some(hook) = self.hook.take() {
                    hook();
                }
                return self.clock.now() + self.jump;
            }
        }
        self.clock.now()
    }
    fn sleep(&mut self, duration: Duration) {
        self.clock.sleep(duration)
    }
}

// Every path that proves the key unsent after the pending write returns the
// record to what the step assessed: the deadline passing at either check in the dispatch callback, the
// authority failing to read there, the surface reporting a changed screen (`Ok(false)`) and a
// stale claim. Only a dispatch that may have sent the key keeps the pending value.
#[test]
fn every_proven_unsent_path_restores_the_assessed_record() {
    for path in [
        "expired",
        "expired after recheck",
        "authority error",
        "screen changed",
        "stale claim",
    ] {
        for older in [false, true] {
            let (c, target, assessed) = if older {
                (
                    older_agy(false),
                    FirstPartyCli::Agy,
                    Some("launch-option-unavailable"),
                )
            } else {
                (
                    consented(FirstPartyCli::Claude, false),
                    FirstPartyCli::Claude,
                    None,
                )
            };
            let armed = Cell::new(false);
            let manifest = c.directory.join("manifest.json");
            // The dispatch callback reads the clock before and after rechecking consent.
            let mut clock = Jumping {
                clock: FakeClock::new(Instant::now()),
                armed: &armed,
                readings: 0,
                at: match path {
                    "expired" | "authority error" => 3,
                    "expired after recheck" => 4,
                    _ => usize::MAX,
                },
                jump: if path.starts_with("expired") {
                    Duration::from_secs(3600)
                } else {
                    Duration::ZERO
                },
                hook: (path == "authority error").then(|| {
                    Box::new(move || fs::write(&manifest, b"{").unwrap()) as Box<dyn FnOnce()>
                }),
            };
            let deadline = clock.clock.now() + Duration::from_secs(3);
            let dispatched = Cell::new(0);
            let screen = if older {
                agy_dialog(&c.workspace)
            } else {
                DIALOG.to_owned()
            };
            let support = if older {
                provider::launch_dialog(FirstPartyCli::Agy)
            } else {
                LaunchDialogSupport::Answered(&FakePolicy::default())
            };
            let result = LaunchDialog {
                directory: &c.directory,
                target,
                expected_claim: "1-2-3",
                deadline,
            }
            .complete(
                support,
                &c.stores.env,
                &mut clock,
                &mut scripted(
                    GuardedKey::Taken,
                    || {
                        armed.set(true);
                        Ok(screen.clone())
                    },
                    || {
                        dispatched.set(dispatched.get() + 1);
                        match path {
                            "screen changed" => Ok(false),
                            "stale claim" => Err(anyhow::Error::new(terminal::StaleDialogClaim)),
                            other => panic!("{other}: no dispatch"),
                        }
                    },
                ),
            );
            let label = format!("{path}, older Agy: {older}");
            let error = format!("{:#}", result.unwrap_err());
            assert!(error.ends_with("no response sent"), "{label}: {error}");
            assert_eq!(observe(&c.directory).applied_marker(), assessed, "{label}");
            if matches!(path, "screen changed" | "stale claim") {
                assert!(dispatched.get() >= 1, "{label}");
            }
        }
    }
}

// The session record's lock is taken with the step's remaining budget. A
// writer that holds it past the deadline ends the step as proven unsent, by the deadline, and
// the record is unchanged.
#[test]
fn a_held_session_record_lock_ends_the_step_unsent_by_its_deadline() {
    let c = consented(FirstPartyCli::Claude, false);
    let holder = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(c.directory.join("workspace-consent.lock"))
        .unwrap();
    holder.lock().unwrap();
    let before = fs::read(c.directory.join(SESSION_FILE)).unwrap();
    let (sent, received) = std::sync::mpsc::channel();
    let directory = c.directory.clone();
    let env = c.stores.env.clone();
    std::thread::spawn(move || {
        let mut clock = FakeClock::new(Instant::now());
        let deadline = clock.now() + Duration::from_secs(1);
        let policy = FakePolicy::default();
        let result = LaunchDialog {
            directory: &directory,
            target: FirstPartyCli::Claude,
            expected_claim: "1-2-3",
            deadline,
        }
        .complete(
            LaunchDialogSupport::Answered(&policy),
            &env,
            &mut clock,
            &mut scripted(
                GuardedKey::Taken,
                || Ok(DIALOG.to_owned()),
                || panic!("no key while the record is held"),
            ),
        );
        let _ = sent.send(result.map_err(|error| format!("{error:#}")));
    });
    let outcome = received
        .recv_timeout(Duration::from_secs(10))
        .expect("the step ends by its deadline while the lock is held");
    let error = outcome.unwrap_err();
    assert!(error.ends_with("no response sent"), "{error}");
    assert_eq!(fs::read(c.directory.join(SESSION_FILE)).unwrap(), before);
    drop(holder);
}

// A source store that becomes unreadable after the session's assessment is
// a refusal for the dialog step, as a missing consent was in 0.4.49: no key and no error.
#[test]
fn an_unreadable_source_store_takes_no_key_and_is_no_error() {
    let c = consented(FirstPartyCli::Claude, false);
    fs::remove_file(&c.stores.pi).unwrap();
    write_private(&c.stores.pi, b"{").unwrap();
    c.complete(
        FirstPartyCli::Claude,
        provider::launch_dialog(FirstPartyCli::Claude),
        &mut FakeClock::new(Instant::now()),
        &mut Untouched,
    )
    .unwrap();
    assert_eq!(observe(&c.directory).applied_marker(), None);
}

// The session record's lock, taken and held by the caller.
fn hold_session_lock(directory: &Path) -> fs::File {
    let holder = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(directory.join("workspace-consent.lock"))
        .unwrap();
    holder.lock().unwrap();
    holder
}

// Runs a Claude dialog step for `c` in a thread, with a one-second deadline and the scripted
// `dispatch`, and returns its outcome, or `None` when it does not end within ten seconds.
fn step_in_thread(
    c: &Consented,
    dispatch: impl FnMut(&Path) -> Result<bool> + Send + 'static,
) -> Option<std::result::Result<(), String>> {
    let (sent, received) = std::sync::mpsc::channel();
    let directory = c.directory.clone();
    let env = c.stores.env.clone();
    let mut dispatch = dispatch;
    std::thread::spawn(move || {
        let mut clock = FakeClock::new(Instant::now());
        let deadline = clock.now() + Duration::from_secs(1);
        let policy = FakePolicy::default();
        let result = LaunchDialog {
            directory: &directory,
            target: FirstPartyCli::Claude,
            expected_claim: "1-2-3",
            deadline,
        }
        .complete(
            LaunchDialogSupport::Answered(&policy),
            &env,
            &mut clock,
            &mut scripted(
                GuardedKey::Taken,
                || Ok(DIALOG.to_owned()),
                || dispatch(&directory),
            ),
        );
        let _ = sent.send(result.map_err(|error| format!("{error:#}")));
    });
    received.recv_timeout(Duration::from_secs(10)).ok()
}

// Recording the provider's confirmation takes the session record's lock
// within the step's deadline. A writer that holds it past then ends the step with the trust
// confirmed and its recording failed, and no input is retried.
#[test]
fn a_held_lock_after_the_answer_reports_confirmed_trust_and_a_failed_record() {
    let c = consented(FirstPartyCli::Claude, false);
    let claude = c.stores.claude.clone();
    let key = native_key(&c.workspace).unwrap();
    let dispatched = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let count = dispatched.clone();
    let holder = std::sync::Arc::new(std::sync::Mutex::new(None));
    let held = holder.clone();
    let outcome = step_in_thread(&c, move |directory| {
        count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        *held.lock().unwrap() = Some(hold_session_lock(directory));
        write_json_atomic(
            &claude,
            &serde_json::json!({"projects": {key.clone(): {"hasTrustDialogAccepted": true}}}),
        )
        .unwrap();
        Ok(true)
    })
    .expect("the step ends by its deadline while the record is held");
    let error = outcome.unwrap_err();
    assert!(
        error.starts_with("provider trust is confirmed; recording the TAB applied marker failed; no input was retried"),
        "{error}"
    );
    assert_eq!(dispatched.load(std::sync::atomic::Ordering::SeqCst), 1);
    drop(holder);
}

// A key proven unsent whose pending marker cannot be restored (the record's
// lock held until the deadline) stops the step and reports both facts: nothing was sent, and the
// marker could not be restored. Nothing is dispatched again.
#[test]
fn a_failed_restore_stops_the_step_and_reports_both_facts() {
    for path in ["screen changed", "stale claim"] {
        let c = consented(FirstPartyCli::Claude, false);
        let dispatched = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = dispatched.clone();
        let holder = std::sync::Arc::new(std::sync::Mutex::new(None));
        let held = holder.clone();
        let outcome = step_in_thread(&c, move |directory| {
            count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            *held.lock().unwrap() = Some(hold_session_lock(directory));
            if path == "screen changed" {
                Ok(false)
            } else {
                Err(anyhow::Error::new(terminal::StaleDialogClaim))
            }
        })
        .expect("the step ends by its deadline while the record is held");
        let error = outcome.unwrap_err();
        assert!(
            error.contains("the pending response marker could not be restored")
                && error.ends_with("no response sent"),
            "{path}: {error}"
        );
        assert_eq!(
            dispatched.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "{path}"
        );
        drop(holder);
        assert_eq!(
            observe(&c.directory).applied_marker(),
            Some(RESPONSE_PENDING),
            "{path}"
        );
    }
}

// A clock that advances past every deadline, for good, at one chosen reading after the screen
// was read.
struct Advancing<'a> {
    clock: FakeClock,
    armed: &'a Cell<bool>,
    readings: usize,
    at: usize,
}

impl Clock for Advancing<'_> {
    fn now(&mut self) -> Instant {
        if self.armed.get() {
            self.readings += 1;
            if self.readings == self.at {
                self.clock.sleep(Duration::from_secs(3600));
            }
        }
        self.clock.now()
    }
    fn sleep(&mut self, duration: Duration) {
        self.clock.sleep(duration)
    }
}

// A provider confirmation first observed after the step's deadline is not
// recorded as timely, even with the record's lock free: the step reports the observed
// confirmation, that the marker was not recorded and that no input was retried.
#[test]
fn a_confirmation_observed_after_the_deadline_is_not_recorded() {
    let c = consented(FirstPartyCli::Claude, false);
    let armed = Cell::new(false);
    // The fifth read after the screen begins the wait after dispatch, which passes
    // the deadline before the next trust read.
    let mut clock = Advancing {
        clock: FakeClock::new(Instant::now()),
        armed: &armed,
        readings: 0,
        at: 5,
    };
    let deadline = clock.clock.now() + Duration::from_secs(3);
    let policy = FakePolicy::default();
    let key = native_key(&c.workspace).unwrap();
    let dispatched = Cell::new(0);
    let error = LaunchDialog {
        directory: &c.directory,
        target: FirstPartyCli::Claude,
        expected_claim: "1-2-3",
        deadline,
    }
    .complete(
        LaunchDialogSupport::Answered(&policy),
        &c.stores.env,
        &mut clock,
        &mut scripted(
            GuardedKey::Taken,
            || {
                armed.set(true);
                Ok(DIALOG.to_owned())
            },
            || {
                dispatched.set(dispatched.get() + 1);
                write_json_atomic(
                    &c.stores.claude,
                    &serde_json::json!({"projects": {key.clone(): {"hasTrustDialogAccepted": true}}}),
                )
                .unwrap();
                Ok(true)
            },
        ),
    )
    .unwrap_err();
    let error = format!("{error:#}");
    assert!(
        error.starts_with("provider trust was observed confirmed after the step's deadline; the TAB applied marker was not recorded; no input was retried"),
        "{error}"
    );
    assert_eq!(dispatched.get(), 1);
    assert_eq!(
        observe(&c.directory).applied_marker(),
        Some(RESPONSE_PENDING)
    );
}

// A restore that finds the marker changed by another writer keeps that
// writer's value, stops the step and says that the key was not sent and the marker was changed.
#[test]
fn a_restore_that_finds_another_writers_value_keeps_it_and_stops() {
    let c = consented(FirstPartyCli::Claude, false);
    let policy = FakePolicy::default();
    let dispatched = Cell::new(0);
    let error = LaunchDialog {
        directory: &c.directory,
        target: FirstPartyCli::Claude,
        expected_claim: "1-2-3",
        deadline: Instant::now() + Duration::from_secs(3),
    }
    .complete(
        LaunchDialogSupport::Answered(&policy),
        &c.stores.env,
        &mut FakeClock::new(Instant::now()),
        &mut scripted(
            GuardedKey::Taken,
            || Ok(DIALOG.to_owned()),
            || {
                dispatched.set(dispatched.get() + 1);
                super::super::record::applied(&c.directory, RESPONSE_CONFIRMED).unwrap();
                Ok(false)
            },
        ),
    )
    .unwrap_err();
    let error = format!("{error:#}");
    assert!(
        error.contains(
            "the key was not sent, and the pending response marker was changed by another writer"
        ) && error.ends_with("no response sent"),
        "{error}"
    );
    assert_eq!(dispatched.get(), 1);
    assert_eq!(
        observe(&c.directory).applied_marker(),
        Some(RESPONSE_CONFIRMED)
    );
}

// A clock for the recording of a provider confirmation. Readings after the screen: 1 observed,
// 2 before the pending write, 3 and 4 in the dispatch, 5 the wait after it, and 6 the
// observation of the confirmation, before recording it. Reading 6 is within the
// deadline and the lock-held check at reading 7 is late. With `real_wait`, reading 6 also waits until the system's
// clock has passed the deadline, for a lock-held check that reads the system's clock.
struct RecordingLate<'a> {
    clock: FakeClock,
    armed: &'a Cell<bool>,
    readings: usize,
    deadline: Instant,
    late: Instant,
    real_wait: bool,
}

impl Clock for RecordingLate<'_> {
    fn now(&mut self) -> Instant {
        if self.armed.get() {
            self.readings += 1;
            match self.readings {
                6 if self.real_wait => {
                    while Instant::now() <= self.deadline {
                        std::thread::sleep(
                            self.deadline.saturating_duration_since(Instant::now())
                                + Duration::from_millis(1),
                        );
                    }
                }
                7 => return self.late,
                _ => {}
            }
        }
        self.clock.now()
    }
    fn sleep(&mut self, duration: Duration) {
        self.clock.sleep(duration)
    }
}

// Runs a Claude dialog step whose provider confirms the answer at once, with `clock`, and returns
// its error and how often it dispatched.
fn confirmed_at_once(c: &Consented, clock: &mut RecordingLate<'_>) -> (String, usize) {
    let policy = FakePolicy::default();
    let key = native_key(&c.workspace).unwrap();
    let dispatched = Cell::new(0);
    let armed = clock.armed;
    let deadline = clock.deadline;
    let error = LaunchDialog {
        directory: &c.directory,
        target: FirstPartyCli::Claude,
        expected_claim: "1-2-3",
        deadline,
    }
    .complete(
        LaunchDialogSupport::Answered(&policy),
        &c.stores.env,
        clock,
        &mut scripted(
            GuardedKey::Taken,
            || {
                armed.set(true);
                Ok(DIALOG.to_owned())
            },
            || {
                dispatched.set(dispatched.get() + 1);
                write_json_atomic(
                    &c.stores.claude,
                    &serde_json::json!({"projects": {key.clone(): {"hasTrustDialogAccepted": true}}}),
                )
                .unwrap();
                Ok(true)
            },
        ),
    )
    .unwrap_err();
    (format!("{error:#}"), dispatched.get())
}

const RECORDING_FAILED: &str =
    "provider trust is confirmed; recording the TAB applied marker failed; no input was retried";

// A confirmation observed within the step's deadline whose recording misses
// it (the deadline passes while the record is locked and read) is reported as confirmed with its
// recording failed, never as observed after the deadline. The pending marker stays and nothing is
// sent again.
#[test]
fn a_timely_confirmation_whose_recording_misses_the_deadline_is_not_reported_late() {
    let c = consented(FirstPartyCli::Claude, false);
    let armed = Cell::new(false);
    let start = Instant::now();
    let deadline = start + Duration::from_millis(300);
    let mut clock = RecordingLate {
        clock: FakeClock::new(start),
        armed: &armed,
        readings: 0,
        deadline,
        late: deadline + Duration::from_secs(3600),
        real_wait: true,
    };
    let (error, dispatched) = confirmed_at_once(&c, &mut clock);
    assert!(
        error.starts_with(RECORDING_FAILED)
            && error.contains(
                "the deadline was reached when the session's consent record could be changed"
            ),
        "{error}"
    );
    assert_eq!(dispatched, 1);
    assert_eq!(
        observe(&c.directory).applied_marker(),
        Some(RESPONSE_PENDING)
    );
}

// The check once the record's lock is held has the same boundary as the
// check before it: a recording at exactly the deadline is not made.
#[test]
fn a_recording_at_exactly_the_deadline_is_not_made() {
    let c = consented(FirstPartyCli::Claude, false);
    let armed = Cell::new(false);
    let start = Instant::now();
    let deadline = start + Duration::from_secs(3);
    let mut clock = RecordingLate {
        clock: FakeClock::new(start),
        armed: &armed,
        readings: 0,
        deadline,
        late: deadline,
        real_wait: false,
    };
    let (error, dispatched) = confirmed_at_once(&c, &mut clock);
    assert!(error.starts_with(RECORDING_FAILED), "{error}");
    assert_eq!(dispatched, 1);
    assert_eq!(
        observe(&c.directory).applied_marker(),
        Some(RESPONSE_PENDING)
    );
}

// The time of the provider's confirmation is taken right after the store
// read that shows it, before the liveness check that follows. A liveness check during which the
// deadline passes (here an hour passes in it) does not make that observation late: the check
// once the record's lock is held then refuses the recording, and the step reports the trust
// confirmed and its recording failed. One dispatch; the pending marker stays.
#[test]
fn a_liveness_check_that_crosses_the_deadline_does_not_make_the_observation_late() {
    let c = consented(FirstPartyCli::Claude, false);
    let mut clock = FakeClock::new(Instant::now());
    let deadline = clock.now() + Duration::from_secs(3);
    let shared = clock.shared();
    // The liveness checks after the response: after the dispatch, at the top of the next round,
    // and after the store read that shows the confirmation, which takes the hour.
    let mut after_response = 0;
    during_liveness_check(Some(Box::new(move |responded| {
        if responded {
            after_response += 1;
            if after_response == 3 {
                shared.set(shared.get() + Duration::from_secs(3600));
            }
        }
    })));
    let policy = FakePolicy::default();
    let key = native_key(&c.workspace).unwrap();
    let dispatched = Cell::new(0);
    let result = LaunchDialog {
        directory: &c.directory,
        target: FirstPartyCli::Claude,
        expected_claim: "1-2-3",
        deadline,
    }
    .complete(
        LaunchDialogSupport::Answered(&policy),
        &c.stores.env,
        &mut clock,
        &mut scripted(
            GuardedKey::Taken,
            || Ok(DIALOG.to_owned()),
            || {
                dispatched.set(dispatched.get() + 1);
                write_json_atomic(
                    &c.stores.claude,
                    &serde_json::json!({"projects": {key.clone(): {"hasTrustDialogAccepted": true}}}),
                )
                .unwrap();
                Ok(true)
            },
        ),
    );
    during_liveness_check(None);
    let error = format!("{:#}", result.unwrap_err());
    assert!(
        error.starts_with(RECORDING_FAILED)
            && error.contains(
                "the deadline was reached when the session's consent record could be changed"
            ),
        "{error}"
    );
    assert_eq!(dispatched.get(), 1);
    assert_eq!(
        observe(&c.directory).applied_marker(),
        Some(RESPONSE_PENDING)
    );
}

struct WorktreeDialogFixture {
    _home: tempfile::TempDir,
    _root: tempfile::TempDir,
    directory: PathBuf,
    stores: Fixture,
    repository: String,
    launch_path_screen: String,
    screen: String,
}

fn worktree_dialog_fixture(main_consented: bool) -> WorktreeDialogFixture {
    let (home, _, stores) = setup();
    let fixture = crate::native::consent::registered(&home.path().canonicalize().unwrap());
    let (root, directory) = session(&fixture.worktree, "launching");
    let mut manifest = Reader::open_unchecked(&directory).manifest().unwrap();
    manifest.provider = FirstPartyCli::Claude.as_str().into();
    write_json_atomic(&directory.join("manifest.json"), &manifest).unwrap();
    let worktree = native_key(&fixture.worktree).unwrap();
    let repository = native_key(&fixture.repository).unwrap();
    if main_consented {
        write_json_atomic(
            &stores.pi,
            &serde_json::json!({&worktree: true, &repository: true}),
        )
        .unwrap();
        assess_with(root.path(), &fixture.repository, &stores.env).unwrap();
    } else {
        write_json_atomic(&stores.pi, &serde_json::json!({&worktree: true})).unwrap();
    }
    let assessment = assess_with(root.path(), &fixture.worktree, &stores.env).unwrap();
    assert_eq!(assessment.state, "verified");
    assert!(assessment.repository_root.is_none());
    record(&directory, &assessment).unwrap();
    let launch_path_screen = claude_dialog(&fixture.worktree, "");
    let screen = launch_path_screen.replace(
        "Security guide\n❯ No, exit\nYes, I trust this folder",
        &format!(
            "Security guide\nThis folder is part of the repository at:\n{repository}\nSaying yes trusts that whole repository, including anything added there later, and its settings can run commands.\n❯ No, exit\nYes, I trust this folder and its repository"
        ),
    );
    WorktreeDialogFixture {
        _home: home,
        _root: root,
        directory,
        stores,
        repository,
        launch_path_screen,
        screen,
    }
}

#[test]
fn claude_uses_existing_repository_trust_without_answering() {
    let r = worktree_dialog_fixture(false);
    write_json_atomic(
        &r.stores.claude,
        &serde_json::json!({"projects": {&r.repository: {"hasTrustDialogAccepted": true}}}),
    )
    .unwrap();
    let mut clock = FakeClock::new(Instant::now());
    let result = LaunchDialog {
        directory: &r.directory,
        target: FirstPartyCli::Claude,
        expected_claim: "1-2-3",
        deadline: clock.now() + Duration::from_secs(3),
    }
    .complete(
        provider::launch_dialog(FirstPartyCli::Claude),
        &r.stores.env,
        &mut clock,
        &mut scripted(
            GuardedKey::Taken,
            || panic!("no screen read"),
            || panic!("no key"),
        ),
    );
    result.unwrap();
    assert_eq!(observe(&r.directory).applied_marker(), None);
}

#[test]
fn claude_wait_observes_a_manual_worktree_answer_without_marking_an_applied_response() {
    let r = worktree_dialog_fixture(false);
    let reads = Cell::new(0);
    let mut clock = FakeClock::new(Instant::now());
    let result = LaunchDialog {
        directory: &r.directory,
        target: FirstPartyCli::Claude,
        expected_claim: "1-2-3",
        deadline: clock.now() + Duration::from_secs(3),
    }
    .complete(
        provider::launch_dialog(FirstPartyCli::Claude),
        &r.stores.env,
        &mut clock,
        &mut scripted(
            GuardedKey::NotTaken { surface: "tmux" },
            || {
                reads.set(reads.get() + 1);
                if reads.get() == 3 {
                    write_json_atomic(
                        &r.stores.claude,
                        &serde_json::json!({"projects": {&r.repository: {"hasTrustDialogAccepted": true}}}),
                    )?;
                }
                Ok(if reads.get() < 3 { r.screen.clone() } else { "> \n".to_owned() })
            },
            || panic!("no key"),
        ),
    );
    result.unwrap();
    assert_eq!(observe(&r.directory).applied_marker(), None);
}

#[test]
fn claude_leaves_a_worktree_repository_dialog_to_the_user() {
    assert_worktree_dialog_stays_manual(|fixture| &fixture.screen);
}

#[test]
fn claude_leaves_a_launch_path_only_worktree_dialog_to_the_user() {
    assert_worktree_dialog_stays_manual(|fixture| &fixture.launch_path_screen);
}

fn assert_worktree_dialog_stays_manual(screen: impl Fn(&WorktreeDialogFixture) -> &str) {
    let mut answer_counts = Vec::new();
    for yolo in [false, true] {
        let r = worktree_dialog_fixture(true);
        let mut manifest = Reader::open_unchecked(&r.directory).manifest().unwrap();
        manifest.yolo = yolo;
        write_json_atomic(&r.directory.join("manifest.json"), &manifest).unwrap();
        launch_dialog_before_spawn(&r.directory, FirstPartyCli::Claude, &manifest).unwrap();
        crate::native::provider::ClaudeCompletionRecordFixture::NATIVE_MODE.write(&r.directory);

        let mut clock = FakeClock::new(Instant::now());
        let reads = Cell::new(0);
        let answers = Cell::new(0);
        let result = LaunchDialog {
            directory: &r.directory,
            target: FirstPartyCli::Claude,
            expected_claim: "1-2-3",
            deadline: clock.now() + Duration::from_secs(3),
        }
        .complete(
            provider::launch_dialog(FirstPartyCli::Claude),
            &r.stores.env,
            &mut clock,
            &mut scripted(
                GuardedKey::Taken,
                || {
                    reads.set(reads.get() + 1);
                    Ok(screen(&r).to_owned())
                },
                || {
                    answers.set(answers.get() + 1);
                    Ok(true)
                },
            ),
        );
        assert!(reads.get() > 0, "bypass={yolo}");
        answer_counts.push((
            answers.get(),
            observe(&r.directory).applied_marker().map(str::to_owned),
        ));
        assert!(result.is_err(), "the user has not answered, bypass={yolo}");
    }
    assert_eq!(answer_counts, [(0, None), (0, None)], "bypass off, then on");
}

#[test]
fn claude_sends_no_key_if_a_git_file_appears_at_dispatch() {
    let c = consented(FirstPartyCli::Claude, false);
    let armed = std::rc::Rc::new(Cell::new(false));
    let dispatch = armed.clone();
    let directory = c.directory.clone();
    during_liveness_check(Some(Box::new(move |_| {
        if observe(&directory).applied_marker() == Some(RESPONSE_PENDING) {
            dispatch.set(true);
        }
    })));
    let pointer = c.workspace.join(".git");
    let gitdir = c.workspace.join("git-metadata");
    let mut clock = Hooked {
        clock: FakeClock::new(Instant::now()),
        armed: &armed,
        readings: 0,
        at: 1,
        hook: Some(Box::new(move || {
            fs::write(&pointer, format!("gitdir: {}\n", gitdir.display())).unwrap();
        })),
    };
    let answers = Cell::new(0);
    let result = c.complete(
        FirstPartyCli::Claude,
        provider::launch_dialog(FirstPartyCli::Claude),
        &mut clock,
        &mut scripted(
            GuardedKey::Taken,
            || Ok(claude_dialog(&c.workspace, "")),
            || {
                answers.set(answers.get() + 1);
                Ok(true)
            },
        ),
    );
    during_liveness_check(None);
    assert!(c.workspace.join(".git").is_file());
    assert_eq!(answers.get(), 0, "a Git file appeared before dispatch");
    assert_eq!(
        format!("{:#}", result.unwrap_err()),
        "workspace consent changed before trust dialog response; no response sent"
    );
    assert_eq!(observe(&c.directory).applied_marker(), None);
}

#[test]
fn claude_sends_no_key_if_the_worktree_git_file_disappears_after_launch() {
    let r = worktree_dialog_fixture(false);
    let manifest = Reader::open_unchecked(&r.directory).manifest().unwrap();
    launch_dialog_before_spawn(&r.directory, FirstPartyCli::Claude, &manifest).unwrap();
    let pointer = manifest.workspace.join(".git");
    assert!(pointer.is_file());

    let answers = Cell::new(0);
    let mut clock = FakeClock::new(Instant::now());
    let result = LaunchDialog {
        directory: &r.directory,
        target: FirstPartyCli::Claude,
        expected_claim: "1-2-3",
        deadline: clock.now() + Duration::from_secs(3),
    }
    .complete(
        provider::launch_dialog(FirstPartyCli::Claude),
        &r.stores.env,
        &mut clock,
        &mut scripted(
            GuardedKey::Taken,
            || {
                if pointer.exists() {
                    fs::remove_file(&pointer)?;
                }
                Ok(r.launch_path_screen.clone())
            },
            || {
                answers.set(answers.get() + 1);
                Ok(true)
            },
        ),
    );
    assert!(!pointer.exists());
    assert_eq!(
        answers.get(),
        0,
        "the launched Claude may have cached the repository scope"
    );
    assert!(
        result
            .unwrap_err()
            .to_string()
            .ends_with("no response sent")
    );
    assert_eq!(observe(&r.directory).applied_marker(), None);
}

// The step before spawn reads no record and no consent: it takes the launch's facts from the
// manifest the launcher holds. Codex and Pi answer no dialog and Agy fixes nothing before spawn,
// so only Claude's step adds a record; a test's own answerer receives the facts.
#[test]
fn the_pre_spawn_step_reads_no_record_and_records_only_for_an_answering_policy() {
    for yolo in [false, true] {
        let c = consented(FirstPartyCli::Codex, yolo);
        let manifest = Reader::open_unchecked(&c.directory).manifest().unwrap();
        for record in ["status.json", "manifest.json", SESSION_FILE] {
            replace_private(&c.directory.join(record), b"{");
        }
        let listing = || {
            let mut names = fs::read_dir(&c.directory)
                .unwrap()
                .map(|entry| entry.unwrap().file_name())
                .collect::<Vec<_>>();
            names.sort();
            names
        };
        let before = listing();
        for provider in [FirstPartyCli::Codex, FirstPartyCli::Pi, FirstPartyCli::Agy] {
            launch_dialog_before_spawn(&c.directory, provider, &manifest).unwrap();
            assert_eq!(listing(), before, "{provider:?} yolo={yolo}");
        }
        launch_dialog_before_spawn(&c.directory, FirstPartyCli::Claude, &manifest).unwrap();
        let after = listing();
        assert_eq!(after.len(), before.len() + 1, "yolo={yolo}");
        assert!(
            before.iter().all(|name| after.contains(name)),
            "yolo={yolo}"
        );

        let fake = FakePolicy::default();
        before_spawn_with(
            LaunchDialogSupport::Answered(&fake),
            &c.directory,
            &manifest,
        )
        .unwrap();
        let bypass = if yolo { Bypass::On } else { Bypass::Off };
        assert_eq!(
            *fake.before_spawn.borrow(),
            [(c.directory.clone(), c.workspace.clone(), bypass)]
        );
        assert!(fake.received.borrow().is_empty());
        before_spawn_with(LaunchDialogSupport::NotAnswered, &c.directory, &manifest).unwrap();
        assert_eq!(listing(), after, "yolo={yolo}");
    }
}
