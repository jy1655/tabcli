use super::super::query;
use super::super::session::{CoreRecord, Store, hold, requests, update_status};
use super::test_support::*;
use super::*;
use agent_bridge::FirstPartyCli;
use std::fs;
#[test]
fn initial_sent_settles_claim_and_removes_initial_prompt_record() {
    let f = Fixture::new();
    let claim = f.claim(true);
    let d = deliver_with(
        claim,
        Turn::Initial {
            gate: &mut |_| Ok(()),
        },
        f.context(),
        &f.fake,
        &f.checks,
    )
    .unwrap();
    assert_eq!(d.correlation_id.as_deref(), Some("correlation"));
    assert!(!f.store.record(CoreRecord::InitialPrompt).path().exists());
    assert!(turn::current_claim_token(&f.store).unwrap().is_some());
    assert_eq!(f.store.status().unwrap().state, SessionState::Working);
}
#[test]
fn follow_up_sent_keeps_no_initial_prompt_and_status_working() {
    let f = Fixture::new();
    f.follow(f.claim(false)).unwrap();
    assert_eq!(f.store.status().unwrap().state, SessionState::Working);
    assert!(!f.store.record(CoreRecord::InitialPrompt).path().exists());
    assert!(turn::current_claim_token(&f.store).unwrap().is_some());
}
#[test]
fn not_sent_rolls_back_claim_with_reason_and_cancels_prepared() {
    let mut f = Fixture::new();
    f.fake.result = "not sent";
    let claim = f.claim(false);
    let token = claim.token().to_owned();
    assert!(f.follow(claim).is_err());
    assert_eq!(f.store.status().unwrap().state, SessionState::Ready);
    assert_eq!(
        f.store.status().unwrap().error.as_deref(),
        Some("send cause")
    );
    assert!(turn::current_claim_token(&f.store).unwrap().is_none());
    assert_eq!(f.calls().last(), Some(&"discard some"));
    // Changed deliberately: the adapter's NotSent is settled as the receipt's failed event
    // by shared settlement; the adapter itself still only returns `Outcome::NotSent`.
    assert_refused_request(&f.store, &token, "send cause");
}

/// The refusal is settled in shared delivery settlement, with the refusal text and
/// `delivery_not_sent` provenance; no adapter writes it.
fn assert_refused_request(store: &Store, claim_token: &str, error: &str) {
    let receipt = requests::for_claim(store, claim_token).unwrap().unwrap();
    let event = store.event_strict(&receipt.event_file).unwrap();
    assert_eq!(event.error.as_deref(), Some(error));
    assert_eq!(
        event.provenance.as_deref(),
        Some(turn::DELIVERY_NOT_SENT_PROVENANCE)
    );
    assert_eq!(store.events().unwrap().len(), 1);
    let result = query::request_result(store, &receipt.request_id).unwrap();
    assert_eq!(result["request_state"], "failed");
    assert_eq!(result["error"], error);
}

#[test]
fn initial_not_sent_fails_the_session_and_records_the_refusal() {
    let mut f = Fixture::new();
    f.fake.result = "not sent";
    let claim = f.claim(true);
    let token = claim.token().to_owned();
    let error = deliver_with(
        claim,
        Turn::Initial {
            gate: &mut |_| Ok(()),
        },
        f.context(),
        &f.fake,
        &f.checks,
    )
    .unwrap_err();
    assert_eq!(format!("{error:#}"), "send cause");
    assert_eq!(f.store.status().unwrap().state, SessionState::Failed);
    assert_eq!(
        f.store.status().unwrap().error.as_deref(),
        Some("send cause")
    );
    assert!(turn::current_claim_token(&f.store).unwrap().is_none());
    assert_refused_request(&f.store, &token, "send cause");
}
#[test]
fn uncertain_keeps_claim_working_with_error_and_never_cancels() {
    let mut f = Fixture::new();
    f.fake.result = "uncertain";
    assert!(f.follow(f.claim(false)).is_err());
    assert_eq!(f.store.status().unwrap().state, SessionState::Working);
    assert_eq!(
        f.store.status().unwrap().error.as_deref(),
        Some("send cause")
    );
    assert!(turn::current_claim_token(&f.store).unwrap().is_some());
    assert!(!f.calls().iter().any(|s| s.starts_with("discard")));
}
#[test]
fn prepare_failure_is_not_sent_without_working_write() {
    let mut f = Fixture::new();
    f.fake.prepare_fails = true;
    let claim = f.claim(false);
    let token = claim.token().to_owned();
    let generation = f.store.status().unwrap().generation;
    assert!(f.follow(claim).is_err());
    assert_eq!(f.store.status().unwrap().generation, generation + 1);
    assert_eq!(f.calls(), ["prepare", "discard none"]);
    // Changed deliberately: a refusal before `begin_delivery` is recorded as well, with
    // the one status write that publishes the rollback.
    assert_refused_request(&f.store, &token, "prepare cause");
}
#[test]
fn ownership_failure_precedes_begin_delivery_for_surface_transport() {
    let mut f = Fixture::new();
    f.checks.fail = "ownership";
    let claim = f.claim(false);
    let generation = f.store.status().unwrap().generation;
    assert!(f.follow(claim).is_err());
    assert_eq!(f.store.status().unwrap().generation, generation + 1);
    assert_eq!(f.calls(), ["prepare", "ownership", "discard some"]);
}
#[test]
fn budget_failure_names_transport_and_is_not_sent() {
    let mut f = Fixture::new();
    f.checks.fail = "budget";
    let e = f.follow(f.claim(false)).unwrap_err();
    assert_eq!(
        format!("{e:#}"),
        "provider follow-up transport fake cannot start inside its remaining total timeout: budget cause"
    );
    assert!(turn::current_claim_token(&f.store).unwrap().is_none());
    // The recorded error is the bare cause: context is added only after settlement.
    let receipt = &requests::list(&f.store).unwrap().receipts[0];
    assert_eq!(
        f.store
            .event_strict(&receipt.event_file)
            .unwrap()
            .error
            .as_deref(),
        Some("budget cause")
    );
}
#[test]
fn begin_delivery_refused_when_claim_replaced_cancels_prepared() {
    let f = Fixture::new();
    let claim = f.claim(false);
    let dir = f.store.directory().to_owned();
    *f.checks.before_begin.borrow_mut() = Some(Box::new(move || {
        let record = Store::open_unchecked(&dir).record(CoreRecord::TurnClaim);
        record.remove().unwrap();
        record.write_private(b"replacement").unwrap();
    }));
    let e = f.follow(claim).unwrap_err();
    assert_eq!(
        format!("{e:#}"),
        "delivery refused: this turn no longer holds the session claim"
    );
    assert_eq!(
        turn::current_claim_token(&f.store).unwrap().as_deref(),
        Some("replacement")
    );
    assert_eq!(f.calls().last(), Some(&"discard some"));
}
#[test]
fn begin_delivery_refused_when_session_closed() {
    let f = Fixture::new();
    let claim = f.claim(false);
    let dir = f.store.directory().to_owned();
    *f.checks.before_begin.borrow_mut() = Some(Box::new(move || {
        update_status(&dir, SessionState::Closed, None, None).unwrap();
    }));
    let e = f.follow(claim).unwrap_err();
    assert!(e.to_string().starts_with("delivery refused:"));
    assert_eq!(f.store.status().unwrap().state, SessionState::Closed);
}
#[test]
fn follow_up_begin_delivery_refused_under_hold() {
    let f = Fixture::new();
    let claim = f.claim(false);
    let dir = f.store.directory().to_owned();
    *f.checks.before_begin.borrow_mut() = Some(Box::new(move || {
        hold::change(&Store::open_unchecked(&dir), false).unwrap();
    }));
    let e = f.follow(claim).unwrap_err();
    assert!(e.to_string().contains("is held"));
    assert!(!f.calls().contains(&"send"));
}
#[test]
fn late_not_sent_after_next_claim_leaves_next_turn_untouched() {
    let mut f = Fixture::new();
    f.fake.result = "not sent";
    let claim = f.claim(false);
    let token = claim.token().to_owned();
    let dir = f.store.directory().to_owned();
    *f.fake.on_send.borrow_mut() = Some(Box::new(move || {
        let store = Store::open_unchecked(&dir);
        turn::Report::for_claim(&store, FirstPartyCli::Pi, Some(&token))
            .complete("done", None, None)
            .unwrap();
        turn::claim_ready(&store, "session-test", &[])
            .unwrap()
            .0
            .retain();
    }));
    assert!(f.follow(claim).is_err());
    assert_eq!(f.store.status().unwrap().state, SessionState::Claimed);
    assert!(f.store.status().unwrap().error.is_none());
}
#[test]
fn gates_run_after_launch_then_before_delivery_in_canonical_order() {
    let f = Fixture::new();
    let claim = f.claim(true);
    let calls = f.fake.calls.clone();
    let mut gate = |g| {
        calls.borrow_mut().push(match g {
            Gate::AfterLaunch => "after launch",
            Gate::BeforeDelivery => "before delivery",
        });
        Ok(())
    };
    deliver_with(
        claim,
        Turn::Initial { gate: &mut gate },
        f.context(),
        &f.fake,
        &f.checks,
    )
    .unwrap();
    assert_eq!(
        f.calls(),
        [
            "ready",
            "after launch",
            "prepare",
            "ownership",
            "remaining",
            "budget",
            "before delivery",
            "send"
        ]
    );
}
#[test]
fn launch_argument_settles_sent_without_waiting_or_sending() {
    let f = Fixture::new();
    let claim = f.claim(true);
    f.store
        .record(CoreRecord::InitialPrompt)
        .remove_raw()
        .unwrap();
    deliver_with(
        claim,
        Turn::Initial {
            gate: &mut |_| panic!("gate"),
        },
        f.context(),
        &LAUNCH_ARGUMENT,
        &f.checks,
    )
    .unwrap();
    assert!(f.calls().is_empty());
    assert!(turn::current_claim_token(&f.store).unwrap().is_some());
}
#[test]
fn surface_steps_skipped_for_non_surface_transport() {
    let mut f = Fixture::new();
    f.fake.surface = false;
    f.follow(f.claim(false)).unwrap();
    assert_eq!(f.calls(), ["prepare", "remaining", "send"]);
}
#[test]
fn follow_up_wording_is_byte_identical_to_0_4_3() {
    for surface in [false, true] {
        for result in ["not sent", "uncertain"] {
            let mut f = Fixture::new();
            f.fake.surface = surface;
            f.fake.result = result;
            let e = f.follow(f.claim(false)).unwrap_err();
            let expected = if surface {
                "provider follow-up transport fake failed: failed to type into visible Windows Console session session-test: send cause"
            } else if result == "uncertain" {
                "provider follow-up transport fake could not confirm delivery; the turn remains claimed until the target reports completion or the session is explicitly closed: send cause"
            } else {
                "provider follow-up transport fake failed: send cause"
            };
            assert_eq!(format!("{e:#}"), expected);
            assert_eq!(
                f.store.status().unwrap().error.as_deref(),
                Some("send cause")
            );
        }
    }
}

#[test]
fn only_an_uncertain_settlement_marks_its_own_context_and_initial_text_is_left_to_the_hook() {
    use crate::native::failure_kind::{FailureKind, classify};
    for surface in [false, true] {
        for result in ["not sent", "uncertain"] {
            let mut f = Fixture::new();
            f.fake.surface = surface;
            f.fake.result = result;
            let uncertain = result == "uncertain";
            let undelivered = deliver(
                f.claim(false),
                Turn::FollowUp { prompt: "prompt" },
                f.context(),
                &f.fake,
                &f.checks,
            )
            .unwrap_err();
            assert_eq!(undelivered.uncertain, uncertain, "{surface} {result}");
            assert_eq!(
                classify(&undelivered.error),
                uncertain.then_some(FailureKind::DeliveryUncertain),
                "{surface} {result}"
            );
            // One send, the claim kept only when uncertain, and the cause persisted as before.
            assert_eq!(f.calls().iter().filter(|call| **call == "send").count(), 1);
            assert_eq!(
                turn::current_claim_token(&f.store).unwrap().is_some(),
                uncertain
            );
            assert_eq!(
                f.store.status().unwrap().error.as_deref(),
                Some("send cause")
            );

            let mut f = Fixture::new();
            f.fake.surface = surface;
            f.fake.result = result;
            let mut gate = |_| Ok(());
            let undelivered = deliver(
                f.claim(true),
                Turn::Initial { gate: &mut gate },
                f.context(),
                &f.fake,
                &f.checks,
            )
            .unwrap_err();
            assert_eq!(
                undelivered.uncertain, uncertain,
                "initial {surface} {result}"
            );
            assert_eq!(format!("{:#}", undelivered.error), "send cause");
            assert_eq!(classify(&undelivered.error), None);
        }
    }
    // An exhausted budget is not sent; its class comes from the real remaining-time leaf.
    let mut f = Fixture::new();
    f.checks.fail = "timeout";
    let undelivered = deliver(
        f.claim(false),
        Turn::FollowUp { prompt: "prompt" },
        f.context(),
        &f.fake,
        &f.checks,
    )
    .unwrap_err();
    assert!(!undelivered.uncertain);
    assert_eq!(
        format!("{:#}", undelivered.error),
        "provider follow-up transport fake exhausted its total timeout before delivery: timed out after 30 seconds"
    );
    assert_eq!(classify(&undelivered.error), Some(FailureKind::TimedOut));
    assert!(!f.calls().contains(&"send"));
}

#[test]
fn remaining_time_expiry_keeps_its_text_and_is_typed() {
    let error = remaining_turn_timeout(Instant::now(), Duration::from_secs(30)).unwrap_err();
    assert_eq!(format!("{error:#}"), "timed out after 30 seconds");
    assert_eq!(format!("{error:#?}"), "timed out after 30 seconds");
    assert_eq!(
        crate::native::failure_kind::classify(&error),
        Some(crate::native::failure_kind::FailureKind::TimedOut)
    );
}

#[test]
fn initial_prompt_delay_must_fit_inside_the_original_ask_budget() {
    // Reach the delay-fit check with budget remaining; the 12-second delay
    // still cannot fit, and this check does not sleep.
    let deadline = Instant::now() + Duration::from_secs(10);
    let error = initial_prompt_delay_within_budget(
        deadline,
        Duration::from_secs(12),
        Duration::from_secs(1),
    )
    .unwrap_err();
    assert!(format!("{error:#}").contains("initial prompt readiness delay"));

    let deadline = Instant::now() + Duration::from_secs(1);
    assert_eq!(
        initial_prompt_delay_within_budget(
            deadline,
            Duration::from_millis(10),
            Duration::from_secs(1),
        )
        .unwrap(),
        Duration::from_millis(10)
    );
}
#[test]
fn preparation_and_preflight_errors_preserve_chains_reasons_and_generations() {
    for initial in [false, true] {
        for surface in [false, true] {
            for failure in ["prepare", "ownership", "timeout", "budget"] {
                if !surface && matches!(failure, "ownership" | "budget") {
                    continue;
                }
                let mut f = Fixture::new();
                f.fake.surface = surface;
                f.fake.prepare_fails = failure == "prepare";
                f.checks.fail = failure;
                let claim = f.claim(initial);
                let generation = f.store.status().unwrap().generation;
                let result = if initial {
                    deliver_with(
                        claim,
                        Turn::Initial {
                            gate: &mut |_| Ok(()),
                        },
                        f.context(),
                        &f.fake,
                        &f.checks,
                    )
                } else {
                    f.follow(claim)
                };
                let cause = match failure {
                    "prepare" => "prepare cause",
                    "ownership" => "ownership cause",
                    "timeout" => "timed out after 30 seconds",
                    _ => "budget cause",
                };
                let expected = if initial || !surface {
                    cause.to_owned()
                } else {
                    match failure {
                        "prepare" | "ownership" => format!(
                            "provider follow-up transport fake failed: failed to prepare input for visible Windows Console session session-test: {cause}"
                        ),
                        "timeout" => format!(
                            "provider follow-up transport fake exhausted its total timeout before delivery: {cause}"
                        ),
                        _ => format!(
                            "provider follow-up transport fake cannot start inside its remaining total timeout: {cause}"
                        ),
                    }
                };
                assert_eq!(
                    format!("{:#}", result.unwrap_err()),
                    expected,
                    "{initial} {surface} {failure}"
                );
                let status = f.store.status().unwrap();
                assert_eq!(status.error.as_deref(), Some(cause));
                assert_eq!(status.generation, generation + 1);
                assert_eq!(
                    status.state,
                    if initial {
                        SessionState::Failed
                    } else {
                        SessionState::Ready
                    }
                );
                assert!(turn::current_claim_token(&f.store).unwrap().is_none());
                assert_eq!(
                    f.store.record(CoreRecord::InitialPrompt).path().exists(),
                    initial
                );
                assert!(!f.calls().contains(&"send"));
                assert_eq!(
                    f.calls().last(),
                    Some(&if failure == "prepare" {
                        "discard none"
                    } else {
                        "discard some"
                    })
                );
            }
        }
    }
}

#[test]
fn initial_send_failures_keep_prompt_and_preserve_the_transport_reason() {
    for surface in [false, true] {
        for result in ["not sent", "uncertain"] {
            let mut f = Fixture::new();
            f.fake.surface = surface;
            f.fake.result = result;
            let claim = f.claim(true);
            let generation = f.store.status().unwrap().generation;
            let error = deliver_with(
                claim,
                Turn::Initial {
                    gate: &mut |_| Ok(()),
                },
                f.context(),
                &f.fake,
                &f.checks,
            )
            .unwrap_err();
            assert_eq!(format!("{error:#}"), "send cause");
            assert_eq!(
                f.store.status().unwrap().error.as_deref(),
                Some("send cause")
            );
            assert_eq!(f.store.status().unwrap().generation, generation + 2);
            assert!(f.store.record(CoreRecord::InitialPrompt).path().is_file());
            assert_eq!(
                turn::current_claim_token(&f.store).unwrap().is_some(),
                result == "uncertain"
            );
        }
    }
}

#[test]
fn sent_initial_cleanup_failure_is_diagnostic_and_never_rolls_back() {
    let f = Fixture::new();
    let claim = f.claim(true);
    let dir = f.store.directory().to_owned();
    *f.fake.on_send.borrow_mut() = Some(Box::new(move || {
        Store::open_unchecked(&dir)
            .record(CoreRecord::InitialPrompt)
            .remove_raw()
            .unwrap();
    }));
    let error = deliver_with(
        claim,
        Turn::Initial {
            gate: &mut |_| Ok(()),
        },
        f.context(),
        &f.fake,
        &f.checks,
    )
    .unwrap_err();
    assert_eq!(
        error.to_string(),
        "failed to remove the delivered initial prompt"
    );
    assert_eq!(
        f.store.status().unwrap().error.as_deref(),
        Some(format!("{error:#}").as_str())
    );
    assert_eq!(f.store.status().unwrap().state, SessionState::Working);
    assert!(turn::current_claim_token(&f.store).unwrap().is_some());
    assert!(!f.calls().iter().any(|call| call.starts_with("discard")));
}

#[test]
fn deadline_and_budget_refusals_precede_a_concurrent_hold() {
    for failure in ["timeout", "budget"] {
        let mut f = Fixture::new();
        f.checks.fail = failure;
        let claim = f.claim(false);
        let dir = f.store.directory().to_owned();
        *f.checks.before_begin.borrow_mut() = Some(Box::new(move || {
            hold::change(&Store::open_unchecked(&dir), false).unwrap();
        }));
        let error = f.follow(claim).unwrap_err();
        assert!(!format!("{error:#}").contains("is held"));
        assert!(hold::read(&f.store).unwrap());
        assert!(!f.calls().contains(&"send"));
    }
}

#[test]
fn launch_gates_preserve_typed_refusal_and_never_send() {
    #[derive(Debug)]
    struct Refused;
    impl std::fmt::Display for Refused {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("typed holder refusal")
        }
    }
    impl std::error::Error for Refused {}
    for rejected in [Gate::AfterLaunch, Gate::BeforeDelivery] {
        let f = Fixture::new();
        let claim = f.claim(true);
        let mut gate = |gate| {
            if gate == rejected {
                Err(anyhow::Error::new(Refused))
            } else {
                Ok(())
            }
        };
        let error = deliver_with(
            claim,
            Turn::Initial { gate: &mut gate },
            f.context(),
            &f.fake,
            &f.checks,
        )
        .unwrap_err();
        assert!(error.downcast_ref::<Refused>().is_some());
        assert!(turn::current_claim_token(&f.store).unwrap().is_none());
        assert!(!f.calls().contains(&"send"));
        assert_eq!(
            f.calls().contains(&"prepare"),
            rejected == Gate::BeforeDelivery
        );
    }
}

#[test]
fn runtime_readiness_keeps_wait_state_and_delay_error_context() {
    let f = Fixture::new();
    let _claim = f.claim(true);
    let mut context = f.context();
    context.deadline = Instant::now();
    let error = RuntimeChecks.ready(&context, Duration::ZERO).unwrap_err();
    assert!(format!("{error:#}").contains("timed out after 30 seconds"));
    let context = f.context();
    let error = RuntimeChecks
        .ready(&context, Duration::from_secs(40))
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        "initial prompt readiness delay of 40 seconds does not fit inside the 30 second ask timeout"
    );
}
#[test]
fn deadline_expiring_during_begin_lock_wait_does_not_add_a_second_preflight() {
    struct BlockingChecks;
    impl Checks for BlockingChecks {
        fn initial_wait(
            &self,
            _: agent_bridge::FirstPartyCli,
        ) -> Option<crate::native::provider::InitialWaitObservation> {
            unreachable!()
        }
        fn screen(&self, _: &DeliveryContext<'_>, _: Instant) -> Result<String> {
            unreachable!()
        }
        fn ready(&self, _: &DeliveryContext<'_>, _: Duration) -> Result<()> {
            unreachable!()
        }
        fn ownership(&self, _: &DeliveryContext<'_>) -> Result<()> {
            Ok(())
        }
        fn remaining(&self, c: &DeliveryContext<'_>) -> Result<Duration> {
            let remaining = RuntimeChecks.remaining(c)?;
            let directory = c.directory.to_owned();
            let deadline = c.deadline;
            let (tx, rx) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                let store = Store::open_unchecked(&directory);
                let lock = store.lock().unwrap();
                tx.send(()).unwrap();
                std::thread::sleep(
                    deadline.saturating_duration_since(Instant::now()) + Duration::from_millis(5),
                );
                drop(lock);
            });
            rx.recv_timeout(Duration::from_secs(5)).unwrap();
            Ok(remaining)
        }
        fn budget(&self, _: &DeliveryContext<'_>, _: usize, _: Duration) -> Result<()> {
            Ok(())
        }
    }
    let f = Fixture::new();
    let claim = f.claim(false);
    let mut context = f.context();
    // Allow preflight to reach RuntimeChecks.remaining on a slow host. The
    // holder above deliberately keeps the begin lock past this one-second budget.
    context.deadline = Instant::now() + Duration::from_secs(1);
    let deadline = context.deadline;
    *f.fake.on_send.borrow_mut() = Some(Box::new(move || assert!(Instant::now() >= deadline)));
    deliver_with(
        claim,
        Turn::FollowUp { prompt: "prompt" },
        context,
        &f.fake,
        &BlockingChecks,
    )
    .unwrap();
    assert!(f.calls().contains(&"send"));
    assert_eq!(f.store.status().unwrap().state, SessionState::Working);
}

#[test]
fn temporary_prompt_lifetime_preserves_initial_and_follow_up_failure_order() {
    for initial in [false, true] {
        for stage in ["ownership", "timeout", "budget", "send"] {
            let mut f = Fixture::new();
            f.checks.fail = stage;
            f.fake.result = "not sent";
            let claim = f.claim(initial);
            let result = if initial {
                deliver_with(
                    claim,
                    Turn::Initial {
                        gate: &mut |_| Ok(()),
                    },
                    f.context(),
                    &f.fake,
                    &f.checks,
                )
            } else {
                f.follow(claim)
            };
            assert!(result.is_err());
            assert_eq!(
                *f.fake.files_at_discard.borrow(),
                vec![!initial && stage != "ownership"]
            );
            assert!(!fs::read_dir(f.store.directory()).unwrap().any(|entry| {
                entry
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .starts_with("pending-prompt-")
            }));
        }
    }
}

#[cfg(any(target_os = "macos", target_os = "linux", windows))]
#[test]
fn copied_tell_admission_never_calls_the_ownership_proof() {
    use crate::native::session::{Store, test_support::copied_owner};
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("session-copy");
    std::fs::create_dir(&dir).unwrap();
    let store = Store::open_unchecked(&dir);
    store.write_owner(&copied_owner("session-copy")).unwrap();
    store
        .write_terminal(
            &terminal::TerminalSession::new(terminal::TerminalKind::Herdr, "surface".into())
                .with_binding(Some("session-copy".into())),
        )
        .unwrap();
    let error = follow_up_surface(
        &store,
        "session-copy",
        Instant::now() + Duration::from_secs(2),
        Duration::from_secs(2),
        |_, _, _, _| panic!("copy ownership proof reached local processes or terminals"),
    )
    .unwrap_err();
    assert_eq!(
        crate::native::failure_kind::classify(&error),
        Some(crate::native::failure_kind::FailureKind::Unsupported)
    );
}

#[test]
fn input_claim_observation_uses_the_exact_record_without_acquiring_the_lifecycle_lock() {
    let f = Fixture::new();
    let claim = f.claim(false);
    let input = InputClaim {
        directory: f.store.directory(),
        token: claim.token(),
    };
    update_status(input.directory, SessionState::Working, None, None).unwrap();
    let lock = f.store.lock().unwrap();
    assert_eq!(input.check().unwrap(), Ok(()));
    assert_eq!(
        InputClaim {
            token: "other",
            ..input
        }
        .check()
        .unwrap(),
        Err(turn::StaleClaim::Changed)
    );

    let mut closed = f.store.status().unwrap();
    closed.state = SessionState::Closed;
    f.store.write_closed(&closed).unwrap();
    assert_eq!(input.check().unwrap(), Err(turn::StaleClaim::Tombstone));
    f.store.record(CoreRecord::Closed).remove().unwrap();
    update_status(input.directory, SessionState::Failed, None, None).unwrap();
    assert_eq!(
        input.check().unwrap(),
        Err(turn::StaleClaim::State(SessionState::Failed))
    );

    let record = f.store.record(CoreRecord::TurnClaim);
    record.remove().unwrap();
    assert_eq!(input.check().unwrap(), Err(turn::StaleClaim::Changed));
    fs::create_dir(record.path()).unwrap();
    assert_eq!(
        input.check().unwrap_err().to_string(),
        "could not verify claim currency before input"
    );
    fs::remove_dir(record.path()).unwrap();
    drop(lock);
    assert!(f.store.try_lock().unwrap().is_some());
}

#[test]
fn round_two_delivery_refuses_at_begin_when_only_close_tombstone_is_visible() {
    let f = Fixture::new();
    let claim = f.claim(false);
    let dir = f.store.directory().to_owned();
    *f.checks.before_begin.borrow_mut() = Some(Box::new(move || {
        let store = Store::open_unchecked(&dir);
        let mut closed = store.status().unwrap();
        assert!(!closed.state.ended());
        closed.state = SessionState::Closed;
        store.write_closed(&closed).unwrap();
    }));
    let error = f.follow(claim).unwrap_err();
    assert_eq!(
        error.to_string(),
        "delivery refused: this turn no longer holds the session claim"
    );
    assert_eq!(f.store.status().unwrap().state, SessionState::Closed);
    assert!(!f.calls().contains(&"send"));
}

#[test]
fn round_two_delivery_forwards_the_original_claim_to_every_transport_step() {
    let mut f = Fixture::new();
    f.fake.result = "not sent";
    let claim = f.claim(false);
    let token = claim.token().to_owned();
    let directory = f.store.directory().to_owned();
    let context = f.context();
    let deadline = context.deadline;
    deliver_with(
        claim,
        Turn::FollowUp {
            prompt: "synthetic request",
        },
        context,
        &f.fake,
        &f.checks,
    )
    .unwrap_err();
    let observed = f.fake.observed_claims.borrow();
    assert_eq!(
        observed.as_slice(),
        &[
            (directory.clone(), token.clone(), deadline),
            (directory.clone(), token.clone(), deadline),
            (directory, token, deadline)
        ]
    );
}
// A completion stopped between its claim release and its journal removal: the event the
// receipt names matches the journal, so the request's own Result released the Claim and
// the uncertain send counts as sent. A journal that the event does not match is no such
// evidence, and the send stays uncertain.
#[test]
fn an_uncertain_send_reads_a_journal_left_after_its_own_result_released_the_claim() {
    for (label, matching) in [("committed", true), ("mismatched", false)] {
        let mut f = Fixture::new();
        f.fake.result = "uncertain";
        let claim = f.claim(false);
        let token = claim.token().to_owned();
        let event_file = claim.receipt().event_file.clone();
        let dir = f.store.directory().to_owned();
        *f.fake.on_send.borrow_mut() = Some(Box::new(move || {
            let store = Store::open_unchecked(&dir);
            turn::Report::for_claim(&store, FirstPartyCli::Pi, Some(&token))
                .complete("done", None, Some("correlation".into()))
                .unwrap();
            let mut pending = turn::PendingTurnCompletion::new(
                &token,
                store.event_strict(&event_file).unwrap(),
                None,
            )
            .unwrap();
            pending.event_file = event_file;
            if !matching {
                pending.event.message = "other".into();
            }
            store.write_completion(&pending).unwrap();
        }));
        let outcome = f.follow(claim);
        assert_eq!(outcome.is_ok(), matching, "{label}");
        assert!(turn::current_claim_token(&f.store).unwrap().is_none());
    }
}
// A send its adapter proved not sent stays not sent, even when a Result for its request was
// published meanwhile (for example a monitor failure): nothing was written for it.
#[test]
fn a_not_sent_send_stays_not_sent_after_its_own_result_was_published() {
    let mut f = Fixture::new();
    f.fake.result = "not sent";
    let claim = f.claim(false);
    let token = claim.token().to_owned();
    let dir = f.store.directory().to_owned();
    *f.fake.on_send.borrow_mut() = Some(Box::new(move || {
        turn::Report::for_claim(
            &Store::open_unchecked(&dir),
            FirstPartyCli::Pi,
            Some(&token),
        )
        .fail("provider exited", None, Some("correlation".into()))
        .unwrap();
    }));
    let error = f.follow(claim).unwrap_err();
    assert_eq!(
        format!("{error:#}"),
        "provider follow-up transport fake failed: failed to type into visible Windows Console session session-test: send cause"
    );
}

/// Puts back the state of a completion that wrote its journal, event and status but has not
/// yet released the claim, and holds the lifecycle lock in another thread for `hold`; with
/// `finish`, that thread then releases the claim and removes the journal as the completion
/// does. Returns once the lock is held.
fn hold_mid_completion(
    dir: &std::path::Path,
    token: &str,
    event_file: &str,
    hold: Duration,
    finish: bool,
) -> std::thread::JoinHandle<()> {
    let store = Store::open_unchecked(dir);
    turn::Report::for_claim(&store, FirstPartyCli::Pi, Some(token))
        .complete("done", None, Some("correlation".into()))
        .unwrap();
    let mut pending =
        turn::PendingTurnCompletion::new(token, store.event_strict(event_file).unwrap(), None)
            .unwrap();
    pending.event_file = event_file.to_owned();
    store.write_completion(&pending).unwrap();
    let claim = store.record(CoreRecord::TurnClaim).path().to_owned();
    fs::write(&claim, token).unwrap();
    let (locked, held) = std::sync::mpsc::channel();
    let dir = dir.to_owned();
    let handle = std::thread::spawn(move || {
        let store = Store::open_unchecked(&dir);
        let lock = store.lock().unwrap();
        locked.send(()).unwrap();
        std::thread::sleep(hold);
        if finish {
            fs::remove_file(&claim).unwrap();
            store.record(CoreRecord::Completion).remove().unwrap();
        }
        drop(lock);
    });
    held.recv().unwrap();
    handle
}

// The evidence is read under the lifecycle lock: a completion that holds the lock while its
// claim is still installed is waited for, and the released claim it leaves is then read.
#[test]
fn the_evidence_is_read_after_a_completion_that_holds_the_lifecycle_lock() {
    let mut f = Fixture::new();
    f.fake.result = "uncertain";
    let claim = f.claim(false);
    let token = claim.token().to_owned();
    let event_file = claim.receipt().event_file.clone();
    let dir = f.store.directory().to_owned();
    let holder = std::rc::Rc::new(std::cell::RefCell::new(None));
    let slot = holder.clone();
    *f.fake.on_send.borrow_mut() = Some(Box::new(move || {
        *slot.borrow_mut() = Some(hold_mid_completion(
            &dir,
            &token,
            &event_file,
            Duration::from_millis(300),
            true,
        ));
    }));
    f.follow(claim).unwrap();
    holder.borrow_mut().take().unwrap().join().unwrap();
}

// A lifecycle lock that is not free before the request's deadline leaves the send uncertain.
#[test]
fn a_lifecycle_lock_held_past_the_deadline_leaves_the_send_uncertain() {
    let mut f = Fixture::new();
    f.fake.result = "uncertain";
    let claim = f.claim(false);
    let token = claim.token().to_owned();
    let event_file = claim.receipt().event_file.clone();
    let dir = f.store.directory().to_owned();
    let holder = std::rc::Rc::new(std::cell::RefCell::new(None));
    let slot = holder.clone();
    *f.fake.on_send.borrow_mut() = Some(Box::new(move || {
        let store = Store::open_unchecked(&dir);
        *slot.borrow_mut() = Some(hold_mid_completion(
            &dir,
            &token,
            &event_file,
            Duration::from_secs(3),
            false,
        ));
        // The published Result alone, with the claim released, while the lock stays held.
        fs::remove_file(store.record(CoreRecord::TurnClaim).path()).unwrap();
        store.record(CoreRecord::Completion).remove().unwrap();
    }));
    let mut context = f.context();
    context.deadline = Instant::now() + Duration::from_millis(500);
    let started = Instant::now();
    let undelivered = deliver(
        claim,
        Turn::FollowUp { prompt: "prompt" },
        context,
        &f.fake,
        &f.checks,
    )
    .unwrap_err();
    // Settlement does not wait for the holder either: the caller is answered near its deadline.
    assert!(
        started.elapsed() < Duration::from_millis(1500),
        "{:?}",
        started.elapsed()
    );
    assert!(undelivered.uncertain);
    let error = undelivered.error;
    assert!(format!("{error:#}").ends_with("send cause"), "{error:#}");
    holder.borrow_mut().take().unwrap().join().unwrap();
}

/// Publishes the request's own Result when the fake sends, releasing its claim.
fn complete_on_send(f: &Fixture, claim: &turn::Claim) {
    let token = claim.token().to_owned();
    let dir = f.store.directory().to_owned();
    *f.fake.on_send.borrow_mut() = Some(Box::new(move || {
        turn::Report::for_claim(
            &Store::open_unchecked(&dir),
            FirstPartyCli::Pi,
            Some(&token),
        )
        .complete("done", None, Some("correlation".into()))
        .unwrap();
    }));
}

/// Takes the lifecycle lock on another thread and keeps it for two seconds.
fn busy_lock(dir: &Path) -> std::thread::JoinHandle<()> {
    let (held, ready) = std::sync::mpsc::channel();
    let store = Store::open_unchecked(dir);
    let holder = std::thread::spawn(move || {
        let _lock = store.lock().unwrap();
        held.send(()).unwrap();
        std::thread::sleep(Duration::from_secs(2));
    });
    ready.recv().unwrap();
    holder
}
fn assert_answered_at_a_300_ms_deadline(started: Instant) {
    let elapsed = started.elapsed();
    assert!(
        elapsed >= Duration::from_millis(300) && elapsed < Duration::from_millis(1500),
        "{elapsed:?}"
    );
}

#[test]
fn a_busy_lock_does_not_delay_an_uncertain_settlement_past_the_deadline() {
    let f = Fixture::new();
    let mut claim = f.claim(false);
    let holder = busy_lock(f.store.directory());
    let started = Instant::now();
    claim
        .settle_delivery(turn::Delivery::Uncertain(
            &anyhow::anyhow!("send cause"),
            started + Duration::from_millis(300),
        ))
        .unwrap();
    assert_answered_at_a_300_ms_deadline(started);
    holder.join().unwrap();
    assert!(turn::current_claim_token(&f.store).unwrap().is_some());
}

#[test]
fn a_busy_lock_does_not_withhold_a_published_result_past_the_deadline() {
    let f = Fixture::new();
    let claim = f.claim(false);
    let event_file = claim.receipt().event_file.clone();
    update_status(f.store.directory(), SessionState::Working, None, None).unwrap();
    turn::Report::for_claim(&f.store, FirstPartyCli::Pi, Some(claim.token()))
        .complete("done", None, Some("correlation".into()))
        .unwrap();
    let holder = busy_lock(f.store.directory());
    let started = Instant::now();
    let event = turn::published_result(&f.store, &event_file, started + Duration::from_millis(300))
        .unwrap();
    assert_answered_at_a_300_ms_deadline(started);
    assert_eq!(event.message, "done");
    holder.join().unwrap();
}

// A request whose deadline has passed takes no lock for the evidence, even a free one: the
// send stays uncertain.
#[test]
fn an_expired_request_does_not_count_its_uncertain_send_as_sent() {
    let mut f = Fixture::new();
    f.fake.result = "uncertain";
    let claim = f.claim(false);
    complete_on_send(&f, &claim);
    let mut context = f.context();
    context.deadline = Instant::now();
    let undelivered = deliver(
        claim,
        Turn::FollowUp { prompt: "prompt" },
        context,
        &f.fake,
        &f.checks,
    )
    .expect_err("an expired request counted its send as sent");
    assert!(undelivered.uncertain);
}

// The evidence is read while this process holds the lifecycle lock.
#[test]
fn the_evidence_is_read_while_the_lifecycle_lock_is_held() {
    let mut f = Fixture::new();
    f.fake.result = "uncertain";
    let claim = f.claim(false);
    complete_on_send(&f, &claim);
    let observed = std::rc::Rc::new(std::cell::Cell::new(None));
    let seen = observed.clone();
    turn::EVIDENCE_HOOK.with_borrow_mut(|hook| {
        *hook = Some(Box::new(move |store: &Store| {
            seen.set(Some(store.try_lock().unwrap().is_none()));
        }))
    });
    f.follow(claim).unwrap();
    assert_eq!(observed.get(), Some(true), "a second lock was taken");
}

// After the deadline, uncertain settlement writes `status.error` only when the lock is free
// at once; a free lock still gets the write and the claim is kept.
#[test]
fn an_expired_uncertain_send_still_records_its_error_when_the_lock_is_free() {
    let mut f = Fixture::new();
    f.fake.result = "uncertain";
    let claim = f.claim(false);
    let mut context = f.context();
    context.deadline = Instant::now();
    let undelivered = deliver(
        claim,
        Turn::FollowUp { prompt: "prompt" },
        context,
        &f.fake,
        &f.checks,
    )
    .unwrap_err();
    assert!(undelivered.uncertain);
    assert_eq!(
        f.store.status().unwrap().error.as_deref(),
        Some("send cause")
    );
    assert!(turn::current_claim_token(&f.store).unwrap().is_some());
}

// A refusal whose not-sent settlement fails returns both causes and keeps the claim.
#[test]
fn a_refusal_whose_settlement_fails_reports_both_and_keeps_the_claim() {
    let f = Fixture::new();
    let claim = f.claim(false);
    let token = claim.token().to_owned();
    hold::change(&f.store, false).unwrap();
    let error = crate::native::session::primitives::with_fault_at(
        "creating a temporary record file",
        || f.follow(claim),
    )
    .unwrap_err();
    let text = format!("{error:#}");
    assert!(text.contains("is held"), "{text}");
    assert!(
        text.contains("the not-sent settlement did not complete"),
        "{text}"
    );
    assert!(
        crate::native::session::primitives::injected_fault(&error),
        "{text}"
    );
    assert!(!f.calls().contains(&"send"));
    assert_eq!(
        turn::current_claim_token(&f.store).unwrap().as_deref(),
        Some(token.as_str())
    );
    assert_eq!(f.store.status().unwrap().state, SessionState::Claimed);
    assert!(f.store.events().unwrap().is_empty());
}
