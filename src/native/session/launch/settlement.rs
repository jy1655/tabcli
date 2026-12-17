//! Failure settlement for an addressed launch. Each route establishes its authority
//! under the lifecycle lock before publishing status and retiring the Claim.
#[cfg(test)]
use super::START_TIMEOUT;
use super::{
    Phase, RESIDUAL_SURFACE_MARKER, Record, SURFACE_FINISHED, WAIT_POLL, confirmed,
    deadline_reason, host, host_record_pending, log, pending, read, read_confirmation,
};
use crate::native::clock::{Clock, SystemClock};
use crate::native::failure_kind::TimedOut;
use crate::native::session::primitives::unix_ms;
use crate::native::session::state::{
    ResidualSurface, SessionState, SessionStatus, update_status_with_residual,
};
use crate::native::session::turn::{
    Claim, recover_pending_completion_locked, remove_turn_claim_locked,
};
use crate::native::session::{CoreRecord, ExistingLock, Reader, Store, TurnClaimLock, turn};
use crate::native::terminal;
use anyhow::{Context, Result, bail};
use std::{fs::File, time::Instant};

pub(in crate::native) struct StartFailure(StartFailureKind);

enum StartFailureKind {
    Preparation(anyhow::Error),
    Launcher(anyhow::Error),
}

impl StartFailure {
    pub(in crate::native) fn preparation(error: anyhow::Error) -> Self {
        Self(StartFailureKind::Preparation(error))
    }

    pub(in crate::native) fn launcher(error: anyhow::Error) -> Self {
        Self(StartFailureKind::Launcher(error))
    }
}

type RefusalWriter<'a> = dyn FnMut(&str, &anyhow::Error) -> Result<()> + 'a;

pub(in crate::native) enum StartPolicy<'a> {
    Fresh,
    Reopen(&'a mut RefusalWriter<'a>),
}

pub(in crate::native) fn settle_start_failure(
    store: &Store,
    claim: &mut Claim,
    failure: StartFailure,
    deadline: Instant,
    policy: StartPolicy<'_>,
) -> anyhow::Error {
    match (policy, failure.0) {
        (StartPolicy::Fresh, StartFailureKind::Preparation(error)) => {
            claim.fence_launch();
            let reason = format!("{error:#}");
            let settled = blocking_lock(store)
                .and_then(|_lock| settle_preparation_locked(store, claim.token(), &reason));
            match settled {
                Ok(_) => error,
                Err(settlement) => error.context(format!(
                    "the failed launch could not be settled: {settlement:#}"
                )),
            }
        }
        (StartPolicy::Fresh, StartFailureKind::Launcher(error)) => error,
        (
            StartPolicy::Reopen(record_refusal),
            StartFailureKind::Preparation(error) | StartFailureKind::Launcher(error),
        ) => {
            claim.fence_launch();
            let mut detail = format!("{error:#}");
            let fence_deadline = match record_refusal(claim.token(), &error) {
                Ok(()) => Some(deadline),
                Err(record_error) => {
                    detail.push_str(&format!(
                        "; the refusal record could not be written: {record_error:#}"
                    ));
                    None
                }
            };
            if let Err(fence_error) =
                fence_failed_start(store, claim.token(), &detail, fence_deadline)
            {
                detail.push_str(&format!(
                    "; the failed launch could not be fenced: {fence_error:#}"
                ));
            }
            anyhow::anyhow!(detail)
        }
    }
}

pub(super) fn blocking_lock(store: &Store) -> Result<TurnClaimLock> {
    store.lock()
}

pub(super) fn try_once(store: &Store) -> Result<Option<TurnClaimLock>> {
    store.try_lock()
}

fn reopen_fence_lock(
    store: &Store,
    deadline: Option<Instant>,
    clock: &mut dyn Clock,
) -> Result<TurnClaimLock> {
    let Some(deadline) = deadline else {
        // Without a durable refusal the next Reopen cannot retry the fence.
        return blocking_lock(store);
    };
    loop {
        if let Some(lock) = try_once(store)? {
            return Ok(lock);
        }
        let remaining = deadline.saturating_duration_since(clock.now());
        clock.sleep(remaining.min(WAIT_POLL));
        if clock.now() >= deadline {
            bail!("the request deadline passed waiting for the child's lifecycle lock");
        }
    }
}

fn fence_failed_start(
    store: &Store,
    expected_token: &str,
    reason: &str,
    deadline: Option<Instant>,
) -> Result<Disposition> {
    #[cfg(test)]
    super::super::primitives::close_io_test::at(
        super::super::primitives::close_io_test::Point::BeforeLock("failed launch fence"),
    );
    let _lock = reopen_fence_lock(store, deadline, &mut SystemClock)?;
    fence_failed_start_locked(store, expected_token, reason)
}

pub(in crate::native) fn retry_failed_start_fence(
    store: &Store,
    expected_token: &str,
    reason: &str,
) -> Result<()> {
    let Some(_lock) = try_once(store)? else {
        return Ok(());
    };
    fence_failed_start_locked(store, expected_token, reason).map(|_| ())
}

enum ClaimReceipt {
    Matching(Record),
    Absent,
    Mismatched,
    Unreadable(anyhow::Error),
}

fn receipt_for_claim(reader: &Reader, token: &str) -> ClaimReceipt {
    match read(reader) {
        Ok(Some(record)) if record.claim_token == token => ClaimReceipt::Matching(record),
        Ok(Some(_)) => ClaimReceipt::Mismatched,
        Ok(None) => ClaimReceipt::Absent,
        Err(error) => ClaimReceipt::Unreadable(error),
    }
}

fn fence_failed_start_locked(
    store: &Store,
    expected_token: &str,
    reason: &str,
) -> Result<Disposition> {
    let status = store.status()?;
    if status.state != SessionState::Launching
        || turn::current_claim_token(store)?.as_deref() != Some(expected_token)
    {
        return Ok(Disposition::Unchanged);
    }
    let reason = status.error.map_or_else(
        || reason.to_owned(),
        |earlier| format!("{earlier}; {reason}"),
    );
    match receipt_for_claim(store, expected_token) {
        ClaimReceipt::Matching(record) => fail_locked(store, &record, &reason),
        ClaimReceipt::Absent | ClaimReceipt::Mismatched | ClaimReceipt::Unreadable(_) => {
            publish_locked(store, Some(StatusWrite::failed(reason)), || false, None)
        }
    }
}

fn settle_preparation_locked(store: &Store, token: &str, reason: &str) -> Result<Disposition> {
    if turn::current_claim_token(store)?.as_deref() != Some(token) {
        return Ok(Disposition::Unchanged);
    }
    if store.status()?.state != SessionState::Launching {
        return publish_locked(store, None, || true, None);
    }
    let reason = match receipt_for_claim(store, token) {
        ClaimReceipt::Matching(record) => return fail_locked(store, &record, reason),
        ClaimReceipt::Absent | ClaimReceipt::Mismatched => reason.to_owned(),
        ClaimReceipt::Unreadable(error) => format!("{reason}; {error:#}"),
    };
    publish_locked(store, Some(StatusWrite::failed(reason)), || true, None)
}

#[derive(PartialEq, Eq)]
pub(super) enum Disposition {
    Unchanged,
    Published,
    Retired,
}

struct StatusWrite {
    state: SessionState,
    exit_code: Option<i32>,
    reason: Option<String>,
    residual_surface: Option<ResidualSurface>,
}

impl StatusWrite {
    fn failed(reason: String) -> Self {
        Self {
            state: SessionState::Failed,
            exit_code: None,
            reason: Some(reason),
            residual_surface: None,
        }
    }
}

// The caller established authority under the lifecycle lock. Evaluate retirement after a
// successful status write, or immediately when no write is needed.
fn publish_locked(
    store: &Store,
    status: Option<StatusWrite>,
    retire: impl FnOnce() -> bool,
    log_reason: Option<&str>,
) -> Result<Disposition> {
    let mut disposition = Disposition::Unchanged;
    if let Some(status) = status {
        update_status_with_residual(
            store.directory(),
            status.state,
            status.exit_code,
            status.reason,
            status.residual_surface,
        )?;
        disposition = Disposition::Published;
    }
    if retire() {
        remove_turn_claim_locked(store.record(CoreRecord::TurnClaim).path())?;
        disposition = Disposition::Retired;
    }
    if let Some(reason) = log_reason {
        log(store, reason);
    }
    Ok(disposition)
}

fn spawn_reason(reason: &str, uncertain: bool) -> String {
    if uncertain {
        format!("{reason}; provider spawn is uncertain; the claim is retained, do not resend")
    } else {
        reason.to_owned()
    }
}

pub(in crate::native) enum FailedStartEvidence {
    NoUnresolvedSpawn,
    VerifyProcess,
    Pending(String),
}

pub(in crate::native) fn failed_start_evidence_locked(
    reader: &Reader,
    expected_token: &str,
) -> Result<FailedStartEvidence> {
    let pending = |reason: &str| Ok(FailedStartEvidence::Pending(reason.to_owned()));
    let state = reader.status()?.state;
    if state.accepts_prompt() || state == SessionState::Working {
        return pending("the session can already accept or execute prompts");
    }
    if turn::current_claim_token(reader)?.is_some_and(|token| token != expected_token) {
        return pending("the current claim belongs to another request");
    }
    let record = match receipt_for_claim(reader, expected_token) {
        ClaimReceipt::Matching(record) => record,
        ClaimReceipt::Absent => return pending("the failed launch has no receipt"),
        ClaimReceipt::Mismatched => return pending("the launch receipt belongs to another claim"),
        ClaimReceipt::Unreadable(error) => return Err(error),
    };
    match record.phase {
        Phase::Pending if state.ended() => {
            if reader
                .record(CoreRecord::ProviderProcess)
                .bytes()?
                .is_none()
            {
                Ok(FailedStartEvidence::NoUnresolvedSpawn)
            } else {
                Ok(FailedStartEvidence::VerifyProcess)
            }
        }
        Phase::Pending => pending("the pending launch is not fenced by an ended status"),
        Phase::Spawning | Phase::Spawned => Ok(FailedStartEvidence::VerifyProcess),
    }
}

pub(super) fn fail_locked(store: &Store, record: &Record, reason: &str) -> Result<Disposition> {
    fail_locked_with_residual(store, record, reason, None)
}

fn fail_locked_with_residual(
    store: &Store,
    record: &Record,
    reason: &str,
    residual_surface: Option<ResidualSurface>,
) -> Result<Disposition> {
    if turn::current_claim_token(store)?.as_deref() != Some(&record.claim_token) {
        return Ok(Disposition::Unchanged);
    }
    fail_current_launch_locked(store, record, reason, residual_surface, store.status()?)
}

// The caller holds the lifecycle lock and verified the current Claim.
fn fail_current_launch_locked(
    store: &Store,
    record: &Record,
    reason: &str,
    residual_surface: Option<ResidualSurface>,
    status: SessionStatus,
) -> Result<Disposition> {
    let pending = record.phase == Phase::Pending;
    if status.state != SessionState::Launching {
        return publish_locked(
            store,
            None,
            || status.state == SessionState::Failed && pending,
            None,
        );
    }
    let reason = spawn_reason(reason, record.phase == Phase::Spawning);
    let status = StatusWrite {
        residual_surface,
        ..StatusWrite::failed(reason.clone())
    };
    publish_locked(store, Some(status), || pending, Some(&reason))
}

// The plain form, which the tests of this module and of close use.
#[cfg(test)]
pub(in crate::native) fn fail(store: &Store, reason: &str) -> Result<()> {
    let Some(_lock) = try_once(store)? else {
        bail!("{reason}; provider startup is in progress; the claim is retained");
    };
    if let Some(record) = read(store)?
        && record.phase != Phase::Spawned
    {
        fail_locked(store, &record, reason)?;
    }
    Ok(())
}

// The error returned by ask, including its JSON error rendering.
pub(in crate::native) fn terminal_failure(
    store: &Store,
    token: &str,
    error: anyhow::Error,
    deadline: Instant,
) -> anyhow::Error {
    let handoff = terminal_handoff(store, token, &error, deadline, &mut SystemClock);
    let residual = error
        .downcast_ref::<terminal::RetainedLaunchSurface>()
        .is_some_and(|surface| surface.unverified_cleanup || handoff.is_err());
    let error = report_handoff(error, handoff);
    if residual && !format!("{error:#}").contains(RESIDUAL_SURFACE_MARKER) {
        error.context(RESIDUAL_SURFACE_MARKER)
    } else {
        error
    }
}

pub(super) fn report_handoff(error: anyhow::Error, handoff: Result<()>) -> anyhow::Error {
    match handoff {
        Ok(()) => error,
        Err(record_error) => {
            error.context(format!("terminal launch failure handoff: {record_error:#}"))
        }
    }
}

#[cfg(all(test, any(target_os = "macos", target_os = "linux", windows)))]
pub(in crate::native) fn terminal_failed(store: &Store, error: &anyhow::Error) -> Result<()> {
    let token = read(store)?.context("missing fixture launch")?.claim_token;
    terminal_handoff(
        store,
        &token,
        error,
        Instant::now() + START_TIMEOUT,
        &mut SystemClock,
    )
}

pub(super) fn terminal_handoff(
    store: &Store,
    token: &str,
    error: &anyhow::Error,
    deadline: Instant,
    clock: &mut dyn Clock,
) -> Result<()> {
    let Some(retained) = error.downcast_ref::<terminal::RetainedLaunchSurface>() else {
        return if let Some(refusal) = error.downcast_ref::<terminal::DirectoryRefusal>() {
            refused_before_surface(store, token, &refusal.recorded(), deadline, clock)
        } else {
            settle_open_failure(store, token, error, deadline, clock)
        };
    };
    let reason = format!("terminal launch failed: {error:#}");
    let _lock = blocking_lock(store)?;
    let evidence = (|| -> Result<_> {
        Ok((
            store.status()?,
            read(store)?,
            turn::current_claim_token(store)?,
            store.closed_if_present()?,
        ))
    })();
    let (status, record, claim, closed) = match evidence {
        Ok(evidence) => evidence,
        Err(error) => {
            let message = format!(
                "{reason}; exact retained surface={:?}; {RESIDUAL_SURFACE_MARKER}; launch handoff evidence could not be read: {error:#}",
                retained.surface
            );
            // Failed evidence grants no bind or lifecycle transition. Preserve the
            // residual warning if the status/tombstone can still be read and amended.
            store
                .record_residual_surface(&message)
                .with_context(|| message.clone())?;
            bail!("{message}");
        }
    };
    if claim.as_deref().is_some_and(|current| current != token)
        || record
            .as_ref()
            .is_some_and(|record| record.claim_token != token)
    {
        bail!(
            "the session is no longer owned by this launch; exact retained surface={:?}; {RESIDUAL_SURFACE_MARKER}; {reason}",
            retained.surface
        );
    }
    let owns_claim = record
        .as_ref()
        .is_some_and(|record| claim.as_deref() == Some(record.claim_token.as_str()));
    if status.state != SessionState::Launching || !owns_claim || closed.is_some() {
        let disposition = if status.state == SessionState::Closed || closed.is_some() {
            "the session was closed during the launch"
        } else {
            "the session is no longer owned by this launch"
        };
        let message = format!(
            "{disposition}; exact retained surface={:?}; {RESIDUAL_SURFACE_MARKER}; {reason}",
            retained.surface
        );
        log(store, &message);
        // Diagnostic-only amendment: never bind or reopen a cancelled launch. The
        // tombstone must carry the warning too, or later status convergence erases it.
        // Preserve state, generation, timestamps and exit code under the status lock.
        store
            .record_residual_surface(&message)
            .with_context(|| message.clone())?;
        bail!("{message}");
    }
    let mut surface = retained.surface.clone();
    surface.managed_session_id = Some(
        store
            .directory()
            .file_name()
            .and_then(|name| name.to_str())
            .context("session directory has no session id")?
            .to_owned(),
    );
    let persisted = store.write_terminal(&surface);
    let residual =
        (retained.unverified_cleanup || persisted.is_err()).then_some(ResidualSurface::Unverified);
    let reason = if residual.is_some() && !reason.contains(RESIDUAL_SURFACE_MARKER) {
        format!("{reason}; {RESIDUAL_SURFACE_MARKER}")
    } else {
        reason
    };
    // Even a failed record write must leave the launch failure and exact surface in
    // status.error. Return the write error as well; never claim persistence succeeded.
    if let Some(record) = record {
        fail_locked_with_residual(store, &record, &reason, residual)?;
    }
    persisted.context("failed to persist the retained launch surface")
}

// The recorded wording of a failure to open a Surface that left none.
fn unbound_wording(store: &Store, record: &Record, reason: &str) -> Result<String> {
    let reader = Reader::open_unchecked(store.directory());
    // Only the records' presence counts here; their content is not interpreted.
    let unbound = reader.record(CoreRecord::Terminal).bytes()?.is_none()
        && reader
            .record(CoreRecord::TerminalClosing)
            .bytes()?
            .is_none();
    Ok(if unbound && record.phase == Phase::Pending {
        format!("{reason}; no surface handle was recorded and no prompt was sent")
    } else {
        reason.to_owned()
    })
}

fn settle_open_failure(
    store: &Store,
    token: &str,
    error: &anyhow::Error,
    deadline: Instant,
    clock: &mut dyn Clock,
) -> Result<()> {
    let lock = open_failure_lock(store, token, deadline, clock)?;
    if turn::current_claim_token(store)?.as_deref() != Some(token) {
        return Ok(());
    }
    let retained = "nothing was recorded; the claim is retained";
    let record = read(store).context(retained)?;
    let warning = if record
        .as_ref()
        .is_some_and(|record| record.phase != Phase::Pending)
    {
        "nothing was recorded; the claim is retained; provider startup may be in progress, do not resend"
    } else {
        retained
    };
    let Some(_lock) = lock.context(warning)? else {
        bail!("{warning}")
    };
    let Some(record) =
        record.filter(|record| record.claim_token == token && record.phase != Phase::Spawned)
    else {
        bail!("{warning}");
    };
    let reason = unbound_wording(
        store,
        &record,
        &format!("terminal launch failed: {error:#}"),
    )
    .context(warning)?;
    let status = store.status().context(warning)?;
    if fail_current_launch_locked(store, &record, &reason, None, status)? == Disposition::Unchanged
    {
        bail!("{warning}");
    }
    Ok(())
}

// Return the lock error separately so the open path can report it after reading the
// Claim and receipt. A busy lock at the deadline has its own earlier diagnostic.
fn open_failure_lock(
    store: &Store,
    token: &str,
    deadline: Instant,
    clock: &mut dyn Clock,
) -> Result<Result<Option<File>>> {
    loop {
        match store.try_lock_existing() {
            Ok(ExistingLock::Held(lock)) => return Ok(Ok(Some(lock))),
            Ok(ExistingLock::Unavailable) => return Ok(Ok(None)),
            Err(error) => return Ok(Err(error)),
            Ok(ExistingLock::Busy) => wait_for_open_lock(store, token, deadline, clock)?,
        }
    }
}

fn wait_for_open_lock(
    store: &Store,
    token: &str,
    deadline: Instant,
    clock: &mut dyn Clock,
) -> Result<()> {
    let remaining = deadline.saturating_duration_since(clock.now());
    if remaining.is_zero() {
        let retained = if turn::current_claim_token(store).ok().flatten().as_deref() == Some(token)
        {
            "; the claim is retained"
        } else {
            ""
        };
        bail!("the lifecycle lock was held until the launch deadline{retained}");
    }
    clock.sleep(remaining.min(WAIT_POLL));
    Ok(())
}

pub(super) fn refused_before_surface(
    store: &Store,
    token: &str,
    recorded: &str,
    deadline: Instant,
    clock: &mut dyn Clock,
) -> Result<()> {
    let reason = format!("terminal launch failed: {recorded}");
    loop {
        match establish_early_facts(store, token, deadline, clock) {
            EarlyFacts::Hold(_lock, record) => {
                let reason = unbound_wording(store, &record, &reason)?;
                return fail_locked(store, &record, &reason).map(|_| ());
            }
            EarlyFacts::Busy => wait_for_open_lock(store, token, deadline, clock)?,
            EarlyFacts::NotEstablished => return Ok(()),
        }
    }
}

/// What `establish_early_facts` found.
enum EarlyFacts {
    /// The facts hold: the lifecycle lock under which they were read, for the decision's write.
    Hold(std::fs::File, Record),
    /// Another holder has the lifecycle lock.
    Busy,
    /// Anything else: nothing is decided.
    NotEstablished,
}

/// The facts of the bar for both early launch decisions (docs/agents/herdr.md, "Early launch
/// decisions"), established in one order and nowhere else, writing nothing: the existing
/// lifecycle lock (`Store::try_lock_existing`), tried once; under it, this launch's Claim at the
/// path; the receipt of this Claim, still `Pending`, and the status `Launching` without a
/// tombstone (`pending::judge`); the launch-host Record, read without its publication
/// (`host_record_pending`); the ordinary poll's reading of the status and the receipt
/// (`read_confirmation`); and last, both clocks: the monotonic launch `deadline` on `clock` and
/// the receipt's deadline. A read that fails or is inconclusive, a fact not as required, a busy
/// or unavailable lock, or a clock that has run out establishes nothing.
fn establish_early_facts(
    store: &Store,
    token: &str,
    deadline: Instant,
    clock: &mut dyn Clock,
) -> EarlyFacts {
    let lock = match store.try_lock_existing() {
        Ok(ExistingLock::Held(lock)) => lock,
        Ok(ExistingLock::Busy) => return EarlyFacts::Busy,
        Ok(ExistingLock::Unavailable) | Err(_) => return EarlyFacts::NotEstablished,
    };
    let receipt = (|| -> Result<Option<Record>> {
        if turn::current_claim_token(store)?.as_deref() != Some(token) {
            return Ok(None);
        }
        let Some(receipt) = read(store)? else {
            return Ok(None);
        };
        if pending::judge(store, &receipt, token, pending::Expiry::Unchecked)?.is_err()
            || !host_record_pending(store, &receipt)
            || read_confirmation(store)?
        {
            return Ok(None);
        }
        Ok(Some(receipt))
    })();
    let Ok(Some(receipt)) = receipt else {
        return EarlyFacts::NotEstablished;
    };
    #[cfg(test)]
    super::early_facts_hook::run();
    if clock.now() >= deadline || unix_ms() >= receipt.deadline_unix_ms {
        return EarlyFacts::NotEstablished;
    }
    EarlyFacts::Hold(lock, receipt)
}

/// One lifecycle-locked decision for wait and Repair. Confirmed or ended state takes
/// precedence over a recorded host failure, which can settle only its current Claim.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum HostDecision {
    Confirmed,
    Ended,
    Failed,
    Pending,
}
pub(super) fn host_decision_locked(store: &Store) -> Result<HostDecision> {
    let Some(receipt) = read(store)? else {
        return Ok(HostDecision::Pending);
    };
    let status = store.status()?;
    if status.state.ended() || store.closed_if_present()?.is_some() {
        return Ok(HostDecision::Ended);
    }
    if confirmed(store, &receipt, &status) {
        return Ok(HostDecision::Confirmed);
    }
    let claim = turn::current_claim_token(store)?;
    if status.state != SessionState::Launching
        || claim.as_deref() != Some(receipt.claim_token.as_str())
    {
        return Ok(HostDecision::Pending);
    }
    if let host::HostObservation::Recorded(record) = host::observe(store, Some(&receipt))
        && let Some(failure) = &record.failure
    {
        use host::Responsibility::*;
        let mut message = match failure.reason.responsibility() {
            StartupFiles => "terminal shell environment could not be prepared",
            Deadline | SurfaceIdentity | HostStep => "terminal launch host failed",
        }
        .to_owned();
        if let Some(detail) = record.failure_detail() {
            message.push_str(&format!(": {detail}"));
        }
        fail_locked(
            store,
            &receipt,
            &format!(
                "{message} ({}); last recorded launch stage: {}",
                failure.reason.word(),
                record.stage.word()
            ),
        )?;
        return Ok(HostDecision::Failed);
    }
    Ok(HostDecision::Pending)
}

// Settle the wait under the lifecycle lock, keeping a confirmed or settled outcome
// and reading the deadline reason again under the lock. A busy lock leaves the records alone.
pub(super) fn settle(store: &Store, reason: String, deadline_reached: bool) -> Result<()> {
    let Some(_lock) = try_once(store)? else {
        let message = format!(
            "{reason}; startup is still holding the lifecycle lock, execution is uncertain; the claim is retained"
        );
        if deadline_reached {
            bail!(TimedOut::new(message));
        }
        bail!("{message}");
    };
    settle_locked(store, reason, deadline_reached)
}

fn settle_locked(store: &Store, reason: String, deadline_reached: bool) -> Result<()> {
    let record = read(store)?.context("launch receipt disappeared")?;
    let status: SessionStatus = store.status()?;
    if confirmed(store, &record, &status) {
        return Ok(());
    }
    match host_decision_locked(store)? {
        HostDecision::Confirmed => return Ok(()),
        HostDecision::Failed | HostDecision::Ended => bail!(
            "{}",
            store
                .status()?
                .error
                .unwrap_or_else(|| "launch has ended".into())
        ),
        HostDecision::Pending => {}
    }
    let reason = if deadline_reached {
        deadline_reason(store, Some(&record))
    } else {
        reason
    };
    fail_locked(store, &record, &reason)?;
    let status: SessionStatus = store.status()?;
    let message = status.error.as_deref().unwrap_or(&reason);
    // The hint needs this wait's own deadline and that reason as the recorded text;
    // another writer's status text stays a plain message.
    if deadline_reached && message == reason {
        bail!(TimedOut::new(message));
    }
    bail!("{message}");
}

/// The decision on a launch whose surface's program its verified core reports finished before
/// startup was confirmed (a Herdr terminal; owner's decision 2026-11-26, option A). An early
/// decision (docs/agents/herdr.md, "Early launch decisions"): only when
/// `establish_early_facts` finds the facts hold (a `Pending` receipt also means that no provider
/// was started that could still confirm) does the launch fail, at once, under the lock that
/// established them, through the deadline's settlement, with a fixed reason that names no path;
/// the error returned to the caller adds the core's report and the launch log's path. Otherwise
/// this probe decides nothing (`None`) and writes nothing: the wait goes on to its next ordinary
/// poll, and the existing paths decide.
pub(super) fn finished_before_startup(
    store: &Store,
    token: &str,
    finished: &str,
    deadline: Instant,
    clock: &mut dyn Clock,
) -> Option<Result<()>> {
    let EarlyFacts::Hold(_lock, _) = establish_early_facts(store, token, deadline, clock) else {
        return None;
    };
    Some(
        settle_locked(store, SURFACE_FINISHED.to_owned(), false).map_err(|error| {
            if format!("{error:#}") != SURFACE_FINISHED {
                return error;
            }
            anyhow::anyhow!(
                "{SURFACE_FINISHED} ({finished}); see the launch log {}",
                store.private(super::LOG).path().display()
            )
        }),
    )
}

pub(super) fn finalize_locked(store: &Store, failure: Option<&anyhow::Error>) -> Result<()> {
    let directory = store.directory();
    // One predicate, `confirmed`, decides both steps: a `Spawning` receipt it accepts is a
    // spawn whose last receipt write failed, and its wrapper's exit settles as after
    // `Spawned`. Every caller is a wrapper whose recorded owner is its own, or comes before
    // any provider process record exists.
    let receipt = read(store)?;
    if let Some(record) = &receipt
        && record.phase != Phase::Spawned
        && !store
            .status()
            .is_ok_and(|status| confirmed(store, record, &status))
        && turn::current_claim_token(store)?.as_deref() != Some(&record.claim_token)
    {
        return Ok(());
    }
    recover_pending_completion_locked(directory, store.record(CoreRecord::TurnClaim).path())?;
    let status = store.status()?;
    let uncertain = receipt.as_ref().is_some_and(|record| {
        record.phase == Phase::Spawning && !confirmed(store, record, &status)
    });
    let write = (!status.state.ended()).then(|| match failure {
        None => StatusWrite {
            state: SessionState::Exited,
            exit_code: Some(0),
            reason: None,
            residual_surface: None,
        },
        Some(error) => StatusWrite {
            exit_code: Some(1),
            ..StatusWrite::failed(spawn_reason(&format!("{error:#}"), uncertain))
        },
    });
    publish_locked(
        store,
        write,
        || !uncertain || status.state == SessionState::Closed,
        None,
    )
    .map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reopen_preparation_failure_without_a_receipt_keeps_the_claim() {
        let directory = tempfile::tempdir().unwrap();
        std::fs::create_dir(directory.path().join("events")).unwrap();
        let store = Store::open_unchecked(directory.path());
        store
            .update_status(SessionState::Launching, None, None, None)
            .unwrap();
        let mut claim = turn::claim(&store, &[]).unwrap();
        let token = claim.token().to_owned();
        let reason = "injected failure before launch receipt";
        let mut recorded = false;
        let mut record_refusal = |expected_token: &str, error: &anyhow::Error| {
            assert_eq!(expected_token, token);
            assert_eq!(format!("{error:#}"), reason);
            recorded = true;
            Ok(())
        };
        let error = settle_start_failure(
            &store,
            &mut claim,
            StartFailure::preparation(anyhow::anyhow!(reason)),
            Instant::now() + START_TIMEOUT,
            StartPolicy::Reopen(&mut record_refusal),
        );
        drop(claim);

        assert!(recorded);
        assert_eq!(format!("{error:#}"), reason);
        let status = store.status().unwrap();
        assert_eq!(
            (status.state, status.error.as_deref()),
            (SessionState::Failed, Some(reason))
        );
        assert_eq!(
            turn::current_claim_token(&store).unwrap().as_deref(),
            Some(token.as_str())
        );
        assert!(read(&store).unwrap().is_none());
    }
}
