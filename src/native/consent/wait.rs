#[cfg(any(windows, test))]
use super::authority::{LaunchOptionCheck, LaunchOptionRead, check_recorded_launch_option};
#[cfg(windows)]
use super::store::user_home;
#[cfg(any(windows, test))]
use super::store::{Environment, Trust};
use crate::native::clock::Clock;
use crate::native::session::Reader;
#[cfg(any(windows, test))]
use crate::native::{clock::SystemClock, provider};
#[cfg(any(windows, test))]
use agent_bridge::FirstPartyCli;
use anyhow::{Result, bail};
use std::path::Path;
use std::time::{Duration, Instant};

// What one poll of a trust wait's readiness callback found. A fatal error is the
// callback's `Err` and ends the wait at once; a retryable observation is `Pending`
// with the reason the timeout message reports when it is the last one.
pub(in crate::native) enum TrustReadiness<R> {
    Ready,
    Pending(R),
}

// How the wait bounds its sleep by the deadline: from the instant it compared with
// the deadline, or from the clock sampled again after the comparison.
#[derive(Clone, Copy)]
pub(in crate::native) enum SleepBound {
    CapturedNow,
    Resampled,
}

// A caller's poll cadence: how long one sleep is at most, and which instant bounds it.
#[derive(Clone, Copy)]
pub(in crate::native) struct TrustPoll {
    pub(in crate::native) interval: Duration,
    pub(in crate::native) sleep_bound: SleepBound,
}

// The one trust wait of the paste gates (AGENTS.md, Trust Store Boundary). Every poll
// looks at the session before it looks at the evidence: a session that has ended has
// no terminal left to send to, whatever becomes of its workspace's trust, and without
// this the launcher of a closed session went on waiting until its deadline (#60). A
// failed status read is ignored. Then the caller's readiness: `Ready` ends the wait,
// and positive evidence wins over an already-expired deadline; a fatal error
// propagates; `Pending` keeps waiting until the deadline, whose message formats the
// current poll's reason. The caller reads the manifest once, outside this loop.
pub(in crate::native) fn wait_until_trusted<R, C: Clock>(
    directory: &Path,
    deadline: Instant,
    poll: TrustPoll,
    clock: &mut C,
    ended_message: &dyn Fn(&str) -> String,
    ready: &mut dyn FnMut() -> Result<TrustReadiness<R>>,
    timeout_message: &dyn Fn(R) -> String,
) -> Result<()> {
    loop {
        if let Ok(status) = Reader::open_unchecked(directory).status()
            && status.state.ended()
        {
            bail!("{}", ended_message(&status.state.to_string()));
        }
        let reason = match ready()? {
            TrustReadiness::Ready => return Ok(()),
            TrustReadiness::Pending(reason) => reason,
        };
        let now = clock.now();
        if now >= deadline {
            bail!("{}", timeout_message(reason));
        }
        let remaining = match poll.sleep_bound {
            SleepBound::CapturedNow => deadline.saturating_duration_since(now),
            SleepBound::Resampled => deadline.saturating_duration_since(clock.now()),
        };
        clock.sleep(remaining.min(poll.interval));
    }
}

#[cfg(any(windows, test))]
const NATIVE_TRUST_TIMEOUT: &str = "workspace trust is not verified; no initial console input was sent. Approve the exact workspace in the managed provider and start a new request after a timeout";

// A provider's positive input-readiness evidence may open the paste gate without exact stored trust.
// It never widens shared consent; see AGENTS.md, Trust Store Boundary.
#[cfg(windows)]
pub(in crate::native) fn wait_for_native_trust(
    directory: &Path,
    target: FirstPartyCli,
    deadline: Instant,
    env: &Environment,
    before_evidence: impl Fn() -> Result<()>,
    ready: &mut dyn FnMut() -> bool,
) -> Result<()> {
    user_home(env)?;
    wait_for_native_trust_checked_with(directory, target, deadline, env, ready, &mut || {
        before_evidence()?;
        check_recorded_launch_option(directory, target, env, LaunchOptionRead::Observed)
    })
}

#[cfg(test)]
fn wait_for_native_trust_with(
    directory: &Path,
    target: FirstPartyCli,
    deadline: Instant,
    env: &Environment,
    ready: &mut dyn FnMut() -> bool,
) -> Result<()> {
    wait_for_native_trust_checked_with(directory, target, deadline, env, ready, &mut || {
        check_recorded_launch_option(directory, target, env, LaunchOptionRead::Observed)
    })
}

// Codex's readiness, in order and short-circuiting: the target's own applied marker, read
// again in the one typed authority result together with its yes (an authority error is
// fatal), then the adapter's exact stored trust (a lookup error is not trust), then the
// adapter's own readiness evidence. Another adapter's marker is not the target's option.
#[cfg(any(windows, test))]
fn wait_for_native_trust_checked_with(
    directory: &Path,
    target: FirstPartyCli,
    deadline: Instant,
    env: &Environment,
    ready: &mut dyn FnMut() -> bool,
    check_option: &mut dyn FnMut() -> Result<LaunchOptionCheck>,
) -> Result<()> {
    let manifest = Reader::open_unchecked(directory).manifest()?;
    wait_until_trusted(
        directory,
        deadline,
        TrustPoll {
            interval: Duration::from_millis(100),
            sleep_bound: SleepBound::Resampled,
        },
        &mut SystemClock,
        &|state| {
            format!(
                "the session is {state} and no longer waits for workspace trust; no initial console input was sent"
            )
        },
        &mut || {
            Ok(
                if check_option()? == LaunchOptionCheck::Consented
                    || matches!(
                        provider::workspace_trust(target, &manifest.workspace, env, None),
                        Ok(Trust::Trusted(_))
                    )
                    || ready()
                {
                    TrustReadiness::Ready
                } else {
                    TrustReadiness::Pending(())
                },
            )
        },
        &|()| NATIVE_TRUST_TIMEOUT.to_owned(),
    )
}

#[cfg(test)]
mod tests {
    use super::super::authority::{authority, check_recorded_launch_option_with};
    use super::super::record::{SESSION_FILE, apply_option, assess_with, record};
    use super::super::store::native_key;
    use super::super::tests::{Fixture, session, setup, trust_pi};
    use super::*;
    use crate::native::clock::FakeClock;
    use crate::native::session::primitives::{write_json_atomic, write_private};
    use std::fs;

    const CODEX: FirstPartyCli = FirstPartyCli::Codex;
    const CODEX_MARKER: &str = "codex-config-override";

    fn recorded_option(
        directory: &Path,
        workspace: &Path,
        fixture: &Fixture,
        target: FirstPartyCli,
        marker: &'static str,
    ) {
        let assessed = assess_with(directory.parent().unwrap(), workspace, &fixture.env).unwrap();
        assert_eq!(assessed.state, "verified");
        record(directory, &assessed).unwrap();
        apply_option(directory, target, marker, workspace, None).unwrap();
    }

    fn trust_codex(fixture: &Fixture, workspace: &Path) {
        let key = serde_json::to_string(&native_key(workspace).unwrap()).unwrap();
        write_private(
            &fixture.codex,
            format!("[projects.{key}]\ntrust_level = \"trusted\"\n").as_bytes(),
        )
        .unwrap();
        assert!(matches!(
            provider::workspace_trust(CODEX, workspace, &fixture.env, None),
            Ok(Trust::Trusted(_))
        ));
    }

    #[test]
    fn native_trust_leaves_independent_evidence_available_without_its_marker() {
        for exact_store in [false, true] {
            let (_temp, workspace, fixture) = setup();
            let (_root, directory) = session(&workspace, "awaiting-initial-input");
            trust_pi(&fixture, &workspace);
            if exact_store {
                trust_codex(&fixture, &workspace);
            }
            let assert_ready = || {
                let wait = |ready: &mut dyn FnMut() -> bool| {
                    wait_for_native_trust_with(
                        &directory,
                        CODEX,
                        Instant::now(),
                        &fixture.env,
                        ready,
                    )
                };
                if exact_store {
                    wait(&mut || panic!("exact store trust precedes composer and deadline"))
                        .unwrap();
                } else {
                    assert_eq!(
                        wait(&mut || false).unwrap_err().to_string(),
                        NATIVE_TRUST_TIMEOUT
                    );
                    wait(&mut || true).unwrap();
                }
            };
            assert_ready();
            recorded_option(
                &directory,
                &workspace,
                &fixture,
                FirstPartyCli::Pi,
                "pi-approve-once",
            );
            assert_ready();

            let path = directory.join(SESSION_FILE);
            let mut record: serde_json::Value =
                serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
            for marker in [
                serde_json::Value::Null,
                serde_json::json!("agy-settings-override"),
                serde_json::json!("unregistered"),
                serde_json::json!(42),
            ] {
                record["applied"] = marker;
                write_json_atomic(&path, &record).unwrap();
                assert_ready();
            }
            record.as_object_mut().unwrap().remove("applied");
            write_json_atomic(&path, &record).unwrap();
            assert_ready();
        }
    }

    #[test]
    fn native_trust_requires_current_consent_for_its_recorded_option() {
        let (_temp, workspace, fixture) = setup();
        let (_root, directory) = session(&workspace, "awaiting-initial-input");
        trust_pi(&fixture, &workspace);
        recorded_option(&directory, &workspace, &fixture, CODEX, CODEX_MARKER);
        let wait = |ready: &mut dyn FnMut() -> bool| {
            wait_for_native_trust_with(&directory, CODEX, Instant::now(), &fixture.env, ready)
        };
        wait(&mut || panic!("consented option precedes composer")).unwrap();
        fs::remove_file(&fixture.pi).unwrap();
        assert_eq!(
            wait(&mut || false).unwrap_err().to_string(),
            NATIVE_TRUST_TIMEOUT
        );
        wait(&mut || true).unwrap();
        trust_codex(&fixture, &workspace);
        wait(&mut || panic!("exact store trust precedes composer and deadline")).unwrap();
    }

    #[test]
    fn native_trust_rechecks_the_marker_with_the_authority_verdict() {
        let (_temp, workspace, fixture) = setup();
        trust_pi(&fixture, &workspace);
        for composer_ready in [false, true] {
            let (_root, directory) = session(&workspace, "awaiting-initial-input");
            recorded_option(&directory, &workspace, &fixture, CODEX, CODEX_MARKER);
            let mut composer_calls = 0;
            let outcome = wait_for_native_trust_checked_with(
                &directory,
                CODEX,
                Instant::now(),
                &fixture.env,
                &mut || {
                    composer_calls += 1;
                    composer_ready
                },
                &mut || {
                    check_recorded_launch_option_with(
                        &directory,
                        CODEX,
                        LaunchOptionRead::Observed,
                        || {
                            apply_option(
                                &directory,
                                FirstPartyCli::Pi,
                                "pi-approve-once",
                                &workspace,
                                None,
                            )?;
                            let found = authority(&directory, CODEX, &fixture.env)?;
                            assert!(found.verdict.is_ok());
                            Ok(found)
                        },
                    )
                },
            );
            assert_eq!(
                super::super::record::observe(&directory).applied_marker(),
                Some("pi-approve-once")
            );
            assert_eq!(composer_calls, 1);
            if composer_ready {
                outcome.unwrap();
            } else {
                assert_eq!(outcome.unwrap_err().to_string(), NATIVE_TRUST_TIMEOUT);
            }
        }
    }

    #[test]
    fn native_trust_propagates_partial_own_marker_before_store_or_composer() {
        let (_temp, workspace, fixture) = setup();
        let (_root, directory) = session(&workspace, "awaiting-initial-input");
        trust_codex(&fixture, &workspace);
        write_json_atomic(
            &directory.join(SESSION_FILE),
            &serde_json::json!({"applied": CODEX_MARKER}),
        )
        .unwrap();
        let error = wait_for_native_trust_with(
            &directory,
            CODEX,
            Instant::now(),
            &fixture.env,
            &mut || panic!("decode error precedes composer"),
        )
        .unwrap_err();
        assert_eq!(
            error.to_string(),
            "missing field `schema` at line 3 column 1"
        );
    }

    #[test]
    fn native_trust_ended_status_precedes_marker_store_and_ready() {
        let (_temp, workspace, fixture) = setup();
        trust_codex(&fixture, &workspace);
        for state in ["closed", "failed", "exited"] {
            let (_root, directory) = session(&workspace, state);
            recorded_option(&directory, &workspace, &fixture, CODEX, CODEX_MARKER);
            let error = wait_for_native_trust_checked_with(
                &directory,
                CODEX,
                Instant::now(),
                &fixture.env,
                &mut || panic!("ready after ended"),
                &mut || panic!("authorization after ended"),
            )
            .unwrap_err();
            assert_eq!(
                error.to_string(),
                format!(
                    "the session is {state} and no longer waits for workspace trust; no initial console input was sent"
                )
            );
        }
    }

    // Issue #60. The store never lists a workspace whose trust the provider takes from
    // elsewhere, and a launcher went on waiting for a session that had been closed.
    #[test]
    fn the_wait_for_native_trust_ends_with_the_adapters_evidence_or_with_the_session() {
        let (_temp, workspace, fixture) = setup();
        let far = || Instant::now() + Duration::from_secs(600);
        let wait = |directory: &Path, deadline: Instant, ready: &mut dyn FnMut() -> bool| {
            wait_for_native_trust_with(
                directory,
                FirstPartyCli::Codex,
                deadline,
                &fixture.env,
                ready,
            )
            .map_err(|error| error.to_string())
        };

        // The adapter is asked on every poll, and the wait ends with its first yes.
        let (_root, waiting) = session(&workspace, "awaiting-initial-input");
        let mut asked = 0;
        wait(&waiting, far(), &mut || {
            asked += 1;
            asked == 3
        })
        .unwrap();
        assert_eq!(asked, 3);

        // A session that has ended is not sent to, even when the evidence holds in the
        // same poll: the adapter is not even asked.
        for state in ["closed", "failed", "exited"] {
            let (_root, ended) = session(&workspace, state);
            let mut asked = false;
            assert_eq!(
                wait(&ended, far(), &mut || {
                    asked = true;
                    true
                }),
                Err(format!(
                    "the session is {state} and no longer waits for workspace trust; no initial console input was sent"
                ))
            );
            assert!(!asked, "{state}");
        }

        // A session that ends while its input waits ends the wait at the next poll.
        let (_root, closing) = session(&workspace, "awaiting-initial-input");
        let mut polls = 0;
        assert_eq!(
            wait(&closing, far(), &mut || {
                polls += 1;
                if polls == 2 {
                    fs::write(
                        closing.join("status.json"),
                        r#"{"state":"closed","generation":2,"updated_unix_ms":2,"exit_code":null,"error":null}"#,
                    )
                    .unwrap();
                }
                false
            }),
            Err(
                "the session is closed and no longer waits for workspace trust; no initial console input was sent"
                    .to_owned()
            )
        );
        assert_eq!(polls, 2);

        let error = wait(
            &waiting,
            Instant::now() + Duration::from_millis(250),
            &mut || false,
        )
        .unwrap_err();
        assert_eq!(error, NATIVE_TRUST_TIMEOUT);
    }
    // The shared loop looks at the session before it asks either caller's readiness,
    // with each caller's own message, and sleeps nothing for an ended session.
    #[test]
    fn the_shared_trust_wait_checks_the_session_before_any_readiness_for_both_callers() {
        let (_temp, workspace, _fixture) = setup();
        let start = Instant::now();
        let poll = TrustPoll {
            interval: Duration::from_millis(100),
            sleep_bound: SleepBound::CapturedNow,
        };
        fn codex_ended(state: &str) -> String {
            format!(
                "the session is {state} and no longer waits for workspace trust; no initial console input was sent"
            )
        }
        fn agy_ended(state: &str) -> String {
            format!(
                "the session is {state} and no longer waits for Agy workspace trust, so the prompt was not pasted"
            )
        }
        type EndedMessage = fn(&str) -> String;
        let messages: [(&str, EndedMessage); 2] = [("codex", codex_ended), ("agy", agy_ended)];
        for state in ["closed", "failed", "exited"] {
            let (_root, ended) = session(&workspace, state);
            for (caller, ended_message) in messages {
                let mut clock = FakeClock::new(start);
                let error = wait_until_trusted(
                    &ended,
                    start + Duration::from_secs(60),
                    poll,
                    &mut clock,
                    &ended_message,
                    &mut || -> Result<TrustReadiness<()>> { panic!("{caller}: ready after ended") },
                    &|()| panic!("{caller}: timeout after ended"),
                )
                .unwrap_err();
                assert_eq!(error.to_string(), ended_message(state), "{caller}");
                assert_eq!(clock.slept, Duration::ZERO, "{caller}");
            }
        }

        // A session that is still waiting is asked, a fatal error ends the wait at
        // once, and the deadline formats the reason of its own poll.
        let (_root, waiting) = session(&workspace, "awaiting-initial-input");
        let mut clock = FakeClock::new(start);
        let error = wait_until_trusted(
            &waiting,
            start + Duration::from_secs(60),
            poll,
            &mut clock,
            &|_| panic!("not ended"),
            &mut || -> Result<TrustReadiness<()>> { bail!("fatal") },
            &|()| panic!("fatal precedes the deadline"),
        )
        .unwrap_err();
        assert_eq!(error.to_string(), "fatal");
        assert_eq!(clock.slept, Duration::ZERO);
        let mut reasons = ["first", "second", "third", "fourth"].into_iter();
        let mut clock = FakeClock::new(start);
        let error = wait_until_trusted(
            &waiting,
            start + Duration::from_millis(250),
            TrustPoll {
                interval: Duration::from_millis(100),
                sleep_bound: SleepBound::Resampled,
            },
            &mut clock,
            &|_| panic!("not ended"),
            &mut || Ok(TrustReadiness::Pending(reasons.next().unwrap())),
            &|reason| format!("timed out: {reason}"),
        )
        .unwrap_err();
        assert_eq!(error.to_string(), "timed out: fourth");
        assert_eq!(clock.slept, Duration::from_millis(250));
    }

    // A source store that becomes unreadable after the session's
    // assessment is a refusal for the Codex wait, as a missing consent was in 0.4.49: the
    // marker route closes and the independent evidence is still checked.
    #[test]
    fn an_unreadable_source_store_leaves_the_independent_evidence_to_the_wait() {
        use super::super::record::{applied, assess_with, record};
        let (_temp, workspace, fixture) = setup();
        let (root, directory) = session(&workspace, "awaiting-initial-input");
        trust_pi(&fixture, &workspace);
        let assessment = assess_with(root.path(), &workspace, &fixture.env).unwrap();
        assert_eq!(assessment.state, "verified");
        record(&directory, &assessment).unwrap();
        applied(&directory, "codex-config-override").unwrap();
        fs::remove_file(&fixture.pi).unwrap();
        crate::native::session::primitives::write_private(&fixture.pi, b"{").unwrap();
        let mut asked = 0;
        wait_for_native_trust_with(
            &directory,
            FirstPartyCli::Codex,
            Instant::now() + Duration::from_secs(5),
            &fixture.env,
            &mut || {
                asked += 1;
                true
            },
        )
        .unwrap();
        assert_eq!(asked, 1);
    }
}
