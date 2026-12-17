use super::*;
use crate::native::clock::FakeClock;
use crate::native::session::{Reader, turn};

fn initial_readiness_with(
    directory: &Path,
    deadline: Instant,
    clock: &mut impl Clock,
    read_screen: &mut impl FnMut() -> Result<String>,
    legacy: impl FnOnce() -> Result<()>,
) -> Result<()> {
    let injected =
        super::super::launch_decision::lifecycle(directory).lifecycle_hooks_injected()?;
    let token = turn::current_claim_token(&Reader::open_unchecked(directory))?.unwrap();
    super::initial_readiness_with(
        InputClaim {
            directory,
            token: &token,
        },
        injected,
        deadline,
        clock,
        read_screen,
        legacy,
    )
}

#[cfg(windows)]
mod positive_gate {
    use super::*;
    use crate::native::session::{SessionState, Store, update_status};
    use serde_json::json;

    fn fixture() -> (tempfile::TempDir, std::path::PathBuf) {
        let root = tempfile::tempdir().unwrap();
        let dir = super::super::super::test_support::launch_session(root.path(), Some("0.163.0"));
        super::super::super::hooks::prepare(&dir, Path::new(r"C:\tabcli.exe")).unwrap();
        update_status(&dir, SessionState::Working, None, None).unwrap();
        (root, dir)
    }

    #[test]
    fn hook_review_picker_rejects_even_a_stale_empty_composer() {
        for picker in ["Review hooks", "Trust all and continue"] {
            assert!(!composer_is_ready(picker));
            assert!(!composer_is_ready(&format!("{COMPOSER_ROW}\n{picker}")));
            assert!(legacy_composer_is_ready(&format!(
                "{COMPOSER_ROW}\n{picker}"
            )));
        }
    }

    #[test]
    fn injected_gate_sends_zero_input_despite_exact_trust_or_applied_override() {
        for applied in [false, true] {
            let (root, dir) = fixture();
            let config = workspace_trust_override(root.path()).unwrap();
            Store::open_unchecked(root.path())
                .private("config.toml")
                .write_private(config.as_bytes())
                .unwrap();
            if applied {
                Store::open_unchecked(&dir)
                    .private("workspace-consent.json")
                    .write_json(&json!({"state":"verified", "applied":"codex-config-override"}))
                    .unwrap();
            }
            let env = crate::native::consent::Environment {
                home: Some(root.path().into()),
                userprofile: Some(root.path().into()),
                codex_home: Some(root.path().into()),
                ..Default::default()
            };
            use crate::native::provider::NativeProviderAdapter;
            assert!(matches!(
                super::super::super::ADAPTER
                    .workspace_trust(root.path(), &env, None)
                    .unwrap(),
                crate::native::consent::Trust::Trusted(_)
            ));
            let start = Instant::now();
            let mut clock = FakeClock::new(start);
            let mut sends = 0;
            let result = initial_readiness_with(
                &dir,
                start + Duration::from_secs(2),
                &mut clock,
                &mut || Ok(String::new()),
                || panic!("consent cannot bypass injected readiness"),
            );
            if result.is_ok() {
                sends += 1;
            }
            assert_eq!(sends, 0);
            assert!(
                result
                    .unwrap_err()
                    .to_string()
                    .contains("no initial console input was sent")
            );
            assert_eq!(clock.slept, Duration::from_secs(2));
        }
    }

    #[test]
    fn injected_gate_ended_session_wins_before_and_after_screen_read() {
        for end_during_read in [false, true] {
            let (_root, dir) = fixture();
            if !end_during_read {
                update_status(&dir, SessionState::Closed, None, None).unwrap();
            }
            let start = Instant::now();
            let mut reads = 0;
            let error = initial_readiness_with(
                &dir,
                start + Duration::from_secs(2),
                &mut FakeClock::new(start),
                &mut || {
                    reads += 1;
                    update_status(&dir, SessionState::Closed, None, None).unwrap();
                    Ok(COMPOSER_ROW.into())
                },
                || panic!("legacy"),
            )
            .unwrap_err();
            assert_eq!(reads, usize::from(end_during_read));
            assert!(error.to_string().contains("session is closed"));
        }
    }

    #[test]
    fn injected_gate_screen_failure_and_picker_deadlines_send_nothing() {
        for screen in [
            None,
            Some("Review hooks"),
            Some("Trust all and continue"),
            Some("› Ask Codex to do anything\nReview hooks"),
        ] {
            let (_root, dir) = fixture();
            let start = Instant::now();
            let mut clock = FakeClock::new(start);
            let error = initial_readiness_with(
                &dir,
                start + Duration::from_secs(2),
                &mut clock,
                &mut || {
                    screen
                        .map(str::to_owned)
                        .ok_or_else(|| anyhow::anyhow!("read failed"))
                },
                || panic!("legacy"),
            )
            .unwrap_err();
            assert_eq!(clock.slept, Duration::from_secs(2));
            assert_eq!(
                error.to_string().contains("hook-review picker"),
                screen.is_some()
            );
            assert!(
                error
                    .to_string()
                    .contains("no initial console input was sent")
            );
        }
    }

    #[test]
    fn injected_gate_answers_at_once_when_codex_shows_its_sign_in_menu() {
        // Read with `tabcli screen` from codex-cli 0.178.0 on 2026-12-17, right padding removed.
        let menu = "  Welcome to Codex, OpenAI's command-line coding agent\n\n  Choose how you want to use Codex.\n\n> 1. Sign in with ChatGPT\n     Usage included with Plus, Pro, Business, and Enterprise plans\n\n  2. Sign in with Device Code\n     Sign in from another device with a one-time code\n\n  3. Sign in another way\n     Use an API key or another provider\n\n  Press enter to continue\n";
        let padded: Vec<_> = menu.lines().map(|row| format!("{row:<120}")).collect();
        let second = menu
            .replace("> 1.", "  1.")
            .replace("  2. Sign", "> 2. Sign");
        for screen in [menu.to_owned(), padded.join("\n"), second] {
            let (_root, dir) = fixture();
            let start = Instant::now();
            let mut clock = FakeClock::new(start);
            let mut reads = 0;
            let error = initial_readiness_with(
                &dir,
                start + Duration::from_secs(900),
                &mut clock,
                &mut || {
                    reads += 1;
                    // Codex draws nothing readable before the menu.
                    Ok(if reads == 1 {
                        String::new()
                    } else {
                        screen.clone()
                    })
                },
                || panic!("legacy"),
            )
            .unwrap_err()
            .to_string();
            assert_eq!((reads, clock.slept), (2, Duration::from_secs(1)));
            assert!(error.contains("sign-in screen; no initial console input was sent"));
            assert!(error.contains("codex login"));
        }
        // A part of the menu, its words in other text, or a composer is not that menu.
        for (screen, ready) in [
            (menu.replace("  Press enter to continue\n", ""), false),
            (menu.replace("> 1. Sign in with ChatGPT\n", ""), false),
            (menu.replace("  2. Sign in with Device Code\n", ""), false),
            (
                menu.replace(
                    "1. Sign in with ChatGPT",
                    "Notes on 1. Sign in with ChatGPT",
                ),
                false,
            ),
            (format!("{menu}\n{COMPOSER_ROW}"), true),
        ] {
            let (_root, dir) = fixture();
            let start = Instant::now();
            let mut clock = FakeClock::new(start);
            let result = initial_readiness_with(
                &dir,
                start + Duration::from_secs(5),
                &mut clock,
                &mut || Ok(screen.clone()),
                || panic!("legacy"),
            );
            if ready {
                result.unwrap();
            } else {
                assert!(
                    result
                        .unwrap_err()
                        .to_string()
                        .contains("readiness was not observed")
                );
                assert_eq!(clock.slept, Duration::from_secs(5));
            }
        }
    }

    #[test]
    fn injected_gate_uses_launch_record_after_settings_change_and_accepts_root_trust_composer() {
        let (root, dir) = fixture();
        Store::open_unchecked(root.path())
            .private("settings.json")
            .write_json(&json!({"schema":1,"codex_lifecycle_hooks":"off"}))
            .unwrap();
        let start = Instant::now();
        assert!(
            initial_readiness_with(
                &dir,
                start + Duration::from_secs(1),
                &mut FakeClock::new(start),
                &mut || Ok(String::new()),
                || panic!("settings cannot bypass gate")
            )
            .is_err()
        );
        initial_readiness_with(
            &dir,
            start + Duration::from_secs(1),
            &mut FakeClock::new(start),
            &mut || Ok(COMPOSER_ROW.into()),
            || panic!("exact trust is not required"),
        )
        .unwrap();
    }

    #[test]
    fn legacy_session_keeps_consent_short_circuit_and_injected_read_cannot_extend_deadline() {
        let (_root, dir) = fixture();
        Store::open_unchecked(&dir)
            .private("codex-launch-mode.json")
            .remove()
            .unwrap();
        let start = Instant::now();
        initial_readiness_with(
            &dir,
            start,
            &mut FakeClock::new(start),
            &mut || panic!("legacy short circuit"),
            || Ok(()),
        )
        .unwrap();
        super::super::super::hooks::prepare(&dir, Path::new(r"C:\tabcli.exe")).unwrap();
        let mut clock = FakeClock::new(start);
        let now = clock.shared();
        let deadline = start + Duration::from_secs(1);
        assert!(
            initial_readiness_with(
                &dir,
                deadline,
                &mut clock,
                &mut || {
                    now.set(deadline);
                    Ok(COMPOSER_ROW.into())
                },
                || panic!("legacy")
            )
            .is_err()
        );
    }
}

// The readiness wait returns an unreadable launch decision as its error: it neither takes the
// legacy consent route nor reads the screen, so no initial input is sent.
#[test]
fn an_unreadable_launch_decision_fails_the_initial_readiness_wait() {
    use crate::native::session::Store;
    let root = tempfile::tempdir().unwrap();
    let dir = super::super::test_support::launch_session(root.path(), Some("0.163.0"));
    Store::open_unchecked(&dir)
        .private(super::super::launch_decision::FILE)
        .write_private(b"{")
        .unwrap();
    let start = std::time::Instant::now();
    let error = initial_readiness_with(
        &dir,
        start + Duration::from_secs(1),
        &mut FakeClock::new(start),
        &mut || panic!("an unreadable launch decision reads no screen"),
        || panic!("an unreadable launch decision is not the legacy route"),
    )
    .unwrap_err();
    assert!(
        format!("{error:#}").starts_with("failed to parse Codex launch mode: "),
        "{error:#}"
    );
}

#[test]
fn workspace_trust_override_uses_a_toml_value_for_paths_with_dots_and_quotes() {
    for workspace in [
        Path::new("/work/space.dir/a\"b"),
        Path::new("C:\\Work\\한글.dir"),
    ] {
        let argument = workspace_trust_override(workspace).unwrap();
        let (key, value) = argument.split_once('=').unwrap();
        // The installed Codex splits this side with str::split('.'), without
        // TOML quoted-key parsing. It must therefore contain only 'projects'.
        assert_eq!(key, "projects");
        let parsed: toml::Value = format!("value={value}").parse().unwrap();
        let mut workspace_key = crate::native::consent::native_key(workspace).unwrap();
        if cfg!(windows) {
            workspace_key = workspace_key.to_ascii_lowercase();
        }
        assert_eq!(
            parsed["value"][&workspace_key]["trust_level"].as_str(),
            Some("trusted")
        );
        assert_eq!(parsed["value"].as_table().unwrap().len(), 1);
    }
}

#[test]
fn submission_observed_rejects_pasted_content_placeholder() {
    let pasted = "› [Pasted Content 21657 chars]";
    assert!(!submission_observed(pasted));
    assert!(!submission_observed(&format!(
        "{COMPOSER_ROW}\n  {pasted}  "
    )));
    assert!(!submission_observed(&format!("{pasted}\n{COMPOSER_ROW}")));
}

#[test]
fn submission_observed_accepts_empty_composer_while_turn_runs() {
    let screen = "  Working (esc to interrupt)\n› Ask Codex to do anything  \n  ? for shortcuts";
    assert!(submission_observed(screen));
}

#[test]
fn submission_observed_rejects_empty_screen() {
    for screen in ["", "\n  \n", "› Ask Codex to do anything else"] {
        assert!(!submission_observed(screen));
    }
}

#[test]
fn submission_check_accepts_observed_submission() {
    let start = Instant::now();
    let mut clock = FakeClock::new(start);
    let mut screens = ["› [Pasted Content 21657 chars]", COMPOSER_ROW].into_iter();
    wait_for_submission_with(
        || Ok(screens.next().unwrap().to_owned()),
        start + Duration::from_secs(10),
        COMPOSER_POLL,
        &mut clock,
    )
    .unwrap();
    assert_eq!(screens.next(), None);
    assert_eq!(clock.slept, COMPOSER_POLL);
}

#[test]
fn submission_check_timeout_is_uncertain() {
    let start = Instant::now();
    let deadline = start + Duration::from_millis(1500);
    let mut clock = FakeClock::new(start);
    let mut reads = 0;
    let failure = wait_for_submission_with(
        || {
            reads += 1;
            Ok("› [Pasted Content 21657 chars]".to_owned())
        },
        deadline,
        COMPOSER_POLL,
        &mut clock,
    )
    .unwrap_err();
    assert_eq!(reads, 2);
    assert_eq!(clock.slept, Duration::from_millis(1500));
    assert!(failure.delivery_may_have_occurred());
    assert_eq!(
        failure.error().to_string(),
        "Codex composer still holds the pasted prompt; the submission was not observed. Press Enter in the surface or close the session; TAB does not resend"
    );
}

#[test]
fn submission_check_screen_read_failure_is_uncertain() {
    let start = Instant::now();
    let mut clock = FakeClock::new(start);
    let mut reads = 0;
    let failure = wait_for_submission_with(
        || {
            reads += 1;
            anyhow::bail!("screen unavailable");
        },
        start + Duration::from_secs(10),
        COMPOSER_POLL,
        &mut clock,
    )
    .unwrap_err();
    assert_eq!(reads, 1);
    assert_eq!(clock.slept, Duration::ZERO);
    assert!(failure.delivery_may_have_occurred());
    assert!(
        failure
            .error()
            .to_string()
            .contains("submission was not observed")
    );
}

#[test]
fn submission_check_requires_time_strictly_before_the_deadline() {
    let deadline = Instant::now() + Duration::from_secs(1);
    for (now, expected_reads) in [
        (deadline - Duration::from_nanos(1), 1),
        (deadline, 0),
        (deadline + Duration::from_nanos(1), 0),
    ] {
        let mut clock = FakeClock::new(now);
        let mut reads = 0;
        let result = wait_for_submission_with(
            || {
                reads += 1;
                Ok(COMPOSER_ROW.into())
            },
            deadline,
            COMPOSER_POLL,
            &mut clock,
        );
        assert_eq!(reads, expected_reads);
        assert_eq!(result.is_ok(), expected_reads == 1);
        if let Err(failure) = result {
            assert!(failure.delivery_may_have_occurred());
        }
        assert_eq!(clock.slept, Duration::ZERO);
    }
}

#[test]
fn submission_check_rechecks_the_deadline_after_reading_ready_screen() {
    let start = Instant::now();
    let deadline = start + Duration::from_secs(1);
    for read_finished in [
        deadline - Duration::from_nanos(1),
        deadline,
        deadline + Duration::from_nanos(1),
    ] {
        let mut clock = FakeClock::new(start);
        let now = clock.shared();
        let mut reads = 0;
        let result = wait_for_submission_with(
            || {
                reads += 1;
                now.set(read_finished);
                Ok(COMPOSER_ROW.into())
            },
            deadline,
            COMPOSER_POLL,
            &mut clock,
        );
        assert_eq!(reads, 1);
        assert_eq!(result.is_ok(), read_finished < deadline);
        if let Err(failure) = result {
            assert!(failure.delivery_may_have_occurred());
        }
        assert_eq!(clock.slept, Duration::ZERO);
    }
}

// The screens an initial paste can meet, as Codex CLI 0.159.3 drew them on
// 2026-10-02 (session-kkpVsB: the dialog; session-nXZtvt: the composer), in the
// order of a start in which the dialog opens and the user answers it.
#[test]
fn only_the_empty_composer_is_evidence_for_an_initial_paste() {
    let dialog = "  Folder access\n  C:\\work\\project\n  Trust this folder? Codex can read, edit, and run files here, subject to your permission settings. Folder settings\n  can run code automatically, even without a model request. Continue only if you trust these files. Your trust\n  decision will be saved.\n› 1. Trust and continue\n  2. Quit\n  enter continue · esc quit";
    let composer = "  >_ OpenAI Codex (v0.159.3)\n     D:\\Dev\\project\n  How deep does this codebase go?\n› Ask Codex to do anything                                   \n  GPT-6.1-Sol low · D:\\Dev\\project\n  ? for shortcuts";
    let start = [
        "",
        "\n\n\n",
        "  >_ OpenAI Codex (v0.159.3)\n",
        dialog,
        composer,
    ];
    assert_eq!(
        start.map(composer_is_ready),
        [false, false, false, false, true],
        "the gate opens with the composer and not before"
    );

    // Another row that begins with the glyph is not the composer: a selected
    // option, a draft, another placeholder.
    for screen in [
        "› 1. Trust and continue",
        "› Ask Codex to do anything else",
        "› Ask a follow-up question",
        "Ask Codex to do anything",
    ] {
        assert!(!composer_is_ready(screen), "{screen}");
    }
    // A screen that shows both is not one this knows.
    assert!(!composer_is_ready(&format!("{dialog}\n{composer}")));
    assert!(!composer_is_ready(&format!("{composer}\n{dialog}")));
}

#[test]
fn windows_codex_inherits_the_exact_workspace_without_a_c_override() {
    let pending = PendingCodexTurn::new("1-2-3").unwrap();
    let workspace = Path::new(r"\\?\C:\repo\trailing.");
    let windows = codex_launch_arguments(
        Path::new(r"C:\agent-bridge.exe"),
        workspace,
        "prompt",
        &pending,
        super::super::SurfaceRoute::ConsolePaste,
    )
    .unwrap();
    assert!(!windows.iter().any(|argument| argument == "-C"));
    assert!(!windows.iter().any(|argument| argument == workspace));

    let non_windows = codex_launch_arguments(
        Path::new("/opt/agent-bridge"),
        workspace,
        "prompt",
        &pending,
        super::super::SurfaceRoute::LaunchArgument { no_daemon: false },
    )
    .unwrap();
    assert_eq!(non_windows[2], OsString::from("-C"));
    assert_eq!(non_windows[3], workspace.as_os_str());
    assert_eq!(
        non_windows.last(),
        Some(&OsString::from(correlated_prompt("prompt", &pending)))
    );
}

#[cfg(windows)]
#[test]
fn input_claim_codex_refuses_replacement_before_both_readiness_routes() {
    use super::super::test_support::{LaunchDecisionFixture, launch_session};
    use crate::native::session::{CoreRecord, SessionState, Store, turn, update_status};
    use std::cell::Cell;

    for decision in [
        LaunchDecisionFixture::LIFECYCLE_INJECTED,
        LaunchDecisionFixture::LIFECYCLE_NOT_INJECTED,
    ] {
        let root = tempfile::tempdir().unwrap();
        let directory = launch_session(root.path(), Some("0.163.0"));
        let store = Store::open_unchecked(&directory);
        update_status(&directory, SessionState::Working, None, None).unwrap();
        decision.write(&directory);
        let original = turn::current_claim_token(&store).unwrap().unwrap();
        let surface = serde_json::from_value(
            serde_json::json!({"terminal":"windows-console", "session_id":"surface"}),
        )
        .unwrap();
        let mut delivery = super::super::super::transport_test_context(
            &directory,
            &surface,
            crate::native::delivery::TurnKind::Initial,
        );
        delivery.claim_token = &original;
        use crate::native::delivery::Transport;
        super::super::install_pending_turn(&directory, &original).unwrap();
        let frame = super::super::CodexInitialPaste
            .prepare(&delivery)
            .unwrap()
            .prompt;
        assert!(frame.contains(&original));
        let path = directory.join("prompt.txt");
        std::fs::write(&path, &frame).unwrap();
        let claim = store.record(CoreRecord::TurnClaim);
        claim.remove().unwrap();
        claim.write_private(b"successor").unwrap();
        let start = Instant::now();
        let calls = Cell::new(0);
        let submitted = || {
            calls.set(calls.get() + 1);
            Ok(())
        };
        let outcome = send_initial_console_with(
            &delivery,
            &path,
            &mut FakeClock::new(start),
            |_| {
                calls.set(calls.get() + 1);
                Ok(COMPOSER_ROW.into())
            },
            |_| {
                calls.set(calls.get() + 1);
                Ok(())
            },
            |_, _, _| submitted(),
        );
        assert_eq!(
            calls.get(),
            0,
            "{decision:?}: a replaced Claim reached readiness or dispatch"
        );
        let error = outcome.unwrap_err();
        assert!(!error.delivery_may_have_occurred());
        assert_eq!(error.error().to_string(), "Codex claim changed");
        assert_ne!(
            turn::current_claim_token(&store).unwrap().as_deref(),
            Some(original.as_str())
        );
    }
}

#[cfg(windows)]
#[test]
fn input_claim_codex_keeps_the_launch_decision_across_the_readiness_wait() {
    use super::super::test_support::{LaunchDecisionFixture, launch_session};
    use crate::native::session::{SessionState, update_status};
    let root = tempfile::tempdir().unwrap();
    let directory = launch_session(root.path(), Some("0.163.0"));
    update_status(&directory, SessionState::Working, None, None).unwrap();
    LaunchDecisionFixture::LIFECYCLE_INJECTED.write(&directory);
    let token = turn::current_claim_token(&Reader::open_unchecked(&directory))
        .unwrap()
        .unwrap();
    let start = Instant::now();
    let injected = std::cell::Cell::new(0);
    let surface = serde_json::from_value(
        serde_json::json!({"terminal":"windows-console", "session_id":"surface"}),
    )
    .unwrap();
    let mut delivery = super::super::super::transport_test_context(
        &directory,
        &surface,
        crate::native::delivery::TurnKind::Initial,
    );
    delivery.claim_token = &token;
    let path = directory.join("prompt.txt");
    send_initial_console_with(
        &delivery,
        &path,
        &mut FakeClock::new(start),
        |_| {
            LaunchDecisionFixture::LIFECYCLE_NOT_INJECTED.write(&directory);
            Ok(COMPOSER_ROW.into())
        },
        |_| panic!("the recorded decision selected injected readiness"),
        |use_hooks, claim, prompt| {
            assert!(
                use_hooks,
                "changing the launch record during readiness cannot switch the input route"
            );
            assert_eq!(claim.token, token);
            assert_eq!(claim.directory, directory);
            assert_eq!(prompt, path);
            injected.set(injected.get() + 1);
            Ok(())
        },
    )
    .unwrap();
    assert_eq!(injected.get(), 1);
}

#[cfg(windows)]
#[test]
fn round_one_codex_close_outranks_replacement_at_entry_and_in_readiness() {
    use super::super::test_support::{LaunchDecisionFixture, launch_session};
    use crate::native::session::{CoreRecord, SessionState, Store, update_status};
    use std::cell::Cell;

    for injected in [true, false] {
        for completed in [false, true] {
            for close_during_wait in [false, true] {
                let root = tempfile::tempdir().unwrap();
                let directory = launch_session(root.path(), Some("0.163.0"));
                update_status(&directory, SessionState::Working, None, None).unwrap();
                if injected {
                    LaunchDecisionFixture::LIFECYCLE_INJECTED
                } else {
                    LaunchDecisionFixture::LIFECYCLE_NOT_INJECTED
                }
                .write(&directory);
                let store = Store::open_unchecked(&directory);
                let token = turn::current_claim_token(&store).unwrap().unwrap();
                let close = || {
                    update_status(&directory, SessionState::Closed, None, None).unwrap();
                    if completed {
                        store.record(CoreRecord::TurnClaim).remove().unwrap();
                    }
                };
                if !close_during_wait {
                    close();
                }
                let reads = Cell::new(0);
                let trusts = Cell::new(0);
                let start = Instant::now();
                let surface = serde_json::from_value(
                    serde_json::json!({"terminal":"windows-console", "session_id":"surface"}),
                )
                .unwrap();
                let mut delivery = super::super::super::transport_test_context(
                    &directory,
                    &surface,
                    crate::native::delivery::TurnKind::Initial,
                );
                delivery.claim_token = &token;
                let error = send_initial_console_with(
                    &delivery,
                    &directory.join("prompt.txt"),
                    &mut FakeClock::new(start),
                    |_| {
                        reads.set(reads.get() + 1);
                        close();
                        Ok(COMPOSER_ROW.into())
                    },
                    |_| {
                        trusts.set(trusts.get() + 1);
                        close();
                        Ok(())
                    },
                    |_, _, _| panic!("Close reached input"),
                )
                .unwrap_err();
                assert_eq!(reads.get(), usize::from(close_during_wait && injected));
                assert_eq!(trusts.get(), usize::from(close_during_wait && !injected));
                let gate = if injected {
                    "the Codex composer"
                } else {
                    "workspace trust"
                };
                assert!(!error.delivery_may_have_occurred());
                assert_eq!(
                    error.error().to_string(),
                    format!(
                        "the session is closed and no longer waits for {gate}; no initial console input was sent"
                    )
                );
            }
        }
    }
}

#[cfg(windows)]
#[test]
fn round_two_codex_legacy_send_preserves_the_delivery_claim_through_the_helper() {
    crate::native::console_control::verify_provider_console_send(
        "native::provider::codex::launch::tests::round_two_codex_legacy_send_preserves_the_delivery_claim_through_the_helper",
        FirstPartyCli::Codex,
        crate::native::console_control::ConsoleClaimRace::AfterCodexReadiness { injected: false },
        send_initial_prompt,
    );
}

#[test]
fn round_two_codex_close_facts_are_independently_diagnostic() {
    use crate::native::session::{CoreRecord, SessionState, Store, update_status};
    for tombstone in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let directory = super::super::test_support::launch_session(root.path(), Some("0.163.0"));
        let store = Store::open_unchecked(&directory);
        update_status(&directory, SessionState::Working, None, None).unwrap();
        let token = turn::current_claim_token(&store).unwrap().unwrap();
        let mut closed = store.status().unwrap();
        closed.state = SessionState::Closed;
        if tombstone {
            store.write_closed(&closed).unwrap();
        } else {
            store
                .record(CoreRecord::Status)
                .write_json(&closed)
                .unwrap();
        }
        store.record(CoreRecord::TurnClaim).remove().unwrap();
        for injected in [false, true] {
            let error = check_readiness_claim(
                InputClaim {
                    directory: &directory,
                    token: &token,
                },
                injected,
            )
            .unwrap_err();
            assert!(
                error
                    .to_string()
                    .starts_with("the session is closed and no longer waits")
            );
        }
    }
}

#[test]
fn round_two_codex_composer_checks_claim_on_both_sides_of_screen_read() {
    use crate::native::session::{CoreRecord, Store, update_status};
    for retire_in_read in [false, true] {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::open_unchecked(directory.path());
        update_status(directory.path(), SessionState::Working, None, None).unwrap();
        let record = store.record(CoreRecord::TurnClaim);
        record.write_private(b"1-2-3").unwrap();
        if !retire_in_read {
            record.remove().unwrap();
        }
        let start = Instant::now();
        let mut clock = FakeClock::new(start);
        let mut reads = 0;
        let result = super::initial_readiness_with(
            InputClaim {
                directory: directory.path(),
                token: "1-2-3",
            },
            true,
            start + Duration::from_secs(2),
            &mut clock,
            &mut || {
                reads += 1;
                assert!(retire_in_read, "read the composer after Claim retirement");
                record.remove().unwrap();
                Ok(String::new())
            },
            || panic!("injected route must use the composer"),
        );
        assert_eq!(result.unwrap_err().to_string(), "Codex claim changed");
        assert_eq!(reads, usize::from(retire_in_read));
        assert_eq!(
            clock.slept,
            Duration::ZERO,
            "kept waiting after Claim retirement"
        );
    }
}

#[cfg(windows)]
#[test]
fn round_two_codex_injected_send_preserves_the_delivery_claim_through_the_helper() {
    crate::native::console_control::verify_provider_console_send(
        "native::provider::codex::launch::tests::round_two_codex_injected_send_preserves_the_delivery_claim_through_the_helper",
        FirstPartyCli::Codex,
        crate::native::console_control::ConsoleClaimRace::AtHelper,
        send_injected_with_framed_prompt,
    );
}

#[test]
fn round_two_codex_legacy_trust_checks_the_claim_before_evidence() {
    use crate::native::session::{CoreRecord, Store, update_status};
    let root = tempfile::tempdir().unwrap();
    let directory = super::super::test_support::launch_session(root.path(), None);
    crate::native::session::test_support::write_test_manifest(&directory, "codex");
    let store = Store::open_unchecked(&directory);
    update_status(&directory, SessionState::Working, None, None).unwrap();
    let record = store.record(CoreRecord::TurnClaim);
    record.remove().unwrap();
    record.write_private(b"9-8-7").unwrap();
    let env = crate::native::consent::Environment {
        home: Some(root.path().into()),
        userprofile: Some(root.path().into()),
        codex_home: Some(root.path().into()),
        ..Default::default()
    };
    let error = wait_for_legacy_trust(
        InputClaim {
            directory: &directory,
            token: "1-2-3",
        },
        Instant::now() + Duration::from_secs(2),
        &env,
        &mut || panic!("readiness evidence was consulted after replacement"),
    )
    .unwrap_err();
    assert_eq!(error.to_string(), "Codex claim changed");
}

#[cfg(windows)]
#[test]
fn round_three_codex_withholds_current_claim_at_legacy_readiness_deadline() {
    use super::super::test_support::{LaunchDecisionFixture, launch_session};
    use crate::native::session::update_status;
    let root = tempfile::tempdir().unwrap();
    let directory = launch_session(root.path(), None);
    update_status(&directory, SessionState::Working, None, None).unwrap();
    LaunchDecisionFixture::LIFECYCLE_NOT_INJECTED.write(&directory);
    let token = turn::current_claim_token(&Reader::open_unchecked(&directory))
        .unwrap()
        .unwrap();
    let surface = serde_json::from_value(
        serde_json::json!({"terminal":"windows-console","session_id":"surface"}),
    )
    .unwrap();
    let mut delivery = super::super::super::transport_test_context(
        &directory,
        &surface,
        crate::native::delivery::TurnKind::Initial,
    );
    delivery.claim_token = &token;
    let mut clock = FakeClock::new(Instant::now());
    let now = clock.shared();
    let result = send_initial_console_with(
        &delivery,
        &directory.join("unused"),
        &mut clock,
        |_| panic!("the legacy trust effect supplies readiness"),
        |claim| {
            assert_eq!(claim.token, token);
            now.set(delivery.deadline);
            Ok(())
        },
        |_, _, _| panic!("expired Codex input reached the sender"),
    );
    let failure = result.unwrap_err();
    assert!(!failure.delivery_may_have_occurred());
    assert_eq!(
        failure.error().to_string(),
        "delivery refused: the input deadline expired"
    );
}

#[cfg(windows)]
#[test]
fn round_three_codex_injected_writer_uses_original_claim_after_readiness() {
    crate::native::console_control::verify_provider_console_send(
        "native::provider::codex::launch::tests::round_three_codex_injected_writer_uses_original_claim_after_readiness",
        FirstPartyCli::Codex,
        crate::native::console_control::ConsoleClaimRace::AfterCodexReadiness { injected: true },
        send_injected_with_framed_prompt,
    );
}

// A successor installed after the injected paste's last Claim check, right before the body's
// text helper, meets the Claim that Delivery holds at the helper: none of the body is written.
#[cfg(windows)]
#[test]
fn codex_injected_body_text_carries_the_delivery_claim_past_the_last_check() {
    crate::native::console_control::verify_provider_console_send(
        "native::provider::codex::launch::tests::codex_injected_body_text_carries_the_delivery_claim_past_the_last_check",
        FirstPartyCli::Codex,
        crate::native::console_control::ConsoleClaimRace::AfterPasteClaimCheck {
            call: 1,
            frame: framed_composer,
        },
        send_injected_with_framed_prompt,
    );
}

// The same for the guarded Return after body and tail were written: the Return is withheld.
#[cfg(windows)]
#[test]
fn codex_injected_return_carries_the_delivery_claim_past_the_last_check() {
    crate::native::console_control::verify_provider_console_send(
        "native::provider::codex::launch::tests::codex_injected_return_carries_the_delivery_claim_past_the_last_check",
        FirstPartyCli::Codex,
        crate::native::console_control::ConsoleClaimRace::AfterPasteClaimCheck {
            call: 3,
            frame: framed_composer,
        },
        send_injected_with_framed_prompt,
    );
}

#[cfg(windows)]
fn framed_prompt(token: &str) -> String {
    format!("body\n<!-- agent-bridge-codex-turn:{token} -->")
}

// The Codex composer showing the whole framed prompt.
#[cfg(windows)]
fn framed_composer(token: &str) -> String {
    format!(
        "› {}\n\n  100% context left\n",
        framed_prompt(token).replace('\n', "\n  ")
    )
}

#[cfg(windows)]
fn send_injected_with_framed_prompt(
    turn: &TurnContext<'_>,
    path: &Path,
) -> terminal::TerminalSendResult {
    super::super::test_support::LaunchDecisionFixture::LIFECYCLE_INJECTED.write(turn.directory);
    std::fs::write(path, framed_prompt(turn.claim_token)).unwrap();
    send_initial_prompt(turn, path)
}

#[cfg(windows)]
#[test]
fn round_three_codex_composer_wait_uses_original_deadline() {
    use super::super::test_support::{LaunchDecisionFixture, launch_session};
    use crate::native::session::update_status;
    let root = tempfile::tempdir().unwrap();
    let directory = launch_session(root.path(), Some("0.163.0"));
    update_status(&directory, SessionState::Working, None, None).unwrap();
    LaunchDecisionFixture::LIFECYCLE_INJECTED.write(&directory);
    let token = turn::current_claim_token(&Reader::open_unchecked(&directory))
        .unwrap()
        .unwrap();
    let surface = serde_json::from_value(
        serde_json::json!({"terminal":"windows-console","session_id":"surface"}),
    )
    .unwrap();
    let mut delivery = super::super::super::transport_test_context(
        &directory,
        &surface,
        crate::native::delivery::TurnKind::Initial,
    );
    let start = Instant::now();
    delivery.claim_token = &token;
    delivery.deadline = start + Duration::from_secs(1);
    let mut clock = FakeClock::new(start);
    let now = clock.shared();
    let result = send_initial_console_with(
        &delivery,
        &directory.join("unused"),
        &mut clock,
        |_| {
            assert!(
                now.get() < delivery.deadline,
                "composer read after the original deadline"
            );
            Ok(String::new())
        },
        |_| panic!("injected route must use the composer"),
        |_, _, _| panic!("empty composer evidence never arrived"),
    );
    let error = result.unwrap_err();
    assert!(!error.delivery_may_have_occurred());
    assert!(
        error
            .error()
            .to_string()
            .contains("readiness was not observed")
    );
    assert_eq!(now.get(), delivery.deadline);
}

#[test]
fn round_three_codex_legacy_trust_does_not_extend_the_deadline() {
    use crate::native::session::update_status;
    let root = tempfile::tempdir().unwrap();
    let directory = super::super::test_support::launch_session(root.path(), None);
    crate::native::session::test_support::write_test_manifest(&directory, "codex");
    update_status(&directory, SessionState::Working, None, None).unwrap();
    let token = turn::current_claim_token(&Reader::open_unchecked(&directory))
        .unwrap()
        .unwrap();
    let env = crate::native::consent::Environment {
        home: Some(root.path().into()),
        userprofile: Some(root.path().into()),
        codex_home: Some(root.path().into()),
        ..Default::default()
    };
    let mut calls = 0;
    let error = wait_for_legacy_trust(
        InputClaim {
            directory: &directory,
            token: &token,
        },
        Instant::now(),
        &env,
        &mut || {
            calls += 1;
            assert_eq!(calls, 1, "trust polled again after the caller's deadline");
            false
        },
    )
    .unwrap_err();
    assert_eq!(calls, 1);
    assert!(
        error
            .to_string()
            .starts_with("workspace trust is not verified")
    );
}
