//! One Turn run from a held Claim to its Result for ask, tell and reopen: address the
//! report, deliver through the adapter's Transport, then detach or wait, and emit.
//! Callers keep everything before the run (admission, launch, consent, refusal gates)
//! and their own early report address; the run repeats that address idempotently.
use super::delivery::{self, Checks, DeliveryContext, RuntimeChecks, Transport, Turn};
use super::session_start::ResultExtra;
use crate::native::query::request::RequestState;
use crate::native::session::schema::SessionEvent;
use crate::native::session::{Store, requests, turn};
use crate::native::turn_report::TurnReport;
use crate::native::{envelope, provider, query, terminal};
use agent_bridge::{FirstPartyCli, PUBLIC_COMMAND, terminal_safe_text};
use anyhow::{Context, Result};
use std::path::Path;
use std::time::{Duration, Instant};

/// The session the Turn is delivered to.
pub(super) struct SessionFacts<'a> {
    pub(super) id: &'a str,
    pub(super) directory: &'a Path,
    pub(super) provider: FirstPartyCli,
    pub(super) provider_path: &'a Path,
    pub(super) surface: &'a terminal::TerminalSession,
}

/// The command's budget: the absolute deadline and the timeout the user asked for.
#[derive(Clone, Copy)]
pub(super) struct Timing {
    pub(super) deadline: Instant,
    pub(super) requested: Duration,
}

#[derive(Clone, Copy)]
pub(super) struct Output {
    pub(super) detach: bool,
    pub(super) json: bool,
}

/// Everything a Turn run needs beside the Claim, the Turn and the report.
pub(super) struct TurnRun<'a> {
    pub(super) facts: SessionFacts<'a>,
    pub(super) timing: Timing,
    pub(super) output: Output,
    /// Fields added to the success rendering (reopen's `source_session`, `resumed_from`).
    pub(super) extra: &'a ResultExtra,
    /// Events already present when the Claim was taken; the wait looks past them.
    pub(super) baseline: usize,
}

/// Production initial-turn run: takes the initial Transport selected by surface admission
/// (`provider::admit_surface`), so delivery uses that decision and cannot choose a second time.
pub(super) fn run_initial(
    report: &mut TurnReport,
    claim: turn::Claim,
    gate: &mut dyn FnMut(delivery::Gate) -> Result<()>,
    transport: &dyn Transport,
    run: &TurnRun<'_>,
    on_delivery_error: impl FnOnce(delivery::Undelivered) -> anyhow::Error,
) -> Result<()> {
    run_with(
        report,
        claim,
        Turn::Initial { gate },
        run,
        on_delivery_error,
        transport,
        &RuntimeChecks,
    )
}

/// Production follow-up run: the adapter's follow-up Transport and the runtime checks.
pub(super) fn run_follow_up(
    report: &mut TurnReport,
    claim: turn::Claim,
    prompt: &str,
    run: &TurnRun<'_>,
    on_delivery_error: impl FnOnce(delivery::Undelivered) -> anyhow::Error,
) -> Result<()> {
    let transport = provider::follow_up_transport(run.facts.provider);
    run_with(
        report,
        claim,
        Turn::FollowUp { prompt },
        run,
        on_delivery_error,
        transport.as_ref(),
        &RuntimeChecks,
    )
}

/// In order: copy the Claim's token and Receipt; address the report; deliver through
/// `delivery::deliver`; on a Delivery error call `on_delivery_error` exactly once with
/// the unwrapped error and its uncertainty, and return its result (the caller adds its
/// own context); on success emit the accepted result (detach) or wait for the
/// Claim-addressed Result and emit it with the event. Wait and emission errors never
/// reach `on_delivery_error`.
pub(super) fn run_with(
    report: &mut TurnReport,
    claim: turn::Claim,
    turn: Turn<'_>,
    run: &TurnRun<'_>,
    on_delivery_error: impl FnOnce(delivery::Undelivered) -> anyhow::Error,
    transport: &dyn Transport,
    checks: &dyn Checks,
) -> Result<()> {
    let TurnRun {
        facts,
        timing,
        output,
        extra,
        baseline,
    } = run;
    let claim_token = claim.token().to_owned();
    let receipt = claim.receipt().clone();
    report.addressed(facts.id.to_owned(), receipt.request_id.clone());
    // Only a launch-argument prompt counts as sent with no screen check before it.
    let launch_argument = transport.facts().readiness == delivery::Readiness::LaunchArgument;
    let delivered = delivery::deliver(
        claim,
        turn,
        DeliveryContext {
            directory: facts.directory,
            session_id: facts.id,
            surface: facts.surface,
            provider_path: facts.provider_path,
            deadline: timing.deadline,
            requested: timing.requested,
        },
        transport,
        checks,
    );
    let delivered = match delivered {
        Ok(delivered) => delivered,
        Err(undelivered) => return Err(on_delivery_error(undelivered)),
    };

    if output.detach {
        return emit_session_result_with(
            output.json,
            facts.id,
            facts.surface,
            facts.provider,
            &receipt,
            None,
            extra,
        );
    }

    // The initial-wait observation (docs/agents/observation.md), inline in the wait; only a
    // waiting caller can be told. A recognized screen ends the wait only in the next round.
    let observation = (launch_argument && facts.surface.kind.registration().background_screen_read)
        .then(|| checks.initial_wait(facts.provider))
        .flatten();
    let began = Instant::now();
    let mut due = began + observation.map_or(Duration::ZERO, |observation| observation.after);
    let mut seen: Option<&str> = None;
    let screen_context = DeliveryContext {
        directory: facts.directory,
        session_id: facts.id,
        surface: facts.surface,
        provider_path: facts.provider_path,
        deadline: timing.deadline,
        requested: timing.requested,
    };
    // A Result that Delivery found answering an uncertain send is read by its event.
    let event = match &delivered.published_event {
        Some(name) => turn::published_result(
            &Store::open_unchecked(facts.directory),
            name,
            timing.deadline,
        ),
        None => turn::wait(
        &Store::open_unchecked(facts.directory),
        *baseline,
        delivered.correlation_id.as_deref(),
        Some(&claim_token),
        timing.deadline,
        timing.requested,
        &mut || {
            let observation = observation?;
            let unbound = || unbound(facts.directory, &claim_token, observation.bound);
            if let Some(message) = seen.take()
                && unbound()
            {
                return Some(anyhow::Error::msg(message));
            }
            let now = Instant::now();
            if now < due
                || now >= began + observation.until
                || timing.deadline.saturating_duration_since(now) < no_read_before_deadline()
            {
                return None;
            }
            due = now + observation.every;
            if !unbound() {
                return None;
            }
            let screen = checks.screen(&screen_context, timing.deadline.min(now + SCREEN_READ_LIMIT));
            seen = screen.ok().as_deref().and_then(observation.stalled);
            None
        },
        ),
    }
    .with_context(|| {
        format!(
            "session {} in {} did not return a successful result; use `{PUBLIC_COMMAND} inspect {}` to inspect its recorded state",
            facts.id,
            facts.surface.kind.display_name(),
            facts.id
        )
    })?;
    emit_session_result(
        output.json,
        facts.id,
        facts.surface,
        facts.provider,
        &receipt,
        Some(&event),
        &query::finished_question_presence(facts.directory, &receipt.request_id),
        extra,
    )
}

// The longest one look holds the wait, and so a result published meanwhile.
const SCREEN_READ_LIMIT: Duration = Duration::from_secs(2);
// No read starts this close to the deadline, so that the rounds after a slow one still find a
// result published meanwhile.
const NO_READ_BEFORE_DEADLINE: Duration = Duration::from_secs(3);
#[cfg(test)]
thread_local! {
    // A test whose subject is not this margin shortens it, so that it waits less.
    static NO_READ_MARGIN: std::cell::Cell<Duration> =
        const { std::cell::Cell::new(NO_READ_BEFORE_DEADLINE) };
}

fn no_read_before_deadline() -> Duration {
    #[cfg(test)]
    return NO_READ_MARGIN.get();
    #[cfg(not(test))]
    NO_READ_BEFORE_DEADLINE
}

/// Whether the Claim `token` is still the session's and the provider bound no turn to it.
fn unbound(
    directory: &Path,
    token: &str,
    bound: fn(&crate::native::session::Reader, &str) -> Result<bool>,
) -> bool {
    let reader = crate::native::session::Reader::open_unchecked(directory);
    turn::current_claim_token(&reader)
        .is_ok_and(|current| current.is_some_and(|current| current.trim() == token))
        && matches!(bound(&reader, token), Ok(false))
}

pub(super) fn emit_session_result_with(
    json: bool,
    id: &str,
    terminal_session: &terminal::TerminalSession,
    provider: FirstPartyCli,
    receipt: &requests::Receipt,
    event: Option<&SessionEvent>,
    extra: &serde_json::Map<String, serde_json::Value>,
) -> Result<()> {
    emit_session_result(
        json,
        id,
        terminal_session,
        provider,
        receipt,
        event,
        &serde_json::Map::new(),
        extra,
    )
}

/// `questions` holds the query's retained question presence fields; they add no exit condition.
#[allow(clippy::too_many_arguments)]
fn emit_session_result(
    json: bool,
    id: &str,
    terminal_session: &terminal::TerminalSession,
    provider: FirstPartyCli,
    receipt: &requests::Receipt,
    event: Option<&SessionEvent>,
    questions: &serde_json::Map<String, serde_json::Value>,
    extra: &serde_json::Map<String, serde_json::Value>,
) -> Result<()> {
    let request_id = &receipt.request_id;
    let (elapsed, elapsed_reason) = query::request::observed_elapsed(Some(receipt), event);
    let mut value = envelope::ok(
        serde_json::json!({
                "session": id,
                "request_id": request_id,
                "context_sources": receipt.context_sources,
                "bridge_observed_elapsed_ms": elapsed,
                "bridge_observed_elapsed_reason": elapsed_reason,
                "request_state": if event.is_some() { RequestState::Completed } else { RequestState::Accepted },
                "provider": provider.as_str(),
                "terminal": terminal_session.kind.as_str(),
                "terminal_session_id": terminal_session.id,
                "terminal_tab_id": terminal_session.tab_id,
                "terminal_window_id": terminal_session.window_id,
                "iterm_session_id": (terminal_session.kind == terminal::TerminalKind::Iterm2)
                    .then_some(terminal_session.id.as_str()),
                "result": event.map(|value| value.message.as_str()),
                "provider_session_id": event.and_then(|value| value.provider_session_id.as_deref()),
                "turn_id": event.and_then(|value| value.turn_id.as_deref()),
        })
        .as_object()
        .unwrap()
        .clone(),
    );
    for (key, field) in questions.iter().chain(extra) {
        value[key.as_str()] = field.clone();
    }
    // A tmux or Herdr session has no window of its own: this is how the user watches or
    // types in it.
    let attach = terminal::attach_command(terminal_session);
    if let Some(attach) = &attach {
        value["attach_command"] = serde_json::json!(attach);
    }
    envelope::emit(json, &value, || {
        println!("session: {id}\nrequest: {request_id}");
        if let Some(attach) = &attach {
            println!("attach: {}", terminal_safe_text(attach, false));
        }
        for (key, field) in extra {
            if let Some(field) = field.as_str() {
                println!("{}: {}", key, terminal_safe_text(field, false));
            }
        }
        for line in query::question_lines(&value) {
            println!("{line}");
        }
        if let Some(event) = event {
            println!();
            println!("{}", terminal_safe_text(&event.message, true));
        }
        Ok(())
    })
}

#[cfg(test)]
mod tests;
