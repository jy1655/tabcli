#[cfg(any(windows, test))]
mod lexical;
#[cfg(any(windows, test))]
use lexical::{COMPOSER_ROW, contains_hook_review_label};
#[cfg(any(windows, test))]
mod paste;
use super::PendingCodexTurn;
use super::correlation::correlated_prompt;
#[cfg(any(windows, test))]
use crate::native::clock::Clock;
#[cfg(windows)]
use crate::native::clock::SystemClock;
use crate::native::delivery::TurnContext;
use crate::native::terminal;
#[cfg(any(windows, test))]
use crate::native::{delivery::InputClaim, session::turn::StaleClaim};
#[cfg(windows)]
use agent_bridge::FirstPartyCli;
use anyhow::Result;
use std::{ffi::OsString, path::Path, time::Instant};

#[cfg(any(windows, test))]
use std::time::Duration;

pub(super) fn send_initial_prompt(
    turn: &TurnContext<'_>,
    prompt_path: &Path,
) -> terminal::TerminalSendResult {
    let claim = turn.input_claim();
    let session = turn.surface;
    let deadline = turn.deadline;
    #[cfg(windows)]
    {
        let mut last_read = None;
        let env = crate::native::consent::Environment::current();
        send_initial_console_with(
            claim,
            deadline,
            &mut SystemClock,
            |end| terminal::read_screen(session, end),
            || {
                crate::native::consent::wait_for_native_trust(
                    claim.directory,
                    FirstPartyCli::Codex,
                    deadline,
                    &env,
                    || check_input_claim(claim),
                    &mut || {
                        // Screen reads start a helper, so keep them at COMPOSER_POLL.
                        if last_read.is_some_and(|read: Instant| read.elapsed() < COMPOSER_POLL) {
                            return false;
                        }
                        last_read = Some(Instant::now());
                        terminal::read_screen(session, deadline)
                            .is_ok_and(|screen| legacy_composer_is_ready(&screen))
                    },
                )
            },
            || {
                paste::send(
                    session,
                    claim,
                    prompt_path,
                    deadline,
                    &mut crate::native::console_control::installed(),
                )
            },
            || terminal::send_file(session, prompt_path, deadline, Some(claim)),
        )
    }
    #[cfg(not(windows))]
    terminal::send_file(session, prompt_path, deadline, Some(claim))
}

#[cfg(windows)]
fn send_initial_console_with(
    claim: InputClaim<'_>,
    deadline: Instant,
    clock: &mut impl Clock,
    mut read_screen: impl FnMut(Instant) -> Result<String>,
    legacy_trust: impl FnOnce() -> Result<()>,
    injected_send: impl FnOnce() -> terminal::TerminalSendResult,
    legacy_send: impl FnOnce() -> terminal::TerminalSendResult,
) -> terminal::TerminalSendResult {
    let readiness = || -> Result<bool> {
        check_input_claim(claim)?;
        let injected =
            super::launch_decision::lifecycle(claim.directory).lifecycle_hooks_injected()?;
        initial_readiness_with(
            claim,
            injected,
            deadline,
            clock,
            &mut || read_screen(deadline),
            legacy_trust,
        )?;
        check_input_claim(claim)?;
        if clock.now() >= deadline {
            anyhow::bail!("delivery refused: the input deadline expired");
        }
        Ok(injected)
    };
    if readiness().map_err(terminal::TerminalSendFailure::not_sent)? {
        return injected_send();
    }
    legacy_send()?;
    let submission_deadline = deadline.min(clock.now() + Duration::from_secs(10));
    wait_for_submission_with(
        || read_screen(submission_deadline),
        submission_deadline,
        COMPOSER_POLL,
        clock,
    )
}

#[cfg(any(windows, test))]
const COMPOSER_POLL: Duration = Duration::from_secs(1);

// The launch record, never mutable settings or a current probe, selects this gate.
// Positive composer evidence already supplies the legacy OR's readiness branch;
// requiring exact trust as well would break repository-root trust.
#[cfg(any(windows, test))]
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
        check_composer_claim(claim)?;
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
        check_composer_claim(claim)?;
        if let Ok(screen) = screen {
            last_screen = screen;
            if composer_is_ready(&last_screen) && clock.now() < deadline {
                return Ok(());
            }
        }
        let remaining = deadline.saturating_duration_since(clock.now());
        clock.sleep(COMPOSER_POLL.min(remaining));
    }
}

#[cfg(any(windows, test))]
fn check_composer_claim(claim: InputClaim<'_>) -> Result<()> {
    match claim.check()? {
        Err(StaleClaim::State(state)) => anyhow::bail!(
            "the session is {state} and no longer waits for the Codex composer; no initial console input was sent"
        ),
        verdict => require_codex_claim(verdict),
    }
}

#[cfg(windows)]
fn check_input_claim(claim: InputClaim<'_>) -> Result<()> {
    require_codex_claim(claim.check()?)
}

#[cfg(any(windows, test))]
fn require_codex_claim(verdict: std::result::Result<(), StaleClaim>) -> Result<()> {
    match verdict {
        Ok(()) => Ok(()),
        Err(StaleClaim::Changed) => anyhow::bail!("Codex claim changed"),
        Err(_) => anyhow::bail!("Codex session ended"),
    }
}

// Require a known empty composer with no dialog; blank/loading screens prove nothing.
// This is input readiness, not shared consent; see docs/verification/2026-10-02-windows.md.
#[cfg(any(windows, test))]
fn composer_is_ready(screen: &str) -> bool {
    if contains_hook_review_label(screen) {
        return false;
    }
    legacy_composer_is_ready(screen)
}

// Preserve the pre-record session's readiness predicate as well as its consent OR.
#[cfg(any(windows, test))]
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
#[cfg(any(windows, test))]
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

#[cfg(any(windows, test))]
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
