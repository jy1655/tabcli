use super::parse as parse_console_control;
use super::*;
use crate::native::parse_args;
#[cfg(windows)]
use crate::native::session::RecordReader;
#[cfg(windows)]
use crate::native::session::test_support::{TERMINAL_CLOSING_FILE, TERMINAL_HANDLE_FILE};
#[cfg(windows)]
use std::{fs, time::Instant};

#[cfg(windows)]
pub(in crate::native) struct InProcessHelper {
    directory: PathBuf,
    expected_token: String,
    expected_deadline: Option<Instant>,
    phase: usize,
    change: &'static str,
    screen: String,
    calls: usize,
    refused: bool,
    written: Vec<windows_sys::Win32::System::Console::INPUT_RECORD>,
}

#[cfg(windows)]
pub(in crate::native) fn with_in_process_helper(
    claim: crate::native::delivery::InputClaim<'_>,
    session: &terminal::TerminalSession,
    provider: agent_bridge::FirstPartyCli,
    deadline: Instant,
    race: (usize, &'static str),
    screen: &str,
    run: impl FnOnce(&mut client::Client<InProcessHelper>),
) {
    let (_, helper) = with_helper(
        in_process_helper(claim, session, provider, deadline, race, screen),
        run,
    );
    assert_eq!(helper.calls, race.0);
    assert_eq!(helper.refused, race.0 != 0);
}

// The same helper behind the installed client, which production code opens for itself.
#[cfg(windows)]
pub(in crate::native) fn with_installed_in_process_helper(
    claim: crate::native::delivery::InputClaim<'_>,
    session: &terminal::TerminalSession,
    provider: agent_bridge::FirstPartyCli,
    deadline: Instant,
    race: (usize, &'static str),
    screen: &str,
    run: impl FnOnce(),
) {
    let (_, helper) = with_installed_helper(
        in_process_helper(claim, session, provider, deadline, race, screen),
        None,
        run,
    );
    assert_eq!(helper.calls, race.0);
    assert_eq!(helper.refused, race.0 != 0);
}

#[cfg(windows)]
fn in_process_helper(
    claim: crate::native::delivery::InputClaim<'_>,
    session: &terminal::TerminalSession,
    provider: agent_bridge::FirstPartyCli,
    deadline: Instant,
    (phase, change): (usize, &'static str),
    screen: &str,
) -> InProcessHelper {
    use crate::native::session::{CoreRecord, Store};
    let directory = claim.directory;
    let store = Store::open_unchecked(directory);
    if !store.record(CoreRecord::Manifest).path().exists() {
        store
            .record(CoreRecord::Manifest)
            .write_json(&crate::native::session::schema::SessionManifest {
                schema: 1,
                id: session.managed_session_id.clone().unwrap(),
                provider: provider.as_str().to_owned(),
                provider_path: "test-provider".into(),
                provider_version: "test".into(),
                workspace: directory.into(),
                title: "console helper fixture".into(),
                model: None,
                effort: None,
                yolo: false,
                created_unix_ms: 1,
            })
            .unwrap();
    }
    store.write_terminal(session).unwrap();
    InProcessHelper {
        directory: directory.into(),
        expected_token: claim.token.into(),
        expected_deadline: Some(deadline),
        phase,
        change,
        screen: screen.into(),
        calls: 0,
        refused: false,
        written: Vec::new(),
    }
}

#[cfg(windows)]
fn with_helper<T>(
    helper: InProcessHelper,
    run: impl FnOnce(&mut client::Client<InProcessHelper>) -> T,
) -> (T, InProcessHelper) {
    let mut client = client::Client::new(helper);
    let result = run(&mut client);
    (result, client.into_helper())
}

// The helper that the installed client reaches in a test. Once the console has taken input,
// its screen shows `after_input` when one is given, as a provider draws what was pasted.
#[cfg(windows)]
struct RecordingHelper {
    helper: std::rc::Rc<std::cell::RefCell<InProcessHelper>>,
    after_input: Option<String>,
}

#[cfg(windows)]
impl HelperProcess for RecordingHelper {
    fn output(
        &mut self,
        command: &mut std::process::Command,
        deadline: Instant,
        label: &str,
    ) -> std::result::Result<std::process::Output, crate::native::process_env::CommandOutputFailure>
    {
        let output = self.helper.borrow_mut().output(command, deadline, label);
        let mut helper = self.helper.borrow_mut();
        if let Some(screen) = &self.after_input
            && !helper.written.is_empty()
        {
            helper.screen.clone_from(screen);
        }
        output
    }
}

#[cfg(windows)]
fn with_installed_helper<T>(
    helper: InProcessHelper,
    after_input: Option<String>,
    run: impl FnOnce() -> T,
) -> (T, InProcessHelper) {
    let helper = std::rc::Rc::new(std::cell::RefCell::new(helper));
    client::TEST_PROCESS_HELPER.with(|slot| {
        assert!(
            slot.replace(Some(Box::new(RecordingHelper {
                helper: helper.clone(),
                after_input,
            })))
            .is_none()
        );
    });
    // Uninstalled however `run` leaves, so a panic does not leave it for the next test.
    struct Uninstall;
    impl Drop for Uninstall {
        fn drop(&mut self) {
            client::TEST_PROCESS_HELPER.with(|slot| {
                slot.replace(None);
            });
        }
    }
    let uninstall = Uninstall;
    let result = run();
    drop(uninstall);
    let helper = std::rc::Rc::into_inner(helper)
        .expect("the installed client keeps no helper")
        .into_inner();
    (result, helper)
}

#[cfg(windows)]
impl client::HelperProcess for InProcessHelper {
    fn output(
        &mut self,
        command: &mut std::process::Command,
        deadline: Instant,
        _label: &str,
    ) -> std::result::Result<std::process::Output, crate::native::process_env::CommandOutputFailure>
    {
        if let Some(expected) = self.expected_deadline {
            assert_eq!(deadline, expected, "changed the original helper deadline");
        }
        use std::os::windows::process::ExitStatusExt;
        let mut stdout = Vec::new();
        let result = (|| -> Result<()> {
            let args = command
                .get_args()
                .map(|value| {
                    value
                        .to_str()
                        .context("helper argument is not UTF-8")
                        .map(str::to_owned)
                })
                .collect::<Result<Vec<_>>>()?;
            let [command, args @ ..] = args.as_slice() else {
                bail!("missing helper command");
            };
            assert_eq!(command, "native-console-control");
            let (id, request) = decode_arguments(args)?;
            let requested_timeout = match request.operation {
                Operation::Send { timeout, .. } | Operation::Dialog { timeout, .. } => {
                    Some(timeout)
                }
                _ => None,
            };
            let expected_directory = self.directory.clone();
            run_with(
                request,
                &id,
                |directory, id, session| {
                    assert_eq!(directory, expected_directory);
                    session.verify_managed_session(id)
                },
                |action, _, records| {
                    let resolved_timeout = match &action {
                        ResolvedAction::Send(send) => Some(send.timeout),
                        ResolvedAction::Dialog { timeout, .. } => Some(*timeout),
                        _ => None,
                    };
                    assert_eq!(
                        resolved_timeout, requested_timeout,
                        "resolver changed the caller's wire timeout"
                    );
                    self.execute(action, records, &mut stdout)
                },
            )
        })();
        Ok(std::process::Output {
            status: std::process::ExitStatus::from_raw(u32::from(result.is_err())),
            stdout,
            stderr: result
                .err()
                .map(|error| format!("Error: {error:?}").into_bytes())
                .unwrap_or_default(),
        })
    }
}

#[cfg(windows)]
impl InProcessHelper {
    fn execute(
        &mut self,
        action: ResolvedAction,
        records: &terminal::WindowsSessionRecords<'_>,
        stdout: &mut Vec<u8>,
    ) -> Result<()> {
        use crate::native::session::{SessionState, Store, update_status};
        use terminal::windows::{AttachedInput, dispatch_attached_input, dispatch_attached_send};
        if matches!(action, ResolvedAction::Screen) {
            stdout.extend_from_slice(screen_output(&self.screen)?.as_bytes());
            return Ok(());
        }
        assert_ne!(self.phase, 0, "expired input reached the console helper");
        self.calls += 1;
        let stale = self.calls == self.phase;
        let store = Store::open_unchecked(&self.directory);
        if stale {
            let _lock = store.lock()?;
            match self.change {
                "retired" => fs::remove_file(self.directory.join("turn.claim"))?,
                "replaced" => {
                    fs::remove_file(self.directory.join("turn.claim"))?;
                    store.private("turn.claim").write_private(b"1-2-3")?;
                }
                "closed" => update_status(&self.directory, SessionState::Closed, None, None)?,
                "expired" | "unreadable-between" | "already-replaced" => {}
                "unreadable-before" => corrupt_console_status(&store)?,
                "tombstone" => {
                    let mut closed = store.status()?;
                    closed.state = SessionState::Closed;
                    store.write_closed(&closed)?;
                }
                _ => unreachable!(),
            }
        }
        let now = Instant::now();
        let mut written = Vec::new();
        let check_lock = match action {
            ResolvedAction::Send(ref send) => send.claimed() || send.submit_count == 0,
            _ => true,
        };
        let mut write = |chunk: &[windows_sys::Win32::System::Console::INPUT_RECORD]| {
            assert_eq!(store.try_lock()?.is_none(), check_lock);
            if written.is_empty() && stale && self.change == "unreadable-between" {
                corrupt_console_status(&store)?;
            }
            written.extend_from_slice(chunk);
            Ok(chunk.len() as u32)
        };
        let pending = || {
            assert!(store.try_lock()?.is_some());
            Ok(0)
        };
        let mut clock = crate::native::clock::FakeClock::new(now);
        let result = match action {
            ResolvedAction::Dialog { input, timeout } => {
                let mut payload = decode_dialog_payload(&RecordReader::at(&input).raw_bytes()?)?;
                assert_eq!(
                    payload.expected_claim.as_deref(),
                    Some(self.expected_token.as_str())
                );
                assert!(payload.expires_unix_ms.is_some());
                if stale && self.change == "expired" {
                    payload.expires_unix_ms = Some(0);
                }
                dispatch_attached_input(
                    records.directory,
                    &serde_json::to_vec(&payload)?,
                    AttachedInput::Dialog {
                        deadline: now + timeout,
                    },
                    || Ok(self.screen.clone()),
                    write,
                    pending,
                    stdout,
                    &mut clock,
                )
            }
            ResolvedAction::Send(send) => {
                if send.claimed() || send.submit_count == 0 {
                    let mut payload =
                        decode_text_payload(&RecordReader::at(&send.input).raw_bytes()?)?;
                    assert_eq!(
                        payload.expected_claim.as_deref(),
                        Some(self.expected_token.as_str())
                    );
                    assert!(payload.expires_unix_ms.is_some());
                    if stale && self.change == "expired" {
                        payload.expires_unix_ms = Some(0);
                        fs::write(&send.input, serde_json::to_vec(&payload)?)?;
                    }
                }
                dispatch_attached_send(
                    records.directory,
                    send,
                    || Ok(()),
                    |(), chunk| write(chunk),
                    |()| pending(),
                    stdout,
                    &mut clock,
                )
            }
            _ => bail!("the race fixture expects console input"),
        };
        if stale && self.change != "unreadable-between" {
            assert!(
                written.is_empty(),
                "stale helper must write zero input records"
            );
            self.refused = true;
        } else {
            assert!(!written.is_empty());
        }
        self.written.extend(written);
        result
    }
}

#[test]
fn console_control_parser_preserves_positional_action_contract() {
    let timeout = Duration::from_millis(7);
    for (tail, expected) in [
        (vec!["screen", "session-route"], Operation::Screen),
        (vec!["close", "session-route"], Operation::Close),
        (
            vec!["window", "session-route", "7"],
            Operation::Window { timeout },
        ),
        (
            vec!["send", "session-route", "pending-prompt-route.txt", "7"],
            Operation::Send {
                mode: SendMode::ProviderDefault,
                input_name: "pending-prompt-route.txt".into(),
                timeout,
            },
        ),
        (
            vec![
                "send",
                "session-route",
                "pending-prompt-route.txt",
                "7",
                "0",
            ],
            Operation::Send {
                mode: SendMode::TextOnly,
                input_name: "pending-prompt-route.txt".into(),
                timeout,
            },
        ),
        (
            vec!["dialog", "session-route", "pending-prompt-route.txt", "7"],
            Operation::Dialog {
                input_name: "pending-prompt-route.txt".into(),
                timeout,
            },
        ),
    ] {
        let NativeCommand::ConsoleControl { request, id } =
            parse_console_control(&tail.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>())
                .unwrap()
        else {
            panic!("wrong command")
        };
        assert_eq!(request.operation, expected);
        assert_eq!(id, "session-route");
    }
    for tail in [
        vec!["screen", "session-route", "7"],
        vec!["close", "session-route", "7"],
        vec!["window", "session-route"],
        vec!["window", "session-route", "7", "extra"],
        vec!["send", "session-route"],
        vec!["send", "session-route", "pending-prompt-route.txt"],
        vec![
            "send",
            "session-route",
            "pending-prompt-route.txt",
            "7",
            "extra",
        ],
        vec!["dialog", "session-route"],
        vec!["dialog", "session-route", "pending-prompt-route.txt"],
        vec![
            "dialog",
            "session-route",
            "pending-prompt-route.txt",
            "7",
            "extra",
        ],
    ] {
        let error =
            parse_console_control(&tail.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>())
                .unwrap_err();
        assert_eq!(
            error.to_string(),
            "invalid native console control arguments",
            "{tail:?}"
        );
    }
    for action in ["send", "dialog"] {
        for input in [
            "outside.txt".to_owned(),
            "../pending-prompt-route.txt".into(),
            "pending-prompt-route.json".into(),
            format!("pending-prompt-{}.txt", "x".repeat(110)),
            format!("pending-prompt-{}.txt", "가".repeat(37)),
        ] {
            let error = parse_args([
                "native-console-control",
                action,
                "session-route",
                &input,
                "invalid",
            ])
            .unwrap_err();
            assert_eq!(
                error.to_string(),
                "invalid native console control arguments"
            );
        }
        let longest = format!("pending-prompt-{}.txt", "x".repeat(109));
        assert!(
            parse_args([
                "native-console-control",
                action,
                "session-route",
                &longest,
                "18446744073709551615"
            ])
            .is_ok()
        );
    }
    for action in ["send", "dialog", "window"] {
        for (timeout, expected) in [
            ("0", "native console timeout must be positive"),
            (
                "bad",
                "invalid native console timeout: invalid digit found in string",
            ),
            (
                "18446744073709551616",
                "invalid native console timeout: number too large to fit in target type",
            ),
        ] {
            let mut args = vec!["native-console-control", action, "session-route"];
            if action != "window" {
                args.push("pending-prompt-route.txt");
            }
            args.push(timeout);
            assert_eq!(format!("{:#}", parse_args(args).unwrap_err()), expected);
        }
    }
}

#[cfg(windows)]
#[test]
fn arguments_round_trip_every_operation_and_send_mode() {
    for args in [
        vec!["screen", "session-route"],
        vec!["close", "session-route"],
        vec!["window", "session-route", "7"],
        vec!["dialog", "session-route", "pending-prompt-route.txt", "7"],
        vec!["send", "session-route", "pending-prompt-route.txt", "7"],
        vec![
            "send",
            "session-route",
            "pending-prompt-route.txt",
            "7",
            "0",
        ],
        vec![
            "send",
            "session-route",
            "pending-prompt-route.txt",
            "7",
            "3",
        ],
    ] {
        let args = args.into_iter().map(str::to_owned).collect::<Vec<_>>();
        let (id, request) = decode_arguments(&args).unwrap();
        let encoded = encode_arguments(&id, &request)
            .into_iter()
            .map(|arg| arg.into_string().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(encoded, args);
        assert_eq!(decode_arguments(&encoded).unwrap(), (id, request));
    }
}

#[cfg(windows)]
#[test]
fn payload_and_reply_codecs_preserve_the_existing_contract() {
    let input = decode_text_payload(br#"{"text":"a\n\ud83d\ude00","extra":true}"#).unwrap();
    assert_eq!(input.text, "a\n😀");
    assert_eq!(input.expected_claim, None);
    assert_eq!(input.expires_unix_ms, None);
    assert!(
        format!("{:#}", decode_text_payload(b"{}").err().unwrap())
            .starts_with("invalid guarded console text payload: missing field `text`")
    );
    assert!(decode_dialog_payload(br#"{"screen":"dialog","key":"Enter"}"#).is_ok());
    assert!(decode_dialog_payload(br#"{"screen":"dialog","key":"down_enter"}"#).is_err());
    for (reply, bytes, expected) in [
        (DialogReply::Sent, b"sent\n".as_slice(), Some(true)),
        (DialogReply::Changed, b"changed\n".as_slice(), Some(false)),
        (DialogReply::Stale, b"stale\n".as_slice(), None),
    ] {
        let mut output = Vec::new();
        write_dialog_reply(&mut output, reply).unwrap();
        assert_eq!(output, bytes);
        match expected {
            Some(expected) => assert_eq!(decode_dialog_reply(&output).unwrap(), expected),
            None => assert!(
                decode_dialog_reply(&output)
                    .unwrap_err()
                    .downcast_ref::<terminal::StaleDialogClaim>()
                    .is_some()
            ),
        }
    }
    for bytes in [b"sent\nchanged".as_slice(), b"SENT", b"\xff"] {
        assert_eq!(
            decode_dialog_reply(bytes).unwrap_err().to_string(),
            "unexpected managed console dialog result"
        );
    }
    assert!(decode_dialog_reply(b" \r\nsent\r\n").unwrap());
    let mut output = Vec::new();
    output.extend_from_slice(screen_output("한😀\n\"screen\"").unwrap().as_bytes());
    assert_eq!(
        serde_json::from_slice::<String>(&output).unwrap(),
        "한😀\n\"screen\""
    );
    output.clear();
    output.extend_from_slice(window_output(-7).as_bytes());
    assert_eq!(output, b"-7\n");
    assert_eq!(decode_window(&output), Some(-7));
    for bytes in [b"0\n".as_slice(), b"1\n2", b"\xff", b""] {
        assert_eq!(decode_window(bytes), None);
    }
}

#[cfg(windows)]
#[test]
fn process_start_evidence_and_prewrite_refusals_classify_delivery() {
    use crate::native::process_env::CommandOutputFailure;
    struct FailedProcess {
        started: bool,
    }
    impl client::HelperProcess for FailedProcess {
        fn output(
            &mut self,
            _: &mut std::process::Command,
            _: Instant,
            label: &str,
        ) -> std::result::Result<std::process::Output, CommandOutputFailure> {
            let error = anyhow::anyhow!("{label} timed out");
            Err(if self.started {
                CommandOutputFailure::started(error)
            } else {
                CommandOutputFailure::not_started(error)
            })
        }
    }
    for started in [false, true] {
        let failure = client::Client::new(FailedProcess { started })
            .run_console_send_command(
                &mut std::process::Command::new("fixture"),
                Instant::now() + Duration::from_secs(5),
            )
            .unwrap_err();
        assert_eq!(failure.delivery_may_have_occurred(), started);
        assert_eq!(
            failure.error().to_string(),
            "Windows console control helper timed out"
        );
    }
    assert!(helper_reports_missing(
        " Error: console process is no longer available\n"
    ));
    assert!(!helper_reports_missing(
        "Error: console process is no longer available: Access is denied. (os error 5)"
    ));
    assert!(!helper_proves_no_input(
        "Windows console claim stale after input dispatch"
    ));
}

#[cfg(windows)]
pub(in crate::native) fn isolated_root(test: &str, child: &str) -> Option<PathBuf> {
    if std::env::var_os(child).is_some() {
        return Some(
            std::env::var_os(crate::native::session::primitives::STATE_DIR_ENV)
                .unwrap()
                .into(),
        );
    }
    let root = tempfile::tempdir().unwrap();
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", test, "--test-threads=1", "--nocapture"])
        .env(child, "1")
        .env(
            crate::native::session::primitives::STATE_DIR_ENV,
            root.path(),
        )
        .env("HOME", root.path())
        .env("USERPROFILE", root.path())
        .env("CODEX_HOME", root.path())
        // The provider stores live under the child's `HOME`; a caller's own directories
        // would move a consent assessment or trust check outside the fixture.
        .env_remove("CLAUDE_CONFIG_DIR")
        .env_remove("PI_CODING_AGENT_DIR")
        .output()
        .unwrap();
    crate::native::tests::assert_child_ran_this_test(&output);
    None
}

#[cfg(windows)]
fn session_fixture(root: &Path, id: &str, provider: &str) -> (PathBuf, terminal::TerminalSession) {
    use crate::native::session::{CoreRecord, Store};
    let directory = root.join(id);
    fs::create_dir(&directory).unwrap();
    let session: terminal::TerminalSession = serde_json::from_value(serde_json::json!({
        "terminal":"windows-console", "session_id":"1", "managed_session_id": id,
    }))
    .unwrap();
    let store = Store::open_unchecked(&directory);
    store
        .record(CoreRecord::Manifest)
        .write_json(&crate::native::session::schema::SessionManifest {
            schema: 1,
            id: id.into(),
            provider: provider.into(),
            provider_path: "test-provider".into(),
            provider_version: "test".into(),
            workspace: directory.clone(),
            title: "console fixture".into(),
            model: None,
            effort: None,
            yolo: false,
            created_unix_ms: 1,
        })
        .unwrap();
    store.write_terminal(&session).unwrap();
    (directory, session)
}

#[cfg(windows)]
#[test]
fn provider_facts_resolve_from_the_manifest_after_surface_verification() {
    let Some(root) = isolated_root(
        "native::console_control::tests::provider_facts_resolve_from_the_manifest_after_surface_verification",
        "AB_CONSOLE_PROTOCOL_PROVIDER_FACTS",
    ) else {
        return;
    };
    for (provider, count, newline) in [
        ("codex", 2, terminal::ConsoleNewline::ShiftReturn),
        ("agy", 1, terminal::ConsoleNewline::LineFeed),
        ("pi", 1, terminal::ConsoleNewline::LineFeed),
    ] {
        let id = format!("session-{provider}");
        let (directory, _) = session_fixture(&root, &id, provider);
        for override_count in [None, Some(0), Some(3)] {
            let mut args = vec![
                "send".to_owned(),
                id.clone(),
                "pending-prompt-test.txt".to_owned(),
                "5000".to_owned(),
            ];
            if let Some(count) = override_count {
                args.push(count.to_string());
            }
            let (id, request) = decode_arguments(&args).unwrap();
            let calls = std::cell::RefCell::new(Vec::new());
            run_with(
                request,
                &id,
                |path, id, session| {
                    assert_eq!(path, directory);
                    session.verify_managed_session(id)?;
                    calls.borrow_mut().push("owner");
                    Ok(())
                },
                |action, _, records| {
                    calls.borrow_mut().push("execute");
                    assert_eq!(records.directory, directory);
                    let ResolvedAction::Send(send) = action else {
                        panic!("wrong action")
                    };
                    assert!(!send.claimed());
                    assert_eq!(send.submit_count, override_count.unwrap_or(count));
                    assert_eq!(send.newline, newline);
                    assert_eq!(send.timeout, Duration::from_secs(5));
                    assert_eq!(send.input, directory.join("pending-prompt-test.txt"));
                    assert!(
                        !send.input.exists(),
                        "resolution must not prefetch the payload"
                    );
                    Ok(())
                },
            )
            .unwrap();
            assert_eq!(*calls.borrow(), ["owner", "execute"]);
        }
    }
    let (directory, session) = session_fixture(&root, "session-invalid", "unsupported-provider");
    let args = [
        "send",
        "session-invalid",
        "pending-prompt-missing.txt",
        "5000",
    ]
    .map(str::to_owned);
    let (id, request) = decode_arguments(&args).unwrap();
    let error = run_with(
        request,
        &id,
        |_, _, _| bail!("owner refused"),
        |_, _, _| panic!("executed before owner verification"),
    )
    .unwrap_err();
    assert_eq!(error.to_string(), "owner refused");
    let (_, request) = decode_arguments(&args).unwrap();
    let error = run_with(
        request,
        &id,
        |_, _, _| Ok(()),
        |_, _, _| panic!("an unsupported provider's send executed"),
    )
    .unwrap_err();
    assert!(error.to_string().contains("unsupported"), "{error:#}");
    let closes = std::cell::Cell::new(0);
    let (_, request) = decode_arguments(&["close".to_owned(), id.clone()]).unwrap();
    run_with(
        request,
        &id,
        |_, _, _| panic!("bound-surface operation asked for an owner"),
        |action, _, _| {
            assert!(matches!(action, ResolvedAction::Close));
            closes.set(closes.get() + 1);
            Ok(())
        },
    )
    .unwrap();
    assert_eq!(closes.get(), 1, "a verified close needs no provider");
    let store = crate::native::session::Store::open_unchecked(&directory);
    let mut foreign = session;
    foreign.managed_session_id = Some("session-foreign".into());
    store.write_terminal(&foreign).unwrap();
    for action in ["close", "window"] {
        let mut args = vec![action.to_owned(), id.clone()];
        if action == "window" {
            args.push("600".into());
        }
        let (id, request) = decode_arguments(&args).unwrap();
        let error = run_with(
            request,
            &id,
            |_, _, _| panic!("bound-surface operation asked for an owner"),
            |_, _, _| panic!("unbound surface executed"),
        )
        .unwrap_err();
        assert!(error.to_string().contains("managed session"), "{error:#}");
        assert!(
            !error.to_string().contains("provider"),
            "provider parsed before session verification: {error:#}"
        );
    }
}

#[cfg(windows)]
#[test]
fn in_process_delivery_uses_the_actual_provider_newline_and_payload_reply_codecs() {
    use crate::native::session::{SessionState, Store, turn, update_status};
    use windows_sys::Win32::System::Console::SHIFT_PRESSED;
    let Some(root) = isolated_root(
        "native::console_control::tests::in_process_delivery_uses_the_actual_provider_newline_and_payload_reply_codecs",
        "AB_CONSOLE_PROTOCOL_IN_PROCESS",
    ) else {
        return;
    };
    for provider in ["codex", "agy", "pi"] {
        let (directory, session) = session_fixture(&root, &format!("session-{provider}"), provider);
        fs::create_dir(directory.join("events")).unwrap();
        update_status(&directory, SessionState::Working, None, None).unwrap();
        let claim = turn::claim(&Store::open_unchecked(&directory), &[]).unwrap();
        let prompt = directory.join("pending-prompt-source.txt");
        Store::open_unchecked(&directory)
            .private("pending-prompt-source.txt")
            .write_private("a\n한😀\n".as_bytes())
            .unwrap();
        let (_, helper) = with_helper(
            InProcessHelper {
                directory: directory.clone(),
                expected_token: claim.token().into(),
                expected_deadline: None,
                phase: usize::MAX,
                change: "",
                screen: "draft".into(),
                calls: 0,
                refused: false,
                written: Vec::new(),
            },
            |client| {
                let count = client
                    .send_file_text_only(
                        &session,
                        &prompt,
                        claim.token(),
                        Instant::now() + Duration::from_secs(5),
                    )
                    .unwrap();
                assert_eq!(count, 5);
            },
        );
        assert_eq!(helper.calls, 1);
        assert!(!helper.refused);
        let keys = helper
            .written
            .iter()
            .map(|record| unsafe { record.Event.KeyEvent })
            .collect::<Vec<_>>();
        assert_eq!(
            keys.iter()
                .filter(|key| key.wVirtualKeyCode == 0x0d && key.dwControlKeyState == SHIFT_PRESSED)
                .count(),
            if provider == "codex" { 4 } else { 0 }
        );
        assert!(
            !keys
                .iter()
                .any(|key| key.wVirtualKeyCode == 0x0d && key.dwControlKeyState == 0)
        );
        assert_eq!(
            fs::read_dir(&directory)
                .unwrap()
                .filter_map(|entry| {
                    let name = entry.unwrap().file_name();
                    let name = name.to_str().unwrap();
                    (name.starts_with("pending-prompt-") && name != "pending-prompt-source.txt")
                        .then_some(())
                })
                .count(),
            0,
            "the client must retire its private payload after the reply"
        );
        claim.retain();
    }
}

#[cfg(windows)]
#[test]
fn client_operations_use_the_owned_helper_and_retire_private_payloads() {
    use crate::native::{consent, process_env::CommandOutputFailure};
    use std::{
        os::windows::process::ExitStatusExt,
        process::{Command, Output},
    };
    let Some(root) = isolated_root(
        "native::console_control::tests::client_operations_use_the_owned_helper_and_retire_private_payloads",
        "AB_CONSOLE_CLIENT",
    ) else {
        return;
    };
    let (directory, session) = session_fixture(&root, "session-client", "codex");
    let prompt = directory.join("pending-prompt-source.txt");
    crate::native::session::RecordStore::at(&prompt)
        .write_private("a\n한😀\n".as_bytes())
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    fn projected_expiry(deadline: Instant) -> u128 {
        crate::native::session::primitives::unix_ms()
            + deadline
                .saturating_duration_since(Instant::now())
                .as_millis()
    }
    let expiry = projected_expiry(deadline);
    struct Replies {
        directory: PathBuf,
        deadline: Instant,
        screen: &'static str,
        initial_expiry: u128,
        calls: Vec<&'static str>,
        payloads: Vec<PathBuf>,
    }
    impl Replies {
        fn assert_expiry(&self, encoded: Option<u128>) {
            // Wall and monotonic clocks can be sampled in different timer ticks.
            let ceiling = projected_expiry(self.deadline) + 16;
            let floor = self.initial_expiry.saturating_sub(16);
            let actual = encoded.expect("wire input needs an expiry");
            assert!(
                (floor..=ceiling).contains(&actual),
                "wire expiry {actual} exceeds or truncates caller bound {floor}..={ceiling}"
            );
        }
    }
    impl client::HelperProcess for Replies {
        fn output(
            &mut self,
            command: &mut Command,
            deadline: Instant,
            _: &str,
        ) -> std::result::Result<Output, CommandOutputFailure> {
            assert_eq!(deadline, self.deadline);
            let args = command
                .get_args()
                .map(|arg| arg.to_str().unwrap().to_owned())
                .collect::<Vec<_>>();
            assert_eq!(args[0], "native-console-control");
            let (id, request) = decode_arguments(&args[1..]).unwrap();
            assert_eq!(id, "session-client");
            let mut stdout = Vec::new();
            let mut stderr = Vec::new();
            match request.operation {
                Operation::Send {
                    input_name,
                    timeout,
                    mode,
                } => {
                    assert!(!timeout.is_zero() && timeout <= Duration::from_secs(30));
                    let path = self.directory.join(input_name);
                    let text = consent::read_store(&path).unwrap().unwrap();
                    if mode == SendMode::ClaimedDefault {
                        self.calls.push("send");
                    } else {
                        assert_eq!(mode, SendMode::TextOnly);
                        self.calls.push("text");
                    }
                    let input = decode_text_payload(text.as_bytes()).unwrap();
                    assert_eq!(input.text, "a\n한😀\n");
                    assert_eq!(input.expected_claim.as_deref(), Some("1-2-3"));
                    self.assert_expiry(input.expires_unix_ms);
                    if mode == SendMode::TextOnly {
                        write_text_count(&mut stdout, 5).unwrap();
                    }
                    self.payloads.push(path);
                }
                Operation::Screen => {
                    self.calls.push("screen");
                    stdout = screen_output(self.screen).unwrap().into_bytes();
                }
                Operation::Dialog {
                    input_name,
                    timeout,
                } => {
                    self.calls.push("dialog");
                    assert!(!timeout.is_zero() && timeout <= Duration::from_secs(30));
                    let path = self.directory.join(input_name);
                    let text = consent::read_store(&path).unwrap().unwrap();
                    let input = decode_dialog_payload(text.as_bytes()).unwrap();
                    assert_eq!(input.screen, self.screen);
                    assert_eq!(input.expected_claim.as_deref(), Some("1-2-3"));
                    self.assert_expiry(input.expires_unix_ms);
                    write_dialog_reply(&mut stdout, DialogReply::Sent).unwrap();
                    self.payloads.push(path);
                }
                Operation::Close => {
                    self.calls.push("close");
                    stderr = format!("Error: {MISSING_PROCESS}\n").into_bytes();
                }
                Operation::Window { .. } => panic!("window lookup has its own asynchronous child"),
            }
            Ok(Output {
                status: std::process::ExitStatus::from_raw(u32::from(!stderr.is_empty())),
                stdout,
                stderr,
            })
        }
    }
    let replies = |screen| Replies {
        directory: directory.clone(),
        deadline,
        screen,
        initial_expiry: expiry,
        calls: Vec::new(),
        payloads: Vec::new(),
    };
    // The wire must carry the caller's Claim even when a successor has already installed.
    crate::native::session::Store::open_unchecked(&directory)
        .record(crate::native::session::CoreRecord::TurnClaim)
        .write_private(b"9-8-7")
        .unwrap();
    let mut first = client::Client::new(replies("first screen"));
    let mut second = client::Client::new(replies("second screen"));
    first
        .send_file(
            &session,
            &prompt,
            deadline,
            crate::native::delivery::InputClaim {
                directory: &directory,
                token: "1-2-3",
            },
        )
        .unwrap();
    assert_eq!(
        first
            .send_file_text_only(&session, &prompt, "1-2-3", deadline)
            .unwrap(),
        5
    );
    assert_eq!(
        second.read_screen(&session, deadline).unwrap(),
        "second screen"
    );
    assert_eq!(
        first.read_screen(&session, deadline).unwrap(),
        "first screen"
    );
    assert!(
        first
            .guarded_dialog_input(
                &directory,
                &session,
                &terminal::GuardedDialogInput {
                    expected_claim: Some("1-2-3".into()),
                    expires_unix_ms: Some(expiry),
                    screen: "first screen".into(),
                    key: terminal::DialogKey::DownEnter,
                },
                deadline
            )
            .unwrap()
    );
    assert!(
        first
            .submit_if_unchanged(
                &directory,
                &session,
                "first screen",
                Some("1-2-3"),
                deadline
            )
            .unwrap()
    );
    assert!(matches!(
        first
            .close_session_until(&directory, &session, deadline)
            .unwrap(),
        terminal::CloseOutcome::Missing
    ));
    let first = first.into_helper();
    assert_eq!(
        first.calls,
        ["send", "text", "screen", "dialog", "dialog", "close"]
    );
    assert_eq!(second.into_helper().calls, ["screen"]);
    assert_eq!(first.payloads.len(), 4);
    assert!(first.payloads.iter().all(|path| !path.exists()));
    assert!(prompt.exists(), "the caller owns the source prompt");
}

#[cfg(windows)]
#[test]
fn close_deadline_console_helper_is_bounded() {
    let powershell = terminal::windows_powershell_executable().unwrap();
    let mut command = std::process::Command::new(&powershell);
    command.args([
        "-NoProfile",
        "-NonInteractive",
        "-Command",
        "Start-Sleep -Seconds 30",
    ]);
    let started = Instant::now();
    let error = client::installed()
        .run_console_helper_command(&mut command, started + Duration::from_millis(100))
        .unwrap_err();
    assert!(format!("{error:#}").contains("timed out"), "{error:#}");
    // The timeout error alone does not prove the bound: a helper that failed to end the
    // command would report it too, after waiting for the 30 s sleep. 25 s proves that the
    // helper did not wait for the sleep, whether it ended the running command or timed out
    // before PowerShell had started, and leaves a loaded runner room to start and end
    // PowerShell; a 5 s bound let a slow runner decide the result, as the 10 s deadline
    // below did (#180).
    let elapsed = started.elapsed();
    assert!(elapsed < Duration::from_secs(25), "{elapsed:?}");
    let mut command = std::process::Command::new(&powershell);
    command.args([
        "-NoProfile",
        "-NonInteractive",
        "-Command",
        "[Console]::Error.WriteLine('own close timeout'); exit 1",
    ]);
    // This case checks that the command's own message survives a failure before the
    // deadline, so the deadline must not expire first. PowerShell did not print within
    // 10 s on a loaded `windows-latest` runner (#180). The command exits at once, so the
    // test never waits this long.
    let error = client::installed()
        .run_console_helper_command(&mut command, Instant::now() + Duration::from_secs(120))
        .unwrap_err();
    assert_eq!(error.to_string(), "own close timeout");
}

#[cfg(windows)]
#[test]
fn guarded_dialog_file_stays_private_in_the_supplied_helper_directory() {
    use crate::native::{
        consent,
        terminal::{self, DialogKey, GuardedDialogInput, TerminalSession},
    };
    use std::{path::PathBuf, process::Command};
    const CHILD: &str = "AB_WINDOWS_DIALOG_DIRECTORY_TEST";
    const TEST: &str = "native::console_control::tests::guarded_dialog_file_stays_private_in_the_supplied_helper_directory";
    if std::env::var_os(CHILD).is_none() {
        let root = tempfile::tempdir().unwrap();
        let output = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", TEST, "--test-threads=1", "--nocapture"])
            .env(CHILD, "1")
            .env("AGENT_BRIDGE_NATIVE_STATE_DIR", root.path())
            .output()
            .unwrap();
        crate::native::tests::assert_child_ran_this_test(&output);
        return;
    }
    let root = PathBuf::from(std::env::var_os("AGENT_BRIDGE_NATIVE_STATE_DIR").unwrap());
    let directory = root.join("session-dialog");
    fs::create_dir(&directory).unwrap();
    let handle: TerminalSession = serde_json::from_value(serde_json::json!({
        "terminal":"windows-console", "session_id":"1", "managed_session_id":"session-dialog"
    }))
    .unwrap();
    let input = GuardedDialogInput {
        expected_claim: None,
        expires_unix_ms: None,
        screen: "exact dialog".into(),
        key: DialogKey::Enter,
    };
    let file = client::dialog_input_file(&directory, &handle, &input).unwrap();
    assert_eq!(file.path().parent(), Some(directory.as_path()));
    let bytes = consent::read_store(file.path()).unwrap().unwrap();
    assert_eq!(bytes, serde_json::to_string(&input).unwrap());
    drop(file);
    assert_eq!(fs::read_dir(&directory).unwrap().count(), 0);
    let other_root = tempfile::tempdir().unwrap();
    let other = other_root.path().join("session-dialog");
    fs::create_dir(&other).unwrap();
    let error = client::installed()
        .submit_if_unchanged(
            &other,
            &handle,
            &input.screen,
            None,
            Instant::now() + Duration::from_secs(2),
        )
        .unwrap_err();
    assert!(error.to_string().contains("helper state root"), "{error:#}");
    for id in [None, Some("session-other".into())] {
        let mut wrong = handle.clone();
        wrong.managed_session_id = id;
        let error = terminal::guarded_dialog_input(
            &directory,
            &wrong,
            &input,
            Instant::now() + Duration::from_secs(2),
        )
        .unwrap_err();
        assert!(error.to_string().contains("managed session"), "{error:#}");
    }
    assert_eq!(
        client::installed()
            .submit_if_unchanged(&directory, &handle, &input.screen, None, Instant::now())
            .unwrap_err()
            .to_string(),
        "managed console dialog input timed out before it started"
    );
    assert_eq!(fs::read_dir(&directory).unwrap().count(), 0);
    assert_eq!(fs::read_dir(&other).unwrap().count(), 0);
}

#[cfg(windows)]
#[test]
fn text_only_launcher_rejects_malformed_success_as_uncertain() {
    assert_eq!(
        super::parse_text_only_output(b"{\"schema\":1,\"written_chars\":3}\n").unwrap(),
        3
    );
    for output in [
        "",
        "{}",
        "{\"schema\":1,\"written_chars\":3,\"unknown\":true}",
        "{\"schema\":1,\"schema\":1,\"written_chars\":3}",
        "{\"schema\":1,\"written_chars\":184467440737095516160}",
        "{\"schema\":2,\"written_chars\":3}",
        "{\"schema\":1,\"written_chars\":1.5}",
        "{\"schema\":1,\"written_chars\":-1}",
        "{\"schema\":1,\"written_chars\":3} garbage",
        "{\"schema\":1,\"written_chars\":3}\n{}",
    ] {
        let failure = super::parse_text_only_output(output.as_bytes()).unwrap_err();
        assert!(failure.delivery_may_have_occurred());
    }
    assert!(
        super::parse_text_only_output(b"\xff")
            .unwrap_err()
            .delivery_may_have_occurred()
    );
    assert_eq!(
        super::parse_text_only_output(b" \n {\"schema\":1,\"written_chars\":3}\n ").unwrap(),
        3
    );
}

#[cfg(windows)]
#[test]
fn text_only_launcher_classifies_start_and_exit_failures() {
    let root = tempfile::tempdir().unwrap();
    let mut missing = std::process::Command::new(root.path().join("missing.exe"));
    let deadline = Instant::now() + Duration::from_secs(120);
    assert!(
        !client::installed()
            .run_console_send_command(&mut missing, deadline)
            .unwrap_err()
            .delivery_may_have_occurred()
    );
    let mut failed =
        crate::native::process_env::helper_command(std::env::var_os("ComSpec").unwrap());
    failed.args(["/d", "/c", "exit 1"]);
    assert!(
        client::installed()
            .run_console_send_command(&mut failed, deadline)
            .unwrap_err()
            .delivery_may_have_occurred()
    );
}

#[cfg(windows)]
#[test]
fn console_protocol_failure_and_dialog_replies_keep_exact_boundaries() {
    use std::os::windows::process::ExitStatusExt;
    for message in [
        "Windows console claim stale before any input",
        "Windows console submission delays do not fit inside the remaining turn timeout",
    ] {
        for prefix in ["", "Error: "] {
            let output = std::process::Output {
                status: std::process::ExitStatus::from_raw(1),
                stdout: vec![],
                stderr: format!(" \n{prefix}{message}\r\n").into_bytes(),
            };
            let failure = super::classify_send_output(output).unwrap_err();
            assert!(!failure.delivery_may_have_occurred());
            assert_eq!(failure.error().to_string(), format!("{prefix}{message}"));
        }
        assert!(!super::helper_proves_no_input(&format!("{message}: extra")));
    }
    for stderr in [b"".as_slice(), b"\n \r\n", b"\xff"] {
        let output = std::process::Output {
            status: std::process::ExitStatus::from_raw(1),
            stdout: b"not a reply".to_vec(),
            stderr: stderr.to_vec(),
        };
        let failure = super::classify_send_output(output).unwrap_err();
        assert!(failure.delivery_may_have_occurred());
        assert_eq!(
            failure.error().to_string(),
            if stderr == b"\xff" {
                "\u{fffd}"
            } else {
                "Windows console control helper failed"
            }
        );
    }
}

#[cfg(windows)]
#[test]
fn console_helpers_explicitly_forward_only_the_selected_state_root() {
    use crate::native::session::primitives::STATE_DIR_ENV;
    const CHILD: &str = "ISSUE111_HELPER_TEST_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let test = "native::console_control::tests::console_helpers_explicitly_forward_only_the_selected_state_root";
        for root in [Some("C:\\selected-private-root"), None] {
            let mut command = std::process::Command::new(std::env::current_exe().unwrap());
            command
                .args(["--exact", test, "--nocapture", "--test-threads=1"])
                .env(CHILD, "1");
            for name in crate::native::process_env::non_provider_removals() {
                command.env(name, "caller-sentinel");
            }
            if let Some(root) = root {
                command.env(STATE_DIR_ENV, root);
            } else {
                command.env_remove(STATE_DIR_ENV);
            }
            let output = crate::native::process_env::command_output_until(
                &mut command,
                Instant::now() + Duration::from_secs(30),
                "helper environment test",
            )
            .unwrap();
            crate::native::tests::assert_child_ran_this_test(&output);
        }
        return;
    }
    let session =
        terminal::TerminalSession::new(terminal::TerminalKind::WindowsConsole, "1".into())
            .with_binding(Some("session-environment".into()));
    let root = std::env::var_os(STATE_DIR_ENV);
    for operation in [
        Operation::Window {
            timeout: Duration::from_millis(600),
        },
        Operation::Screen,
        Operation::Dialog {
            input_name: "pending-prompt-test.txt".into(),
            timeout: Duration::from_secs(1),
        },
        Operation::Send {
            input_name: "pending-prompt-test.txt".into(),
            timeout: Duration::from_secs(1),
            mode: SendMode::ProviderDefault,
        },
        Operation::Close,
    ] {
        let command = client::request_command(&session, operation).unwrap();
        crate::native::process_env::tests::assert_helper_environment(
            &command,
            &[(STATE_DIR_ENV, root.as_deref())],
        );
    }
}

#[cfg(windows)]
#[test]
fn windows_console_helper_accepts_only_managed_session_identity() {
    assert!(matches!(
        parse_args([
            "native-console-control",
            "send",
            "session-owner123",
            "pending-prompt-1.txt",
            "5000",
        ])
        .unwrap(),
        NativeCommand::ConsoleControl {
            request: ConsoleControlRequest { operation: Operation::Send { input_name, timeout, mode: SendMode::ProviderDefault } },
            id,
        } if timeout == Duration::from_millis(5000) && id == "session-owner123" && input_name == "pending-prompt-1.txt"
    ));
    assert!(parse_args(["native-console-control", "close", "1234"]).is_err());
    assert!(
        parse_args([
            "native-console-control",
            "send",
            "session-owner123",
            "..\\outside.txt",
            "5000",
        ])
        .is_err()
    );
    assert!(matches!(
        parse_args(["native-console-control", "window", "session-owner123", "600"]).unwrap(),
        NativeCommand::ConsoleControl {
            request: ConsoleControlRequest { operation: Operation::Window { timeout } },
            id,
        } if timeout == Duration::from_millis(600) && id == "session-owner123"
    ));
    for invalid in [
        &["window", "session-owner123"][..],
        &["window", "session-owner123", "0"],
        &["window", "session-owner123", "pending-prompt-1.txt", "600"],
    ] {
        let mut arguments = vec!["native-console-control"];
        arguments.extend_from_slice(invalid);
        assert!(parse_args(arguments).is_err(), "{invalid:?}");
    }
}

#[cfg(windows)]
#[test]
fn console_control_requests_preserve_surface_verification_and_handle_selection() {
    let directory = tempfile::tempdir().unwrap();
    let closing = directory.path().join(TERMINAL_CLOSING_FILE);
    fs::create_dir(&closing).unwrap();
    // The close handle's path is checked under the core read policy: a directory there is
    // refused, not passed over for the active handle.
    assert!(
        format!(
            "{:#}",
            terminal::windows_console_handle_path(directory.path(), true).unwrap_err()
        )
        .contains("refusing non-regular session file")
    );
    assert_eq!(
        terminal::windows_console_handle_path(directory.path(), false).unwrap(),
        directory.path().join(TERMINAL_HANDLE_FILE)
    );
    fs::remove_dir(&closing).unwrap();
    fs::write(&closing, b"closing").unwrap();
    for (request, bound_only) in [
        (Operation::Screen, false),
        (
            Operation::Send {
                mode: SendMode::ProviderDefault,
                input_name: "pending-prompt-route.txt".into(),
                timeout: Duration::from_millis(7),
            },
            false,
        ),
        (
            Operation::Dialog {
                input_name: "pending-prompt-route.txt".into(),
                timeout: Duration::from_millis(7),
            },
            false,
        ),
        (
            Operation::Window {
                timeout: Duration::from_millis(7),
            },
            true,
        ),
        (Operation::Close, true),
    ] {
        let request = ConsoleControlRequest { operation: request };
        assert_eq!(request.needs_only_bound_surface(), bound_only);
        let expected = if request.is_close() {
            TERMINAL_CLOSING_FILE
        } else {
            TERMINAL_HANDLE_FILE
        };
        assert_eq!(
            terminal::windows_console_handle_path(directory.path(), request.is_close()).unwrap(),
            directory.path().join(expected)
        );
    }
}

#[cfg(windows)]
#[test]
fn claimed_send_round_trips_original_address_and_provider_input() {
    use crate::native::delivery::InputClaim;
    use crate::native::session::{CoreRecord, SessionState, Store, update_status};

    let Some(root) = isolated_root(
        "native::console_control::tests::claimed_send_round_trips_original_address_and_provider_input",
        "AB_CLAIMED_SEND_FIXTURE",
    ) else {
        return;
    };
    for (provider, returns) in [("codex", 2), ("agy", 1), ("pi", 1)] {
        let (directory, session) = session_fixture(&root, &format!("session-{provider}"), provider);
        let store = Store::open_unchecked(&directory);
        store
            .record(CoreRecord::TurnClaim)
            .write_private(b"original")
            .unwrap();
        update_status(&directory, SessionState::Working, None, None).unwrap();
        let prompt = directory.join("pending-prompt-source.txt");
        fs::write(&prompt, "first\nsecond").unwrap();
        let claim = InputClaim {
            directory: &directory,
            token: "original",
        };
        let deadline = Instant::now() + Duration::from_secs(12);
        let (_, helper) = with_helper(
            InProcessHelper {
                directory: directory.clone(),
                expected_token: claim.token.into(),
                expected_deadline: None,
                phase: usize::MAX,
                change: "",
                screen: String::new(),
                calls: 0,
                refused: false,
                written: Vec::new(),
            },
            |client| {
                let mut foreign = session.clone();
                foreign.managed_session_id = Some("session-other".into());
                let error = client
                    .send_file(&foreign, &prompt, deadline, claim)
                    .unwrap_err();
                assert!(!error.delivery_may_have_occurred());
                client
                    .send_file(&session, &prompt, deadline, claim)
                    .unwrap();
            },
        );
        assert_eq!(helper.calls, 1);
        let keys = helper
            .written
            .iter()
            .map(|record| unsafe { record.Event.KeyEvent });
        let count = keys
            .filter(|key| {
                key.bKeyDown != 0 && key.wVirtualKeyCode == 0x0d && key.dwControlKeyState == 0
            })
            .count();
        assert_eq!(count, returns);
    }
}

#[cfg(windows)]
#[test]
fn an_older_helper_refuses_the_claimed_action_once_and_delivery_is_uncertain() {
    use crate::native::delivery::InputClaim;
    use crate::native::process_env::CommandOutputFailure;
    use std::os::windows::process::ExitStatusExt;
    use std::process::{Command, ExitStatus, Output};

    #[derive(Default)]
    struct OldHelper(usize);
    impl HelperProcess for OldHelper {
        fn output(
            &mut self,
            command: &mut Command,
            _: Instant,
            _: &str,
        ) -> std::result::Result<Output, CommandOutputFailure> {
            self.0 += 1;
            let args = command.get_args().collect::<Vec<_>>();
            assert_eq!(args[1], "send-claimed");
            Ok(Output {
                status: ExitStatus::from_raw(1),
                stdout: Vec::new(),
                stderr: b"Error: unsupported native console action: send-claimed\n".to_vec(),
            })
        }
    }

    let Some(root) = isolated_root(
        "native::console_control::tests::an_older_helper_refuses_the_claimed_action_once_and_delivery_is_uncertain",
        "AB_OLDER_CLAIM_HELPER_FIXTURE",
    ) else {
        return;
    };
    let (directory, session) = session_fixture(&root, "session-old-helper", "codex");
    let prompt = directory.join("pending-prompt-source.txt");
    fs::write(&prompt, "prompt").unwrap();
    let claim = InputClaim {
        directory: &directory,
        token: "original",
    };
    let mut client = Client::new(OldHelper::default());
    let error = client
        .send_file(
            &session,
            &prompt,
            Instant::now() + Duration::from_secs(6),
            claim,
        )
        .unwrap_err();
    assert!(error.delivery_may_have_occurred());
    assert_eq!(client.into_helper().0, 1);
}

#[cfg(windows)]
fn corrupt_console_status(store: &crate::native::session::Store) -> Result<()> {
    let status = store.record(crate::native::session::CoreRecord::Status);
    status.remove()?;
    status.write_private(b"{")
}

#[cfg(windows)]
#[test]
fn round_one_windows_guard_error_classifies_by_whether_a_write_was_attempted() {
    use crate::native::delivery::InputClaim;
    use crate::native::session::{CoreRecord, SessionState, Store, update_status};
    let Some(root) = isolated_root(
        "native::console_control::tests::round_one_windows_guard_error_classifies_by_whether_a_write_was_attempted",
        "AB_CLAIM_ERROR_FIXTURE",
    ) else {
        return;
    };
    for change in ["unreadable-before", "unreadable-between"] {
        let (directory, session) = session_fixture(&root, &format!("session-{change}"), "pi");
        let store = Store::open_unchecked(&directory);
        store
            .record(CoreRecord::TurnClaim)
            .write_private(b"original")
            .unwrap();
        update_status(&directory, SessionState::Working, None, None).unwrap();
        let prompt = directory.join("pending-prompt-source.txt");
        fs::write(&prompt, "x".repeat(1200)).unwrap();
        let claim = InputClaim {
            directory: &directory,
            token: "original",
        };
        let (error, helper) = with_helper(
            InProcessHelper {
                directory: directory.clone(),
                expected_token: claim.token.into(),
                expected_deadline: None,
                phase: 1,
                change,
                screen: String::new(),
                calls: 0,
                refused: false,
                written: Vec::new(),
            },
            |client| {
                client
                    .send_file(
                        &session,
                        &prompt,
                        Instant::now() + Duration::from_secs(5),
                        claim,
                    )
                    .unwrap_err()
            },
        );
        assert_eq!(
            helper.written.len(),
            if change == "unreadable-before" {
                0
            } else {
                1024
            }
        );
        assert_eq!(
            error.delivery_may_have_occurred(),
            change == "unreadable-between",
            "{change}: {error:?}"
        );
        let message = error.error().to_string();
        assert!(
            message.contains("could not verify claim currency before input"),
            "{message}"
        );
        assert!(message.contains("status.json"), "{message}");
    }
}

#[cfg(windows)]
#[test]
fn round_one_windows_claimed_wire_withholds_input_after_close() {
    use crate::native::delivery::InputClaim;
    use crate::native::session::{CoreRecord, SessionState, Store, update_status};
    let Some(root) = isolated_root(
        "native::console_control::tests::round_one_windows_claimed_wire_withholds_input_after_close",
        "AB_CLAIMED_SEND_CLOSE_FIXTURE",
    ) else {
        return;
    };
    for provider in ["agy", "pi", "codex"] {
        let (directory, session) = session_fixture(&root, &format!("session-{provider}"), provider);
        let store = Store::open_unchecked(&directory);
        store
            .record(CoreRecord::TurnClaim)
            .write_private(b"original")
            .unwrap();
        update_status(&directory, SessionState::Working, None, None).unwrap();
        let prompt = directory.join("pending-prompt-source.txt");
        fs::write(&prompt, "prompt").unwrap();
        let claim = InputClaim {
            directory: &directory,
            token: "original",
        };
        let helper = |phase, change| InProcessHelper {
            directory: directory.clone(),
            expected_token: claim.token.into(),
            expected_deadline: None,
            phase,
            change,
            screen: String::new(),
            calls: 0,
            refused: false,
            written: Vec::new(),
        };
        let (result, claimed) = with_helper(helper(1, "tombstone"), |client| {
            client.send_file(
                &session,
                &prompt,
                Instant::now() + Duration::from_secs(10),
                claim,
            )
        });
        let failure = result.unwrap_err();
        assert!(!failure.delivery_may_have_occurred());
        assert!(failure.error().to_string().contains(STALE_BEFORE_INPUT));
        assert!(claimed.written.is_empty());
        assert_eq!(claimed.calls, 1);
        // Earlier clients still send raw bytes through the same helper selection.
        let (_, raw) = with_helper(helper(usize::MAX, ""), |client| {
            let mut request = std::process::Command::new("fixture");
            request.args([
                "native-console-control",
                "send",
                session.managed_session_id.as_deref().unwrap(),
                "pending-prompt-source.txt",
                "10000",
            ]);
            client
                .run_console_send_command(&mut request, Instant::now() + Duration::from_secs(10))
                .unwrap();
        });
        assert!(!raw.written.is_empty());
        assert_eq!(raw.calls, 1);
    }
}

#[cfg(windows)]
#[derive(Clone, Copy)]
pub(in crate::native) enum ConsoleClaimRace {
    BeforeWriter,
    AtHelper,
    AfterCodexReadiness {
        injected: bool,
    },
    /// The successor is installed after the injected paste's last Claim check, right before
    /// its helper call `call` (1 the body, 2 the tail, 3 the Return). Once input was written,
    /// the console shows `frame` of the Delivery's token.
    AfterPasteClaimCheck {
        call: usize,
        frame: fn(&str) -> String,
    },
}

#[cfg(windows)]
pub(in crate::native) fn verify_provider_console_send(
    test: &str,
    provider: agent_bridge::FirstPartyCli,
    race: ConsoleClaimRace,
    send: impl FnOnce(&crate::native::delivery::TurnContext<'_>, &Path) -> terminal::TerminalSendResult,
) {
    use crate::native::delivery::{TurnContext, TurnKind};
    use crate::native::session::{CoreRecord, SessionState, Store, update_status};

    let Some(root) = isolated_root(test, "AB_PROVIDER_CONSOLE_HANDOFF") else {
        return;
    };
    let (directory, surface) = session_fixture(&root, "session-handoff", provider.as_str());
    let store = Store::open_unchecked(&directory);
    let token = "6-5-4";
    store
        .record(CoreRecord::TurnClaim)
        .write_private(token.as_bytes())
        .unwrap();
    update_status(&directory, SessionState::Working, None, None).unwrap();
    let prompt = directory.join("pending-prompt-source.txt");
    fs::write(&prompt, "original prepared frame").unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    let helper = InProcessHelper {
        directory: directory.clone(),
        expected_token: token.into(),
        expected_deadline: Some(deadline),
        phase: match race {
            ConsoleClaimRace::AfterPasteClaimCheck { call, .. } => call,
            _ => 1,
        },
        change: match race {
            ConsoleClaimRace::AtHelper => "replaced",
            _ => "already-replaced",
        },
        screen: "› Ask Codex to do anything".into(),
        calls: 0,
        refused: false,
        written: Vec::new(),
    };
    let replace_claim = {
        let store = Store::open_unchecked(&directory);
        move || {
            let _lock = store.lock().unwrap();
            let record = store.record(CoreRecord::TurnClaim);
            record.remove().unwrap();
            record.write_private(b"1-2-3").unwrap();
        }
    };
    match race {
        ConsoleClaimRace::BeforeWriter => replace_claim(),
        ConsoleClaimRace::AfterCodexReadiness { .. } => BEFORE_INITIAL_CONSOLE_SEND.with(|slot| {
            assert!(slot.replace(Some(Box::new(replace_claim))).is_none());
        }),
        ConsoleClaimRace::AfterPasteClaimCheck { call, .. } => {
            AFTER_PASTE_CLAIM_CHECK.with(|slot| {
                assert!(
                    slot.replace(Some((call, Box::new(replace_claim))))
                        .is_none()
                );
            });
        }
        ConsoleClaimRace::AtHelper => {}
    }
    // An unconsumed checkpoint is cleared however the send leaves; the assertion below reads
    // whether it was consumed before this runs.
    struct ClearPasteCheckpoint;
    impl Drop for ClearPasteCheckpoint {
        fn drop(&mut self) {
            AFTER_PASTE_CLAIM_CHECK.with(|slot| slot.borrow_mut().take());
        }
    }
    let _clear_paste_checkpoint = ClearPasteCheckpoint;
    let after_input = match race {
        ConsoleClaimRace::AfterPasteClaimCheck { frame, .. } => Some(frame(token)),
        _ => None,
    };
    let (result, helper) = with_installed_helper(helper, after_input, || {
        send(
            &TurnContext {
                kind: TurnKind::Initial,
                directory: &directory,
                session_id: "session-handoff",
                claim_token: token,
                surface: &surface,
                provider_path: Path::new("provider"),
                bridge_executable: Path::new("tabcli"),
                prompt: "original prepared frame",
                deadline,
            },
            &prompt,
        )
    });
    let error = result.unwrap_err();
    // (diagnosis, helper calls, whether the provider may have taken input)
    let (expected, calls, may_have_occurred) = match race {
        ConsoleClaimRace::AfterCodexReadiness { injected: true } => {
            ("Codex claim changed", 0, false)
        }
        ConsoleClaimRace::AfterPasteClaimCheck { call, .. } => {
            assert!(
                AFTER_PASTE_CLAIM_CHECK.with(|slot| slot.borrow_mut().take().is_none()),
                "the paste never reached helper call {call}"
            );
            assert!(helper.refused, "helper call {call} was not refused");
            ("stale", call, call != 1)
        }
        _ => (STALE_BEFORE_INPUT, 1, false),
    };
    assert_eq!(error.delivery_may_have_occurred(), may_have_occurred);
    assert!(error.error().to_string().contains(expected), "{error:?}");
    assert_eq!(helper.calls, calls);
    // Only the calls before the refused one wrote.
    assert_eq!(helper.written.is_empty(), calls <= 1);
}

#[cfg(windows)]
#[test]
fn round_two_windows_dialog_keeps_the_claim_across_terminal_dispatch() {
    verify_provider_console_send(
        "native::console_control::tests::round_two_windows_dialog_keeps_the_claim_across_terminal_dispatch",
        agent_bridge::FirstPartyCli::Claude,
        ConsoleClaimRace::BeforeWriter,
        |turn, _| {
            let input = terminal::GuardedDialogInput {
                expected_claim: Some(turn.claim_token.into()),
                expires_unix_ms: Some(u128::MAX),
                screen: "› Ask Codex to do anything".into(),
                key: terminal::DialogKey::Enter,
            };
            let error =
                terminal::guarded_dialog_input(turn.directory, turn.surface, &input, turn.deadline)
                    .unwrap_err();
            assert!(error.is::<terminal::StaleDialogClaim>(), "{error:#}");
            Err(terminal::TerminalSendFailure::not_sent(anyhow::anyhow!(
                STALE_BEFORE_INPUT
            )))
        },
    );
}

#[cfg(windows)]
#[test]
fn round_three_terminal_claim_is_the_delivery_claim_after_replacement() {
    verify_provider_console_send(
        "native::console_control::tests::round_three_terminal_claim_is_the_delivery_claim_after_replacement",
        agent_bridge::FirstPartyCli::Agy,
        ConsoleClaimRace::BeforeWriter,
        |turn, path| terminal::send_file(turn.surface, path, turn.deadline, turn.input_claim()),
    );
}

#[cfg(windows)]
thread_local! {
    static BEFORE_INITIAL_CONSOLE_SEND: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        std::cell::RefCell::new(None);
}

#[cfg(windows)]
pub(in crate::native) fn run_before_initial_console_send() {
    BEFORE_INITIAL_CONSOLE_SEND.with(|slot| {
        if let Some(before_send) = slot.take() {
            before_send();
        }
    });
}

// The step to run at one of the injected paste's helper calls, counted from 1.
#[cfg(windows)]
type PasteCheckpoint = (usize, Box<dyn FnOnce()>);

#[cfg(windows)]
thread_local! {
    static AFTER_PASTE_CLAIM_CHECK: std::cell::RefCell<Option<PasteCheckpoint>> =
        const { std::cell::RefCell::new(None) };
}

// Called by the injected paste between its last Claim check and each helper call.
#[cfg(windows)]
pub(in crate::native) fn run_after_paste_claim_check() {
    let due = AFTER_PASTE_CLAIM_CHECK.with(|slot| {
        let mut slot = slot.borrow_mut();
        match slot.as_mut() {
            Some((call, _)) if *call > 1 => {
                *call -= 1;
                None
            }
            Some(_) => slot.take().map(|(_, step)| step),
            None => None,
        }
    });
    if let Some(step) = due {
        step();
    }
}
