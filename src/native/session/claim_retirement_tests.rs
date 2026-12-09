//! Every release of a Claim first lets an adapter that installed a component for the session
//! retire the records that would let it treat the Claim as current or act for it, and a
//! retirement that fails keeps the Claim. Whether an adapter does so is decided by its own
//! launch record, written once before the provider is spawned, and by nothing else in the
//! directory. Today only the Pi adapter has such records, so they are the observable here;
//! its fixture stages and lists them, and no test names one.
use super::turn::{Delivery, Report, claim, claim_ready, current_claim_token};
use super::*;
use crate::native::provider::PiClaimRecordsFixture as PiRecords;
use crate::native::session::primitives::{
    injected_fault, with_fault_at, with_fault_budget, with_step_at,
};
use crate::native::session::test_support::write_test_manifest;
use agent_bridge::FirstPartyCli;
use std::path::Path;

/// The boundary at which retirement removes its first record.
const FIRST_REMOVAL: &str = "removing a record file";

fn session(state: SessionState) -> (tempfile::TempDir, Store) {
    session_of(Some("pi"), state)
}

/// A session whose manifest names `provider`, or one without a manifest.
fn session_of(provider: Option<&str>, state: SessionState) -> (tempfile::TempDir, Store) {
    let directory = tempfile::Builder::new()
        .prefix("session-")
        .tempdir()
        .unwrap();
    let store = Store::open_unchecked(directory.path());
    fs::create_dir(store.record(CoreRecord::Events).path()).unwrap();
    if let Some(provider) = provider {
        write_test_manifest(directory.path(), provider);
    }
    update_status(store.directory(), state, None, None).unwrap();
    (directory, store)
}

/// A working session, launched by this version with its Pi extension, whose retained
/// Claim has all of its adapter records staged.
fn claimed() -> (tempfile::TempDir, Store, String) {
    let (directory, store) = session(SessionState::Working);
    PiRecords::launched(directory.path());
    let claimed = claim(&store, &[]).unwrap();
    let token = claimed.token().to_owned();
    claimed.retain();
    PiRecords::stage(directory.path(), &token);
    assert_eq!(PiRecords::remaining(directory.path()), PiRecords::ALL);
    (directory, store, token)
}

fn assert_retired(store: &Store, case: &str) {
    assert!(
        current_claim_token(store).unwrap().is_none(),
        "{case}: the claim is still installed"
    );
    assert!(
        PiRecords::remaining(store.directory()).is_empty(),
        "{case}: adapter records outlived the claim: {:?}",
        PiRecords::remaining(store.directory())
    );
}

fn write_cancel_intent(store: &Store, claim_token: &str) {
    let receipt = requests::for_claim(store, claim_token).unwrap().unwrap();
    store
        .record(CoreRecord::Cancel)
        .write_json(&cancel::Cancel {
            schema: 1,
            request_id: receipt.request_id,
            claim_token: claim_token.to_owned(),
            created_unix_ms: 1,
        })
        .unwrap();
}

#[test]
fn every_report_outcome_retires_the_claims_adapter_records() {
    for outcome in ["complete", "fail", "cancelled"] {
        let (_directory, store, token) = claimed();
        let report = Report::for_claim(&store, FirstPartyCli::Pi, Some(&token));
        match outcome {
            "complete" => report.complete("answer", None, None),
            "fail" => report.fail("failure", None, None),
            _ => {
                write_cancel_intent(&store, &token);
                report.cancelled("aborted", None, None)
            }
        }
        .unwrap();
        assert_retired(&store, outcome);
        assert_eq!(store.events().unwrap().len(), 1, "{outcome}");
        assert_eq!(store.status().unwrap().state, SessionState::Ready);
    }
}

/// The two ways a Claim is released: by settling a completion that `provider` reports, and
/// by a close, which settles none.
fn release(store: &Store, token: &str, provider: FirstPartyCli, settles: bool) {
    if settles {
        Report::for_claim(store, provider, Some(token))
            .complete("answer", None, None)
            .unwrap();
    } else {
        close_without_a_terminal(store);
    }
    assert!(current_claim_token(store).unwrap().is_none());
}

fn close_without_a_terminal(store: &Store) {
    close::close(store, None, close::budget::close_deadline(), |_| {
        panic!("no terminal handle")
    })
    .unwrap();
    assert_eq!(store.status().unwrap().state, SessionState::Closed);
}

/// A manifest for `provider` whose model alone is larger than 64 KiB: `--model` takes any
/// nonblank string, so TAB itself can write one.
fn write_large_manifest(directory: &Path, provider: &str) {
    write_test_manifest(directory, provider);
    let path = directory.join("manifest.json");
    let mut manifest: serde_json::Value =
        serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    manifest["model"] = serde_json::json!("m".repeat(65_536));
    fs::write(&path, serde_json::to_vec_pretty(&manifest).unwrap()).unwrap();
    assert!(fs::metadata(&path).unwrap().len() > 64 * 1024);
    Store::open_unchecked(directory).manifest().unwrap();
}

// Files in another provider's session that merely carry a Pi record's name are not that
// adapter's records. Nothing but Pi's own launch record makes them so: a release there
// neither removes them nor depends on them, whether it settles a completion or not.
#[test]
fn another_providers_release_never_touches_or_waits_on_pi_named_files() {
    for (provider, cli) in [
        ("codex", FirstPartyCli::Codex),
        ("claude", FirstPartyCli::Claude),
        ("agy", FirstPartyCli::Agy),
    ] {
        for settles in [true, false] {
            let (directory, store) = session_of(Some(provider), SessionState::Working);
            let claimed = claim(&store, &[]).unwrap();
            let token = claimed.token().to_owned();
            claimed.retain();
            PiRecords::stage(directory.path(), &token);
            release(&store, &token, cli, settles);
            assert_eq!(
                PiRecords::remaining(directory.path()),
                PiRecords::ALL,
                "{provider} settles={settles}: a release in this session removed files it does not own"
            );
        }
    }
}

// No other file in the directory stands in for the launch record. Each of these is in a
// Codex session together with the Pi-named claim files, and neither a settlement nor a
// close removes them: a startup record that is empty or that reports the current schema, a
// file at the launch record's path that is not the record, a manifest larger than any bound
// a release could apply, and no manifest at all.
#[test]
fn nothing_but_the_launch_record_makes_pi_named_files_a_pi_installation() {
    type Stray = fn(&Path, &str);
    let strays: [(&str, Stray); 6] = [
        ("an empty startup record", |directory, _| {
            fs::write(PiRecords::startup_path(directory), b"").unwrap();
        }),
        (
            "a startup record of the current schema",
            |directory, token| {
                PiRecords::stage_startup(directory, 3, token);
            },
        ),
        (
            "an empty file at the launch record's path",
            |directory, _| {
                fs::write(PiRecords::launch_decision_path(directory), b"").unwrap();
            },
        ),
        (
            "another object at the launch record's path",
            |directory, _| {
                fs::write(PiRecords::launch_decision_path(directory), b"{}").unwrap();
            },
        ),
        ("a manifest over 64 KiB", |directory, _| {
            write_large_manifest(directory, "codex");
        }),
        ("no manifest", |directory, _| {
            fs::remove_file(directory.join("manifest.json")).unwrap();
        }),
    ];
    for (case, stray) in strays {
        for settles in [true, false] {
            let (directory, store) = session_of(Some("codex"), SessionState::Working);
            let claimed = claim(&store, &[]).unwrap();
            let token = claimed.token().to_owned();
            claimed.retain();
            PiRecords::stage(directory.path(), &token);
            stray(directory.path(), &token);
            release(&store, &token, FirstPartyCli::Codex, settles);
            assert_eq!(
                PiRecords::remaining(directory.path()),
                PiRecords::ALL,
                "{case}, settles={settles}"
            );
        }
    }
}

// The launch record is written before the pending turn and before Pi is spawned, so a
// session this version launched is retired from its first release on, whatever else its
// records say: before the extension has written its startup record, when the completion
// being settled names another provider, when the manifest names another provider, is
// larger than 64 KiB or is missing.
#[test]
fn a_session_this_version_launched_is_retired_whatever_its_other_records_say() {
    type Other = fn(&Path);
    let others: [(&str, FirstPartyCli, Other); 5] = [
        ("no startup record yet", FirstPartyCli::Pi, |_| {}),
        (
            "a completion that names another provider",
            FirstPartyCli::Codex,
            |_| {},
        ),
        (
            "a manifest that names another provider",
            FirstPartyCli::Pi,
            |directory| {
                write_test_manifest(directory, "codex");
            },
        ),
        ("a manifest over 64 KiB", FirstPartyCli::Pi, |directory| {
            write_large_manifest(directory, "pi");
        }),
        ("no manifest", FirstPartyCli::Pi, |directory| {
            fs::remove_file(directory.join("manifest.json")).unwrap();
        }),
    ];
    for (case, reported_by, other) in others {
        for settles in [true, false] {
            let (directory, store) = session(SessionState::Working);
            PiRecords::launched(directory.path());
            let claimed = claim(&store, &[]).unwrap();
            let token = claimed.token().to_owned();
            claimed.retain();
            PiRecords::stage(directory.path(), &token);
            other(directory.path());
            release(&store, &token, reported_by, settles);
            assert_retired(&store, &format!("{case}, settles={settles}"));
        }
    }
}

// A session without the launch record has one behaviour: nothing is retired. That is the
// same for a Pi session launched before the record existed, which keeps the lifecycle its
// records had then, and for another provider's session holding Pi-named files.
#[test]
fn a_session_without_the_launch_record_retires_nothing() {
    for (provider, cli) in [("pi", FirstPartyCli::Pi), ("codex", FirstPartyCli::Codex)] {
        for startup_schema in [None, Some(1), Some(2), Some(3)] {
            for settles in [true, false] {
                let (directory, store) = session_of(Some(provider), SessionState::Working);
                let claimed = claim(&store, &[]).unwrap();
                let token = claimed.token().to_owned();
                claimed.retain();
                PiRecords::stage(directory.path(), &token);
                if let Some(schema) = startup_schema {
                    PiRecords::stage_startup(directory.path(), schema, &token);
                }
                release(&store, &token, cli, settles);
                assert_eq!(
                    PiRecords::remaining(directory.path()),
                    PiRecords::ALL,
                    "{provider}, startup schema {startup_schema:?}, settles={settles}"
                );
            }
        }
    }
}

// The adapter's own monitor can fail while the provider still runs the turn; the Claim it
// releases must not leave the provider's integration believing the turn is current.
#[test]
fn a_monitor_failure_retires_the_claims_adapter_records() {
    let (_directory, store, _) = claimed();
    Report::monitor_failure(&store, FirstPartyCli::Pi, "monitor failed").unwrap();
    assert_retired(&store, "monitor failure");
    assert_eq!(store.status().unwrap().state, SessionState::Failed);
}

#[test]
fn a_retirement_that_fails_keeps_the_claim_until_recovery_repeats_it() {
    let (_directory, store, token) = claimed();
    let error = with_fault_at(FIRST_REMOVAL, || {
        Report::for_claim(&store, FirstPartyCli::Pi, Some(&token)).complete("answer", None, None)
    })
    .unwrap_err();
    assert!(injected_fault(&error), "{error:#}");
    assert!(
        format!("{error:#}").contains("failed to retire the adapter records"),
        "{error:#}"
    );
    // The result is published and journaled, but the Claim is not released past its
    // adapter records: all of them are still there with it.
    assert_eq!(
        current_claim_token(&store).unwrap().as_deref(),
        Some(token.as_str())
    );
    assert_eq!(PiRecords::remaining(store.directory()), PiRecords::ALL);
    assert!(store.record(CoreRecord::Completion).present().unwrap());
    assert_eq!(store.events().unwrap().len(), 1);
    assert!(turn::recover_pending_completion(store.directory()).unwrap());
    assert_retired(&store, "recovery");
    assert!(!store.record(CoreRecord::Completion).present().unwrap());
    assert_eq!(store.events().unwrap().len(), 1);
}

// A process that stops anywhere inside a settlement never leaves adapter records behind a
// released Claim, and recovery converges to one of two states: the turn still claimed with
// its records, or released with none.
#[test]
fn no_interruption_of_a_settlement_leaves_adapter_records_behind_a_released_claim() {
    // Stops observed with the Claim still installed: inside the retirement (some records
    // gone, some left) and after it (all gone, the claim file not yet removed).
    let mut stopped_inside_retirement = 0;
    let mut stopped_after_retirement = 0;
    for budget in 0.. {
        let (_directory, store, token) = claimed();
        let outcome = with_fault_budget(budget, || {
            Report::for_claim(&store, FirstPartyCli::Pi, Some(&token))
                .complete("answer", None, None)
        });
        let remaining = PiRecords::remaining(store.directory()).len();
        if current_claim_token(&store).unwrap().is_none() {
            assert_eq!(
                remaining, 0,
                "budget {budget}: adapter records outlived the released claim"
            );
        }
        let Err(error) = outcome else {
            assert_retired(&store, "uninterrupted");
            assert!(budget > 0);
            break;
        };
        assert!(injected_fault(&error), "budget {budget}: {error:#}");
        if current_claim_token(&store).unwrap().is_some() {
            stopped_inside_retirement +=
                usize::from(remaining > 0 && remaining < PiRecords::ALL.len());
            stopped_after_retirement += usize::from(remaining == 0);
        }
        turn::recover_pending_completion(store.directory()).unwrap();
        if current_claim_token(&store).unwrap().is_some() {
            // Nothing was journaled: the turn is still the session's, records and all.
            assert_eq!(
                PiRecords::remaining(store.directory()),
                PiRecords::ALL,
                "budget {budget}"
            );
            assert!(store.events().unwrap().is_empty(), "budget {budget}");
        } else {
            assert_retired(&store, &format!("budget {budget}"));
            assert_eq!(store.events().unwrap().len(), 1, "budget {budget}");
        }
        assert!(budget < 64, "the settlement never completed");
    }
    assert!(
        stopped_inside_retirement > 0,
        "no interruption left the claim installed with only some of its adapter records"
    );
    assert!(
        stopped_after_retirement > 0,
        "no interruption left the claim installed after all of its adapter records were retired"
    );
}

#[test]
fn a_refused_delivery_and_a_dropped_claim_retire_the_claims_adapter_records() {
    let refusal = anyhow::anyhow!("transport refused: nothing was sent");
    // A follow-up whose delivery began and was then refused.
    let (directory, store) = session(SessionState::Ready);
    PiRecords::launched(directory.path());
    let id = directory.path().file_name().unwrap().to_str().unwrap();
    let (mut follow_up, _) = claim_ready(&store, id, &[]).unwrap();
    follow_up.begin_delivery().unwrap();
    PiRecords::stage(directory.path(), follow_up.token());
    follow_up
        .settle_delivery(Delivery::NotSent(&refusal))
        .unwrap();
    assert_retired(&store, "not sent");
    assert_eq!(store.status().unwrap().state, SessionState::Ready);
    drop(follow_up);

    // A follow-up dropped before delivery rolls its status back with the release.
    let (directory, store) = session(SessionState::Ready);
    PiRecords::launched(directory.path());
    let id = directory.path().file_name().unwrap().to_str().unwrap();
    let (follow_up, _) = claim_ready(&store, id, &[]).unwrap();
    PiRecords::stage(directory.path(), follow_up.token());
    drop(follow_up);
    assert_retired(&store, "dropped follow-up");
    assert_eq!(store.status().unwrap().state, SessionState::Ready);

    // An initial Claim dropped before its launch was fenced.
    let (directory, store) = session(SessionState::Launching);
    PiRecords::launched(directory.path());
    let initial = claim(&store, &[]).unwrap();
    PiRecords::stage(directory.path(), initial.token());
    drop(initial);
    assert_retired(&store, "dropped initial claim");
}

#[test]
fn a_close_without_a_terminal_handle_retires_the_claims_adapter_records() {
    let (_directory, store, _) = claimed();
    close_without_a_terminal(&store);
    assert_retired(&store, "close");
}

// A close that stopped after its tombstone is finished by whichever command converges the
// session next; the Claim it then releases is retired like any other.
#[test]
fn closed_tombstone_recovery_retires_the_claims_adapter_records() {
    let (_directory, store, token) = claimed();
    let mut tombstone = store.status().unwrap();
    tombstone.state = SessionState::Closed;
    store.write_closed(&tombstone).unwrap();
    assert_eq!(
        current_claim_token(&store).unwrap().as_deref(),
        Some(token.as_str())
    );
    assert!(turn::recover_pending_completion(store.directory()).unwrap());
    assert_eq!(store.status().unwrap().state, SessionState::Closed);
    assert_retired(&store, "tombstone recovery");
}

// The owner's death proves nothing about the provider: Repair releases the Claim of a
// session whose provider may still run, so the release must retire.
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
#[test]
fn dead_owner_repair_retires_the_claims_adapter_records() {
    use crate::native::process_identity::{Gone, ProcessObservation};
    use crate::native::session::owner::{ControlAttestation, OwnerAttestation};
    use crate::native::terminal::ownership::NativeSessionOwner;

    let (directory, store) = session(SessionState::Exited);
    PiRecords::launched(directory.path());
    store
        .record(CoreRecord::TurnClaim)
        .write_private(b"1-2-3\n")
        .unwrap();
    PiRecords::stage(directory.path(), "1-2-3");
    store
        .write_owner(&NativeSessionOwner {
            pid: 42,
            ..Default::default()
        })
        .unwrap();
    assert!(
        close::repair_dead_owner_attested_until(
            &store,
            |_| OwnerAttestation {
                process: ProcessObservation::Gone(Gone::Exited),
                control: ControlAttestation::NotRecorded,
                pid_alive: Some(false),
            },
            close::budget::close_deadline()
        )
        .unwrap()
    );
    assert_eq!(store.status().unwrap().state, SessionState::Closed);
    assert_retired(&store, "dead-owner repair");
}

// The wrapper settles a launch after its wait for the spawned provider returned an error,
// which does not prove that the provider stopped.
#[test]
fn wrapper_settlement_after_a_wait_error_retires_the_claims_adapter_records() {
    let (directory, store, token) = launch::test_support::pending_launch(
        "session-",
        &std::env::temp_dir(),
        std::time::Duration::from_secs(30),
    );
    // The provider was spawned and its launch confirmed before the wait failed.
    let mut receipt = launch::read(&store).unwrap().unwrap();
    receipt.phase = launch::Phase::Spawned;
    store
        .record(CoreRecord::Launch)
        .write_json(&receipt)
        .unwrap();
    update_status(store.directory(), SessionState::Running, None, None).unwrap();
    PiRecords::launched(directory.path());
    PiRecords::stage(directory.path(), &token);
    launch::finalize(
        &store,
        &Err(anyhow::anyhow!("waiting for the provider failed")),
    )
    .unwrap();
    assert_eq!(store.status().unwrap().state, SessionState::Failed);
    assert_retired(&store, "wrapper settlement");
}

// A cancel admitted before a settlement is forwarded, and the settlement then retires it
// with the Claim.
#[test]
fn a_cancel_forwarded_before_the_settlement_is_retired_with_the_claim() {
    let (directory, store) = session(SessionState::Working);
    let id = directory.path().file_name().unwrap().to_str().unwrap();
    let claimed = claim(&store, &[]).unwrap();
    let token = claimed.token().to_owned();
    claimed.retain();
    PiRecords::launched(directory.path());
    PiRecords::stage_pending(directory.path(), &token);
    PiRecords::stage_startup(directory.path(), 3, &token);
    cancel::request(&store, id).unwrap();
    assert!(PiRecords::request_present(directory.path()));
    Report::for_claim(&store, FirstPartyCli::Pi, Some(&token))
        .complete("answer", None, None)
        .unwrap();
    assert_retired(&store, "settlement");
}

// The settlement decides, retires and releases under one hold of the lifecycle lock. A
// cancel that would be admitted (running turn, current Claim, nothing recorded yet) starts
// competing for that lock while the settlement is inside its retirement; the settlement
// goes on only once the competitor is at the lock. The competitor therefore runs its
// admission after the release and is refused: no intent and no forwarded copy are left for
// the released Claim.
#[test]
fn a_cancel_competing_with_a_settlement_is_admitted_only_after_the_release() {
    use crate::native::session::primitives::close_io_test::{self, Point};
    use std::{cell::RefCell, rc::Rc};
    let (directory, store) = session(SessionState::Working);
    let id = directory
        .path()
        .file_name()
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned();
    let claimed = claim(&store, &[]).unwrap();
    let token = claimed.token().to_owned();
    claimed.retain();
    PiRecords::launched(directory.path());
    PiRecords::stage_pending(directory.path(), &token);
    PiRecords::stage_startup(directory.path(), 3, &token);
    // Admissible right now: this is what the competitor would be granted without the lock.
    cancel::admission(&store, &id, || {
        crate::native::provider::cancel_support(FirstPartyCli::Pi, store.directory())
    })
    .unwrap();

    let competitor = Rc::new(RefCell::new(None));
    let started = Rc::clone(&competitor);
    let path = directory.path().to_owned();
    with_step_at(
        FIRST_REMOVAL,
        move || {
            // Retirement is about to remove its first record: the Claim is still installed
            // and the lifecycle lock is held.
            let observer = Store::open_unchecked(&path);
            assert!(observer.try_lock().unwrap().is_none());
            assert!(current_claim_token(&observer).unwrap().is_some());
            let (waiting, waited) = std::sync::mpsc::channel();
            *started.borrow_mut() = Some(std::thread::spawn(move || {
                close_io_test::during(
                    move |point| {
                        if point == Point::BlockingLock {
                            let _ = waiting.send(());
                        }
                    },
                    || {
                        cancel::request(&Store::open_unchecked(&path), &id)
                            .map(|record| record.request_id)
                            .map_err(|error| {
                                error
                                    .downcast_ref::<cancel::Refusal>()
                                    .map(cancel::Refusal::reason)
                            })
                    },
                )
            }));
            // The barrier: the settlement does not continue until the competitor has
            // reached its blocking attempt on the lock this settlement holds.
            waited
                .recv()
                .expect("the competing cancel must reach the lifecycle lock");
        },
        || {
            Report::for_claim(&store, FirstPartyCli::Pi, Some(&token))
                .complete("answer", None, None)
        },
    )
    .unwrap();
    assert_retired(&store, "settlement");
    let competed = competitor.borrow_mut().take().unwrap().join().unwrap();
    assert_eq!(
        competed,
        Err(Some(cancel::RefusalReason::StateNotRunning)),
        "a cancel that waited for the settlement must be refused"
    );
    assert!(!store.record(CoreRecord::Cancel).present().unwrap());
    assert_retired(&store, "after the refused cancel");
}
