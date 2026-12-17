use super::*;
use crate::native::query;
use crate::native::reopen::tests::snapshot_directory;
use crate::native::session::close as session_close;
use crate::native::session::names::{TURN_CLAIM_FILE, TURN_COMPLETION_FILE};
use crate::native::session::primitives::{
    injected_fault, injected_sync_failure, lock_turn_claim, read_json, with_fault_at,
    with_fault_budget, with_step_at, with_sync_failure, write_json_atomic, write_private,
};
use crate::native::session::state::{ResidualSurface, update_status_with_residual};
use crate::native::session::test_support::write_test_manifest;
use crate::native::session::turn;
use crate::native::session::{Reader, Store};
use crate::native::terminal;
use std::fs;

// Every fixture carries a manifest: a delivery refusal records an event that names the
// session's provider from it, as the monitor-failure event does.
fn fixture(state: SessionState) -> (tempfile::TempDir, Store) {
    let directory = tempfile::Builder::new()
        .prefix("session-")
        .tempdir()
        .unwrap();
    let store = Store::open_unchecked(directory.path());
    fs::create_dir(store.record(CoreRecord::Events).path()).unwrap();
    write_test_manifest(directory.path(), "codex");
    update_status(store.directory(), state, None, None).unwrap();
    (directory, store)
}

#[test]
fn readiness_wait_expiry_keeps_its_text_and_only_its_own_deadline_is_typed() {
    use crate::native::failure_kind::{FailureKind, classify};
    let (_directory, store) = fixture(SessionState::Launching);
    let error = wait_for_status(
        store.directory(),
        SessionState::AwaitingInitialInput,
        Instant::now(),
        Duration::from_secs(7),
    )
    .unwrap_err();
    assert_eq!(
        format!("{error:#}"),
        format!(
            "timed out after 7 seconds waiting for session state {}",
            SessionState::AwaitingInitialInput
        )
    );
    assert_eq!(classify(&error), Some(FailureKind::TimedOut));
    // A recorded error of an ended session is text from another writer, not this deadline.
    update_status(
        store.directory(),
        SessionState::Failed,
        None,
        Some("provider timed out upstream".to_owned()),
    )
    .unwrap();
    let error = wait_for_status(
        store.directory(),
        SessionState::AwaitingInitialInput,
        Instant::now() + Duration::from_secs(5),
        Duration::from_secs(7),
    )
    .unwrap_err();
    assert_eq!(format!("{error:#}"), "provider timed out upstream");
    assert_eq!(classify(&error), None);
}

fn refusal_event(store: &Store, claim_token: &str, error: &str) -> SessionEvent {
    let receipt = requests::for_claim(store, claim_token).unwrap().unwrap();
    let event = store.event_strict(&receipt.event_file).unwrap();
    assert_eq!(
        event.provenance.as_deref(),
        Some(DELIVERY_NOT_SENT_PROVENANCE)
    );
    assert_eq!(event.provider, "codex");
    assert_eq!(event.message, "");
    assert_eq!(event.error.as_deref(), Some(error));
    assert!(!event.cancelled);
    assert!(event.provider_session_id.is_none());
    assert!(event.turn_id.is_none());
    assert!(event.created_unix_ms.is_some());
    event
}

fn event(message: &str) -> SessionEvent {
    SessionEvent {
        provenance: None,
        cancelled: false,
        provider: "codex".to_owned(),
        message: message.to_owned(),
        error: None,
        provider_session_id: Some("provider-session".to_owned()),
        turn_id: Some("provider-turn".to_owned()),
        created_unix_ms: Some(1),
        usage: None,
        usage_error: None,
    }
}

#[test]
fn journal_comparison_requires_exact_bytes_inside_the_read_limit() {
    let pending = PendingTurnCompletion::new("1-2-3", event("한글 result"), None).unwrap();
    let canonical = serde_json::to_vec_pretty(&pending.event).unwrap();
    let limit = canonical.len() as u64;
    assert_eq!(
        journaled_event_state_of(&pending, &canonical, limit).unwrap(),
        JournaledEventState::Committed
    );
    assert_eq!(
        journaled_event_state_of(&pending, &canonical, limit - 1).unwrap(),
        JournaledEventState::Oversized(limit)
    );
    for bytes in [
        serde_json::to_vec(&pending.event).unwrap(),
        b"\xff".to_vec(),
        Vec::new(),
    ] {
        assert_eq!(
            journaled_event_state_of(&pending, &bytes, limit).unwrap(),
            JournaledEventState::Mismatched
        );
    }
}

// Unchanged with the refusal event: a late NotSent whose claim a completion already won
// records nothing, because the refusal journal is written only for the installed claim.
#[test]
fn delivery_settlement_regression_late_not_sent_preserves_newer_turn() {
    let (_directory, store) = fixture(SessionState::Working);
    let mut old = claim(&store, &[]).unwrap();
    Report::for_claim(&store, FirstPartyCli::Codex, Some(old.token()))
        .complete("already completed", None, None)
        .unwrap();
    let (newer, _) = claim_ready(&store, "session-test", &[]).unwrap();
    let before = fs::read(store.record(CoreRecord::Status).path()).unwrap();
    old.settle_delivery(Delivery::NotSent(&anyhow::anyhow!("late not sent")))
        .unwrap();
    drop(old);
    assert_eq!(
        fs::read(store.record(CoreRecord::Status).path()).unwrap(),
        before
    );
    assert_eq!(
        current_claim_token(&store).unwrap().as_deref(),
        Some(newer.token())
    );
    assert_eq!(store.events().unwrap().len(), 1);
    newer.retain();
}

#[test]
fn delivery_settlement_regression_not_sent_keeps_failure_reason() {
    let (_directory, store) = fixture(SessionState::Ready);
    let (mut claim, _) = claim_ready(&store, "session-test", &[]).unwrap();
    update_status(store.directory(), SessionState::Working, None, None).unwrap();
    let failure = terminal::TerminalSendFailure::not_sent(anyhow::anyhow!("delivery refused"));
    {
        let delivery_error = failure.error();
        let _ = claim.settle_delivery(if failure.delivery_may_have_occurred() {
            turn::Delivery::Uncertain(delivery_error, crate::native::session::turn::far_deadline())
        } else {
            turn::Delivery::NotSent(delivery_error)
        });
    };
    let token = claim.token().to_owned();
    drop(claim);
    let status = store.status().unwrap();
    assert_eq!(status.state, SessionState::Ready);
    assert_eq!(status.error.as_deref(), Some("delivery refused"));
    assert!(current_claim_token(&store).unwrap().is_none());
    // Changed deliberately: a refusal now journals a failed event for the receipt, so the
    // request reads `failed` instead of `unresolved` (reopen gate, PR #260 verifier).
    assert_eq!(store.events().unwrap().len(), 1);
    refusal_event(&store, &token, "delivery refused");
}

#[test]
fn not_sent_follow_up_settles_as_a_failed_request_in_every_reader() {
    let (directory, store) = fixture(SessionState::Ready);
    let id = directory.path().file_name().unwrap().to_str().unwrap();
    let root = directory.path().parent().unwrap();
    let (mut claimed, baseline) = claim_ready(&store, id, &[]).unwrap();
    let token = claimed.token().to_owned();
    let request = claimed.receipt().request_id.clone();
    claimed.begin_delivery().unwrap();
    claimed
        .settle_delivery(Delivery::NotSent(&anyhow::anyhow!(
            "transport refused: nothing was sent"
        )))
        .unwrap();
    drop(claimed);
    let status = store.status().unwrap();
    assert_eq!(status.state, SessionState::Ready);
    assert_eq!(
        status.error.as_deref(),
        Some("transport refused: nothing was sent")
    );
    assert!(current_claim_token(&store).unwrap().is_none());
    assert!(!store.record(CoreRecord::Completion).path().exists());
    let event = refusal_event(&store, &token, "transport refused: nothing was sent");
    // The synchronous follow-up waiter observes the refusal as the turn's failure.
    let waited = turn::wait(
        &store,
        baseline,
        None,
        Some(&token),
        std::time::Instant::now() + Duration::from_secs(5),
        Duration::from_secs(5),
        &mut || None,
    )
    .unwrap_err();
    assert_eq!(format!("{waited:#}"), "transport refused: nothing was sent");
    let result = query::request_result(&store, &request).unwrap();
    assert_eq!(result["request_state"], "failed");
    assert_eq!(result["error"], "transport refused: nothing was sent");
    assert_eq!(result["event_id"], event_file_of(&store, &token));
    assert!(result["provider_session_id"].is_null());
    let waited = query::wait_one(root, id, &request, Duration::from_secs(5)).unwrap();
    assert_eq!(waited["request_state"], "failed");
    assert_eq!(waited["error"], "transport refused: nothing was sent");
    let inspected = query::inspect_value(&store, id).unwrap();
    assert_eq!(inspected["requests"][0]["request_id"], request);
    assert_eq!(inspected["requests"][0]["active"], false);
    assert!(inspected["requests"][0]["bridge_observed_elapsed_ms"].is_number());
    assert_eq!(inspected["turn_claimed"], false);
    assert_eq!(inspected["recorded_events"], 1);
    assert_eq!(inspected["latest_result"]["request_state"], "failed");
    assert_eq!(
        inspected["latest_result"]["error"],
        "transport refused: nothing was sent"
    );
    let timeline = query::timeline_value(&store, id, Some(&request)).unwrap();
    assert_eq!(timeline["requests"][0]["request_state"], "failed");
    assert_eq!(timeline["requests"][0]["delivery"], "refused_not_sent");
    assert_eq!(
        timeline["requests"][0]["error"],
        "transport refused: nothing was sent"
    );
    let entries = timeline["entries"].as_array().unwrap();
    let refusal = entries
        .iter()
        .filter(|e| {
            e["record_state"] == "observed" && e["source"].as_str().unwrap().starts_with("events/")
        })
        .collect::<Vec<_>>();
    assert_eq!(refusal.len(), 1);
    assert_eq!(refusal[0]["stage"], "delivery_refusal");
    assert_eq!(
        refusal[0]["detail"]["provenance"],
        DELIVERY_NOT_SENT_PROVENANCE
    );
    assert_eq!(
        event.error.as_deref(),
        Some("transport refused: nothing was sent")
    );
    // A refusal is not searchable output: search skips error events.
    assert!(event.message.is_empty());
}

fn event_file_of(store: &Store, claim_token: &str) -> String {
    requests::for_claim(store, claim_token)
        .unwrap()
        .unwrap()
        .event_file
}

#[test]
fn not_sent_before_delivery_began_keeps_todays_session_state_and_records_the_event() {
    // Preparation, budget and hold failures refuse before `begin_delivery`: the claim is
    // still `Claimed` (follow-up) or `AwaitingInitialInput` (initial), states a provider
    // completion report would reject.
    for initial in [false, true] {
        let (_directory, store) = fixture(if initial {
            SessionState::AwaitingInitialInput
        } else {
            SessionState::Ready
        });
        let mut claimed = if initial {
            claim(&store, &[]).unwrap()
        } else {
            claim_ready(&store, "session-test", &[]).unwrap().0
        };
        let token = claimed.token().to_owned();
        let request = claimed.receipt().request_id.clone();
        claimed
            .settle_delivery(Delivery::NotSent(&anyhow::anyhow!(
                "refused before delivery"
            )))
            .unwrap();
        drop(claimed);
        let status = store.status().unwrap();
        assert_eq!(
            status.state,
            if initial {
                SessionState::Failed
            } else {
                SessionState::Ready
            }
        );
        assert_eq!(status.error.as_deref(), Some("refused before delivery"));
        assert!(current_claim_token(&store).unwrap().is_none());
        assert_eq!(store.events().unwrap().len(), 1);
        refusal_event(&store, &token, "refused before delivery");
        let result = query::request_result(&store, &request).unwrap();
        assert_eq!(result["request_state"], "failed");
        assert_eq!(result["error"], "refused before delivery");
        assert_eq!(
            result["session_state"],
            if initial { "failed" } else { "ready" }
        );
    }
}

#[test]
fn an_interrupted_refusal_journal_never_releases_the_claim_and_settles_the_same() {
    // Every boundary of the refusal journal: a write that stops before the journal exists
    // leaves the claim installed and nothing recorded; one that stops after it leaves a
    // journal that recovery publishes to the same failed event.
    let mut saw_retained_without_journal = false;
    let mut saw_recoverable_journal = false;
    for budget in 0..=12 {
        let (_directory, store) = fixture(SessionState::Ready);
        let (mut claimed, _) = claim_ready(&store, "session-test", &[]).unwrap();
        let token = claimed.token().to_owned();
        claimed.begin_delivery().unwrap();
        let settled = with_fault_budget(budget, || {
            claimed.settle_delivery(Delivery::NotSent(&anyhow::anyhow!("refused")))
        });
        drop(claimed);
        if let Err(error) = &settled {
            assert!(injected_fault(error), "{error:#}");
            assert_eq!(
                current_claim_token(&store).unwrap().as_deref(),
                Some(token.as_str()),
                "budget {budget}"
            );
            if store.record(CoreRecord::Completion).path().exists() {
                saw_recoverable_journal = true;
            } else {
                saw_retained_without_journal = true;
                assert!(store.events().unwrap().is_empty(), "budget {budget}");
                assert_eq!(store.status().unwrap().state, SessionState::Working);
                continue;
            }
        }
        store.converge().unwrap();
        assert!(
            current_claim_token(&store).unwrap().is_none(),
            "budget {budget}"
        );
        assert!(!store.record(CoreRecord::Completion).path().exists());
        assert_eq!(store.events().unwrap().len(), 1, "budget {budget}");
        refusal_event(&store, &token, "refused");
        let status = store.status().unwrap();
        assert_eq!(status.state, SessionState::Ready);
        assert_eq!(status.error.as_deref(), Some("refused"));
    }
    assert!(saw_retained_without_journal);
    assert!(saw_recoverable_journal);
}

#[test]
fn report_complete_publishes_once_and_releases_exclusive_ownership() {
    let (_directory, store) = fixture(SessionState::Working);
    let claimed = claim(&store, &[]).unwrap();
    assert!(claim(&store, &[]).is_err());
    assert!(!published(&store, Some(claimed.token())).unwrap());
    let request_id = claimed.receipt().request_id.clone();
    let event_name = claimed.receipt().event_file.clone();
    Report::for_claim(&store, FirstPartyCli::Codex, Some(claimed.token()))
        .complete("completed", None, None)
        .unwrap();
    assert!(published(&store, Some(claimed.token())).unwrap());
    assert!(current_claim_token(&store).unwrap().is_none());
    assert_eq!(store.status().unwrap().state, SessionState::Ready);
    assert_eq!(store.events().unwrap().len(), 1);
    let completed = store.event_strict(&event_name).unwrap();
    assert_eq!(completed.message, "completed");
    assert!(completed.error.is_none());
    assert!(completed.created_unix_ms.is_some());
    assert_eq!(
        requests::list(&store).unwrap().receipts[0].request_id,
        request_id
    );
    // Repeating the provider completion cannot publish twice.
    Report::for_claim(&store, FirstPartyCli::Codex, Some(claimed.token()))
        .complete("duplicate", None, None)
        .unwrap();
    Report::for_claim(&store, FirstPartyCli::Codex, Some(claimed.token()))
        .complete("duplicate", None, None)
        .unwrap();
    assert_eq!(store.events().unwrap().len(), 1);
    assert!(claim(&store, &[]).is_ok());
}

#[test]
fn delivery_outcomes_keep_claims_and_receipts_distinct_from_results() {
    for initial in [false, true] {
        for outcome in ["sent", "not_sent", "uncertain"] {
            let (_directory, store) = fixture(if initial {
                SessionState::AwaitingInitialInput
            } else {
                SessionState::Ready
            });
            let mut claimed = if initial {
                claim(&store, &[]).unwrap()
            } else {
                claim_ready(&store, "session-test", &[]).unwrap().0
            };
            let request = claimed.receipt().request_id.clone();
            claimed.begin_delivery().unwrap();
            let error = anyhow::anyhow!("delivery evidence");
            claimed
                .settle_delivery(match outcome {
                    "sent" => Delivery::Sent,
                    "not_sent" => Delivery::NotSent(&error),
                    _ => Delivery::Uncertain(&error, crate::native::session::turn::far_deadline()),
                })
                .unwrap();
            drop(claimed);
            let status = store.status().unwrap();
            assert_eq!(
                status.state,
                if outcome == "not_sent" {
                    if initial {
                        SessionState::Failed
                    } else {
                        SessionState::Ready
                    }
                } else {
                    SessionState::Working
                }
            );
            assert_eq!(
                status.error.as_deref(),
                if outcome == "sent" {
                    None
                } else {
                    Some("delivery evidence")
                }
            );
            assert_eq!(
                current_claim_token(&store).unwrap().is_some(),
                outcome != "not_sent"
            );
            assert_eq!(
                requests::list(&store).unwrap().receipts[0].request_id,
                request
            );
            // Changed deliberately: only a refusal records an event, the receipt's failed
            // result; Sent and Uncertain still leave the result to the provider.
            assert_eq!(
                store.events().unwrap().len(),
                usize::from(outcome == "not_sent")
            );
        }
    }
}

// Unchanged with the refusal event: the completion winner and its successor keep their
// records, and the late refusal adds no event.
#[test]
fn delivery_reports_after_completion_never_resurrect_or_mutate_a_turn() {
    for successor in [false, true] {
        for outcome in ["sent", "not_sent", "uncertain"] {
            let (_directory, store) = fixture(SessionState::Working);
            let mut old = claim(&store, &[]).unwrap();
            Report::for_claim(&store, FirstPartyCli::Codex, Some(old.token()))
                .complete("completed before the sender settled", None, None)
                .unwrap();
            let newer = successor.then(|| claim_ready(&store, "session-test", &[]).unwrap().0);
            let before = fs::read(store.record(CoreRecord::Status).path()).unwrap();
            let token = current_claim_token(&store).unwrap();
            let error = anyhow::anyhow!("late delivery report");
            old.settle_delivery(match outcome {
                "sent" => Delivery::Sent,
                "not_sent" => Delivery::NotSent(&error),
                _ => Delivery::Uncertain(&error, crate::native::session::turn::far_deadline()),
            })
            .unwrap();
            drop(old);
            assert_eq!(
                fs::read(store.record(CoreRecord::Status).path()).unwrap(),
                before
            );
            assert_eq!(current_claim_token(&store).unwrap(), token);
            assert_eq!(store.events().unwrap().len(), 1);
            if let Some(newer) = newer {
                newer.retain();
            }
        }
    }
}

// Unchanged with the refusal event: a close (committed or interrupted) ends the claim
// before the refusal is journaled, so no event is recorded after the tombstone.
#[test]
fn delivery_settlement_after_close_preserves_the_tombstone() {
    for interrupted in [false, true] {
        for outcome in ["sent", "not_sent", "uncertain"] {
            let (_directory, store) = fixture(SessionState::Working);
            let mut claimed = claim(&store, &[]).unwrap();
            claimed.begin_delivery().unwrap();
            update_status_with_residual(
                store.directory(),
                SessionState::Working,
                None,
                Some("unverified surface".to_owned()),
                Some(ResidualSurface::Unverified),
            )
            .unwrap();
            if interrupted {
                // A close committed its tombstone before claim/journal cleanup.
                let pending =
                    PendingTurnCompletion::new(claimed.token(), event("unpublished"), None)
                        .unwrap();
                store.write_completion(&pending).unwrap();
                let mut closed = store.status().unwrap();
                closed.state = SessionState::Closed;
                closed.generation += 1;
                store.write_closed(&closed).unwrap();
            } else {
                session::close::close(
                    &store,
                    None,
                    crate::native::session::close::budget::close_deadline(),
                    |_| panic!("no bound surface"),
                )
                .unwrap();
            }
            let tombstone = store.record(CoreRecord::Closed).bytes().unwrap().unwrap();
            let error = anyhow::anyhow!("late delivery report");
            claimed
                .settle_delivery(match outcome {
                    "sent" => Delivery::Sent,
                    "not_sent" => Delivery::NotSent(&error),
                    _ => Delivery::Uncertain(&error, crate::native::session::turn::far_deadline()),
                })
                .unwrap();
            drop(claimed);
            assert_eq!(
                store.record(CoreRecord::Closed).bytes().unwrap().unwrap(),
                tombstone
            );
            assert!(store.events().unwrap().is_empty());
            // Sent only retains; Uncertain may restore status. The normal convergence
            // owns any still-pending close cleanup, not delivery settlement.
            store.converge().unwrap();
            assert_eq!(
                store.record(CoreRecord::Status).bytes().unwrap().unwrap(),
                tombstone
            );
            assert!(current_claim_token(&store).unwrap().is_none());
            assert!(!store.record(CoreRecord::Completion).path().exists());
            assert!(store.events().unwrap().is_empty());
        }
    }
}

// Unchanged with the refusal event: the recovered completion is the receipt's result and
// the refusal journals nothing after it.
#[test]
fn delivery_refusal_recovers_a_completion_before_rolling_back() {
    let (_directory, store) = fixture(SessionState::Working);
    let mut claimed = claim(&store, &[]).unwrap();
    let pending = PendingTurnCompletion::new(claimed.token(), event("completed"), None).unwrap();
    store.write_completion(&pending).unwrap();
    claimed
        .settle_delivery(Delivery::NotSent(&anyhow::anyhow!("late refusal")))
        .unwrap();
    drop(claimed);
    assert_eq!(store.status().unwrap().state, SessionState::Ready);
    assert!(store.status().unwrap().error.is_none());
    assert!(current_claim_token(&store).unwrap().is_none());
    assert_eq!(
        store.event_strict(&pending.event_file).unwrap(),
        event("completed")
    );
    assert_eq!(store.events().unwrap().len(), 1);
}

#[test]
fn delivery_begin_refuses_closed_and_replaced_claims() {
    for closed in [false, true] {
        let (_directory, store) = fixture(SessionState::Working);
        let mut old = claim(&store, &[]).unwrap();
        Report::for_claim(&store, FirstPartyCli::Codex, Some(old.token()))
            .complete("completed", None, None)
            .unwrap();
        let newer = if closed {
            session::close::close(
                &store,
                None,
                crate::native::session::close::budget::close_deadline(),
                |_| panic!("no surface"),
            )
            .unwrap();
            None
        } else {
            Some(claim_ready(&store, "session-test", &[]).unwrap().0)
        };
        let before = fs::read(store.record(CoreRecord::Status).path()).unwrap();
        assert!(old.begin_delivery().is_err());
        assert_eq!(
            fs::read(store.record(CoreRecord::Status).path()).unwrap(),
            before
        );
        if let Some(newer) = newer {
            newer.retain();
        }
    }
}

#[test]
fn delivery_uncertainty_and_post_send_cleanup_failures_keep_the_claim() {
    for cleanup in [false, true] {
        let (_directory, store) = fixture(SessionState::Working);
        let mut claimed = claim(&store, &[]).unwrap();
        if cleanup {
            fs::create_dir(store.record(CoreRecord::InitialPrompt).path()).unwrap();
            assert!(claimed.complete_initial_delivery().is_err());
        } else {
            let path = store.record(CoreRecord::Status).path().to_owned();
            fs::remove_file(&path).unwrap();
            fs::create_dir(path).unwrap();
            assert!(
                claimed
                    .settle_delivery(Delivery::Uncertain(
                        &anyhow::anyhow!("uncertain"),
                        crate::native::session::turn::far_deadline()
                    ))
                    .is_err()
            );
        }
        let token = claimed.token().to_owned();
        drop(claimed);
        assert_eq!(current_claim_token(&store).unwrap(), Some(token));
        assert!(claim(&store, &[]).is_err());
        assert!(store.events().unwrap().is_empty());
    }
}

#[test]
fn report_fail_records_failure_and_releases_ownership() {
    let (_directory, store) = fixture(SessionState::Working);
    let claimed = claim(&store, &[]).unwrap();
    let event_name = claimed.receipt().event_file.clone();
    Report::for_claim(&store, FirstPartyCli::Pi, Some(claimed.token()))
        .fail("turn failed", None, None)
        .unwrap();
    let result = store.event_strict(&event_name).unwrap();
    assert_eq!(result.provider, "pi");
    assert_eq!(result.error.as_deref(), Some("turn failed"));
    assert!(result.message.is_empty());
    assert_eq!(
        store.status().unwrap().error.as_deref(),
        Some("turn failed")
    );
    assert_eq!(store.status().unwrap().state, SessionState::Ready);
    assert!(current_claim_token(&store).unwrap().is_none());
    assert!(published(&store, Some(claimed.token())).unwrap());
}

#[test]
fn dropped_claim_rolls_back_without_publishing() {
    let (_directory, store) = fixture(SessionState::Ready);
    let (claimed, baseline) = claim_ready(&store, "session-test", &[]).unwrap();
    assert_eq!(baseline, 0);
    assert_eq!(store.status().unwrap().state, SessionState::Claimed);
    assert!(current_claim_token(&store).unwrap().is_some());
    drop(claimed);
    assert_eq!(store.status().unwrap().state, SessionState::Ready);
    assert!(current_claim_token(&store).unwrap().is_none());
    assert!(store.events().unwrap().is_empty());
    // Initial claims also roll back, without imposing a ready status.
    update_status(store.directory(), SessionState::Claimed, None, None).unwrap();
    let claimed = claim(&store, &[]).unwrap();
    drop(claimed);
    assert!(current_claim_token(&store).unwrap().is_none());
    assert_eq!(store.status().unwrap().state, SessionState::Claimed);
}

#[test]
fn recovery_publishes_once_at_every_partial_completion() {
    for completed_mutations in 0..=3 {
        let (_directory, store) = fixture(SessionState::Working);
        let claimed = claim(&store, &[]).unwrap();
        let token = claimed.token().to_owned();
        let name = claimed.receipt().event_file.clone();
        let mut pending =
            PendingTurnCompletion::new(&token, event("committed result"), None).unwrap();
        pending.event_file = name.clone();
        claimed.retain();
        store.write_completion(&pending).unwrap();
        if completed_mutations >= 1 {
            write_completion_event(store.directory(), &pending).unwrap();
        }
        if completed_mutations >= 2 {
            update_status(store.directory(), SessionState::Ready, None, None).unwrap();
        }
        if completed_mutations >= 3 {
            release_claim_token(store.record(CoreRecord::TurnClaim).path(), &token).unwrap();
        }
        assert!(recover_pending_completion(store.directory()).unwrap());
        assert!(!recover_pending_completion(store.directory()).unwrap());
        assert_eq!(store.events().unwrap().len(), 1);
        assert_eq!(
            store.event_strict(&name).unwrap(),
            event("committed result")
        );
        assert!(current_claim_token(&store).unwrap().is_none());
        assert!(
            store
                .record(CoreRecord::Completion)
                .text()
                .unwrap()
                .is_none()
        );
        assert_eq!(store.status().unwrap().state, SessionState::Ready);
        assert!(published(&store, Some(&token)).unwrap());
    }
}

#[test]
fn stale_report_cannot_complete_or_fail_a_replacement_claim() {
    let (_directory, store) = fixture(SessionState::Working);
    let stale = claim(&store, &[]).unwrap();
    let stale_token = stale.token().to_owned();
    drop(stale);
    let current = claim(&store, &[]).unwrap();
    let generation = store.status().unwrap().generation;
    let report = Report::for_claim(&store, FirstPartyCli::Claude, Some(&stale_token));
    report
        .complete("stale result", Some("claude-session".to_owned()), None)
        .unwrap();
    report.fail("stale failure", None, None).unwrap();
    assert_eq!(
        current_claim_token(&store).unwrap().as_deref(),
        Some(current.token())
    );
    assert!(store.events().unwrap().is_empty());
    assert_eq!(store.status().unwrap().generation, generation);
    assert_eq!(store.status().unwrap().state, SessionState::Working);
    Report::for_claim(&store, FirstPartyCli::Claude, Some(current.token()))
        .complete("current", None, None)
        .unwrap();
    assert_eq!(store.events().unwrap().len(), 1);
    assert!(current_claim_token(&store).unwrap().is_none());
}

#[test]
fn dropping_a_failed_completion_keeps_its_journal_recoverable() {
    let (_directory, store) = fixture(SessionState::Working);
    let mut claimed = claim(&store, &[]).unwrap();
    let token = claimed.token().to_owned();
    let name = claimed.receipt().event_file.clone();
    claimed.settle_delivery(Delivery::Sent).unwrap();
    let error = with_sync_failure(store.record(CoreRecord::Events).path(), || {
        Report::for_claim(&store, FirstPartyCli::Codex, Some(claimed.token())).complete(
            "interrupted completion",
            None,
            None,
        )
    })
    .unwrap_err();
    assert!(injected_sync_failure(&error));
    drop(claimed);
    assert_eq!(
        current_claim_token(&store).unwrap().as_deref(),
        Some(token.as_str())
    );
    assert!(recover_pending_completion(store.directory()).unwrap());
    assert!(!recover_pending_completion(store.directory()).unwrap());
    assert_eq!(store.events().unwrap().len(), 1);
    assert_eq!(
        store.event_strict(&name).unwrap().message,
        "interrupted completion"
    );
    assert!(current_claim_token(&store).unwrap().is_none());
}

#[test]
fn retained_claim_stays_exclusive_until_report_completes() {
    let (_directory, store) = fixture(SessionState::Working);
    let claimed = claim(&store, &[]).unwrap();
    let token = claimed.token().to_owned();
    claimed.retain();
    assert!(claim(&store, &[]).is_err());
    Report::for_claim(&store, FirstPartyCli::Codex, Some(&token))
        .complete("done", None, None)
        .unwrap();
    assert!(claim(&store, &[]).is_ok());
    assert_eq!(store.events().unwrap().len(), 1);
}

fn hold_fixture(state: SessionState) -> (tempfile::TempDir, Store) {
    fixture(state)
}

fn assert_hold_receipt_unresolved(store: &Store) {
    let receipts = requests::list(store).unwrap().receipts;
    assert_eq!(receipts.len(), 1);
    let value = crate::native::query::request_result(store, &receipts[0].request_id).unwrap();
    assert_eq!(value["request_state"], "unresolved");
}

fn assert_hold_receipt_failed(store: &Store, error: &str) {
    let receipts = requests::list(store).unwrap().receipts;
    assert_eq!(receipts.len(), 1);
    let value = crate::native::query::request_result(store, &receipts[0].request_id).unwrap();
    assert_eq!(value["request_state"], "failed");
    assert_eq!(value["error"], error);
}

// H8: each callback is outside the lifecycle lock, so the production writer can run.
#[test]
fn hold_after_first_admission_refuses_before_claim_creation() {
    let (_directory, store) = hold_fixture(SessionState::Ready);
    let result = claim_ready_with_callbacks(
        store.directory(),
        "session-test",
        || {
            session::hold::change(&store, false).unwrap();
        },
        || Ok(()),
        || {},
        &[],
    );
    assert!(result.is_err());
    assert!(current_claim_token(&store).unwrap().is_none());
    assert!(requests::list(&store).unwrap().receipts.is_empty());
    assert_eq!(store.status().unwrap().state, SessionState::Ready);
}

#[test]
fn hold_after_claim_before_claimed_keeps_unresolved_receipt() {
    let (_directory, store) = hold_fixture(SessionState::Ready);
    let result = claim_ready_with_callbacks(
        store.directory(),
        "session-test",
        || {},
        || {
            session::hold::change(&store, false)?;
            Ok(())
        },
        || {},
        &[],
    );
    assert!(result.is_err());
    assert!(current_claim_token(&store).unwrap().is_none());
    assert_hold_receipt_unresolved(&store);
    assert!(store.events().unwrap().is_empty());
    assert_eq!(store.status().unwrap().state, SessionState::Ready);
}

#[test]
fn hold_after_claimed_before_delivery_rolls_back_with_reason() {
    let (_directory, store) = hold_fixture(SessionState::Ready);
    let (mut claimed, _) = claim_ready(&store, "session-test", &[]).unwrap();
    session::hold::change(&store, false).unwrap();
    let error = claimed.begin_delivery().unwrap_err();
    assert_eq!(
        error.to_string(),
        "session session-test is held; release the hold before sending a follow-up"
    );
    claimed.settle_delivery(Delivery::NotSent(&error)).unwrap();
    drop(claimed);
    assert_eq!(store.status().unwrap().state, SessionState::Ready);
    assert_eq!(
        store.status().unwrap().error.as_deref(),
        Some(error.to_string().as_str())
    );
    assert!(current_claim_token(&store).unwrap().is_none());
    // Changed deliberately: the hold refusal is a NotSent settlement, now recorded as the
    // receipt's failed result instead of an unresolved receipt.
    assert_hold_receipt_failed(&store, &error.to_string());
    assert_eq!(store.events().unwrap().len(), 1);
}

#[test]
fn hold_after_delivery_began_does_not_refuse_delivery() {
    for uncertain in [false, true] {
        let (_directory, store) = hold_fixture(SessionState::Ready);
        let (mut claimed, _) = claim_ready(&store, "session-test", &[]).unwrap();
        claimed.begin_delivery().unwrap();
        session::hold::change(&store, false).unwrap();
        let error = anyhow::anyhow!("delivery uncertain");
        claimed
            .settle_delivery(if uncertain {
                Delivery::Uncertain(&error, crate::native::session::turn::far_deadline())
            } else {
                Delivery::Sent
            })
            .unwrap();
        drop(claimed);
        assert_eq!(store.status().unwrap().state, SessionState::Working);
        assert!(current_claim_token(&store).unwrap().is_some());
        assert_eq!(requests::list(&store).unwrap().receipts.len(), 1);
        assert!(store.events().unwrap().is_empty());
    }
}

#[test]
fn initial_delivery_ignores_preexisting_valid_and_unreadable_hold() {
    for malformed in [false, true] {
        let (_directory, store) = hold_fixture(SessionState::AwaitingInitialInput);
        if malformed {
            store
                .record(CoreRecord::Hold)
                .write_private(b"malformed")
                .unwrap();
        } else {
            session::hold::change(&store, false).unwrap();
        }
        let mut initial = claim(&store, &[]).unwrap();
        initial.begin_delivery().unwrap();
        initial.settle_delivery(Delivery::Sent).unwrap();
        drop(initial);
        assert_eq!(store.status().unwrap().state, SessionState::Working);
        assert!(current_claim_token(&store).unwrap().is_some());
    }
}

#[test]
fn hold_delivery_refusal_does_not_claim_successful_rollback_on_io_failure() {
    let (_directory, store) = hold_fixture(SessionState::Ready);
    let (mut claimed, _) = claim_ready(&store, "session-test", &[]).unwrap();
    session::hold::change(&store, false).unwrap();
    let error = claimed.begin_delivery().unwrap_err();
    let token = claimed.token().to_owned();
    let failed =
        session::with_fault_budget(0, || claimed.settle_delivery(Delivery::NotSent(&error)));
    assert!(failed.is_err());
    drop(claimed);
    // Unchanged in substance: a refusal journal that fails before it exists releases
    // nothing and records nothing; the claim stays with its receipt.
    assert_eq!(store.status().unwrap().state, SessionState::Claimed);
    assert_eq!(
        current_claim_token(&store).unwrap().as_deref(),
        Some(token.as_str())
    );
    assert_eq!(requests::list(&store).unwrap().receipts.len(), 1);
    assert!(store.events().unwrap().is_empty());
    assert!(!store.record(CoreRecord::Completion).path().exists());
    // The receipt is still the installed claim's: the request reads `pending`.
    let value = query::request_result(
        &store,
        &requests::list(&store).unwrap().receipts[0].request_id,
    )
    .unwrap();
    assert_eq!(value["request_state"], "pending");
}

#[test]
fn hold_writer_waits_for_close_and_refuses_after_its_tombstone() {
    use std::sync::mpsc;
    let (_directory, store) = hold_fixture(SessionState::Ready);
    let directory = store.directory().to_owned();
    let (started, ready) = mpsc::channel();
    let lock = store.lock().unwrap();
    let writer = std::thread::spawn(move || {
        started.send(()).unwrap();
        session::hold::change(&Store::open_unchecked(directory), false)
    });
    ready.recv().unwrap();
    // Model close's terminal partial transition while it owns the lifecycle lock.
    let mut closed = store.status().unwrap();
    closed.state = SessionState::Closed;
    store.write_closed(&closed).unwrap();
    drop(lock);
    let error = writer.join().unwrap().err().unwrap();
    assert_eq!(
        error.to_string(),
        "the session is closed; a hold cannot be set or released"
    );
    assert!(store.record(CoreRecord::Hold).bytes().unwrap().is_none());
}

#[test]
fn released_hold_allows_a_new_follow_up_and_unknown_hold_refuses() {
    let (_directory, store) = hold_fixture(SessionState::Ready);
    store
        .record(CoreRecord::Hold)
        .write_private(b"malformed")
        .unwrap();
    let error = claim_ready(&store, "session-test", &[]).err().unwrap();
    assert_eq!(
        error.to_string(),
        "session session-test has an unreadable hold record; inspect it before sending a follow-up"
    );
    assert!(requests::list(&store).unwrap().receipts.is_empty());
    session::hold::change(&store, false).unwrap();
    assert!(claim_ready(&store, "session-test", &[]).is_err());
    session::hold::change(&store, true).unwrap();
    let (mut claimed, _) = claim_ready(&store, "session-test", &[]).unwrap();
    claimed.begin_delivery().unwrap();
    claimed.settle_delivery(Delivery::Sent).unwrap();
    assert_eq!(store.status().unwrap().state, SessionState::Working);
    // State refusal retains its exact original text even when also held.
    session::hold::change(&store, false).unwrap();
    let error = claim_ready(&store, "session-test", &[]).err().unwrap();
    assert_eq!(
        error.to_string(),
        "session session-test is working; tell requires the ready state"
    );
}

#[test]
fn report_failure_waits_for_lock_and_recovers_prior_completion() {
    use std::sync::mpsc;
    let (_directory, store) = fixture(SessionState::Working);
    let claimed = claim(&store, &[]).unwrap();
    let token = claimed.token().to_owned();
    let name = claimed.receipt().event_file.clone();
    claimed.retain();
    let lock = store.lock().unwrap();
    let mut pending =
        PendingTurnCompletion::new(&token, event("earlier completion"), None).unwrap();
    pending.event_file = name.clone();
    store.write_completion(&pending).unwrap();
    let directory = store.directory().to_owned();
    let (started, ready) = mpsc::channel();
    let (finished, done) = mpsc::channel();
    let writer = std::thread::spawn(move || {
        let store = Store::open_unchecked(directory);
        started.send(()).unwrap();
        let result = Report::for_claim(&store, FirstPartyCli::Codex, Some(&token)).fail(
            "late failure",
            None,
            None,
        );
        finished.send(result).unwrap();
    });
    ready.recv().unwrap();
    assert!(done.recv_timeout(Duration::from_millis(50)).is_err());
    drop(lock);
    done.recv_timeout(Duration::from_secs(5)).unwrap().unwrap();
    writer.join().unwrap();
    assert_eq!(
        store.event_strict(&name).unwrap(),
        event("earlier completion")
    );
    assert_eq!(store.events().unwrap().len(), 1);
    assert!(current_claim_token(&store).unwrap().is_none());
    assert_eq!(store.status().unwrap().state, SessionState::Ready);
    assert!(store.status().unwrap().error.is_none());
    assert!(
        store
            .record(CoreRecord::Completion)
            .bytes()
            .unwrap()
            .is_none()
    );
}

#[test]
fn failure_reports_keep_claim_until_event_sync_and_recover_before_late_failure() {
    for cancellation in [false, true] {
        let (_directory, store) = fixture(SessionState::Working);
        let claimed = claim(&store, &[]).unwrap();
        let token = claimed.token().to_owned();
        let receipt = claimed.receipt().clone();
        claimed.retain();
        if cancellation {
            store.record(CoreRecord::Cancel).write_json(&serde_json::json!({
                "schema":1, "request_id":receipt.request_id, "claim_token":token, "created_unix_ms":1
            })).unwrap();
        }
        let report = Report::for_claim(&store, FirstPartyCli::Pi, Some(&token));
        let error = with_sync_failure(store.record(CoreRecord::Events).path(), || {
            if cancellation {
                report.cancelled("interrupted", None, None)
            } else {
                report.fail("interrupted", None, None)
            }
        })
        .unwrap_err();
        assert!(injected_sync_failure(&error));
        assert_eq!(
            current_claim_token(&store).unwrap().as_deref(),
            Some(token.as_str())
        );
        assert_eq!(store.status().unwrap().state, SessionState::Working);
        let pending: PendingTurnCompletion = store.record(CoreRecord::Completion).json().unwrap();
        assert_eq!(pending.event.cancelled, cancellation);
        assert_eq!(
            store.event_strict(&receipt.event_file).unwrap(),
            pending.event
        );
        report
            .fail("later failure must not replace the journal", None, None)
            .unwrap();
        assert_eq!(
            store.event_strict(&receipt.event_file).unwrap(),
            pending.event
        );
        assert_eq!(store.events().unwrap().len(), 1);
        assert_eq!(store.status().unwrap().state, SessionState::Ready);
        assert_eq!(store.status().unwrap().error, pending.event.error);
        assert!(current_claim_token(&store).unwrap().is_none());
        assert!(
            store
                .record(CoreRecord::Completion)
                .bytes()
                .unwrap()
                .is_none()
        );
    }
}

#[test]
fn launch_fence_preserves_claim_status_and_receipt_on_drop() {
    for fenced in [false, true] {
        let (_directory, store) = fixture(SessionState::AwaitingInitialInput);
        update_status(
            store.directory(),
            SessionState::AwaitingInitialInput,
            None,
            Some("launch diagnostic".into()),
        )
        .unwrap();
        let mut claimed = claim(&store, &[]).unwrap();
        assert_eq!(claimed.rollback_state, None);
        let token = claimed.token().to_owned();
        let claim_bytes = store.record(CoreRecord::TurnClaim).bytes().unwrap();
        let status_bytes = store.record(CoreRecord::Status).bytes().unwrap();
        let receipt = claimed.receipt().clone();
        let receipt_path = store
            .record(CoreRecord::Requests)
            .path()
            .join(format!("{}.json", receipt.claim_token));
        let receipt_bytes = fs::read(&receipt_path).unwrap();
        if fenced {
            claimed.fence_launch();
        }
        drop(claimed);
        assert_eq!(
            store.record(CoreRecord::Status).bytes().unwrap(),
            status_bytes
        );
        assert_eq!(fs::read(receipt_path).unwrap(), receipt_bytes);
        assert!(store.events().unwrap().is_empty());
        assert!(
            store
                .record(CoreRecord::Completion)
                .bytes()
                .unwrap()
                .is_none()
        );
        if fenced {
            assert_eq!(
                store.record(CoreRecord::TurnClaim).bytes().unwrap(),
                claim_bytes
            );
            assert_eq!(current_claim_token(&store).unwrap(), Some(token));
            assert!(claim(&store, &[]).is_err());
        } else {
            assert!(current_claim_token(&store).unwrap().is_none());
            assert!(claim(&store, &[]).is_ok());
        }
    }
}

#[test]
fn startup_confirmation_restores_only_the_existing_drop_policy() {
    for confirmed in [false, true] {
        let (_directory, store) = fixture(SessionState::AwaitingInitialInput);
        let mut claimed = claim(&store, &[]).unwrap();
        let token = claimed.token().to_owned();
        let status_bytes = store.record(CoreRecord::Status).bytes().unwrap();
        let receipt_path = store
            .record(CoreRecord::Requests)
            .path()
            .join(format!("{}.json", claimed.token()));
        let receipt_bytes = fs::read(&receipt_path).unwrap();
        claimed.fence_launch();
        if confirmed {
            claimed.startup_confirmed();
        }
        assert_eq!(claimed.rollback_state, None);
        drop(claimed);
        assert_eq!(
            store.record(CoreRecord::Status).bytes().unwrap(),
            status_bytes
        );
        assert_eq!(fs::read(receipt_path).unwrap(), receipt_bytes);
        assert!(store.events().unwrap().is_empty());
        assert!(
            store
                .record(CoreRecord::Completion)
                .bytes()
                .unwrap()
                .is_none()
        );
        if confirmed {
            assert!(current_claim_token(&store).unwrap().is_none());
            assert!(claim(&store, &[]).is_ok());
        } else {
            assert_eq!(current_claim_token(&store).unwrap(), Some(token));
            assert!(claim(&store, &[]).is_err());
        }
    }
    let (_directory, store) = fixture(SessionState::Ready);
    let (mut claimed, _) = claim_ready(&store, "session-test", &[]).unwrap();
    assert_eq!(claimed.rollback_state, Some(SessionState::Ready));
    let receipt_path = store
        .record(CoreRecord::Requests)
        .path()
        .join(format!("{}.json", claimed.token()));
    let receipt_bytes = fs::read(&receipt_path).unwrap();
    claimed.fence_launch();
    claimed.startup_confirmed();
    assert_eq!(claimed.rollback_state, Some(SessionState::Ready));
    drop(claimed);
    assert!(current_claim_token(&store).unwrap().is_none());
    assert_eq!(store.status().unwrap().state, SessionState::Ready);
    assert_eq!(fs::read(receipt_path).unwrap(), receipt_bytes);
    assert!(store.events().unwrap().is_empty());
    assert!(
        store
            .record(CoreRecord::Completion)
            .bytes()
            .unwrap()
            .is_none()
    );
    assert!(claim_ready(&store, "session-test", &[]).is_ok());
}

#[test]
fn close_during_turn_claim_cannot_resurrect_the_session() {
    let directory = tempfile::tempdir().unwrap();
    fs::create_dir(directory.path().join("events")).unwrap();
    update_status(directory.path(), SessionState::Ready, None, None).unwrap();
    let (claimed_tx, claimed_rx) = std::sync::mpsc::channel();
    let (continue_tx, continue_rx) = std::sync::mpsc::channel();
    let waiter_directory = directory.path().to_owned();
    let waiter = thread::spawn(move || {
        claim_ready_with_callbacks(
            &waiter_directory,
            "session-closing123",
            || {},
            || {
                claimed_tx.send(()).unwrap();
                continue_rx.recv().unwrap();
                Ok(())
            },
            || {},
            &[],
        )
    });
    claimed_rx.recv().unwrap();

    session_close::close(
        &Store::open_unchecked(directory.path()),
        None,
        session_close::budget::close_deadline(),
        |_| panic!("no terminal handle"),
    )
    .map(|_| ())
    .unwrap();
    continue_tx.send(()).unwrap();
    let error = match waiter.join().unwrap() {
        Ok(_) => panic!("closed session unexpectedly reacquired a turn"),
        Err(error) => error,
    };

    assert!(error.to_string().contains("claim disappeared"));
    let status: SessionStatus = read_json(&directory.path().join("status.json")).unwrap();
    assert_eq!(status.state.as_str(), "closed");
    assert!(!directory.path().join(TURN_CLAIM_FILE).exists());
}

#[test]
fn close_cannot_interleave_between_ready_validation_and_claimed_publication() {
    let directory = tempfile::tempdir().unwrap();
    fs::create_dir(directory.path().join("events")).unwrap();
    update_status(directory.path(), SessionState::Ready, None, None).unwrap();
    let (publish_tx, publish_rx) = std::sync::mpsc::channel();
    let (continue_tx, continue_rx) = std::sync::mpsc::channel();
    let tell_directory = directory.path().to_owned();
    let tell = thread::spawn(move || {
        claim_ready_with_callbacks(
            &tell_directory,
            "session-closing123",
            || {},
            || Ok(()),
            || {
                publish_tx.send(()).unwrap();
                continue_rx.recv().unwrap();
            },
            &[],
        )
    });
    publish_rx.recv().unwrap();
    let close_directory = directory.path().to_owned();
    let close = thread::spawn(move || {
        session_close::close(
            &Store::open_unchecked(&close_directory),
            None,
            session_close::budget::close_deadline(),
            |_| panic!("no terminal handle"),
        )
        .map(|_| ())
    });

    continue_tx.send(()).unwrap();
    let (claim, _) = tell.join().unwrap().unwrap();
    drop(claim);
    close.join().unwrap().unwrap();

    let status: SessionStatus = read_json(&directory.path().join("status.json")).unwrap();
    assert_eq!(status.state.as_str(), "closed");
    assert!(!directory.path().join(TURN_CLAIM_FILE).exists());
}

#[test]
fn timeline_uses_the_existing_publication_predicate_at_every_completion_boundary() {
    for mutations in 0..=3 {
        let (directory, store) = hold_fixture(SessionState::Working);
        let claimed = claim(&store, &[]).unwrap();
        let request = claimed.receipt().request_id.clone();
        let token = claimed.token().to_owned();
        let event_path = store
            .record(CoreRecord::Events)
            .path()
            .join(&claimed.receipt().event_file);
        claimed.retain();
        let event = SessionEvent {
            provenance: None,
            cancelled: false,
            provider: "codex".to_owned(),
            message: "same result".to_owned(),
            error: None,
            provider_session_id: Some("thread".to_owned()),
            turn_id: Some("turn".to_owned()),
            created_unix_ms: Some(5),
            usage: None,
            usage_error: None,
        };
        let mut pending = PendingTurnCompletion::new(&token, event, None).unwrap();
        pending.event_file = event_path.file_name().unwrap().to_str().unwrap().to_owned();
        write_json_atomic(&directory.path().join(TURN_COMPLETION_FILE), &pending).unwrap();
        if mutations >= 1 {
            write_completion_event(directory.path(), &pending).unwrap();
        }
        if mutations >= 2 {
            update_status(directory.path(), SessionState::Ready, None, None).unwrap();
        }
        if mutations >= 3 {
            release_claim_token(&directory.path().join(TURN_CLAIM_FILE), &token).unwrap();
        }
        let before = snapshot_directory(directory.path());
        let value = query::timeline_value(
            &Reader::open_unchecked(directory.path()),
            "session-query",
            Some(&request),
        )
        .unwrap();
        assert_eq!(
            value["requests"][0]["request_state"],
            if mutations == 0 {
                "recovery_required"
            } else {
                "completed"
            }
        );
        assert_eq!(value["recovery_required"], true);
        assert_eq!(
            value["entries"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|e| e["stage"] == "completion" && e["record_state"] == "observed")
                .count(),
            usize::from(mutations >= 1)
        );
        assert_eq!(snapshot_directory(directory.path()), before);
    }
}

#[test]
fn an_oversized_completion_settles_identically_whichever_write_it_stops_after() {
    fn request_state(directory: &Path, request_id: &str) -> (String, String) {
        let value = query::request_result(&Reader::open_unchecked(directory), request_id).unwrap();
        (
            value["request_state"].as_str().unwrap().to_owned(),
            value["session_state"].as_str().unwrap().to_owned(),
        )
    }

    /// Everything a query or a lifecycle step can observe of a settled completion.
    #[derive(Debug, PartialEq)]
    struct SettledCompletion {
        request: (String, String),
        status: (String, Option<String>),
        event: SessionEvent,
        claim_present: bool,
        journal_present: bool,
    }

    fn settled_completion(
        directory: &Path,
        request_id: &str,
        event_path: &Path,
    ) -> SettledCompletion {
        let status: SessionStatus = read_json(&directory.join("status.json")).unwrap();
        SettledCompletion {
            request: request_state(directory, request_id),
            status: (status.state.to_string(), status.error),
            event: read_json(event_path).unwrap(),
            claim_present: directory.join(TURN_CLAIM_FILE).exists(),
            journal_present: directory.join(TURN_COMPLETION_FILE).exists(),
        }
    }
    // The size policy is applied when the journal is created: a completion whose event
    // record would exceed the read limit is journaled as a failed completion whose error
    // names the size. Stopping the commit before every record write, then recovering, must
    // therefore reach one final state whether the event was written before the stop or not.
    const LIMIT: u64 = 4096;
    let event = event(&"x".repeat(LIMIT as usize));
    let size = serde_json::to_vec_pretty(&event).unwrap().len() as u64;
    assert!(size > LIMIT);
    let expected_error =
        format!("provider result of {size} bytes exceeds the {LIMIT} byte event limit");
    let mut journal_only = 0;
    let mut journal_and_event = 0;
    let mut settled = Vec::new();
    for budget in 0.. {
        let (_root, store) = hold_fixture(SessionState::Working);
        let directory = store.directory().to_owned();
        let claimed = claim(&store, &[]).unwrap();
        let request_id = claimed.receipt().request_id.clone();
        let claim_token = claimed.token().to_owned();
        let event_path = store
            .record(CoreRecord::Events)
            .path()
            .join(&claimed.receipt().event_file);
        claimed.retain();
        let claim_path = directory.join(TURN_CLAIM_FILE);
        let outcome = with_fault_budget(budget, || {
            let _lock = lock_turn_claim(&claim_path).unwrap();
            commit_completion_within_locked(
                &directory,
                &claim_path,
                &claim_token,
                event.clone(),
                SessionState::Ready,
                LIMIT,
            )
        });
        let interrupted = match outcome {
            Ok(()) => false,
            Err(error) => {
                assert!(injected_fault(&error), "{error:#}");
                true
            }
        };
        let label = format!("budget {budget}");
        let journal_present = directory.join(TURN_COMPLETION_FILE).exists();
        if journal_present {
            // The journal never holds a publishable record over the limit.
            let pending: PendingTurnCompletion =
                read_json(&directory.join(TURN_COMPLETION_FILE)).unwrap();
            assert_eq!(pending.event.message, "", "{label}");
            assert_eq!(pending.status_state.as_str(), "failed", "{label}");
            assert_eq!(
                pending.event.error.as_deref(),
                Some(expected_error.as_str()),
                "{label}"
            );
            if event_path.exists() {
                journal_and_event += 1;
            } else {
                journal_only += 1;
            }
        } else if !event_path.exists() {
            // The stop came before the journal: nothing to recover and the claim stays.
            assert!(interrupted, "{label}");
            assert!(!recover_pending_completion(&directory).unwrap(), "{label}");
            assert_eq!(
                request_state(&directory, &request_id),
                ("pending".to_owned(), "working".to_owned()),
                "{label}"
            );
            continue;
        }
        // Otherwise the journal was created (and possibly already settled and removed):
        // recovery must converge on the one final state.
        recover_pending_completion(&directory).unwrap();
        settled.push(settled_completion(&directory, &request_id, &event_path));
        assert!(!recover_pending_completion(&directory).unwrap(), "{label}");
        if !interrupted {
            break;
        }
    }
    assert!(
        journal_only >= 1,
        "no stop between the journal and the event"
    );
    assert!(journal_and_event >= 1, "no stop after the event");
    let first = &settled[0];
    assert_eq!(first.request, ("failed".to_owned(), "failed".to_owned()));
    assert_eq!(
        first.status,
        ("failed".to_owned(), Some(expected_error.clone()))
    );
    assert_eq!(first.event.message, "");
    assert_eq!(first.event.error.as_deref(), Some(expected_error.as_str()));
    assert_eq!(
        first.event.provider_session_id.as_deref(),
        Some("provider-session")
    );
    assert_eq!(first.event.turn_id.as_deref(), Some("provider-turn"));
    assert!(!first.claim_present);
    assert!(!first.journal_present);
    for (index, state) in settled.iter().enumerate() {
        assert_eq!(state, first, "stop {index} settled differently");
    }
}

#[test]
fn cancel_reproduced_pre_cancel_writer_bytes_preserve_publication_and_recovery() {
    // Reproduced output of the pre-cancel writer at main commit 2947306, not a
    // runtime capture. EVENT is the literal form of tests/interrupted_close.rs's
    // event_text(). JOURNAL follows PendingTurnCompletion in session/turn.rs and
    // SessionEvent in native.rs, in their declared field order. Both use
    // session/primitives.rs::write_json_atomic: serde_json::to_vec_pretty, two-space
    // indentation, and no trailing newline. These sources were read with git show
    // 2947306:<path>; the separate main checkout was only read, never executed.
    // Neither fixture is generated by the current serializer or has dynamic ids.
    const EVENT: &[u8] = br#"{
  "provider": "codex",
  "message": "late result",
  "error": null,
  "provider_session_id": "thread",
  "turn_id": "turn-7",
  "created_unix_ms": 3
}"#;
    const JOURNAL: &[u8] = br#"{
  "schema": 1,
  "claim_token": "7-7-7",
  "event_file": "event-7.json",
  "event": {
    "provider": "codex",
    "message": "late result",
    "error": null,
    "provider_session_id": "thread",
    "turn_id": "turn-7",
    "created_unix_ms": 3
  },
  "status_error": null,
  "status_state": "ready"
}"#;
    for stage in 0..=3 {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join("events")).unwrap();
        update_status(dir.path(), SessionState::Working, None, None).unwrap();
        let token = "7-7-7";
        write_private(&dir.path().join(TURN_CLAIM_FILE), token.as_bytes()).unwrap();
        let event: SessionEvent = serde_json::from_slice(EVENT).unwrap();
        let pending: PendingTurnCompletion = serde_json::from_slice(JOURNAL).unwrap();
        assert!(!event.cancelled);
        assert_eq!(serde_json::to_vec_pretty(&event).unwrap(), EVENT);
        assert_eq!(serde_json::to_vec_pretty(&pending).unwrap(), JOURNAL);
        write_private(&dir.path().join(TURN_COMPLETION_FILE), JOURNAL).unwrap();
        if stage >= 1 {
            write_private(&dir.path().join("events/event-7.json"), EVENT).unwrap();
        }
        if stage >= 2 {
            update_status(dir.path(), SessionState::Ready, None, None).unwrap();
        }
        if stage >= 3 {
            release_claim_token(&dir.path().join(TURN_CLAIM_FILE), token).unwrap();
        }
        let reader = Reader::open_unchecked(dir.path());
        let read = reader
            .journaled_event_state_within(&pending, EVENT_READ_LIMIT)
            .unwrap();
        assert_eq!(
            session::turn::event_published(true, Some(&read), stage < 3),
            stage >= 1
        );
        recover_pending_completion(dir.path()).unwrap();
        assert_eq!(
            fs::read(dir.path().join("events/event-7.json")).unwrap(),
            EVENT
        );
        assert!(!dir.path().join(TURN_CLAIM_FILE).exists());
    }
}

#[test]
fn stale_turn_claim_cannot_release_a_new_owner() {
    let directory = tempfile::tempdir().unwrap();
    let stale = turn::claim(&Store::open_unchecked(directory.path()), &[]).unwrap();
    {
        let store = Store::open_unchecked(directory.path());
        let _lock = store.lock().unwrap();
        remove_turn_claim_locked(store.record(CoreRecord::TurnClaim).path()).unwrap();
    }
    let current = turn::claim(&Store::open_unchecked(directory.path()), &[]).unwrap();

    drop(stale);

    assert!(turn::claim(&Store::open_unchecked(directory.path()), &[]).is_err());
    drop(current);
    assert!(turn::claim(&Store::open_unchecked(directory.path()), &[]).is_ok());
}

#[test]
fn immutable_request_mapping_survives_each_partial_completion_recovery() {
    for completed_mutations in 0..=3 {
        let directory = tempfile::tempdir().unwrap();
        fs::create_dir(directory.path().join("events")).unwrap();
        update_status(directory.path(), SessionState::Working, None, None).unwrap();
        let claim = turn::claim(&Store::open_unchecked(directory.path()), &[]).unwrap();
        let receipt = claim.receipt().clone();
        let token = claim.token().to_owned();
        claim.retain();
        let event = SessionEvent {
            provenance: None,
            cancelled: false,
            provider: "codex".to_owned(),
            message: "same text".to_owned(),
            error: None,
            provider_session_id: Some("thread".to_owned()),
            turn_id: Some("turn".to_owned()),
            created_unix_ms: Some(1),
            usage: None,
            usage_error: None,
        };
        let mut pending = PendingTurnCompletion::new(&token, event, None).unwrap();
        pending.event_file = receipt.event_file.clone();
        write_json_atomic(&directory.path().join(TURN_COMPLETION_FILE), &pending).unwrap();
        if completed_mutations >= 1 {
            write_completion_event(directory.path(), &pending).unwrap();
        }
        if completed_mutations >= 2 {
            update_status(directory.path(), SessionState::Ready, None, None).unwrap();
        }
        if completed_mutations >= 3 {
            release_claim_token(&directory.path().join(TURN_CLAIM_FILE), &token).unwrap();
        }
        recover_pending_completion(directory.path()).unwrap();
        let recovered = requests::for_claim(&Reader::open_unchecked(directory.path()), &token)
            .unwrap()
            .unwrap();
        assert_eq!(recovered.request_id, receipt.request_id);
        assert_eq!(recovered.event_file, receipt.event_file);
        let stored: SessionEvent =
            read_json(&directory.path().join("events").join(recovered.event_file)).unwrap();
        assert_eq!(stored, pending.event);
    }
}

#[test]
fn refusal_release_is_fenced_by_claim_ownership_without_publishing_events() {
    let directory = tempfile::tempdir().unwrap();
    let directory = directory.path();
    fs::create_dir(directory.join("events")).unwrap();
    update_status(directory, SessionState::Ready, None, None).unwrap();
    let (mut refused, _) =
        turn::claim_ready(&Store::open_unchecked(directory), "session-test", &[]).unwrap();
    let refused_request = refused.receipt().request_id.clone();
    let refusal = anyhow::anyhow!("reopen refused (reopen-conflict): held by pid 4242");

    // The refused claim is released out from under the refusal before it is recorded, and
    // the next `tell` claims the turn and starts working.
    {
        let store = Store::open_unchecked(directory);
        let _lock = store.lock().unwrap();
        remove_turn_claim_locked(store.record(CoreRecord::TurnClaim).path()).unwrap();
    }
    update_status(directory, SessionState::Ready, None, None).unwrap();
    let (next, _) =
        turn::claim_ready(&Store::open_unchecked(directory), "session-test", &[]).unwrap();
    let next_token = next.token().to_owned();
    let next_request = next.receipt().request_id.clone();
    update_status(directory, SessionState::Working, None, None).unwrap();

    let reported = format!("{refusal:#}");
    assert!(
        !refused
            .release_now_with_reason(SessionState::Ready, reported.clone())
            .unwrap()
    );
    drop(refused);

    let status: SessionStatus = read_json(&directory.join("status.json")).unwrap();
    assert_eq!(status.state.as_str(), "working", "{status:?}");
    assert_eq!(status.error, None, "{status:?}");
    assert_eq!(
        fs::read_to_string(directory.join(TURN_CLAIM_FILE))
            .unwrap()
            .trim(),
        next_token
    );
    let receipts = requests::list(&Reader::open_unchecked(directory)).unwrap();
    assert_eq!(receipts.unreadable, 0);
    let mut recorded: Vec<&str> = receipts
        .receipts
        .iter()
        .map(|receipt| receipt.request_id.as_str())
        .collect();
    recorded.sort_unstable();
    let mut expected = [refused_request.as_str(), next_request.as_str()];
    expected.sort_unstable();
    assert_eq!(recorded, expected);
    for receipt in &receipts.receipts {
        assert!(
            !directory.join("events").join(&receipt.event_file).exists(),
            "{}: no result was recorded for either request",
            receipt.request_id
        );
    }
    next.retain();
    assert!(directory.join(TURN_CLAIM_FILE).is_file());

    // With the turn still its own, the refusal releases the claim and publishes its reason
    // in the same write.
    {
        let store = Store::open_unchecked(directory);
        let _lock = store.lock().unwrap();
        remove_turn_claim_locked(store.record(CoreRecord::TurnClaim).path()).unwrap();
    }
    update_status(directory, SessionState::Ready, None, None).unwrap();
    let (mut refused, _) =
        turn::claim_ready(&Store::open_unchecked(directory), "session-test", &[]).unwrap();
    let refusal = anyhow::anyhow!("reopen refused (reopen-conflict): held by pid 4242");
    let reported = format!("{refusal:#}");
    assert!(
        refused
            .release_now_with_reason(SessionState::Ready, reported.clone())
            .unwrap()
    );
    drop(refused);
    let status: SessionStatus = read_json(&directory.join("status.json")).unwrap();
    assert_eq!(status.state.as_str(), "ready", "{status:?}");
    assert_eq!(
        status.error.as_deref(),
        Some(format!("{reported:#}").as_str())
    );
    assert!(!directory.join(TURN_CLAIM_FILE).exists());
}

fn sample_usage() -> crate::native::session::schema::ProviderUsage {
    crate::native::session::schema::ProviderUsage {
        source: "pi_extension_agent_end".to_owned(),
        scope: "request".to_owned(),
        coverage: "complete".to_owned(),
        runs: 1,
        assistant_messages: 2,
        input_tokens: 793,
        output_tokens: 58,
        cache_read_tokens: 16640,
        cache_write_tokens: 0,
        reasoning_tokens: Some(23),
        total_tokens: 17491,
    }
}

#[test]
fn size_policy_drops_usage_before_it_fails_a_message_that_fits_on_its_own() {
    use crate::native::session::schema::USAGE_OMITTED_SIZE;
    let mut with_usage = event("fits");
    with_usage.usage = Some(sample_usage());
    let without_usage = event("fits");
    let bare = serde_json::to_vec_pretty(&without_usage).unwrap().len() as u64;
    let full = serde_json::to_vec_pretty(&with_usage).unwrap().len() as u64;
    assert!(full > bare);
    let pending =
        |event: &SessionEvent| PendingTurnCompletion::new("1-2-3", event.clone(), None).unwrap();
    // Room for everything: the usage is kept.
    let kept = bound_pending_completion(pending(&with_usage), full).unwrap();
    assert_eq!(kept.event, with_usage);
    assert_eq!(kept.status_state, SessionState::Ready);
    // Room for the message but not the usage: the completion is recorded without usage.
    let dropped = bound_pending_completion(pending(&with_usage), full - 1).unwrap();
    assert_eq!(dropped.event.usage, None);
    assert_eq!(
        dropped.event.usage_error.as_deref(),
        Some(USAGE_OMITTED_SIZE)
    );
    assert_eq!(dropped.event.message, "fits");
    assert_eq!(dropped.event.error, None);
    assert_eq!(dropped.status_state, SessionState::Ready);
    assert_eq!(dropped.status_error, None);
    let mut expected = without_usage.clone();
    expected.usage_error = Some(USAGE_OMITTED_SIZE.to_owned());
    assert_eq!(dropped.event, expected);
    // The message exceeds the limit on its own: the existing size failure, named by the
    // size of the bare event, with both usage fields absent.
    let failed = bound_pending_completion(pending(&with_usage), bare - 1).unwrap();
    let error = format!(
        "provider result of {bare} bytes exceeds the {} byte event limit",
        bare - 1
    );
    assert_eq!(failed.event.message, "");
    assert_eq!(failed.event.error.as_deref(), Some(error.as_str()));
    assert_eq!(failed.status_error.as_deref(), Some(error.as_str()));
    assert_eq!(failed.status_state, SessionState::Failed);
    assert_eq!(failed.event.usage, None);
    assert_eq!(failed.event.usage_error, None);
    // A completion without usage behaves exactly as before.
    let plain = bound_pending_completion(pending(&without_usage), bare - 1).unwrap();
    assert_eq!(plain.status_state, SessionState::Failed);
    assert_eq!(
        plain.event.error.as_deref(),
        Some(
            format!(
                "provider result of {bare} bytes exceeds the {} byte event limit",
                bare - 1
            )
            .as_str()
        )
    );
    assert_eq!(plain.event.usage_error, None);
}

#[test]
fn size_policy_publishes_a_bare_event_at_the_limit_before_it_fails() {
    use crate::native::query::request::reported_usage;
    use crate::native::session::schema::USAGE_OMITTED_SIZE;
    let without_usage = event("fits");
    let bare = serde_json::to_vec_pretty(&without_usage).unwrap().len() as u64;
    let pending =
        |event: &SessionEvent| PendingTurnCompletion::new("1-2-3", event.clone(), None).unwrap();
    // The bare event is exactly the limit; the usage pushes it over, and so does the
    // omission marker that replaces it. The event is published bare, not failed.
    let mut with_usage = event("fits");
    with_usage.usage = Some(sample_usage());
    let published = bound_pending_completion(pending(&with_usage), bare).unwrap();
    assert_eq!(published.event, without_usage);
    assert_eq!(published.status_state, SessionState::Ready);
    assert_eq!(published.status_error, None);
    assert_eq!(
        reported_usage(Some(&published.event)),
        (None, Some("not_reported"), None)
    );
    // The only extra is a malformed-usage error the writer recorded: it is dropped the same
    // way, and never turns a message that fits on its own into a failure.
    let mut with_error = event("fits");
    with_error.usage_error = Some("malformed usage: total_tokens".to_owned());
    let with_error_size = serde_json::to_vec_pretty(&with_error).unwrap().len() as u64;
    assert!(with_error_size > bare);
    let published = bound_pending_completion(pending(&with_error), bare).unwrap();
    assert_eq!(published.event, without_usage);
    assert_eq!(published.status_state, SessionState::Ready);
    // With room for the marker but not the malformed error, the marker is recorded.
    let mut marked = without_usage.clone();
    marked.usage_error = Some(USAGE_OMITTED_SIZE.to_owned());
    let marked_size = serde_json::to_vec_pretty(&marked).unwrap().len() as u64;
    assert!(marked_size < with_error_size);
    let omitted = bound_pending_completion(pending(&with_error), marked_size).unwrap();
    assert_eq!(omitted.event, marked);
    // Below the bare size the failure record carries neither usage field.
    let failed = bound_pending_completion(pending(&with_error), bare - 1).unwrap();
    assert_eq!(failed.status_state, SessionState::Failed);
    assert_eq!(failed.event.message, "");
    assert_eq!(
        failed.event.error.as_deref(),
        Some(
            format!(
                "provider result of {bare} bytes exceeds the {} byte event limit",
                bare - 1
            )
            .as_str()
        )
    );
    assert_eq!(failed.event.usage, None);
    assert_eq!(failed.event.usage_error, None);
}

#[test]
fn monitor_failure_publishes_failed_status_with_sanitized_error() {
    let (_directory, store) = fixture(SessionState::Working);
    let claimed = claim(&store, &[]).unwrap();
    let receipt = claimed.receipt().clone();
    Report::monitor_failure(&store, FirstPartyCli::Codex, "monitor\r\u{1b}[0m\n\t").unwrap();
    let status = store.status().unwrap();
    assert_eq!(status.state, SessionState::Failed);
    assert_eq!(status.error.as_deref(), Some("monitor\\r\\u{1b}[0m\n\t"));
    let event = store.event_strict(&receipt.event_file).unwrap();
    assert_eq!(event.error.as_deref(), Some("monitor\\r\\u{1b}[0m\n\t"));
    assert!(current_claim_token(&store).unwrap().is_none());
}

#[test]
fn delivery_refusal_publishes_error_with_each_passed_rollback_state() {
    for rollback_state in [SessionState::Ready, SessionState::Failed] {
        let (_directory, store) = fixture(SessionState::Working);
        let claimed = claim(&store, &[]).unwrap();
        let claim_path = store.record(CoreRecord::TurnClaim).path().to_owned();
        {
            let _lock = store.lock().unwrap();
            assert!(
                settle_delivery_refusal_locked(
                    store.directory(),
                    &claim_path,
                    claimed.token(),
                    rollback_state.clone(),
                    "delivery refused".to_owned(),
                )
                .unwrap()
            );
        }
        let status = store.status().unwrap();
        assert_eq!(status.state, rollback_state);
        assert_eq!(status.error.as_deref(), Some("delivery refused"));
        refusal_event(&store, claimed.token(), "delivery refused");
        assert!(current_claim_token(&store).unwrap().is_none());
    }
}

#[test]
fn report_producers_preserve_text_and_require_matching_cancel_intent() {
    session::tests::with_fixed_time(|| {
        let text = "a\r\u{1b}[0m\n\t";
        // Expected text is independent of terminal_safe_text and EventOutcome.
        for (kind, intent, expected_message, expected_error, expected_cancelled) in [
            ("complete", "absent", text, None, false),
            ("fail", "absent", "", Some("a\\r\\u{1b}[0m\n\t"), false),
            (
                "cancelled",
                "matching",
                "",
                Some("cancelled: a\\r\\u{1b}[0m\n\t"),
                true,
            ),
            ("cancelled", "absent", "", Some("a\\r\\u{1b}[0m\n\t"), false),
            (
                "cancelled",
                "different",
                "",
                Some("a\\r\\u{1b}[0m\n\t"),
                false,
            ),
        ] {
            let (_directory, store) = fixture(SessionState::Working);
            let claimed = claim(&store, &[]).unwrap();
            let receipt = claimed.receipt().clone();
            if intent != "absent" {
                let token = if intent == "matching" {
                    claimed.token()
                } else {
                    "1-2-3"
                };
                assert!(intent == "matching" || token != claimed.token());
                store
                    .record(CoreRecord::Cancel)
                    .write_json(&serde_json::json!({
                        "schema": 1,
                        "request_id": receipt.request_id,
                        "claim_token": token,
                        "created_unix_ms": 1
                    }))
                    .unwrap();
            }
            let report = Report::for_claim(&store, FirstPartyCli::Pi, Some(claimed.token()))
                .with_provenance(Some("signal"))
                .with_usage(Some(sample_usage()), None);
            let provider_session_id = Some("provider-session".to_owned());
            let turn_id = Some("provider-turn".to_owned());
            match kind {
                "complete" => report.complete(text, provider_session_id, turn_id),
                "fail" => report.fail(text, provider_session_id, turn_id),
                _ => report.cancelled(text, provider_session_id, turn_id),
            }
            .unwrap();
            let expected = SessionEvent {
                cancelled: expected_cancelled,
                provider: "pi".into(),
                message: expected_message.into(),
                error: expected_error.map(str::to_owned),
                provider_session_id: Some("provider-session".into()),
                turn_id: Some("provider-turn".into()),
                created_unix_ms: Some(123456789),
                provenance: Some("signal".into()),
                usage: Some(sample_usage()),
                usage_error: None,
            };
            assert_eq!(
                store.event_strict(&receipt.event_file).unwrap(),
                expected,
                "{kind}/{intent}"
            );
            let status = store.status().unwrap();
            assert_eq!(status.state, SessionState::Ready, "{kind}/{intent}");
            assert_eq!(status.error.as_deref(), expected_error, "{kind}/{intent}");
            assert!(current_claim_token(&store).unwrap().is_none());
        }
    });
}

#[test]
fn outcome_constructor_preserves_event_bytes_without_preparing_text() {
    // Independent wire expectations: do not build these through the constructor or
    // replace the raw legacy/recovery fixtures elsewhere with EventOutcome values.
    for (outcome, provenance, usage_error, expected) in [
        (
            EventOutcome::Success("answer\n\u{1b}".into()),
            None,
            None,
            r#"{"provider":"pi","message":"answer\n\u001b","error":null,"provider_session_id":"session","turn_id":"turn","created_unix_ms":123}"#,
        ),
        (
            EventOutcome::Failure("failure\n\u{1b}".into()),
            None,
            None,
            r#"{"provider":"pi","message":"","error":"failure\n\u001b","provider_session_id":"session","turn_id":"turn","created_unix_ms":123}"#,
        ),
        (
            EventOutcome::ConfirmedCancelled("caller-prepared detail".into()),
            Some("signal".into()),
            Some("usage unavailable".into()),
            r#"{"cancelled":true,"provider":"pi","message":"","error":"caller-prepared detail","provider_session_id":"session","turn_id":"turn","created_unix_ms":123,"provenance":"signal","usage_error":"usage unavailable"}"#,
        ),
    ] {
        let event = outcome.into_event(
            provenance,
            "pi".into(),
            Some("session".into()),
            Some("turn".into()),
            123,
            Usage {
                usage: None,
                usage_error,
            },
        );
        assert_eq!(serde_json::to_string(&event).unwrap(), expected);
        assert_eq!(
            serde_json::from_str::<SessionEvent>(expected).unwrap(),
            event
        );
    }
}

#[test]
fn journal_predicate_accepts_legacy_event_bytes_and_round_trips_usage() {
    // An event this binary writes without usage has the bytes an older writer produced:
    // no usage field appears, so an old journal and its old event read as Committed.
    let legacy = event("legacy");
    let legacy_bytes = serde_json::to_vec_pretty(&legacy).unwrap();
    assert!(!String::from_utf8_lossy(&legacy_bytes).contains("usage"));
    let old_journal: PendingTurnCompletion = serde_json::from_str(&format!(
        r#"{{"schema":1,"claim_token":"1-2-3","event_file":"event-1-1.json","event":{},"status_error":null}}"#,
        String::from_utf8(legacy_bytes.clone()).unwrap()
    ))
    .unwrap();
    assert_eq!(old_journal.event.usage, None);
    assert_eq!(old_journal.event.usage_error, None);
    assert_eq!(
        journaled_event_state_of(&old_journal, &legacy_bytes, EVENT_READ_LIMIT).unwrap(),
        JournaledEventState::Committed
    );
    // The strict decoders read a legacy event and an event with usage alike.
    let decoded: SessionEvent = crate::native::session::record::decode(&legacy_bytes).unwrap();
    assert_eq!(decoded, legacy);
    let mut with_usage = event("usage");
    with_usage.usage = Some(sample_usage());
    let (_root, store) = fixture(SessionState::Working);
    let pending = PendingTurnCompletion::new("1-2-3", with_usage.clone(), None).unwrap();
    let path = store
        .record(CoreRecord::Events)
        .path()
        .join(&pending.event_file);
    RecordStore::at(&path).write_json(&pending.event).unwrap();
    let bytes = fs::read(&path).unwrap();
    assert_eq!(
        journaled_event_state_of(&pending, &bytes, EVENT_READ_LIMIT).unwrap(),
        JournaledEventState::Committed
    );
    let decoded: SessionEvent = crate::native::session::record::decode(&bytes).unwrap();
    assert_eq!(decoded, with_usage);
    assert_eq!(
        Reader::open_unchecked(store.directory())
            .event_strict(&pending.event_file)
            .unwrap(),
        with_usage
    );
    // An older binary would drop the fields and see Mismatched: the declared no-downgrade
    // boundary while a session's turn is journaled.
    let mut dropped = pending.event.clone();
    dropped.usage = None;
    assert_ne!(serde_json::to_vec_pretty(&dropped).unwrap(), bytes);
}

#[test]
fn report_usage_never_changes_the_recorded_outcome() {
    for (kind, cancelled_flag) in [("complete", false), ("fail", false), ("cancelled", false)] {
        let (_root, store) = hold_fixture(SessionState::Working);
        let claimed = claim(&store, &[]).unwrap();
        let token = claimed.token().to_owned();
        claimed.retain();
        let report = Report::for_claim(&store, FirstPartyCli::Pi, Some(&token))
            .with_usage(Some(sample_usage()), None);
        match kind {
            "complete" => report.complete("done", None, None).unwrap(),
            "fail" => report.fail("broken", None, None).unwrap(),
            _ => report.cancelled("stopped", None, None).unwrap(),
        }
        let paths = crate::native::session::primitives::event_paths(store.directory()).unwrap();
        let event: SessionEvent = read_json(&paths[0]).unwrap();
        assert_eq!(event.usage, Some(sample_usage()), "{kind}");
        assert_eq!(event.usage_error, None, "{kind}");
        // No cancel intent was recorded, so `cancelled` is an ordinary failure here.
        assert_eq!(event.cancelled, cancelled_flag, "{kind}");
        assert_eq!(event.error.is_some(), kind != "complete", "{kind}");
        let request_id = requests::list(&Reader::open_unchecked(store.directory()))
            .unwrap()
            .receipts[0]
            .request_id
            .clone();
        let value =
            query::request_result(&Reader::open_unchecked(store.directory()), &request_id).unwrap();
        assert_eq!(value["usage"]["total_tokens"], 17491, "{kind}");
        assert_eq!(value["usage_reason"], serde_json::Value::Null, "{kind}");
        assert_eq!(
            value["request_state"],
            if kind == "complete" {
                "completed"
            } else {
                "failed"
            },
            "{kind}"
        );
    }
}

#[test]
fn provenance_is_optional_byte_compatible_and_old_journal_readers_lose_it() {
    let legacy = br#"{"provider":"codex","message":"legacy","error":null,"provider_session_id":"provider-session","turn_id":"provider-turn","created_unix_ms":1}"#;
    let decoded: SessionEvent = serde_json::from_slice(legacy).unwrap();
    assert_eq!(decoded.provenance, None);
    assert_eq!(serde_json::to_vec(&decoded).unwrap(), legacy);
    let mut marked = decoded;
    marked.provenance = Some("codex_notify".into());
    let journal = PendingTurnCompletion::new("1-2-3", marked, None).unwrap();
    let bytes = serde_json::to_vec_pretty(&journal.event).unwrap();
    let encoded = serde_json::to_vec(&journal).unwrap();
    let decoded: PendingTurnCompletion = serde_json::from_slice(&encoded).unwrap();
    assert_eq!(
        journaled_event_state_of(&decoded, &bytes, EVENT_READ_LIMIT).unwrap(),
        JournaledEventState::Committed
    );
    // Actual pre-provenance event shape (unknown fields ignored), inside a pending journal.
    #[derive(Deserialize, Serialize)]
    struct OldEvent {
        provider: String,
        message: String,
        error: Option<String>,
        provider_session_id: Option<String>,
        turn_id: Option<String>,
        created_unix_ms: Option<u128>,
    }
    #[derive(Deserialize)]
    struct OldJournal {
        event: OldEvent,
    }
    let old: OldJournal = serde_json::from_slice(&encoded).unwrap();
    let mut dropped: PendingTurnCompletion = serde_json::from_slice(&encoded).unwrap();
    dropped.event = serde_json::from_value(serde_json::to_value(old.event).unwrap()).unwrap();
    assert_eq!(
        journaled_event_state_of(&dropped, &bytes, EVENT_READ_LIMIT).unwrap(),
        JournaledEventState::Mismatched
    );
}

#[test]
fn provenance_survives_each_completion_publication_fault_boundary() {
    let mut journal_only = false;
    let mut journal_and_event = false;
    for budget in 0..40 {
        let (_root, store) = hold_fixture(SessionState::Working);
        let claimed = claim(&store, &[]).unwrap();
        let token = claimed.token().to_owned();
        let request_id = claimed.receipt().request_id.clone();
        claimed.retain();
        let outcome = with_fault_budget(budget, || {
            Report::for_claim(&store, FirstPartyCli::Codex, Some(&token))
                .with_provenance(Some("codex_notify"))
                .complete("done", Some("thread".into()), Some("turn".into()))
        });
        if let Err(error) = &outcome {
            assert!(injected_fault(error), "{error:#}");
        }
        let reader = Reader::open_unchecked(store.directory());
        let journal: Option<PendingTurnCompletion> = reader
            .record(CoreRecord::Completion)
            .optional_json_with(|text| serde_json::from_str(text))
            .unwrap();
        if let Some(journal) = journal {
            assert_eq!(journal.event.provenance.as_deref(), Some("codex_notify"));
            if reader.events().unwrap().is_empty() {
                journal_only = true;
            } else {
                journal_and_event = true;
            }
        } else if reader.events().unwrap().is_empty() {
            continue;
        }
        recover_pending_completion(store.directory()).unwrap();
        let events = reader.events().unwrap();
        assert_eq!(events.len(), 1);
        let event: SessionEvent = read_json(&events[0]).unwrap();
        assert_eq!(event.provenance.as_deref(), Some("codex_notify"));
        let result = query::request_result(&reader, &request_id).unwrap();
        assert_eq!(result["request_state"], "completed");
        assert_eq!(
            reader
                .event_strict(events[0].file_name().unwrap().to_str().unwrap())
                .unwrap()
                .provenance,
            event.provenance
        );
        if outcome.is_ok() {
            assert!(journal_only && journal_and_event);
            return;
        }
    }
    panic!("publication did not finish within the fault sweep");
}

#[test]
fn stale_and_duplicate_reports_never_rewrite_winning_provenance_in_either_order() {
    for (first, second) in [
        ("codex_notify", "codex_transcript_task_complete"),
        ("codex_transcript_task_complete", "codex_notify"),
    ] {
        for failure in [false, true] {
            let (_root, store) = fixture(SessionState::Working);
            let claim = claim(&store, &[]).unwrap();
            let report = Report::for_claim(&store, FirstPartyCli::Codex, Some(claim.token()))
                .with_provenance(Some(first));
            if failure {
                report
                    .fail("failed", Some("thread".into()), Some("turn".into()))
                    .unwrap();
            } else {
                report
                    .complete("done", Some("thread".into()), Some("turn".into()))
                    .unwrap();
            }
            let reader = Reader::open_unchecked(store.directory());
            let path = reader.events().unwrap().pop().unwrap();
            let before = fs::read(&path).unwrap();
            Report::for_claim(&store, FirstPartyCli::Codex, Some(claim.token()))
                .with_provenance(Some(second))
                .complete("stale", Some("thread".into()), Some("turn".into()))
                .unwrap();
            let next = turn::claim(&store, &[]).unwrap();
            update_status(store.directory(), SessionState::Claimed, None, None).unwrap();
            update_status(store.directory(), SessionState::Working, None, None).unwrap();
            Report::for_claim(&store, FirstPartyCli::Codex, Some(next.token()))
                .with_provenance(Some(second))
                .fail(
                    "duplicate identity",
                    Some("thread".into()),
                    Some("turn".into()),
                )
                .unwrap();
            assert_eq!(fs::read(&path).unwrap(), before);
            assert_eq!(reader.events().unwrap().len(), 1);
            assert_eq!(
                reader
                    .event_strict(path.file_name().unwrap().to_str().unwrap())
                    .unwrap()
                    .provenance
                    .as_deref(),
                Some(first)
            );
        }
    }
}

#[test]
fn claim_currency_policy_table_and_locked_execution() {
    use ClaimState::{Any, NotEnded, Turn};
    use ClaimTombstone::{Ignored, Refused};
    let states = [
        (SessionState::Launching, true, false),
        (SessionState::Running, true, true),
        (SessionState::AwaitingInitialInput, true, false),
        (SessionState::Ready, true, false),
        (SessionState::Claimed, true, false),
        (SessionState::Working, true, true),
        (SessionState::ResumePending, true, true),
        (SessionState::Exited, false, false),
        (SessionState::Failed, false, false),
        (SessionState::Closed, false, false),
        (SessionState::Unknown("future-state".into()), true, false),
    ];
    for (state, not_ended, turn) in states {
        let (_directory, store) = fixture(state.clone());
        fs::write(store.record(CoreRecord::TurnClaim).path(), b"expected\n").unwrap();
        for (policy, accepted) in [(Any, true), (NotEnded, not_ended), (Turn, turn)] {
            let guard = ClaimCurrency {
                expected: Some("expected"),
                state: policy,
                tombstone: Ignored,
                expires: None,
            };
            assert_eq!(
                guard.check(&store).unwrap(),
                if accepted {
                    Ok(())
                } else {
                    Err(StaleClaim::State(state.clone()))
                }
            );
        }
    }
    let (_directory, store) = fixture(SessionState::Working);
    let mut guard = ClaimCurrency {
        expected: Some("expected"),
        state: Any,
        tombstone: Ignored,
        expires: None,
    };
    for token in [None, Some("successor")] {
        if let Some(token) = token {
            fs::write(store.record(CoreRecord::TurnClaim).path(), token.as_bytes()).unwrap();
        }
        assert_eq!(guard.check(&store).unwrap(), Err(StaleClaim::Changed));
        assert_eq!(
            guard.run(&store, || panic!("stale claim wrote")).unwrap(),
            Err::<(), _>(StaleClaim::Changed)
        );
    }
    fs::write(store.record(CoreRecord::TurnClaim).path(), b"expected").unwrap();
    for expiry in [None, Some(u128::MAX), Some(0)] {
        guard.expires = expiry;
        assert_eq!(
            guard.check(&store).unwrap(),
            if expiry == Some(0) {
                Err(StaleClaim::Expired)
            } else {
                Ok(())
            }
        );
    }
    guard.expires = None;
    store
        .record(CoreRecord::Closed)
        .write_json(&store.status().unwrap())
        .unwrap();
    for (policy, verdict) in [(Ignored, Ok(())), (Refused, Err(StaleClaim::Tombstone))] {
        guard.tombstone = policy;
        assert_eq!(guard.check(&store).unwrap(), verdict);
    }
    guard.tombstone = Ignored;
    let lock = store.lock().unwrap();
    assert_eq!(
        guard
            .try_run(&store, || panic!("busy claim wrote"))
            .unwrap(),
        Err::<(), _>(StaleClaim::Busy)
    );
    drop(lock);
    assert_eq!(
        guard
            .run(&store, || {
                assert!(store.try_lock()?.is_none());
                Ok(42)
            })
            .unwrap(),
        Ok(42)
    );
    assert_eq!(
        guard
            .try_run(&store, || {
                assert!(store.try_lock()?.is_none());
                Ok(43)
            })
            .unwrap(),
        Ok(43)
    );
    assert!(store.try_lock().unwrap().is_some());
}

const REPORT_OUTCOMES: [&str; 3] = ["complete", "fail", "cancelled"];

/// Sends one outcome through the adapters' `Report` interface.
fn report_outcome(
    report: &Report<'_>,
    outcome: &str,
    provider_session_id: Option<&str>,
    turn_id: Option<&str>,
) -> Result<()> {
    let provider_session_id = provider_session_id.map(str::to_owned);
    let turn_id = turn_id.map(str::to_owned);
    match outcome {
        "complete" => report.complete("admitted answer", provider_session_id, turn_id),
        "fail" => report.fail("admitted failure", provider_session_id, turn_id),
        "cancelled" => report.cancelled("admitted interruption", provider_session_id, turn_id),
        other => unreachable!("{other}"),
    }
}

/// Writes any session state without the transition table, as a concurrent lifecycle writer
/// can leave it between a provider signal and its report.
fn force_state(store: &Store, state: SessionState) {
    let mut status = store.status().unwrap();
    status.state = state;
    store.write_status(&status).unwrap();
}

/// Snapshot taken after the lifecycle lock file exists, so a refused report that takes the
/// lock compares equal when it writes nothing else.
fn locked_snapshot(directory: &Path, store: &Store) -> std::collections::BTreeMap<String, Vec<u8>> {
    drop(store.lock().unwrap());
    snapshot_directory(directory)
}

fn write_cancel_intent(store: &Store, request_id: &str, claim_token: &str) {
    store
        .record(CoreRecord::Cancel)
        .write_json(&serde_json::json!({
            "schema": 1,
            "request_id": request_id,
            "claim_token": claim_token,
            "created_unix_ms": 1
        }))
        .unwrap();
}

#[test]
fn report_without_a_claim_or_token_is_a_silent_no_op_for_every_outcome() {
    for outcome in REPORT_OUTCOMES {
        for initial in [false, true] {
            let (directory, store) = fixture(SessionState::Working);
            // Recovery refuses this journal (no claim, no committed event), so a report that
            // reached recovery would fail instead of returning.
            let pending = PendingTurnCompletion::new("1-2-3", event("unpublished"), None).unwrap();
            store.write_completion(&pending).unwrap();
            let before = snapshot_directory(directory.path());
            let report = if initial {
                Report::initial(&store, FirstPartyCli::Claude)
            } else {
                Report::for_claim(&store, FirstPartyCli::Claude, None)
            };
            report_outcome(
                &report,
                outcome,
                Some("provider-session"),
                Some("provider-turn"),
            )
            .unwrap();
            assert_eq!(
                snapshot_directory(directory.path()),
                before,
                "{outcome}/{initial}"
            );
            assert!(recover_pending_completion(store.directory()).is_err());
        }
    }
}

#[test]
fn report_claim_reads_keep_their_error_modes_for_every_outcome() {
    for outcome in REPORT_OUTCOMES {
        // Without a report token the claim is read before the lifecycle lock is taken.
        let (directory, store) = fixture(SessionState::Working);
        fs::create_dir(store.record(CoreRecord::TurnClaim).path()).unwrap();
        let before = snapshot_directory(directory.path());
        let error = report_outcome(
            &Report::for_claim(&store, FirstPartyCli::Codex, None),
            outcome,
            None,
            None,
        )
        .unwrap_err();
        assert_eq!(
            error.to_string(),
            "failed to inspect native turn claim",
            "{outcome}"
        );
        assert_eq!(snapshot_directory(directory.path()), before, "{outcome}");

        // With a report token the claim is read only after the state is accepted.
        for state in [SessionState::Working, SessionState::Ready] {
            let (directory, store) = fixture(SessionState::Working);
            fs::create_dir(store.record(CoreRecord::TurnClaim).path()).unwrap();
            force_state(&store, state.clone());
            let before = locked_snapshot(directory.path(), &store);
            let result = report_outcome(
                &Report::for_claim(&store, FirstPartyCli::Codex, Some("1-2-3")),
                outcome,
                None,
                None,
            );
            if state == SessionState::Working {
                assert_eq!(
                    result.unwrap_err().to_string(),
                    "failed to inspect native turn claim",
                    "{outcome}"
                );
            } else {
                result.unwrap();
            }
            assert_eq!(snapshot_directory(directory.path()), before, "{outcome}");
        }

        // A missing claim file is not current.
        let (directory, store) = fixture(SessionState::Working);
        let before = locked_snapshot(directory.path(), &store);
        report_outcome(
            &Report::for_claim(&store, FirstPartyCli::Codex, Some("1-2-3")),
            outcome,
            None,
            None,
        )
        .unwrap();
        assert_eq!(snapshot_directory(directory.path()), before, "{outcome}");
    }
}

#[test]
fn stale_report_tokens_are_refused_for_every_outcome() {
    for outcome in REPORT_OUTCOMES {
        let (directory, store) = fixture(SessionState::Working);
        let stale = claim(&store, &[]).unwrap();
        let stale_token = stale.token().to_owned();
        drop(stale);
        let current = claim(&store, &[]).unwrap();
        let current_token = current.token().to_owned();
        // Intent recorded for the stale token cannot make its report current.
        write_cancel_intent(&store, &current.receipt().request_id, &stale_token);
        current.retain();
        let before = locked_snapshot(directory.path(), &store);
        report_outcome(
            &Report::for_claim(&store, FirstPartyCli::Pi, Some(&stale_token)),
            outcome,
            Some("provider-session"),
            Some("provider-turn"),
        )
        .unwrap();
        assert_eq!(snapshot_directory(directory.path()), before, "{outcome}");
        assert_eq!(
            current_claim_token(&store).unwrap().as_deref(),
            Some(current_token.as_str()),
            "{outcome}"
        );
    }
}

#[test]
fn reports_are_admitted_only_in_the_turn_state_set_for_every_outcome() {
    let states = [
        (SessionState::Launching, false),
        (SessionState::Running, true),
        (SessionState::AwaitingInitialInput, false),
        (SessionState::Ready, false),
        (SessionState::Claimed, false),
        (SessionState::Working, true),
        (SessionState::ResumePending, true),
        (SessionState::Exited, false),
        (SessionState::Failed, false),
        (SessionState::Closed, false),
        (SessionState::Unknown("future-state".into()), false),
    ];
    for outcome in REPORT_OUTCOMES {
        for (state, turn) in states.clone() {
            let (directory, store) = fixture(SessionState::Working);
            let claimed = claim(&store, &[]).unwrap();
            let token = claimed.token().to_owned();
            claimed.retain();
            force_state(&store, state.clone());
            let before = locked_snapshot(directory.path(), &store);
            report_outcome(
                &Report::for_claim(&store, FirstPartyCli::Codex, Some(&token)),
                outcome,
                None,
                None,
            )
            .unwrap();
            if turn {
                assert_eq!(store.events().unwrap().len(), 1, "{outcome}/{state}");
                assert!(current_claim_token(&store).unwrap().is_none());
                assert_eq!(store.status().unwrap().state, SessionState::Ready);
            } else {
                assert_eq!(
                    snapshot_directory(directory.path()),
                    before,
                    "{outcome}/{state}"
                );
            }
        }
    }
}

#[test]
fn initial_reports_are_refused_after_the_providers_first_event_for_every_outcome() {
    for outcome in REPORT_OUTCOMES {
        for (earlier_provider, admitted) in
            [(FirstPartyCli::Claude, false), (FirstPartyCli::Codex, true)]
        {
            let (directory, store) = fixture(SessionState::Working);
            let first = claim(&store, &[]).unwrap();
            let first_token = first.token().to_owned();
            first.retain();
            Report::for_claim(&store, earlier_provider, Some(&first_token))
                .complete("earlier", None, None)
                .unwrap();
            let next = claim(&store, &[]).unwrap();
            let token = next.token().to_owned();
            next.retain();
            update_status(store.directory(), SessionState::Claimed, None, None).unwrap();
            update_status(store.directory(), SessionState::Working, None, None).unwrap();
            let before = locked_snapshot(directory.path(), &store);
            report_outcome(
                &Report::initial(&store, FirstPartyCli::Claude),
                outcome,
                Some("claude-session"),
                None,
            )
            .unwrap();
            if admitted {
                assert_eq!(store.events().unwrap().len(), 2, "{outcome}");
                assert!(current_claim_token(&store).unwrap().is_none());
            } else {
                assert_eq!(snapshot_directory(directory.path()), before, "{outcome}");
                assert_eq!(
                    current_claim_token(&store).unwrap().as_deref(),
                    Some(token.as_str())
                );
            }
        }
    }
}

#[test]
fn duplicate_provider_turns_are_refused_for_every_outcome() {
    for outcome in REPORT_OUTCOMES {
        for (provider, provider_session_id, turn_id, admitted) in [
            (FirstPartyCli::Codex, Some("thread"), Some("turn"), false),
            (FirstPartyCli::Pi, Some("thread"), Some("turn"), true),
            (FirstPartyCli::Codex, None, Some("turn"), true),
            (FirstPartyCli::Codex, Some("thread"), None, true),
        ] {
            let (directory, store) = fixture(SessionState::Working);
            let first = claim(&store, &[]).unwrap();
            let first_token = first.token().to_owned();
            first.retain();
            Report::for_claim(&store, FirstPartyCli::Codex, Some(&first_token))
                .complete("first", Some("thread".into()), Some("turn".into()))
                .unwrap();
            let next = claim(&store, &[]).unwrap();
            let token = next.token().to_owned();
            next.retain();
            update_status(store.directory(), SessionState::Claimed, None, None).unwrap();
            update_status(store.directory(), SessionState::Working, None, None).unwrap();
            let before = locked_snapshot(directory.path(), &store);
            report_outcome(
                &Report::for_claim(&store, provider, Some(&token)),
                outcome,
                provider_session_id,
                turn_id,
            )
            .unwrap();
            let case = format!("{outcome}/{provider:?}/{provider_session_id:?}/{turn_id:?}");
            if admitted {
                assert_eq!(store.events().unwrap().len(), 2, "{case}");
                assert!(current_claim_token(&store).unwrap().is_none(), "{case}");
            } else {
                assert_eq!(snapshot_directory(directory.path()), before, "{case}");
            }
        }
    }
}

#[test]
fn unreadable_status_fails_every_outcome_before_the_claim_is_compared() {
    for outcome in REPORT_OUTCOMES {
        for missing in [true, false] {
            for stale in [false, true] {
                let (directory, store) = fixture(SessionState::Working);
                let claimed = claim(&store, &[]).unwrap();
                let token = claimed.token().to_owned();
                claimed.retain();
                let status_path = store.record(CoreRecord::Status).path().to_owned();
                if missing {
                    fs::remove_file(&status_path).unwrap();
                } else {
                    fs::write(&status_path, b"{").unwrap();
                }
                let report_token = if stale {
                    "stale-token".to_owned()
                } else {
                    token.clone()
                };
                let before = locked_snapshot(directory.path(), &store);
                let error = report_outcome(
                    &Report::for_claim(&store, FirstPartyCli::Codex, Some(&report_token)),
                    outcome,
                    Some("thread"),
                    Some("turn"),
                )
                .unwrap_err();
                let expected = if missing {
                    format!("failed to read {}", status_path.display())
                } else {
                    format!("invalid JSON in {}", status_path.display())
                };
                let case = format!("{outcome}/missing={missing}/stale={stale}");
                assert_eq!(error.to_string(), expected, "{case}");
                assert_eq!(snapshot_directory(directory.path()), before, "{case}");
            }
        }
    }
}

#[test]
fn report_admission_runs_recovery_then_initial_gate_then_currency_then_duplicate_scan() {
    for outcome in REPORT_OUTCOMES {
        // Recovery runs before every gate: a journal of another claim fails each report,
        // including one that a gate would refuse.
        for refused_by in ["stale-token", "initial", "state"] {
            let (directory, store) = fixture(SessionState::Working);
            let first = claim(&store, &[]).unwrap();
            let first_token = first.token().to_owned();
            first.retain();
            Report::for_claim(&store, FirstPartyCli::Claude, Some(&first_token))
                .complete("earlier", None, None)
                .unwrap();
            let next = claim(&store, &[]).unwrap();
            let token = next.token().to_owned();
            next.retain();
            update_status(store.directory(), SessionState::Claimed, None, None).unwrap();
            update_status(store.directory(), SessionState::Working, None, None).unwrap();
            let pending = PendingTurnCompletion::new("1-2-3", event("other claim"), None).unwrap();
            store.write_completion(&pending).unwrap();
            let report = match refused_by {
                "stale-token" => Report::for_claim(&store, FirstPartyCli::Claude, Some("1-2-4")),
                "initial" => Report::initial(&store, FirstPartyCli::Claude),
                _ => {
                    force_state(&store, SessionState::Ready);
                    Report::for_claim(&store, FirstPartyCli::Claude, Some(&token))
                }
            };
            let before = locked_snapshot(directory.path(), &store);
            let error = report_outcome(&report, outcome, None, None).unwrap_err();
            assert_eq!(
                error.to_string(),
                "pending native completion belongs to a different turn claim",
                "{outcome}/{refused_by}"
            );
            assert_eq!(
                snapshot_directory(directory.path()),
                before,
                "{outcome}/{refused_by}"
            );
        }

        // The initial gate runs before the status is read.
        let (directory, store) = fixture(SessionState::Working);
        let first = claim(&store, &[]).unwrap();
        let first_token = first.token().to_owned();
        first.retain();
        Report::for_claim(&store, FirstPartyCli::Claude, Some(&first_token))
            .complete("earlier", None, None)
            .unwrap();
        let next = claim(&store, &[]).unwrap();
        next.retain();
        fs::remove_file(store.record(CoreRecord::Status).path()).unwrap();
        let before = locked_snapshot(directory.path(), &store);
        report_outcome(
            &Report::initial(&store, FirstPartyCli::Claude),
            outcome,
            None,
            None,
        )
        .unwrap();
        assert_eq!(snapshot_directory(directory.path()), before, "{outcome}");

        // Currency runs before the duplicate scan reads any event.
        for current in [false, true] {
            let (directory, store) = fixture(SessionState::Working);
            let claimed = claim(&store, &[]).unwrap();
            let token = claimed.token().to_owned();
            claimed.retain();
            fs::write(
                store
                    .record(CoreRecord::Events)
                    .path()
                    .join(Store::new_event_file_name().unwrap()),
                b"{",
            )
            .unwrap();
            let report_token = if current { token } else { "1-2-4".to_owned() };
            let before = locked_snapshot(directory.path(), &store);
            let result = report_outcome(
                &Report::for_claim(&store, FirstPartyCli::Codex, Some(&report_token)),
                outcome,
                Some("thread"),
                Some("turn"),
            );
            assert_eq!(result.is_err(), current, "{outcome}/current={current}");
            assert_eq!(
                snapshot_directory(directory.path()),
                before,
                "{outcome}/current={current}"
            );
        }
    }
}

#[test]
fn every_outcome_waits_for_the_lock_and_recovers_a_prior_completion_first() {
    use crate::native::session::primitives::close_io_test::{self, Point};
    use std::sync::mpsc;
    for outcome in REPORT_OUTCOMES {
        let (_directory, store) = fixture(SessionState::Working);
        let claimed = claim(&store, &[]).unwrap();
        let token = claimed.token().to_owned();
        let name = claimed.receipt().event_file.clone();
        // Matching intent would confirm a cancellation if the report were admitted.
        write_cancel_intent(&store, &claimed.receipt().request_id, &token);
        claimed.retain();
        let lock = store.lock().unwrap();
        let mut pending =
            PendingTurnCompletion::new(&token, event("earlier completion"), None).unwrap();
        pending.event_file = name.clone();
        store.write_completion(&pending).unwrap();
        let directory = store.directory().to_owned();
        let (reached, lock_attempt) = mpsc::channel();
        let (finished, done) = mpsc::channel();
        let writer = std::thread::spawn(move || {
            let store = Store::open_unchecked(directory);
            // The checkpoint runs right before the blocking call of every lock; only the
            // lifecycle lock's attempt is reported, and only the first one.
            let mut acquiring = None;
            let mut reached = Some(reached);
            let result = close_io_test::during(
                move |point| match point {
                    Point::BeforeLock(name) => acquiring = Some(name),
                    Point::BlockingLock if acquiring == Some("turn claim lifecycle") => {
                        if let Some(reached) = reached.take() {
                            reached.send(()).unwrap();
                        }
                    }
                    _ => {}
                },
                || {
                    report_outcome(
                        &Report::for_claim(&store, FirstPartyCli::Codex, Some(&token)),
                        outcome,
                        Some("provider-session"),
                        Some("provider-turn"),
                    )
                },
            );
            finished.send(result).unwrap();
        });
        // The timeout only bounds a report that never attempts the lifecycle lock.
        lock_attempt
            .recv_timeout(Duration::from_secs(10))
            .unwrap_or_else(|error| {
                panic!("{outcome}: the report never attempted the lifecycle lock: {error}")
            });
        // The report is at the lock this test holds: nothing it does under the lock has run.
        let journal = store
            .record(CoreRecord::Completion)
            .bytes()
            .unwrap()
            .unwrap_or_else(|| panic!("{outcome}: recovery ran before the lifecycle lock"));
        let journal: PendingTurnCompletion = serde_json::from_slice(&journal).unwrap();
        assert_eq!(
            (journal.claim_token, journal.event_file, journal.event),
            (
                pending.claim_token.clone(),
                pending.event_file.clone(),
                pending.event.clone()
            ),
            "{outcome}"
        );
        assert!(store.events().unwrap().is_empty(), "{outcome}");
        assert_eq!(
            current_claim_token(&store).unwrap().as_deref(),
            Some(pending.claim_token.as_str()),
            "{outcome}"
        );
        assert!(
            matches!(done.try_recv(), Err(mpsc::TryRecvError::Empty)),
            "{outcome}: the report finished while the lifecycle lock was held"
        );
        drop(lock);
        done.recv_timeout(Duration::from_secs(5)).unwrap().unwrap();
        writer.join().unwrap();
        assert_eq!(
            store.event_strict(&name).unwrap(),
            event("earlier completion"),
            "{outcome}"
        );
        assert_eq!(store.events().unwrap().len(), 1, "{outcome}");
        assert!(current_claim_token(&store).unwrap().is_none());
        assert_eq!(store.status().unwrap().state, SessionState::Ready);
        assert!(store.status().unwrap().error.is_none());
        assert!(
            store
                .record(CoreRecord::Completion)
                .bytes()
                .unwrap()
                .is_none()
        );
    }
}

/// Runs `report` and, at each status-lock attempt, asks a second handle in this process
/// whether the lifecycle lock is held. Recovery and the commit write the status only under
/// the lifecycle lock, so every attempt must find it held. Returns one entry per attempt.
fn lifecycle_lock_held_at_status_writes(
    store: &Store,
    report: impl FnOnce() -> Result<()>,
) -> (Result<()>, Vec<bool>) {
    use crate::native::session::primitives::close_io_test::{self, Point};
    use std::{cell::RefCell, rc::Rc};
    let directory = store.directory().to_owned();
    let observed = Rc::new(RefCell::new(Vec::new()));
    let record = Rc::clone(&observed);
    let result = close_io_test::during(
        move |point| {
            if point == Point::BeforeLock("status") {
                let held = Store::open_unchecked(&directory)
                    .try_lock()
                    .unwrap()
                    .is_none();
                record.borrow_mut().push(held);
            }
        },
        report,
    );
    let observed = observed.borrow().clone();
    (result, observed)
}

#[test]
fn every_outcome_holds_the_lifecycle_lock_while_it_recovers_a_prior_completion() {
    for outcome in REPORT_OUTCOMES {
        let (_directory, store) = fixture(SessionState::Working);
        let claimed = claim(&store, &[]).unwrap();
        let token = claimed.token().to_owned();
        let name = claimed.receipt().event_file.clone();
        claimed.retain();
        let mut pending =
            PendingTurnCompletion::new(&token, event("earlier completion"), None).unwrap();
        pending.event_file = name.clone();
        store.write_completion(&pending).unwrap();
        let (result, held) = lifecycle_lock_held_at_status_writes(&store, || {
            report_outcome(
                &Report::for_claim(&store, FirstPartyCli::Codex, Some(&token)),
                outcome,
                Some("provider-session"),
                Some("provider-turn"),
            )
        });
        result.unwrap();
        assert!(!held.is_empty(), "{outcome}: recovery wrote no status");
        assert!(
            held.iter().all(|held| *held),
            "{outcome}: the lifecycle lock was free during recovery: {held:?}"
        );
        assert!(store.try_lock().unwrap().is_some(), "{outcome}");
        assert_eq!(
            store.event_strict(&name).unwrap(),
            event("earlier completion"),
            "{outcome}"
        );
        assert_eq!(store.events().unwrap().len(), 1, "{outcome}");
        assert!(current_claim_token(&store).unwrap().is_none());
        assert_eq!(store.status().unwrap().state, SessionState::Ready);
        assert!(store.status().unwrap().error.is_none());
        assert!(
            store
                .record(CoreRecord::Completion)
                .bytes()
                .unwrap()
                .is_none()
        );
    }
}

#[test]
fn every_admitted_outcome_holds_the_lifecycle_lock_while_it_commits() {
    for (outcome, message, error, cancelled) in [
        ("complete", "admitted answer", None, false),
        ("fail", "", Some("admitted failure"), false),
        (
            "cancelled",
            "",
            Some("cancelled: admitted interruption"),
            true,
        ),
    ] {
        let (_directory, store) = fixture(SessionState::Working);
        let claimed = claim(&store, &[]).unwrap();
        let token = claimed.token().to_owned();
        let name = claimed.receipt().event_file.clone();
        if cancelled {
            write_cancel_intent(&store, &claimed.receipt().request_id, &token);
        }
        claimed.retain();
        let (result, held) = lifecycle_lock_held_at_status_writes(&store, || {
            report_outcome(
                &Report::for_claim(&store, FirstPartyCli::Codex, Some(&token)),
                outcome,
                Some("provider-session"),
                Some("provider-turn"),
            )
        });
        result.unwrap();
        assert!(!held.is_empty(), "{outcome}: the commit wrote no status");
        assert!(
            held.iter().all(|held| *held),
            "{outcome}: the lifecycle lock was free during the commit: {held:?}"
        );
        assert!(store.try_lock().unwrap().is_some(), "{outcome}");
        let published = store.event_strict(&name).unwrap();
        assert_eq!(published.provider, "codex", "{outcome}");
        assert_eq!(published.message, message, "{outcome}");
        assert_eq!(published.error.as_deref(), error, "{outcome}");
        assert_eq!(published.cancelled, cancelled, "{outcome}");
        assert_eq!(
            published.provider_session_id.as_deref(),
            Some("provider-session")
        );
        assert_eq!(published.turn_id.as_deref(), Some("provider-turn"));
        assert_eq!(store.events().unwrap().len(), 1, "{outcome}");
        assert!(current_claim_token(&store).unwrap().is_none());
        let status = store.status().unwrap();
        assert_eq!(status.state, SessionState::Ready, "{outcome}");
        assert_eq!(status.error.as_deref(), error, "{outcome}");
        assert!(
            store
                .record(CoreRecord::Completion)
                .bytes()
                .unwrap()
                .is_none()
        );
    }
}

// The three report admissions that list `events`: a correlated success and failure (the
// duplicate provider-turn scan runs only with a turn id) and Claude's initial report.
const LISTING_REPORTS: [&str; 3] = ["complete", "fail", "initial"];

fn listing_report(store: &Store, token: &str, case: &str) -> Result<()> {
    let correlated = Report::for_claim(store, FirstPartyCli::Codex, Some(token));
    match case {
        "complete" => correlated.complete(
            "done",
            Some("provider-session".to_owned()),
            Some("provider-turn".to_owned()),
        ),
        "fail" => correlated.fail(
            "failed",
            Some("provider-session".to_owned()),
            Some("provider-turn".to_owned()),
        ),
        "initial" => Report::initial(store, FirstPartyCli::Claude).complete("done", None, None),
        _ => unreachable!("{case}"),
    }
}

/// Moves the session's `events` directory outside it and leaves a directory link in its place.
#[cfg(unix)]
fn link_events_outside(store: &Store) -> (tempfile::TempDir, std::path::PathBuf) {
    let outside = tempfile::tempdir().unwrap();
    let target = outside.path().join("events");
    let events = store.record(CoreRecord::Events).path().to_owned();
    fs::rename(&events, &target).unwrap();
    std::os::unix::fs::symlink(&target, &events).unwrap();
    (outside, target)
}

#[test]
fn reports_list_a_missing_events_directory_as_empty_and_fail_at_their_commit() {
    // The empty listing admits the report; the commit's recovery then requires `events`,
    // so the journal and the Claim stay installed and nothing is created.
    for case in LISTING_REPORTS {
        let (_directory, store) = fixture(SessionState::Working);
        let claimed = claim(&store, &[]).unwrap();
        let token = claimed.token().to_owned();
        claimed.retain();
        fs::remove_dir(store.record(CoreRecord::Events).path()).unwrap();
        let error = listing_report(&store, &token, case).unwrap_err();
        assert_eq!(
            format!("{error:#}"),
            "events directory is missing",
            "{case}"
        );
        assert!(
            store.record(CoreRecord::Completion).path().exists(),
            "{case}"
        );
        assert_eq!(
            current_claim_token(&store).unwrap().as_deref(),
            Some(token.as_str()),
            "{case}"
        );
        assert!(!store.record(CoreRecord::Events).path().exists(), "{case}");
        assert_eq!(
            store.status().unwrap().state,
            SessionState::Working,
            "{case}"
        );
    }
}

#[test]
fn a_follow_up_claim_counts_a_missing_events_directory_as_no_events() {
    let (_directory, store) = fixture(SessionState::Ready);
    fs::remove_dir(store.record(CoreRecord::Events).path()).unwrap();
    let (claimed, baseline) = claim_ready(&store, "session-test", &[]).unwrap();
    assert_eq!(baseline, 0);
    assert_eq!(store.status().unwrap().state, SessionState::Claimed);
    assert_eq!(
        current_claim_token(&store).unwrap().as_deref(),
        Some(claimed.token())
    );
    drop(claimed);
    assert!(current_claim_token(&store).unwrap().is_none());
}

#[test]
fn the_turn_wait_reads_a_missing_events_directory_as_no_result_yet() {
    let (_directory, store) = fixture(SessionState::Ready);
    fs::remove_dir(store.record(CoreRecord::Events).path()).unwrap();
    update_status(
        store.directory(),
        SessionState::Failed,
        None,
        Some("provider exited".to_owned()),
    )
    .unwrap();
    let error = turn::wait(
        &store,
        0,
        None,
        Some("1-2-3"),
        Instant::now() + Duration::from_secs(5),
        Duration::from_secs(5),
        &mut || None,
    )
    .unwrap_err();
    assert_eq!(format!("{error:#}"), "provider exited");
}

#[cfg(unix)]
#[test]
fn reports_refuse_a_linked_events_directory_before_their_journal() {
    for case in LISTING_REPORTS {
        let (_directory, store) = fixture(SessionState::Working);
        let claimed = claim(&store, &[]).unwrap();
        let token = claimed.token().to_owned();
        claimed.retain();
        let (_outside, target) = link_events_outside(&store);
        let error = listing_report(&store, &token, case).unwrap_err();
        assert_eq!(
            format!("{error:#}"),
            "events directory is a symlink",
            "{case}"
        );
        assert!(
            !store.record(CoreRecord::Completion).path().exists(),
            "{case}"
        );
        assert_eq!(
            current_claim_token(&store).unwrap().as_deref(),
            Some(token.as_str()),
            "{case}"
        );
        assert_eq!(fs::read_dir(&target).unwrap().count(), 0, "{case}");
        assert_eq!(
            store.status().unwrap().state,
            SessionState::Working,
            "{case}"
        );
    }
}

#[cfg(unix)]
#[test]
fn a_follow_up_claim_refuses_a_linked_events_directory_and_releases_its_claim() {
    let (_directory, store) = fixture(SessionState::Ready);
    let (_outside, target) = link_events_outside(&store);
    write_json_atomic(&target.join("event-1-1.json"), &event("behind the link")).unwrap();
    let error = claim_ready(&store, "session-test", &[]).err().unwrap();
    assert_eq!(format!("{error:#}"), "events directory is a symlink");
    assert!(current_claim_token(&store).unwrap().is_none());
    assert_eq!(store.status().unwrap().state, SessionState::Ready);
}

#[cfg(unix)]
#[test]
fn the_turn_wait_refuses_a_linked_events_directory() {
    let (_directory, store) = fixture(SessionState::Ready);
    let (_outside, target) = link_events_outside(&store);
    // Behind the link stands a published result the wait would otherwise return.
    write_json_atomic(&target.join("event-1-1.json"), &event("behind the link")).unwrap();
    let error = turn::wait(
        &store,
        0,
        None,
        Some("1-2-3"),
        Instant::now() + Duration::from_secs(5),
        Duration::from_secs(5),
        &mut || None,
    )
    .unwrap_err();
    assert_eq!(format!("{error:#}"), "events directory is a symlink");
}

// An attached `ask` or `tell` wait runs Repair before its owner check. A live owner with its
// recorded creation time and another image cannot be judged: Repair fails with the conflict,
// so the attached wait returns that error at once and leaves the session's records as they
// were. Driven through the installed owner observation of this test process.
#[cfg(windows)]
#[test]
fn an_attached_wait_returns_repairs_error_for_an_image_conflict_at_the_recorded_creation_time() {
    use crate::native::terminal::ownership::NativeSessionOwner;
    let (directory, store) = fixture(SessionState::Working);
    let session_id = directory
        .path()
        .file_name()
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned();
    let pid = std::process::id();
    let live = terminal::windows_process_identity(pid).unwrap();
    let mut recorded = live.clone();
    recorded.executable_path.push_str(".other");
    store
        .write_owner(&NativeSessionOwner {
            pid,
            managed_session_id: Some(session_id),
            windows_process_identity: Some(recorded.clone()),
            ..Default::default()
        })
        .unwrap();
    let status = || fs::read(store.record(CoreRecord::Status).path()).unwrap();
    let before = status();
    let conflict = format!(
        "process {pid} cannot be judged: the live process has the recorded creation time and another image: recorded {:?}, live {:?}",
        terminal::WindowsIncarnation(recorded),
        terminal::WindowsIncarnation(live),
    );
    let requested = Duration::from_secs(20);
    let started = Instant::now();
    let error = turn::wait(
        &store,
        0,
        None,
        None,
        started + requested,
        requested,
        &mut || None,
    )
    .unwrap_err();
    assert_eq!(format!("{error:#}"), conflict);
    let error = wait_for_status(
        store.directory(),
        SessionState::Ready,
        Instant::now() + requested,
        requested,
    )
    .unwrap_err();
    assert_eq!(format!("{error:#}"), conflict);
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "{:?}",
        started.elapsed()
    );
    assert_eq!(status(), before);
    assert_eq!(store.status().unwrap().state, SessionState::Working);
}

// A failure after the claim file was created exclusively, before its receipt exists, removes
// that file: the session stays Ready and the next follow-up claims it.
#[test]
fn a_claim_creation_that_fails_after_its_file_exists_leaves_no_claim() {
    for case in ["directory sync", "token write", "receipt"] {
        let (_directory, store) = fixture(SessionState::Ready);
        let claim = || claim_ready(&store, "session-test", &[]).map(|_| ());
        let error = match case {
            "directory sync" => with_sync_failure(store.directory(), claim),
            "token write" => with_fault_at("writing the turn claim", claim),
            _ => {
                fs::write(store.record(CoreRecord::Requests).path(), b"").unwrap();
                let error = claim();
                fs::remove_file(store.record(CoreRecord::Requests).path()).unwrap();
                error
            }
        }
        .unwrap_err();
        assert!(
            injected_fault(&error) || injected_sync_failure(&error) || case == "receipt",
            "{case}: {error:#}"
        );
        assert!(current_claim_token(&store).unwrap().is_none(), "{case}");
        assert_eq!(store.status().unwrap().state, SessionState::Ready, "{case}");
        let (retry, _) = claim_ready(&store, "session-test", &[]).unwrap();
        assert_eq!(
            current_claim_token(&store).unwrap().as_deref(),
            Some(retry.token()),
            "{case}"
        );
    }
    // An installed claim stays as it is: the exclusive creation fails before any of this.
    let (_directory, store) = fixture(SessionState::Ready);
    write_private(store.record(CoreRecord::TurnClaim).path(), b"1-2-3\n").unwrap();
    let error = claim(&store, &[]).err().unwrap();
    assert!(format!("{error:#}").contains(session::TURN_ALREADY_CLAIMED));
    assert_eq!(
        current_claim_token(&store).unwrap().as_deref(),
        Some("1-2-3")
    );
}

// The follow-up's Claimed write fails after its replacement or before it, a sync fault lasts
// through its undoing, or the status cannot be read; each way the session is Ready without the
// claim, and the next follow-up claims it.
#[test]
fn a_claimed_status_write_that_fails_leaves_ready_without_a_claim() {
    for label in [
        "syncing a renamed record",
        "renaming a temporary record over its final path",
        "every sync of the session directory",
        "status unreadable",
    ] {
        let (_directory, store) = fixture(SessionState::Ready);
        let directory = store.directory().to_owned();
        let status = store.record(CoreRecord::Status).path().to_owned();
        // The sync fault lasts through the write, the restored `Ready` and the release. The
        // status cannot be read for the write and the read after it, and then can again.
        CLAIMED_WRITE_HOOK.set(Some(Box::new(move |publish| match label {
            "every sync of the session directory" => with_sync_failure(&directory, publish),
            "status unreadable" => {
                let bytes = fs::read(&status).unwrap();
                fs::remove_file(&status).unwrap();
                fs::create_dir(&status).unwrap();
                let published = publish();
                fs::remove_dir(&status).unwrap();
                fs::write(&status, bytes).unwrap();
                published
            }
            _ => with_fault_at(label, publish),
        })));
        let error = claim_ready(&store, "session-test", &[]).err().unwrap();
        assert!(current_claim_token(&store).unwrap().is_none(), "{label}");
        assert!(
            injected_fault(&error)
                || injected_sync_failure(&error)
                || format!("{error:#}")
                    .contains("failed to read the status after the Claimed write"),
            "{label}: {error:#}"
        );
        assert!(CLAIMED_WRITE_HOOK.with_borrow(Option::is_none));
        assert_eq!(
            store.status().unwrap().state,
            SessionState::Ready,
            "{label}"
        );
        let (retry, _) = claim_ready(&store, "session-test", &[]).unwrap();
        assert_eq!(
            store.status().unwrap().state,
            SessionState::Claimed,
            "{label}"
        );
        drop(retry);
        assert_eq!(
            store.status().unwrap().state,
            SessionState::Ready,
            "{label}"
        );
    }
}

// When `Ready` cannot be restored after `Claimed` became visible, the claim stays with it.
#[test]
fn a_claimed_status_that_cannot_be_undone_keeps_its_claim() {
    let (_directory, store) = fixture(SessionState::Ready);
    // Three boundaries pass: the write's last one, after its replacement, fails, and so does
    // every later one, the restore's first included. A removal of the claim file, if one
    // were attempted, would clear the fault first and succeed.
    CLAIMED_WRITE_HOOK.set(Some(Box::new(|publish| {
        with_fault_budget(3, || {
            with_step_at(
                "removing a record file",
                || with_fault_budget(0, || {}),
                publish,
            )
        })
    })));
    let error = claim_ready(&store, "session-test", &[]).err().unwrap();
    assert!(injected_fault(&error), "{error:#}");
    assert!(
        format!("{error:#}").contains("failed to restore the ready state"),
        "{error:#}"
    );
    assert_eq!(store.status().unwrap().state, SessionState::Claimed);
    assert!(current_claim_token(&store).unwrap().is_some());
}
