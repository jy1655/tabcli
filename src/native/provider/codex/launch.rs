mod lexical;
pub(super) use lexical::is_sign_in_menu;
use lexical::{COMPOSER_ROW, contains_hook_review_label};
#[cfg(any(windows, test))]
mod paste;
use super::PendingCodexTurn;
use super::correlation::correlated_prompt;
use crate::native::clock::{Clock, SystemClock};
use crate::native::delivery::TurnContext;
use crate::native::terminal;
use crate::native::{
    delivery::InputClaim,
    session::{Reader, SessionState, turn::StaleClaim},
};
use agent_bridge::FirstPartyCli;
use anyhow::Result;
use std::{ffi::OsString, path::Path, time::Instant};

use std::time::Duration;

pub(super) fn send_initial_prompt(
    turn: &TurnContext<'_>,
    prompt_path: &Path,
) -> terminal::TerminalSendResult {
    let session = turn.surface;
    let deadline = turn.deadline;
    if cfg!(windows) {
        let mut last_read = None;
        let env = crate::native::consent::Environment::current();
        return send_initial_console_with(
            turn,
            prompt_path,
            &mut SystemClock,
            |end| terminal::read_screen(session, end),
            |claim| {
                wait_for_legacy_trust(claim, deadline, &env, &mut || {
                    // Screen reads start a helper, so keep them at COMPOSER_POLL.
                    if last_read.is_some_and(|read: Instant| read.elapsed() < COMPOSER_POLL) {
                        return false;
                    }
                    last_read = Some(Instant::now());
                    terminal::read_screen(session, deadline)
                        .is_ok_and(|screen| legacy_composer_is_ready(&screen))
                })
            },
            |injected, claim, path| {
                if injected {
                    #[cfg(windows)]
                    return paste::send(
                        session,
                        claim,
                        path,
                        deadline,
                        &mut crate::native::console_control::installed(),
                    );
                    #[cfg(not(windows))]
                    unreachable!("injected input is Windows-only");
                }
                terminal::send_file(session, path, deadline, claim)
            },
        );
    }
    let claim = turn.input_claim();
    check_input_claim(claim).map_err(terminal::TerminalSendFailure::not_sent)?;
    if Instant::now() >= deadline {
        return Err(terminal::TerminalSendFailure::not_sent(anyhow::anyhow!(
            "delivery refused: the input deadline expired"
        )));
    }
    terminal::send_file(session, prompt_path, deadline, claim)
}

fn wait_for_legacy_trust(
    claim: InputClaim<'_>,
    deadline: Instant,
    env: &crate::native::consent::Environment,
    ready: &mut dyn FnMut() -> bool,
) -> Result<()> {
    crate::native::consent::wait_for_native_trust(
        claim.directory,
        FirstPartyCli::Codex,
        deadline,
        env,
        || check_readiness_claim(claim, false),
        ready,
    )
}

fn send_initial_console_with(
    turn: &TurnContext<'_>,
    prompt_path: &Path,
    clock: &mut impl Clock,
    mut read_screen: impl FnMut(Instant) -> Result<String>,
    legacy_trust: impl FnOnce(InputClaim<'_>) -> Result<()>,
    send: impl FnOnce(bool, InputClaim<'_>, &Path) -> terminal::TerminalSendResult,
) -> terminal::TerminalSendResult {
    let claim = turn.input_claim();
    let deadline = turn.deadline;
    let readiness = || -> Result<bool> {
        let ended = readiness_end(claim)?;
        let injected =
            super::launch_decision::lifecycle(claim.directory).lifecycle_hooks_injected()?;
        if let Some(state) = ended {
            return Err(ended_readiness(state, injected));
        }
        initial_readiness_with(
            claim,
            injected,
            deadline,
            clock,
            &mut || read_screen(deadline),
            || legacy_trust(claim),
        )?;
        check_readiness_claim(claim, injected)?;
        if clock.now() >= deadline {
            anyhow::bail!("delivery refused: the input deadline expired");
        }
        Ok(injected)
    };
    let injected = readiness().map_err(terminal::TerminalSendFailure::not_sent)?;
    #[cfg(all(test, windows))]
    crate::native::console_control::run_before_initial_console_send();
    send(injected, claim, prompt_path)?;
    if injected {
        return Ok(());
    }
    let submission_deadline = deadline.min(clock.now() + Duration::from_secs(10));
    wait_for_submission_with(
        || read_screen(submission_deadline),
        submission_deadline,
        COMPOSER_POLL,
        clock,
    )
}

const COMPOSER_POLL: Duration = Duration::from_secs(1);

// The launch record, never mutable settings or a current probe, selects this gate.
// Positive composer evidence already supplies the legacy OR's readiness branch;
// requiring exact trust as well would break repository-root trust.
fn initial_readiness_with(
    claim: InputClaim<'_>,
    injected: bool,
    deadline: Instant,
    clock: &mut impl crate::native::clock::Clock,
    read_screen: &mut impl FnMut() -> Result<String>,
    legacy: impl FnOnce() -> Result<()>,
) -> Result<()> {
    if !injected {
        return legacy();
    }
    let mut last_screen = String::new();
    loop {
        check_readiness_claim(claim, true)?;
        if clock.now() >= deadline {
            let picker = if contains_hook_review_label(&last_screen) {
                " The last screen contained Review hooks or Trust all and continue (hook-review picker); TAB never answers this picker."
            } else {
                ""
            };
            anyhow::bail!(
                "Codex empty composer readiness was not observed; no initial console input was sent.{picker}"
            );
        }
        let screen = read_screen();
        check_readiness_claim(claim, true)?;
        if let Ok(screen) = screen {
            last_screen = screen;
            if composer_is_ready(&last_screen) && clock.now() < deadline {
                return Ok(());
            }
            // No composer follows until a person signs in, and nothing was written yet, so
            // the caller gets its answer now instead of at the request deadline (#500).
            if is_sign_in_menu(&last_screen) {
                anyhow::bail!(
                    "Codex shows its sign-in screen; no initial console input was sent. Sign in with `codex login`, close this session and ask again"
                );
            }
        }
        let remaining = deadline.saturating_duration_since(clock.now());
        clock.sleep(COMPOSER_POLL.min(remaining));
    }
}

fn readiness_end(claim: InputClaim<'_>) -> Result<Option<SessionState>> {
    match claim.check() {
        Ok(Ok(())) => Ok(None),
        Ok(Err(StaleClaim::State(state))) => Ok(Some(state)),
        Ok(Err(StaleClaim::Tombstone)) => Ok(Some(SessionState::Closed)),
        verdict => {
            // Close publishes its end before retiring the Claim. Preserve that
            // diagnosis even when the currency read could not establish a match.
            let reader = Reader::open_unchecked(claim.directory);
            if reader
                .closed_if_present()
                .is_ok_and(|closed| closed.is_some())
            {
                return Ok(Some(SessionState::Closed));
            }
            if let Ok(status) = reader.status()
                && status.state.ended()
            {
                return Ok(Some(status.state));
            }
            require_codex_claim(verdict?).map(|()| None)
        }
    }
}

fn ended_readiness(state: SessionState, injected: bool) -> anyhow::Error {
    let gate = if injected {
        "the Codex composer"
    } else {
        "workspace trust"
    };
    anyhow::anyhow!(
        "the session is {state} and no longer waits for {gate}; no initial console input was sent"
    )
}

fn check_readiness_claim(claim: InputClaim<'_>, injected: bool) -> Result<()> {
    if let Some(state) = readiness_end(claim)? {
        return Err(ended_readiness(state, injected));
    }
    Ok(())
}

fn check_input_claim(claim: InputClaim<'_>) -> Result<()> {
    require_codex_claim(claim.check()?)
}

fn require_codex_claim(verdict: std::result::Result<(), StaleClaim>) -> Result<()> {
    match verdict {
        Ok(()) => Ok(()),
        Err(StaleClaim::Changed) => anyhow::bail!("Codex claim changed"),
        Err(_) => anyhow::bail!("Codex session ended"),
    }
}

// Require a known empty composer with no dialog; blank/loading screens prove nothing.
// This is input readiness, not shared consent; see docs/verification/2026-10-02-windows.md.
fn composer_is_ready(screen: &str) -> bool {
    if contains_hook_review_label(screen) {
        return false;
    }
    legacy_composer_is_ready(screen)
}

// Preserve the pre-record session's readiness predicate as well as its consent OR.
fn legacy_composer_is_ready(screen: &str) -> bool {
    let mut composer = false;
    for line in screen.lines() {
        if line.contains("Trust this folder?") || line.contains("Trust and continue") {
            return false;
        }
        composer |= line.trim() == COMPOSER_ROW;
    }
    composer
}

// legacy console route for not-injected launches (#124)
fn submission_observed(screen: &str) -> bool {
    let mut composer = false;
    for line in screen.lines().map(str::trim) {
        if line.starts_with("› [Pasted Content") {
            return false;
        }
        composer |= line == COMPOSER_ROW;
    }
    composer
}

fn wait_for_submission_with(
    mut read_screen: impl FnMut() -> Result<String>,
    deadline: Instant,
    poll: Duration,
    clock: &mut impl Clock,
) -> terminal::TerminalSendResult {
    while clock.now() < deadline {
        match read_screen() {
            Ok(screen) if submission_observed(&screen) && clock.now() < deadline => return Ok(()),
            Err(_) => break,
            Ok(_) => {}
        }
        let remaining = deadline.saturating_duration_since(clock.now());
        clock.sleep(poll.min(remaining));
    }
    Err(terminal::TerminalSendFailure::delivery_uncertain(
        anyhow::anyhow!(
            "Codex composer still holds the pasted prompt; the submission was not observed. Press Enter in the surface or close the session; TAB does not resend"
        ),
    ))
}

pub(super) fn workspace_trust_override(workspace: &Path) -> Result<String> {
    let key = crate::native::consent::native_key(workspace)?;
    #[cfg(windows)]
    let key = super::trust::windows_override_key(&key);
    // Codex config/src/overrides.rs splits the left side on every dot and does
    // not parse quoted TOML keys. Put the path in the TOML VALUE instead: quoted
    // dotted keys on the left create a different project and leave the dialog up.
    Ok(format!(
        "projects={{{}={{trust_level=\"trusted\"}}}}",
        serde_json::to_string(&key)?
    ))
}

pub(super) fn codex_launch_arguments(
    bridge_executable: &Path,
    workspace: &Path,
    prompt: &str,
    pending: &PendingCodexTurn,
    route: super::SurfaceRoute,
) -> Result<Vec<OsString>> {
    let notify = serde_json::to_string(&[
        bridge_executable.to_string_lossy().as_ref(),
        "native-hook",
        "codex",
    ])?;
    let mut arguments = vec![
        OsString::from("-c"),
        OsString::from(format!("notify={notify}")),
    ];
    if route.passes_prompt_argument() {
        arguments.extend([
            OsString::from("-C"),
            workspace.as_os_str().to_owned(),
            OsString::from(correlated_prompt(prompt, pending)),
        ]);
    }
    Ok(arguments)
}

#[cfg(test)]
mod tests;
