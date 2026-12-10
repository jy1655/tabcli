use super::readiness::{ReadinessTiming, wait_for_startup_readiness_observed};
use super::receipt::confirm_input_receipt_with;
use super::trust::{trust_at_dispatch, wait_for_workspace_trust, workspace_customizations_loaded};
use super::turn::{PendingAgyTurn, read_pending_turn};
use super::{AGY_LOG_FILE, INPUT_RECEIPT_WINDOW, STARTUP_POLL_INTERVAL};

use crate::native::consent::Environment;
use crate::native::delivery::{InputClaim, TurnContext};
use crate::native::session::turn::StaleClaim;
use crate::native::session::{Reader, RecordReader, Store};
use crate::native::terminal;
use anyhow::{Context, Result, bail, ensure};
use std::path::Path;
use std::time::{Duration, Instant};

// Paste only after exact trust, per-process customization load, startup and quiet log evidence.
// Windows also requires redraw; macOS launch arguments need no paste gate.
// Replaced logs reset readiness; the qualifying read's byte length bounds the receipt search.
// Only a complete framed HandleUserInput marker after that offset proves delivery.
// Later activity never revokes a receipt; missing evidence stays uncertain and is never re-pasted.
// Keep the claim and status.error on uncertainty; cleanup belongs to an explicit caller action.
// Replace these gates when Agy exposes input/acceptance; the transcript monitor is independent.
// See docs/verification/2026-10-01-bug-triage.md for the investigation.

const INPUT_RECEIPT_POLL_INTERVAL: Duration = Duration::from_millis(100);

// The clock is consent's, shared with the trust wait; the readiness and receipt gates
// take it so that tests run them on simulated time.
pub(super) use crate::native::clock::{Clock, SystemClock};

pub(super) fn read_log_bytes(log_path: &Path) -> Result<Option<Vec<u8>>> {
    RecordReader::at(log_path).bytes()
}

// Agy owns these effects; the gates borrow clock and I/O independently so each
// poll remains a fresh read. Trust deliberately keeps its real store/log reads.
pub(super) trait Io {
    fn environment(&mut self) -> Environment;
    fn trust_at_dispatch(&mut self, directory: &Path, env: &Environment) -> Result<()>;
    fn read_log(&mut self, path: &Path) -> Result<Option<Vec<u8>>>;
    fn send(&mut self, turn: &TurnContext<'_>, prompt: &Path) -> terminal::TerminalSendResult;
}

pub(super) trait Runtime {
    type Clock: Clock;
    type Io: Io;
    fn split(&mut self) -> (&mut Self::Clock, &mut Self::Io);
}

pub(super) struct Console {
    clock: SystemClock,
    io: ConsoleIo,
}

impl Console {
    pub(super) fn new() -> Self {
        Self {
            clock: SystemClock,
            io: ConsoleIo,
        }
    }
}

impl Runtime for Console {
    type Clock = SystemClock;
    type Io = ConsoleIo;
    fn split(&mut self) -> (&mut Self::Clock, &mut Self::Io) {
        (&mut self.clock, &mut self.io)
    }
}

pub(super) struct ConsoleIo;
impl Io for ConsoleIo {
    fn environment(&mut self) -> Environment {
        Environment::current()
    }
    fn read_log(&mut self, path: &Path) -> Result<Option<Vec<u8>>> {
        read_log_bytes(path)
    }
    fn trust_at_dispatch(&mut self, directory: &Path, env: &Environment) -> Result<()> {
        trust_at_dispatch(directory, env)
    }
    fn send(&mut self, turn: &TurnContext<'_>, prompt: &Path) -> terminal::TerminalSendResult {
        terminal::send_file(turn.surface, prompt, turn.deadline, turn.input_claim())
    }
}

// Only preparation can produce a paste-ready turn. Consuming it issues one paste
// and checks the receipt against the offset from the read that passed readiness.
struct PreparedTerminalTurn<'a> {
    directory: &'a Path,
    pending: PendingAgyTurn,
    pre_paste_len: usize,
}

impl<'a> PreparedTerminalTurn<'a> {
    fn prepare_with<R>(
        claim: InputClaim<'a>,
        runtime: &mut R,
        trust: impl FnOnce(&mut R) -> Result<()>,
        readiness: impl FnOnce(&mut R) -> Result<usize>,
    ) -> Result<Self> {
        trust(runtime)?;
        let pending =
            read_pending_turn(claim.directory)?.context("Agy turn correlation state is missing")?;
        check_pending_claim(&pending, claim)?;
        let pre_paste_len = readiness(runtime)?;
        Ok(Self {
            directory: claim.directory,
            pending,
            pre_paste_len,
        })
    }

    // `at_dispatch` runs immediately before `send`, after every wait: the trust is consumed
    // there, and its refusal sends nothing. That is the last point the provider-neutral code
    // controls; the terminal backend's own steps after it are not asked again (router's limit,
    // 2026-11-26), so a revocation after it does not stop the paste already handed to the
    // backend.
    fn deliver<R>(
        self,
        terminal: &str,
        runtime: &mut R,
        at_dispatch: impl FnOnce(&mut R) -> Result<()>,
        send: impl FnOnce(&mut R) -> terminal::TerminalSendResult,
        confirm: impl FnOnce(&mut R, &PendingAgyTurn, usize) -> terminal::TerminalSendResult,
    ) -> terminal::TerminalSendResult {
        trace_terminal_delivery(
            self.directory,
            &self.pending,
            self.pre_paste_len,
            terminal,
            runtime,
            at_dispatch,
            send,
            |runtime| confirm(runtime, &self.pending, self.pre_paste_len),
        )
    }
}

// Every paste waits for the trust evidence first: Agy's own store or this session's applied
// setting with current consent, and this process's own log line. A Windows follow-up has
// already passed startup readiness in its initial paste and skips only that wait; all other
// pastes also wait for readiness before preparing the turn.
pub(super) fn deliver_terminal_turn<R: Runtime>(
    turn: &TurnContext<'_>,
    prompt_path: &Path,
    readiness: Option<ReadinessTiming>,
    runtime: &mut R,
) -> terminal::TerminalSendResult {
    use terminal::TerminalSendFailure;
    let claim = turn.input_claim();
    let directory = claim.directory;
    let deadline = turn.deadline;
    let log_path = Reader::open_unchecked(directory)
        .private(AGY_LOG_FILE)
        .path()
        .to_owned();
    let env = runtime.split().1.environment();
    let prepared = PreparedTerminalTurn::prepare_with(
        claim,
        runtime,
        |runtime| wait_for_workspace_trust(claim, deadline, &env, runtime.split().0),
        |runtime| {
            let (clock, io) = runtime.split();
            // The receipt offset and the very contents it was measured on, from one read: the
            // readiness wait returns its qualifying observation instead of having every poll
            // copied.
            let (offset, qualifying) = if let Some(timing) = readiness {
                // No later log read may replace the gate's receipt offset.
                wait_for_startup_readiness_observed(
                    &mut || {
                        check_input_claim(claim)?;
                        io.read_log(&log_path).context("Agy startup readiness could not be observed")
                    },
                    deadline,
                    timing,
                    STARTUP_POLL_INTERVAL,
                    clock,
                )?
            } else {
                let log = io
                    .read_log(&log_path)
                    .context("Agy log could not be read before the console paste")?;
                (follow_up_pre_paste_offset(log.as_deref())?, log)
            };
            check_input_claim(claim)?;
            // This process's own load line, in the very contents whose length is the receipt
            // offset: a replaced or rotated log that lost it supplies no offset.
            ensure!(
                qualifying
                    .as_deref()
                    .and_then(|log| log.get(..offset))
                    .is_some_and(workspace_customizations_loaded),
                "the {AGY_LOG_FILE} contents that supply the receipt offset do not show this session's workspace customization load, so the prompt was not pasted"
            );
            Ok(offset)
        },
    )
    .map_err(TerminalSendFailure::not_sent)?;
    prepared.deliver(
        turn.surface.kind.as_str(),
        runtime,
        // The trust is consumed here, after every wait and immediately before the paste.
        |runtime| {
            let (clock, io) = runtime.split();
            io.trust_at_dispatch(directory, &env)?;
            check_before_input(claim, deadline, clock)
        },
        |runtime| runtime.split().1.send(turn, prompt_path),
        |runtime, pending, pre_paste_len| {
            let (clock, io) = runtime.split();
            // The composer after an unconfirmed paste is unknown; never paste again.
            confirm_input_receipt_with(
                &mut || io.read_log(&log_path),
                pending,
                pre_paste_len,
                clock.now(),
                deadline,
                INPUT_RECEIPT_POLL_INTERVAL,
                clock,
            )
        },
    )
}

// Request-scoped timing evidence for #48. A missing receipt alone cannot locate
// the failure between terminal injection, a late reload, and Agy's input loop.
// Record actual dispatch times and the offset used by the receipt check without
// copying prompt text. Diagnostic write failures never cancel or retry delivery.
// The paste timestamps surround the send itself: `at_dispatch` runs
// before them, and its refusal leaves them empty and records the input as not sent.
#[allow(clippy::too_many_arguments)]
fn trace_terminal_delivery<R, A, S, C>(
    directory: &Path,
    pending: &PendingAgyTurn,
    pre_paste_len: usize,
    terminal: &str,
    runtime: &mut R,
    at_dispatch: A,
    send: S,
    confirm: C,
) -> terminal::TerminalSendResult
where
    A: FnOnce(&mut R) -> Result<()>,
    S: FnOnce(&mut R) -> terminal::TerminalSendResult,
    C: FnOnce(&mut R) -> terminal::TerminalSendResult,
{
    let record = Store::open_unchecked(directory)
        .private(&format!("agy-input-{}.json", pending.claim_token));
    let mut trace = serde_json::json!({
        "schema":1, "claim_token":pending.claim_token, "terminal":terminal,
        "pre_paste_offset":pre_paste_len, "prepared_unix_ms":crate::native::session::primitives::unix_ms(),
        "outcome":"prepared", "paste_started_unix_ms":null,
        "paste_returned_unix_ms":null, "receipt_finished_unix_ms":null, "error":null,
    });
    let _ = record.write_json(&trace);
    let result = match at_dispatch(runtime) {
        Err(error) => Err(terminal::TerminalSendFailure::not_sent(error)),
        Ok(()) => {
            trace["paste_started_unix_ms"] =
                serde_json::json!(crate::native::session::primitives::unix_ms());
            let result = send(runtime);
            trace["paste_returned_unix_ms"] =
                serde_json::json!(crate::native::session::primitives::unix_ms());
            let result = result.and_then(|()| confirm(runtime));
            trace["receipt_finished_unix_ms"] =
                serde_json::json!(crate::native::session::primitives::unix_ms());
            result
        }
    };
    trace["outcome"] = serde_json::json!(match &result {
        Ok(()) => "confirmed",
        Err(error) if error.delivery_may_have_occurred() => "delivery-uncertain",
        Err(_) => "not-sent",
    });
    if let Err(error) = &result {
        trace["error"] = serde_json::json!(error.error().to_string());
    }
    let _ = record.write_json(&trace);
    result
}

// A follow-up is pasted into a session whose Agy has been logging since launch, so
// the log it will write the receipt to already exists. A missing log is a
// discontinuity, never offset zero: pasting against it could only end uncertain.
fn follow_up_pre_paste_offset(log: Option<&[u8]>) -> Result<usize> {
    log.map(<[u8]>::len).context(
        "agy.log is missing before the console paste, so no input receipt could be observed; the follow-up was not pasted",
    )
}

pub(super) fn check_pending_claim(pending: &PendingAgyTurn, claim: InputClaim<'_>) -> Result<()> {
    ensure!(
        pending.claim_token == claim.token,
        "Agy pending turn does not identify this delivery claim; the prompt was not pasted"
    );
    Ok(())
}

pub(super) fn check_input_claim(claim: InputClaim<'_>) -> Result<()> {
    match claim.check()? {
        Ok(()) => Ok(()),
        Err(StaleClaim::Changed) => {
            bail!("Agy turn claim changed or retired; the prompt was not pasted")
        }
        Err(_) => bail!("Agy session ended; the prompt was not pasted"),
    }
}

pub(super) fn check_before_input(
    claim: InputClaim<'_>,
    deadline: Instant,
    clock: &mut impl Clock,
) -> Result<()> {
    check_input_claim(claim)?;
    ensure!(
        clock.now() < deadline,
        "delivery refused: the input deadline expired"
    );
    Ok(())
}

pub(super) fn input_receipt_window_end(now: Instant, deadline: Instant) -> Instant {
    now.checked_add(INPUT_RECEIPT_WINDOW)
        .map_or(deadline, |end| end.min(deadline))
}

#[cfg(test)]
mod tests;
