//! Claims, receipts, completion publication and recovery for one session.
use crate::native::failure_kind::TimedOut;
use crate::native::session;
use crate::native::session::primitives::unix_ms;
use crate::native::session::schema::{
    EVENT_READ_LIMIT, ProviderUsage, SessionEvent, USAGE_OMITTED_SIZE,
};
use crate::native::session::state::{SessionState, SessionStatus, update_status};
use crate::native::session::{CoreRecord, CoreRecordReader, Reader, RecordStore, Store, requests};
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
use crate::native::terminal::ownership::NativeSessionOwner;

#[cfg(any(target_os = "macos", target_os = "linux", windows))]
use crate::native::process_identity::{Gone, ProcessObservation};
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
use crate::native::session::owner::{OwnerAttestation, attest_owner};
use agent_bridge::{FirstPartyCli, terminal_safe_text};
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::{
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

pub(in crate::native) static TURN_CLAIM_SEQUENCE: AtomicU64 = AtomicU64::new(0);

/// State policy for Claim currency; Turn names the provider turn-state set once, for
/// [`ClaimCurrency`] and for Report admission alike.
#[derive(Clone, Copy, Debug)]
pub(in crate::native) enum ClaimState {
    Any,
    #[cfg_attr(
        not(any(target_os = "macos", target_os = "linux", windows, test)),
        allow(dead_code)
    )]
    NotEnded,
    Turn,
}

impl ClaimState {
    fn accepts(self, state: &SessionState) -> bool {
        match self {
            Self::Any => true,
            Self::NotEnded => !state.ended(),
            Self::Turn => matches!(
                state,
                SessionState::Running | SessionState::Working | SessionState::ResumePending
            ),
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub(in crate::native) enum ClaimTombstone {
    Ignored,
    Refused,
}

#[derive(Debug, PartialEq, Eq)]
pub(in crate::native) enum StaleClaim {
    Changed,
    Tombstone,
    State(SessionState),
    Expired,
    #[cfg(any(target_os = "macos", target_os = "linux", test))]
    Busy,
}

/// Core-only currency observation. None preserves callers with no token requirement.
/// This never recovers completion or reads adapter-private records.
pub(in crate::native) struct ClaimCurrency<'a> {
    pub(in crate::native) expected: Option<&'a str>,
    pub(in crate::native) state: ClaimState,
    pub(in crate::native) tombstone: ClaimTombstone,
    pub(in crate::native) expires: Option<u128>,
}

impl<'a> ClaimCurrency<'a> {
    pub(in crate::native) fn input(expected: &'a str, expires: Option<u128>) -> Self {
        Self {
            expected: Some(expected),
            state: ClaimState::NotEnded,
            tombstone: ClaimTombstone::Refused,
            expires,
        }
    }

    /// Caller holds the lifecycle lock, or explicitly accepts an advisory observation.
    pub(in crate::native) fn check(
        &self,
        reader: &Reader,
    ) -> Result<std::result::Result<(), StaleClaim>> {
        if let Some(expected) = self.expected
            && current_claim_token(reader)?.as_deref() != Some(expected)
        {
            return Ok(Err(StaleClaim::Changed));
        }
        if matches!(self.tombstone, ClaimTombstone::Refused)
            && reader.closed_if_present()?.is_some()
        {
            return Ok(Err(StaleClaim::Tombstone));
        }
        if !matches!(self.state, ClaimState::Any) {
            let state = reader.status()?.state;
            if !self.state.accepts(&state) {
                return Ok(Err(StaleClaim::State(state)));
            }
        }
        if self.expires.is_some_and(|expiry| unix_ms() >= expiry) {
            return Ok(Err(StaleClaim::Expired));
        }
        Ok(Ok(()))
    }

    pub(in crate::native) fn run<T>(
        &self,
        store: &Store,
        write: impl FnOnce() -> Result<T>,
    ) -> Result<std::result::Result<T, StaleClaim>> {
        let _lock = store.lock()?;
        match self.check(store)? {
            Ok(()) => write().map(Ok),
            Err(stale) => Ok(Err(stale)),
        }
    }

    #[cfg(any(target_os = "macos", target_os = "linux", test))]
    pub(in crate::native) fn try_run<T>(
        &self,
        store: &Store,
        write: impl FnOnce() -> Result<T>,
    ) -> Result<std::result::Result<T, StaleClaim>> {
        let Some(_lock) = store.try_lock()? else {
            return Ok(Err(StaleClaim::Busy));
        };
        match self.check(store)? {
            Ok(()) => write().map(Ok),
            Err(stale) => Ok(Err(stale)),
        }
    }
}

/// Provenance of a TAB-owned failure event that records a delivery refusal: nothing was
/// sent to the provider, and the event's error is the refusal text.
pub(in crate::native) const DELIVERY_NOT_SENT_PROVENANCE: &str = "delivery_not_sent";

/// Provenance of a TAB-owned failure event that a provider adapter's result monitor records
/// when the monitor itself fails: it says nothing about whether the provider got the prompt.
pub(in crate::native) const MONITOR_FAILURE_PROVENANCE: &str = "monitor_failure";

#[derive(Debug, Deserialize, Serialize)]
pub(in crate::native) struct PendingTurnCompletion {
    pub(in crate::native) schema: u32,
    pub(in crate::native) claim_token: String,
    pub(in crate::native) event_file: String,
    pub(in crate::native) event: SessionEvent,
    pub(in crate::native) status_error: Option<String>,
    #[serde(default = "default_completion_status_state")]
    pub(in crate::native) status_state: SessionState,
}

impl PendingTurnCompletion {
    #[cfg(test)]
    pub(in crate::native) fn new(
        claim_token: &str,
        event: SessionEvent,
        status_error: Option<String>,
    ) -> Result<Self> {
        Self::new_with_status(claim_token, event, status_error, SessionState::Ready)
    }

    fn new_with_status(
        claim_token: &str,
        event: SessionEvent,
        status_error: Option<String>,
        status_state: SessionState,
    ) -> Result<Self> {
        if !valid_turn_claim_token(claim_token) {
            bail!("invalid native completion claim token")
        }
        if !matches!(status_state, SessionState::Ready | SessionState::Failed) {
            bail!("invalid native completion status state")
        }
        Ok(Self {
            schema: 1,
            claim_token: claim_token.to_owned(),
            event_file: Store::new_event_file_name()?,
            event,
            status_error,
            status_state,
        })
    }
}

fn default_completion_status_state() -> SessionState {
    SessionState::Ready
}

/// An already-decided outcome. Callers retain authority checks, text preparation,
/// clock reads and usage policy; this type only encodes the event's outcome fields.
enum EventOutcome {
    Success(String),
    Failure(String),
    ConfirmedCancelled(String),
}

impl EventOutcome {
    fn into_event(
        self,
        provenance: Option<String>,
        provider: String,
        provider_session_id: Option<String>,
        turn_id: Option<String>,
        created_unix_ms: u128,
        usage: Usage,
    ) -> SessionEvent {
        let (message, error, cancelled) = match self {
            Self::Success(message) => (message, None, false),
            Self::Failure(error) => (String::new(), Some(error), false),
            Self::ConfirmedCancelled(error) => (String::new(), Some(error), true),
        };
        SessionEvent {
            provenance,
            cancelled,
            provider,
            message,
            error,
            provider_session_id,
            turn_id,
            created_unix_ms: Some(created_unix_ms),
            usage: usage.usage,
            usage_error: usage.usage_error,
        }
    }
}

fn record_monitor_failure(directory: &Path, provider: FirstPartyCli, error: &str) -> Result<()> {
    let claim_path = Reader::open_unchecked(directory)
        .record(CoreRecord::TurnClaim)
        .path()
        .to_owned();
    let _claim_lock = Store::open_unchecked((claim_path).with_file_name("")).lock()?;
    recover_pending_completion_locked(directory, &claim_path)?;
    let status: SessionStatus = Reader::open_unchecked(directory).status()?;
    if status.state.ended() {
        return Ok(());
    }
    let Some(claim_token) = read_claim_token(directory)? else {
        return update_status(
            directory,
            SessionState::Failed,
            None,
            Some(terminal_safe_text(error, true)),
        );
    };
    let error = terminal_safe_text(error, true);
    let event = EventOutcome::Failure(error).into_event(
        Some(MONITOR_FAILURE_PROVENANCE.to_owned()),
        provider.as_str().to_owned(),
        None,
        None,
        unix_ms(),
        Usage::default(),
    );
    commit_provider_completion_with_status_locked(
        directory,
        &claim_path,
        &claim_token,
        event,
        SessionState::Failed,
    )
}

fn provider_has_completed_turn(directory: &Path, provider: FirstPartyCli) -> Result<bool> {
    for path in Reader::open_unchecked(directory).events()? {
        let event: SessionEvent =
            session::CoreRecordReader::at(&path).json_with(super::record::event)?;
        if event.provider == provider.as_str() {
            return Ok(true);
        }
    }
    Ok(false)
}

fn read_claim_token(directory: &Path) -> Result<Option<String>> {
    Ok(Reader::open_unchecked(directory)
        .record(CoreRecord::TurnClaim)
        .text()
        .context("failed to inspect native turn claim")?
        .map(|token| token.trim().to_owned()))
}

// The status is read before the Claim token: an unreadable status fails the report even
// when its token is stale. `ClaimCurrency::check` reads in the other order.
fn claim_is_current(directory: &Path, expected_claim_token: &str) -> Result<bool> {
    let status: SessionStatus = Reader::open_unchecked(directory).status()?;
    if !ClaimState::Turn.accepts(&status.state) {
        return Ok(false);
    }
    Ok(read_claim_token(directory)?.as_deref() == Some(expected_claim_token))
}

// These historical identity checks remain inside the report's lifecycle critical
// section. Moving the scan to an adapter before Report::complete would let another
// hook publish between the scan and the claim check, or skip recovery before the scan.
// An adapter-side pre-check is not equivalent without extending the locked interface.
fn provider_completion_is_current(
    directory: &Path,
    provider: FirstPartyCli,
    provider_session_id: Option<&str>,
    turn_id: Option<&str>,
    expected_claim_token: &str,
) -> Result<bool> {
    if !claim_is_current(directory, expected_claim_token)? {
        return Ok(false);
    }
    let Some(turn_id) = turn_id else {
        return Ok(true);
    };
    for path in Reader::open_unchecked(directory).events()? {
        let event: SessionEvent =
            session::CoreRecordReader::at(&path).json_with(super::record::event)?;
        if event.provider == provider.as_str()
            && event.provider_session_id.as_deref() == provider_session_id
            && event.turn_id.as_deref() == Some(turn_id)
        {
            return Ok(false);
        }
    }
    Ok(true)
}

fn commit_completion_locked(
    directory: &Path,
    claim_path: &Path,
    claim_token: &str,
    event: SessionEvent,
) -> Result<()> {
    commit_provider_completion_with_status_locked(
        directory,
        claim_path,
        claim_token,
        event,
        SessionState::Ready,
    )
}

fn commit_provider_completion_with_status_locked(
    directory: &Path,
    claim_path: &Path,
    claim_token: &str,
    event: SessionEvent,
    status_state: SessionState,
) -> Result<()> {
    commit_completion_within_locked(
        directory,
        claim_path,
        claim_token,
        event,
        status_state,
        EVENT_READ_LIMIT,
    )
}

/// [`commit_provider_completion_with_status_locked`] with an explicit event size limit, so
/// tests exercise the size policy without writing 64 MiB records. Production callers pass
/// [`EVENT_READ_LIMIT`]: the journal is created under the same limit the publication
/// predicate reads with, so no interruption can change whether a completion recovers.
fn commit_completion_within_locked(
    directory: &Path,
    claim_path: &Path,
    claim_token: &str,
    event: SessionEvent,
    status_state: SessionState,
    event_limit: u64,
) -> Result<()> {
    // Derive both errors before the size policy can replace them together.
    let status_error = event.error.clone();
    let mut pending =
        PendingTurnCompletion::new_with_status(claim_token, event, status_error, status_state)?;
    // Request indexing must not prevent a provider-verified completion from publishing.
    // A missing or damaged receipt remains explicitly unresolved in request queries.
    if let Ok(Some(receipt)) = requests::for_claim(&Reader::open_unchecked(directory), claim_token)
    {
        pending.event_file = receipt.event_file;
    }
    let pending = bound_pending_completion(pending, event_limit)?;
    // Every caller recovers under the lifecycle lock first, so a journal that still exists
    // here belongs to a completion that could not be recovered; refuse to replace it.
    let completion_path = Reader::open_unchecked(directory)
        .record(CoreRecord::Completion)
        .path()
        .to_owned();
    if CoreRecordReader::at(&completion_path).present()? {
        bail!("a pending native turn completion is still awaiting recovery")
    }
    // The journal is published by rename so that a partial journal never exists at its
    // final path; the temporary file carries the same private permissions.
    Store::open_unchecked(directory).write_completion(&pending)?;
    recover_pending_completion_locked(directory, claim_path)?;
    Ok(())
}

/// The one size policy, applied where a completion is journaled. An event record larger
/// than `event_limit` (the bytes the journal would write) is never journaled as
/// publishable: the publication predicate reads at most that many bytes, so such a record
/// could be published when the commit stopped before writing it and refused when it
/// stopped after. The event is measured as recorded, usage fields included. One that
/// exceeds the limit is retried in this order and the first shape that fits is journaled:
/// first without `usage` and with [`USAGE_OMITTED_SIZE`] as its `usage_error`, so that a
/// completion that exceeds the limit only because of its usage is journaled as it would
/// have been without usage; then bare, without either usage field, so that the omission
/// marker, or a malformed-usage error the writer recorded, never turns a message that fits
/// on its own into a failure. Only a bare event that still exceeds the limit is journaled
/// as a failure whose error names the size, with both usage fields absent and keeping the
/// provider identity, so every interruption settles to the same state.
fn bound_pending_completion(
    mut pending: PendingTurnCompletion,
    event_limit: u64,
) -> Result<PendingTurnCompletion> {
    let mut size = serde_json::to_vec_pretty(&pending.event)?.len() as u64;
    if size <= event_limit {
        return Ok(pending);
    }
    if pending.event.usage.is_some() || pending.event.usage_error.is_some() {
        pending.event.usage = None;
        pending.event.usage_error = Some(USAGE_OMITTED_SIZE.to_owned());
        size = serde_json::to_vec_pretty(&pending.event)?.len() as u64;
        if size <= event_limit {
            return Ok(pending);
        }
        pending.event.usage_error = None;
        size = serde_json::to_vec_pretty(&pending.event)?.len() as u64;
        if size <= event_limit {
            return Ok(pending);
        }
    }
    let error =
        format!("provider result of {size} bytes exceeds the {event_limit} byte event limit");
    pending.event.message = String::new();
    pending.event.error = Some(error.clone());
    pending.status_error = Some(error);
    pending.status_state = SessionState::Failed;
    Ok(pending)
}

/// The final delivery fact after the adapter has decided whether a fallback is safe.
/// Settlement never sends input or publishes a provider result. The one event it records
/// is a refusal: a TAB-owned failure event with [`DELIVERY_NOT_SENT_PROVENANCE`] whose
/// error is the refusal text, evidence that nothing was sent for that receipt. The
/// request reads `failed` from it where a receipt without an event reads `unresolved`.
pub(in crate::native) enum Delivery<'a> {
    Sent,
    NotSent(&'a anyhow::Error),
    /// The request's deadline bounds the status write's wait for the lifecycle lock.
    Uncertain(&'a anyhow::Error, Instant),
}

pub(in crate::native) struct Claim {
    path: PathBuf,
    token: String,
    receipt: requests::Receipt,
    retained: bool,
    rollback_state: Option<SessionState>,
    // Only claim_ready assigns this; initial claims never acquire a Hold gate.
    follow_up_session: Option<String>,
}

impl Claim {
    pub(in crate::native) fn begin_delivery(&mut self) -> Result<()> {
        self.begin_delivery_with(|store| {
            update_status(store.directory(), SessionState::Working, None, None)
        })
    }

    fn begin_delivery_with(&mut self, working: impl FnOnce(&Store) -> Result<()>) -> Result<()> {
        let directory = self
            .path
            .parent()
            .context("turn claim has no session directory")?;
        let store = Store::open_unchecked(directory);
        let _lock = store.lock()?;
        recover_pending_completion_locked(directory, &self.path)?;
        if read_claim_token(directory)?.as_deref() != Some(self.token.as_str()) {
            bail!("delivery refused: this turn no longer holds the session claim");
        }
        if store.closed_if_present()?.is_some() || store.status()?.state == SessionState::Closed {
            bail!("delivery refused: the session is closed");
        }
        if let Some(id) = &self.follow_up_session {
            session::hold::permit(&store, id)?;
        }
        working(&store)
    }

    pub(in crate::native) fn settle_delivery(&mut self, delivery: Delivery<'_>) -> Result<()> {
        // In particular, a failed diagnostic write must never release uncertain input.
        self.retained = true;
        let directory = self
            .path
            .parent()
            .context("turn claim has no session directory")?;
        match delivery {
            Delivery::Sent => Ok(()),
            Delivery::Uncertain(error, deadline) => self.settle_uncertain(error, deadline),
            Delivery::NotSent(error) => {
                let error = terminal_safe_text(&format!("{error:#}"), true);
                let _lock = Store::open_unchecked(directory).lock()?;
                settle_delivery_refusal_locked(
                    directory,
                    &self.path,
                    &self.token,
                    self.rollback_state.clone().unwrap_or(SessionState::Failed),
                    error,
                )?;
                Ok(())
            }
        }
    }

    pub(in crate::native) fn complete_initial_delivery(&mut self) -> Result<()> {
        self.settle_delivery(Delivery::Sent)?;
        let directory = self
            .path
            .parent()
            .context("turn claim has no session directory")?;
        Store::open_unchecked(directory)
            .record(CoreRecord::InitialPrompt)
            .remove_raw()
            .context("failed to remove the delivered initial prompt")
    }

    // Sent already retained the claim; failure to remove its prompt is a diagnostic,
    // not a second delivery outcome. Use the same token-fenced write as uncertainty.
    pub(in crate::native) fn record_delivery_diagnostic(
        &self,
        error: &anyhow::Error,
    ) -> Result<()> {
        let directory = self
            .path
            .parent()
            .context("turn claim has no session directory")?;
        let error = terminal_safe_text(&format!("{error:#}"), true);
        update_status_for_turn(directory, &self.token, SessionState::Working, Some(error))?;
        Ok(())
    }

    /// Records confirmed provider startup and consent: delivery now owns the existing
    /// Drop policy. An initial claim still has no status rollback state.
    pub(in crate::native) fn startup_confirmed(&mut self) {
        self.retained = false;
    }

    /// Records that launch failure publication owns this claim; Drop must not release it.
    /// Once the terminal accepts the wrapper command, only a fenced launch failure may
    /// release it. Detached callers also wait for provider startup, not its result.
    pub(in crate::native) fn fence_launch(&mut self) {
        self.retained = true;
    }

    // Releases the claim now and publishes `state` with `reason` in the same status write,
    // under the lifecycle lock and only while the claim file still holds this token. Returns
    // whether that write happened; a claim that another request already owns is left alone
    // together with the status it published. Dropping the claim later does nothing more.
    pub(in crate::native) fn release_now_with_reason(
        &mut self,
        state: SessionState,
        reason: String,
    ) -> Result<bool> {
        if self.retained {
            return Ok(false);
        }
        self.retained = true;
        rollback_turn_claim_token_with_error(&self.path, &self.token, state, Some(reason))
    }

    pub(in crate::native) fn retain(mut self) {
        self.retained = true;
    }

    /// The event of this Claim's own request when that request's published Result released
    /// the Claim, read under the lifecycle lock taken before `deadline`: the claim file no
    /// longer holds this token, no close tombstone exists, the receipt stored for this token
    /// is the one this Claim holds, `events/` is a real directory, the receipt's event is
    /// recorded, readable and not a monitor's failure about itself, and a completion journal
    /// naming that event matches it byte for byte. The lock is released before this returns.
    /// A lock not taken before `deadline`, or a record that cannot be read, answers `None`.
    pub(in crate::native) fn own_published_event(&self, deadline: Instant) -> Option<String> {
        let store = Store::open_unchecked(self.path.parent()?);
        let _lock = lock_before(&store, deadline).ok()??;
        #[cfg(test)]
        EVIDENCE_HOOK.with_borrow_mut(|hook| hook.take().map(|hook| hook(&store)));
        own_published_event(&store, &self.token, &self.receipt).unwrap_or(None)
    }

    /// Uncertain settlement within the request's deadline: the status write (`status.error`,
    /// token-fenced as in `settle_delivery`) waits for the lifecycle lock until `deadline`, and
    /// after it tries the lock once, so a holder cannot keep the caller past its deadline. The
    /// Claim is kept either way.
    fn settle_uncertain(&self, error: &anyhow::Error, deadline: Instant) -> Result<()> {
        let directory = self
            .path
            .parent()
            .context("turn claim has no session directory")?;
        let store = Store::open_unchecked(directory);
        let lock = match lock_before(&store, deadline)? {
            Some(lock) => Some(lock),
            None => store.try_lock()?,
        };
        let Some(_lock) = lock else {
            return Ok(());
        };
        let error = terminal_safe_text(&format!("{error:#}"), true);
        update_status_for_turn_locked(directory, &self.token, SessionState::Working, Some(error))?;
        Ok(())
    }
}

// A deadline no test reaches.
#[cfg(test)]
pub(in crate::native) fn far_deadline() -> Instant {
    Instant::now() + Duration::from_secs(600)
}

// Test builds only: runs once while `own_published_event` holds the lifecycle lock.
#[cfg(test)]
pub(in crate::native) type EvidenceHook = Option<Box<dyn FnOnce(&Store)>>;
#[cfg(test)]
thread_local! {
    pub(in crate::native) static EVIDENCE_HOOK: std::cell::RefCell<EvidenceHook> =
        const { std::cell::RefCell::new(None) };
}

// Test builds only: runs the follow-up's `Claimed` status publication (the write and, when
// it fails, its undoing) in place of the plain call, so a test can fail its steps.
#[cfg(test)]
pub(in crate::native) type ClaimedWriteHook =
    Option<Box<dyn FnOnce(&dyn Fn() -> Result<()>) -> Result<()>>>;
#[cfg(test)]
thread_local! {
    pub(in crate::native) static CLAIMED_WRITE_HOOK: std::cell::RefCell<ClaimedWriteHook> =
        const { std::cell::RefCell::new(None) };
}

// The lifecycle lock, polled while the deadline has not passed; `None` when it was not taken
// before `deadline`. The deadline is read before each attempt and once the lock is held.
fn lock_before(store: &Store, deadline: Instant) -> Result<Option<session::TurnClaimLock>> {
    while Instant::now() < deadline {
        if let Some(lock) = store.try_lock()? {
            return Ok((Instant::now() < deadline).then_some(lock));
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        thread::sleep(remaining.min(Duration::from_millis(5)));
    }
    Ok(None)
}

fn own_published_event(
    reader: &Reader,
    token: &str,
    held: &requests::Receipt,
) -> Result<Option<String>> {
    let claim_matches_receipt = current_claim_token(reader)?.as_deref() == Some(token);
    if claim_matches_receipt || reader.closed_if_present()?.is_some() {
        return Ok(None);
    }
    let Some(receipt) = requests::for_claim(reader, token)?.filter(|stored| {
        stored.request_id == held.request_id && stored.event_file == held.event_file
    }) else {
        return Ok(None);
    };
    reader.require_events_directory()?;
    let pending = reader
        .record(CoreRecord::Completion)
        .bytes()?
        .map(|bytes| {
            super::record::journal(&bytes)
                .map_err(|error| error.context("invalid pending native turn completion"))
        })
        .transpose()?;
    let journaled = pending.filter(|pending| pending.event_file == receipt.event_file);
    let read = journaled
        .as_ref()
        .map(|pending| reader.journaled_event_state_within(pending, EVENT_READ_LIMIT))
        .transpose()?;
    let Ok(event) = reader.event_strict(&receipt.event_file) else {
        return Ok(None);
    };
    Ok(
        (event.provenance.as_deref() != Some(MONITOR_FAILURE_PROVENANCE)
            && event_published(journaled.is_some(), read.as_ref(), claim_matches_receipt))
        .then_some(receipt.event_file),
    )
}

/// The published event `name`, read as the wait reads a Result: `events/` must be a real
/// directory, and an event that carries an error is that error. A completion journal left
/// behind is converged first when the lifecycle lock can be taken before `deadline`; the event
/// is already published, so a lock that stays busy or a failed recovery does not withhold it.
pub(in crate::native) fn published_result(
    store: &Store,
    name: &str,
    deadline: Instant,
) -> Result<SessionEvent> {
    if let Ok(Some(_lock)) = lock_before(store, deadline) {
        let claim = store.record(CoreRecord::TurnClaim).path().to_owned();
        let _ = recover_pending_completion_locked(store.directory(), &claim);
    }
    let reader: &Reader = store;
    reader.require_events_directory()?;
    let event = reader.event_strict(name).map_err(anyhow::Error::msg)?;
    if let Some(error) = event.error.as_deref() {
        bail!("{error}");
    }
    Ok(event)
}

/// Settles a delivery refusal under the lifecycle lock the caller already holds: the
/// refusal becomes the receipt's failed event, journaled through the same durable
/// completion machinery as a provider result, and the claim is released with the status
/// rolled back to `state` carrying the refusal text. Returns whether this claim was still
/// the installed one.
///
/// Not `Report::fail`: that report rejects the `Claimed` and `AwaitingInitialInput`
/// states a refusal before `begin_delivery` settles from (preparation, budget and hold
/// failures), always publishes `Ready` where an initial refusal keeps `Failed`, releases
/// the claim itself and takes the lifecycle lock again. The order here is the one every
/// late-report protection relies on: a pending completion that outlived its sender is
/// recovered first and wins; a claim another turn now holds, or no claim, records nothing
/// and changes nothing; a close tombstone or closed status records nothing. Only then is
/// the refusal journaled, with `created_unix_ms`, and recovered to its event, status and
/// claim release in that order. A journal write that fails leaves the claim installed:
/// nothing falls through to a release.
fn settle_delivery_refusal_locked(
    directory: &Path,
    claim_path: &Path,
    claim_token: &str,
    state: SessionState,
    error: String,
) -> Result<bool> {
    // A completion journal may have outlived its sender. Publish it before deciding
    // whether this refusal still owns any state to settle.
    recover_pending_completion_locked(directory, claim_path)?;
    if read_claim_token(directory)?.as_deref() != Some(claim_token) {
        return Ok(false);
    }
    let store = Store::open_unchecked(directory);
    if store.closed_if_present()?.is_some() || store.status()?.state == SessionState::Closed {
        return Ok(false);
    }
    // The event names the session's provider as the monitor-failure event does; the
    // refusal itself carries no provider identity, so reopen keeps an older turn's.
    let provider = store.manifest()?.provider;
    let event = EventOutcome::Failure(error).into_event(
        Some(DELIVERY_NOT_SENT_PROVENANCE.to_owned()),
        provider,
        None,
        None,
        unix_ms(),
        Usage::default(),
    );
    commit_provider_completion_with_status_locked(
        directory,
        claim_path,
        claim_token,
        event,
        state,
    )?;
    Ok(true)
}

/// Compare-and-set status write on behalf of one turn: the status changes only while the
/// claim named by `claim_token` is still the installed claim, checked and written under
/// the turn-claim lifecycle lock. A writer whose turn has already been released or
/// replaced is rejected with `Ok(false)` and leaves the status generation untouched.
///
/// Every status writer that reports about a specific turn (delivery failures, delivery
/// uncertainty) goes through this helper; writers that report about the session as a
/// whole (process exit, monitor failure, close) use `update_status` under their own
/// guards.
fn update_status_for_turn(
    directory: &Path,
    claim_token: &str,
    state: SessionState,
    error: Option<String>,
) -> Result<bool> {
    let claim_path = Reader::open_unchecked(directory)
        .record(CoreRecord::TurnClaim)
        .path()
        .to_owned();
    let _lock = Store::open_unchecked((claim_path).with_file_name("")).lock()?;
    update_status_for_turn_locked(directory, claim_token, state, error)
}

fn update_status_for_turn_locked(
    directory: &Path,
    claim_token: &str,
    state: SessionState,
    error: Option<String>,
) -> Result<bool> {
    if read_claim_token(directory)?.as_deref() != Some(claim_token) {
        return Ok(false);
    }
    update_status(directory, state, None, error)?;
    Ok(true)
}

impl Drop for Claim {
    fn drop(&mut self) {
        if !self.retained {
            if let Some(state) = self.rollback_state.clone() {
                let _ = rollback_turn_claim_token(&self.path, &self.token, state);
            } else {
                let _ = release_claim_token(&self.path, &self.token);
            }
        }
    }
}

fn rollback_turn_claim_token(path: &Path, expected_token: &str, state: SessionState) -> Result<()> {
    rollback_turn_claim_token_with_error(path, expected_token, state, None).map(|_| ())
}

// Under the lifecycle lock: the claim is removed and the status is rolled back to `state`
// (carrying `error`) only while the claim file still holds `expected_token`. Returns
// whether that happened. The reliability branch introduces `update_status_for_turn` for
// claim-checked status writes; this helper is the equivalent for the rollback path.
//
// Merge reconciliation note: this must remain one lifecycle critical section that does the
// ownership check, the status publication, and the claim removal under a single hold of the
// lock. It is not a drop-in for `update_status_for_turn` followed by removal: that helper
// takes the same lock (calling it from inside this section would lock recursively), and
// calling the claim-checking helper after the removal would find no claim and report the
// write as not owned. Keep all three steps here, under the one lock.
fn rollback_turn_claim_token_with_error(
    path: &Path,
    expected_token: &str,
    state: SessionState,
    error: Option<String>,
) -> Result<bool> {
    let _lock = Store::open_unchecked((path).with_file_name("")).lock()?;
    rollback_turn_claim_token_with_error_locked(path, expected_token, state, error)
}

fn rollback_turn_claim_token_with_error_locked(
    path: &Path,
    expected_token: &str,
    state: SessionState,
    error: Option<String>,
) -> Result<bool> {
    let Some(current) = CoreRecordReader::at(path)
        .text()
        .context("failed to inspect native turn claim")?
    else {
        return Ok(false);
    };
    if current.trim() != expected_token {
        return Ok(false);
    }
    remove_turn_claim_locked(path)?;
    let directory = path
        .parent()
        .context("turn claim has no session directory")?;
    update_status(directory, state, None, error)?;
    Ok(true)
}

// The receipt records the pinned context sources the caller already resolved.
fn acquire_turn_claim_with_context(
    directory: &Path,
    context_sources: &[requests::ContextSource],
) -> Result<Claim> {
    let path = Reader::open_unchecked(directory)
        .record(CoreRecord::TurnClaim)
        .path()
        .to_owned();
    let _lock = Store::open_unchecked((path).with_file_name("")).lock()?;
    create_turn_claim_locked(path, context_sources)
}

fn claim_ready_with_context(
    directory: &Path,
    session_id: &str,
    context_sources: &[requests::ContextSource],
) -> Result<(Claim, usize)> {
    claim_ready_with_callbacks(
        directory,
        session_id,
        || {},
        || Ok(()),
        || {},
        context_sources,
    )
}

fn claim_ready_with_callbacks<B, F, G>(
    directory: &Path,
    session_id: &str,
    before_claim: B,
    after_claim: F,
    before_publish: G,
    context_sources: &[requests::ContextSource],
) -> Result<(Claim, usize)>
where
    B: FnOnce(),
    F: FnOnce() -> Result<()>,
    G: FnOnce(),
{
    let path = Reader::open_unchecked(directory)
        .record(CoreRecord::TurnClaim)
        .path()
        .to_owned();
    session::hold::follow_up_admission(&Reader::open_unchecked(directory), session_id)?;
    before_claim();
    let mut claim = {
        let _lock = Store::open_unchecked((path).with_file_name("")).lock()?;
        session::hold::follow_up_admission(&Reader::open_unchecked(directory), session_id)?;
        create_turn_claim_locked(path.clone(), context_sources)?
    };
    if let Err(error) = after_claim() {
        let _lock = Store::open_unchecked((path).with_file_name("")).lock()?;
        let _ = release_turn_claim_token_locked(&path, &claim.token);
        claim.retain();
        return Err(error);
    }
    let _lock = Store::open_unchecked((path).with_file_name("")).lock()?;
    let current = CoreRecordReader::at(&path)
        .required_text()
        .with_context(|| "native turn claim disappeared before it could start")?;
    if current.trim() != claim.token {
        bail!("native turn claim changed before it could start");
    }
    session::hold::follow_up_admission(&Reader::open_unchecked(directory), session_id)?;
    let baseline = Reader::open_unchecked(directory).events()?.len();
    before_publish();
    // A write can fail after its replacement made `Claimed` visible. `Ready` is then restored
    // before the claim is released; only a status that still reads `Claimed` after a failed
    // restore keeps the claim. Every other case releases it.
    let publish = || {
        let Err(error) = update_status(directory, SessionState::Claimed, None, None) else {
            return Ok(());
        };
        let reader = Reader::open_unchecked(directory);
        let mut failures = Vec::new();
        let keep = match reader.status() {
            Ok(status) if status.state == SessionState::Claimed => {
                match update_status(directory, SessionState::Ready, None, None) {
                    Ok(()) => false,
                    Err(restore) => {
                        failures.push(restore.context("failed to restore the ready state"));
                        match reader.status() {
                            Ok(status) => status.state == SessionState::Claimed,
                            Err(read) => {
                                failures.push(
                                    read.context(
                                        "failed to read the status after the Ready restore",
                                    ),
                                );
                                false
                            }
                        }
                    }
                }
            }
            Ok(_) => false,
            Err(read) => {
                failures.push(read.context("failed to read the status after the Claimed write"));
                false
            }
        };
        if !keep && let Err(release) = release_turn_claim_token_locked(&path, &claim.token) {
            failures.push(release);
        }
        if failures.is_empty() {
            return Err(error);
        }
        let failures: Vec<_> = failures
            .iter()
            .map(|failure| format!("{failure:#}"))
            .collect();
        Err(anyhow::anyhow!(
            "{error:#}; undoing the claim also failed: {}",
            failures.join("; ")
        ))
    };
    #[cfg(test)]
    let published = match CLAIMED_WRITE_HOOK.with_borrow_mut(Option::take) {
        Some(hook) => hook(&publish),
        None => publish(),
    };
    #[cfg(not(test))]
    let published = publish();
    if let Err(error) = published {
        claim.retain();
        return Err(error);
    }
    claim.rollback_state = Some(SessionState::Ready);
    claim.follow_up_session = Some(session_id.to_owned());
    Ok((claim, baseline))
}

fn create_turn_claim_locked(
    path: PathBuf,
    context_sources: &[requests::ContextSource],
) -> Result<Claim> {
    let store = Store::open_unchecked(path.with_file_name(""));
    let mut file = store.create_claim_file()?;
    // The new claim file is this request's: a failure before its receipt exists removes it
    // under the lock the caller holds, so no claim is left without a sender.
    let created = (|| -> Result<(String, requests::Receipt)> {
        let token = format!(
            "{}-{}-{}",
            std::process::id(),
            SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos(),
            TURN_CLAIM_SEQUENCE.fetch_add(1, Ordering::Relaxed)
        );
        store.write_claim_token(&mut file, &token)?;
        let directory = path
            .parent()
            .context("turn claim has no session directory")?;
        let receipt = requests::create(&Store::open_unchecked(directory), &token, context_sources)
            .context("failed to persist request receipt before dispatch")?;
        Ok((token, receipt))
    })();
    drop(file);
    let (token, receipt) = match created {
        Ok(created) => created,
        Err(error) => {
            return Err(match remove_turn_claim_locked(&path) {
                Ok(()) => error,
                Err(cleanup) => anyhow::anyhow!(
                    "{error:#}; removing the new turn claim also failed: {cleanup:#}"
                ),
            });
        }
    };
    Ok(Claim {
        path,
        token,
        receipt,
        retained: false,
        rollback_state: None,
        follow_up_session: None,
    })
}

fn release_claim_token(path: &Path, expected_token: &str) -> Result<()> {
    let _lock = Store::open_unchecked((path).with_file_name("")).lock()?;
    release_turn_claim_token_locked(path, expected_token)
}

fn release_turn_claim_token_locked(path: &Path, expected_token: &str) -> Result<()> {
    let Some(token) = CoreRecordReader::at(path)
        .text()
        .context("failed to inspect native turn claim")?
    else {
        return Ok(());
    };
    if token.trim() != expected_token {
        return Ok(());
    }
    retire_and_remove_claim_locked(path)
}

pub(super) fn remove_turn_claim_locked(path: &Path) -> Result<()> {
    retire_and_remove_claim_locked(path)
}

/// The one step through which every release of a Claim passes, under the lifecycle lock
/// the caller holds: an adapter that installed a component for the session retires the
/// records that would let it act for the Claim, and only then is the claim file removed. A
/// retirement that fails leaves the Claim installed and fails the caller's transition. A
/// stop between the two steps leaves the Claim installed and already retired; whichever
/// release follows retires again, which finds nothing, and removes it.
fn retire_and_remove_claim_locked(path: &Path) -> Result<()> {
    crate::native::provider::retire_claim(&Store::open_unchecked(path.with_file_name("")))
        .context("failed to retire the adapter records of the native turn claim")?;
    RecordStore::at(path)
        .remove()
        .context("failed to release native turn claim")
}

pub(in crate::native) fn valid_turn_claim_token(token: &str) -> bool {
    !token.is_empty()
        && token.len() <= 160
        && token
            .bytes()
            .all(|byte| byte.is_ascii_digit() || byte == b'-')
}

pub(in crate::native) fn recover_pending_completion(directory: &Path) -> Result<bool> {
    let claim_path = Reader::open_unchecked(directory)
        .record(CoreRecord::TurnClaim)
        .path()
        .to_owned();
    let _lock = Store::open_unchecked((claim_path).with_file_name("")).lock()?;
    recover_pending_completion_locked(directory, &claim_path)
}

/// Converges every partial lifecycle transition that a stopped process can leave behind,
/// under the turn-claim lifecycle lock. Returns whether any record changed.
///
/// Two transitions are journaled and therefore recoverable: a provider completion (journal
/// -> event -> status -> claim release -> journal removal) and an explicit or repair close
/// (tombstone -> status -> set aside an unverified event -> claim release -> journal
/// removal). The `closed.json` tombstone is the durable commit point of a close: once it
/// exists the session is closed even when the later cleanup steps never ran, so recovery
/// finishes those steps instead of publishing. Both sequences release the claim before they
/// remove the journal: while the claim is installed the journal is the only evidence that
/// the event at its path is the provider's committed result, so no interruption may leave
/// the claim without the journal. For the same reason both sequences sync `events/` before
/// they discard the journal of an event that already matches it: the completion that wrote
/// the event may have stopped between its rename and that sync.
pub(super) fn recover_pending_completion_locked(
    directory: &Path,
    claim_path: &Path,
) -> Result<bool> {
    recover_pending_completion_from_tombstone_locked(
        directory,
        claim_path,
        Reader::open_unchecked(directory).closed_if_present()?,
    )
}

pub(super) fn recover_pending_completion_from_tombstone_locked(
    directory: &Path,
    claim_path: &Path,
    tombstone: Option<SessionStatus>,
) -> Result<bool> {
    let completion_path = Reader::open_unchecked(directory)
        .record(CoreRecord::Completion)
        .path()
        .to_owned();
    if let Some(tombstone) = tombstone {
        return super::close::converge_interrupted(
            &Store::open_unchecked(directory),
            claim_path,
            &tombstone,
        );
    }
    let Some(bytes) = CoreRecordReader::at(&completion_path).bytes()? else {
        return Ok(false);
    };
    let pending = super::record::journal(&bytes)
        .map_err(|error| error.context("invalid pending native turn completion"))?;

    match CoreRecordReader::at(claim_path)
        .text()
        .context("failed to inspect pending completion turn claim")?
    {
        Some(current) if current.trim() == pending.claim_token => {
            write_completion_event(directory, &pending)?;
            update_status(
                directory,
                pending.status_state.clone(),
                None,
                pending.status_error.clone(),
            )?;
            release_turn_claim_token_locked(claim_path, &pending.claim_token)?;
            RecordStore::at(&completion_path).remove()?;
            Ok(true)
        }
        Some(_) => bail!("pending native completion belongs to a different turn claim"),
        None => {
            // The same byte-match predicate every other lifecycle path uses: a semantically
            // equal event stored in another encoding is not the journal's committed write.
            match journaled_event_state(directory, &pending)? {
                JournaledEventState::Committed => (),
                JournaledEventState::Absent => {
                    bail!("claim-free pending completion has no committed event")
                }
                JournaledEventState::Mismatched | JournaledEventState::Oversized(_) => {
                    bail!("claim-free pending completion event does not match its journal")
                }
            }
            let status: SessionStatus = Reader::open_unchecked(directory).status()?;
            if status.state != pending.status_state || status.error != pending.status_error {
                bail!("claim-free pending completion has no matching terminal status")
            }
            // The claim is released only after the event's directory was synced, but the
            // journal is the last evidence of the result, so its removal is preceded by
            // the same barrier regardless of which run released the claim.
            sync_committed_event_directory(directory)?;
            RecordStore::at(&completion_path).remove()?;
            Ok(true)
        }
    }
}

/// How the file at a journal's event path relates to the journal.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(in crate::native) enum JournaledEventState {
    /// No event file exists at the journal's event path: nothing was published.
    Absent,
    /// The event file holds exactly the bytes the journal would write, so it is the
    /// provider result under its receipt's immutable event name. Byte equality alone does
    /// not make it durable: the completion that wrote it may have stopped between the
    /// rename and the sync of `events/`, so every lifecycle path syncs `events/` before it
    /// discards the journal of a committed event (`sync_committed_event_directory`).
    Committed,
    /// A different record occupies the journal's event path.
    Mismatched,
    /// The file at the journal's event path is larger than the caller's read limit (its
    /// size in bytes), so it was not compared and is never treated as published.
    Oversized(u64),
}

/// The publication predicate's verdict together with what it cost: the bytes it read, and
/// the stored text when they are the journal's, so a budgeted caller can charge the read
/// once and search the record without reading it again.
pub(in crate::native) struct JournaledEventRead {
    pub(in crate::native) state: JournaledEventState,
    pub(in crate::native) bytes_read: u64,
    pub(in crate::native) committed_text: Option<String>,
}

/// Compare bytes already read by a bounded reader. Timeline supplies its retained
/// read here; publication readers supply their single bounded file read.
pub(in crate::native) fn journaled_event_state_of(
    pending: &PendingTurnCompletion,
    bytes: &[u8],
    limit: u64,
) -> Result<JournaledEventState> {
    if bytes.len() as u64 > limit {
        return Ok(JournaledEventState::Oversized(bytes.len() as u64));
    }
    Ok(if bytes == serde_json::to_vec_pretty(&pending.event)? {
        JournaledEventState::Committed
    } else {
        JournaledEventState::Mismatched
    })
}

/// The single byte-match predicate: a journaled event is committed exactly when its file
/// holds the bytes the journal would write. Every lifecycle path (completion recovery,
/// claim-free recovery, close, interrupted close) and every read-only query decide
/// publication with this comparison.
pub(in crate::native) fn journaled_event_state(
    directory: &Path,
    pending: &PendingTurnCompletion,
) -> Result<JournaledEventState> {
    Ok(Reader::open_unchecked(directory)
        .journaled_event_state_within(pending, EVENT_READ_LIMIT)?
        .state)
}

pub(in crate::native) fn validate_pending_completion(
    pending: &PendingTurnCompletion,
) -> Result<()> {
    if pending.event.cancelled
        && (pending.event.error.is_none() || !pending.event.message.is_empty())
    {
        bail!("cancelled completion requires an error and no successful body");
    }
    if pending.event.created_unix_ms.is_none() {
        bail!("pending native completion event is missing created_unix_ms")
    }
    if pending.schema != 1
        || !valid_turn_claim_token(&pending.claim_token)
        || !matches!(
            pending.status_state,
            SessionState::Ready | SessionState::Failed
        )
    {
        bail!("invalid pending native completion identity")
    }
    if !Reader::valid_event_file_name(&pending.event_file) {
        bail!("invalid pending native completion event file")
    }
    if pending.event.error != pending.status_error {
        bail!("pending native completion status does not match its event")
    }
    Ok(())
}

fn write_completion_event(directory: &Path, pending: &PendingTurnCompletion) -> Result<()> {
    validate_pending_completion(pending)?;
    match journaled_event_state(directory, pending)? {
        // The completion that wrote this event may have stopped between its rename and
        // the sync of `events/`; the journal is discarded once this returns, so the
        // entry is made durable here.
        JournaledEventState::Committed => sync_committed_event_directory(directory),
        JournaledEventState::Mismatched => {
            bail!("pending native completion event file contains different data")
        }
        JournaledEventState::Oversized(size) => {
            bail!(
                "pending native completion event file is {size} bytes, over the {EVENT_READ_LIMIT} byte read limit"
            )
        }
        JournaledEventState::Absent => {
            // The same size policy the journal was created under, re-checked for a
            // journal an earlier version wrote: an event the predicate could never compare
            // is not written, so the absent and present orders settle the same way.
            let size = serde_json::to_vec_pretty(&pending.event)?.len() as u64;
            if size > EVENT_READ_LIMIT {
                bail!(
                    "pending native completion event is {size} bytes, over the {EVENT_READ_LIMIT} byte read limit"
                )
            }
            RecordStore::at(
                &Reader::open_unchecked(directory)
                    .record(CoreRecord::Events)
                    .path()
                    .to_owned()
                    .join(&pending.event_file),
            )
            .write_json(&pending.event)
        }
    }
}

#[cfg(any(target_os = "macos", target_os = "linux", windows))]
// An attached `ask` or `tell` stops waiting once the recorded owner is verified gone, on every
// OS: Repair leaves a terminal that outlives its owner for an explicit close, so a closed
// session can no longer be the only sign of the owner's death.
fn running_wait_owner(directory: &Path) -> Result<()> {
    running_wait_owner_with(directory, attest_owner)
}

#[cfg(any(target_os = "macos", target_os = "linux", windows))]
pub(in crate::native) fn running_wait_owner_with(
    directory: &Path,
    observe: impl FnOnce(&NativeSessionOwner) -> OwnerAttestation,
) -> Result<()> {
    // The running wait attests the recorded process whatever Session the record names.
    let owner = match super::owner::observe(&Reader::open_unchecked(directory)) {
        super::owner::OwnerRecord::Absent => None,
        super::owner::OwnerRecord::Unreadable(error) => return Err(error),
        super::owner::OwnerRecord::Malformed { error, .. } => {
            return Err(anyhow::Error::new(error).context("invalid native-session owner record"));
        }
        super::owner::OwnerRecord::Recorded(recorded) => Some(recorded.owner),
    };
    if let Some(owner) = owner {
        match observe(&owner).process {
            ProcessObservation::Gone(Gone::Exited) => bail!(
                "native session process {} is no longer running; terminal cleanup remains unverified",
                owner.pid
            ),
            ProcessObservation::Gone(Gone::Reused(reason)) => {
                bail!("native session process {} was reused; {reason}", owner.pid)
            }
            ProcessObservation::Live(_) | ProcessObservation::Unknown(_) => {}
        }
    }
    Ok(())
}

pub(in crate::native) fn wait_for_status(
    directory: &Path,
    expected_state: SessionState,
    deadline: Instant,
    requested: Duration,
) -> Result<SessionStatus> {
    loop {
        Store::open_unchecked(directory).converge_until(deadline)?;
        if let Ok(status) = Reader::open_unchecked(directory).status() {
            if status.state.ended() {
                let reason = status
                    .error
                    .unwrap_or_else(|| format!("session entered state {}", status.state));
                bail!("{reason}");
            }
            #[cfg(any(target_os = "macos", target_os = "linux", windows))]
            running_wait_owner(directory)?;
            if status.state == expected_state {
                return Ok(status);
            }
        }
        let remaining = deadline
            .checked_duration_since(Instant::now())
            .filter(|remaining| !remaining.is_zero())
            .with_context(|| {
                TimedOut::new(format!(
                    "timed out after {} seconds waiting for session state {expected_state}",
                    requested.as_secs()
                ))
            })?;
        thread::sleep(remaining.min(Duration::from_millis(50)));
    }
}

/// What an attached wait holds of its request: the event the Claim's receipt named when the
/// Claim was created, and the provider's correlation of the delivered turn, if any.
pub(in crate::native) struct HeldRequest<'a> {
    pub(in crate::native) event_file: &'a str,
    pub(in crate::native) turn_id: Option<&'a str>,
}

impl HeldRequest<'_> {
    /// The answer of one round, read without the lifecycle lock. `events/` must be a real
    /// directory or absent. Once the Claim (`token`) is released: the named event, of the held
    /// turn when there is a correlation. Without it, an ended session is left to its status
    /// and a Claim another request now holds to the rounds that follow; otherwise the result
    /// cannot be identified.
    fn result(&self, reader: &Reader, session: &str, token: &str) -> Result<Option<SessionEvent>> {
        let events = reader.events_directory_state()?;
        if wait_claim_token(reader)?.is_some_and(|current| current == token) {
            return Ok(None);
        }
        let record = reader.event(self.event_file);
        let event = if events == super::EventsDirectory::Present && record.present()? {
            Some(record.json_with(super::record::event)?)
        } else {
            None
        };
        if let Some(event) = event.filter(|event| {
            self.turn_id
                .is_none_or(|expected| event.turn_id.as_deref() == Some(expected))
        }) {
            return Ok(Some(event));
        }
        if reader.status().is_ok_and(|status| status.state.ended())
            || wait_claim_token(reader)?.is_some()
        {
            return Ok(None);
        }
        bail!(
            "the request's result cannot be identified: its event {} is not recorded for this turn; use `{} result {session} --latest` to read the session's results",
            self.event_file,
            agent_bridge::PUBLIC_COMMAND
        )
    }
}

/// The current Claim token as the attached wait reads it: a Claim released between the check
/// of its file and its read is absent, as is one already gone.
fn wait_claim_token(reader: &Reader) -> Result<Option<String>> {
    let released = |error: &anyhow::Error| {
        error.chain().any(|cause| {
            cause
                .downcast_ref::<std::io::Error>()
                .is_some_and(|error| error.kind() == std::io::ErrorKind::NotFound)
        })
    };
    match reader.record(CoreRecord::TurnClaim).text() {
        Ok(token) => Ok(token.map(|token| token.trim().to_owned())),
        Err(error) if released(&error) => Ok(None),
        Err(error) => Err(error.context("failed to inspect native turn claim")),
    }
}

#[allow(clippy::too_many_arguments)]
fn wait_for_event_for_turn_until(
    directory: &Path,
    baseline: usize,
    held: Option<(&HeldRequest<'_>, &str)>,
    expected_turn_id: Option<&str>,
    expected_claim_token: Option<&str>,
    deadline: Instant,
    requested: Duration,
    early_end: &mut dyn FnMut() -> Option<anyhow::Error>,
) -> Result<SessionEvent> {
    loop {
        // A lock held past the deadline leaves this round to the records as they are, and a
        // completion journal it left unconverged withholds any answer in this round.
        let converged = Store::open_unchecked(directory).converge_for_wait(deadline)?;
        let reader = Reader::open_unchecked(directory);
        let journaled = !converged && reader.record(CoreRecord::Completion).present()?;
        let event = match held {
            _ if journaled => None,
            // The release comes after the event; its address is the held request's.
            Some((held, session)) => {
                held.result(&reader, session, expected_claim_token.unwrap_or_default())?
            }
            None => unheld_result(&reader, baseline, expected_turn_id, expected_claim_token)?,
        };
        if let Some(event) = event {
            if let Some(error) = event.error.as_deref() {
                bail!("{error}");
            }
            return Ok(event);
        }
        if let Ok(status) = Reader::open_unchecked(directory).status()
            && status.state.ended()
        {
            let reason = status
                .error
                .unwrap_or_else(|| format!("session entered state {}", status.state));
            bail!("{reason}");
        }
        #[cfg(any(target_os = "macos", target_os = "linux", windows))]
        running_wait_owner(directory)?;
        // After the result and the session's end were looked for in this round.
        if let Some(error) = early_end() {
            return Err(error);
        }
        let remaining = deadline
            .checked_duration_since(Instant::now())
            .filter(|remaining| !remaining.is_zero())
            .with_context(|| {
                TimedOut::new(format!("timed out after {} seconds", requested.as_secs()))
            })?;
        thread::sleep(remaining.min(Duration::from_millis(200)));
    }
}

// The first event past `baseline` (of the expected turn), once published.
fn unheld_result(
    reader: &Reader,
    baseline: usize,
    expected_turn_id: Option<&str>,
    expected_claim_token: Option<&str>,
) -> Result<Option<SessionEvent>> {
    let paths = reader.events()?;
    if paths.len() <= baseline {
        return Ok(None);
    }
    let candidates = &paths[baseline..];
    let event = if let Some(expected_turn_id) = expected_turn_id {
        let mut matched = None;
        for path in candidates {
            let event: SessionEvent = CoreRecordReader::at(path).json_with(super::record::event)?;
            if event.turn_id.as_deref() == Some(expected_turn_id) {
                matched = Some(event);
                break;
            }
        }
        matched
    } else {
        Some(
            CoreRecordReader::at(candidates.first().context("event path disappeared")?)
                .json_with(super::record::event)?,
        )
    };
    Ok(match event {
        Some(event) if published(reader, expected_claim_token)? => Some(event),
        _ => None,
    })
}

/// Whether the Claim that `expected_claim_token` names is released. The attached wait decides
/// this in `HeldRequest::result`, and read-only queries use `event_published` on their snapshot.
pub(in crate::native) fn published(
    reader: &Reader,
    expected_claim_token: Option<&str>,
) -> Result<bool> {
    if let Some(expected_token) = expected_claim_token {
        return Ok(reader
            .record(CoreRecord::TurnClaim)
            .text()
            .context("failed to inspect native turn claim")?
            .is_none_or(|current_token| current_token.trim() != expected_token));
    }
    Ok(reader
        .status()
        .is_ok_and(|status| status.state == SessionState::Ready))
}

/// Acquire the initial turn, binding its receipt before dispatch.
pub(in crate::native) fn claim(
    store: &Store,
    context: &[requests::ContextSource],
) -> Result<Claim> {
    acquire_turn_claim_with_context(store.directory(), context)
}

/// Acquire a follow-up and its event baseline under the existing lifecycle protocol.
pub(in crate::native) fn claim_ready(
    store: &Store,
    session_id: &str,
    context: &[requests::ContextSource],
) -> Result<(Claim, usize)> {
    claim_ready_with_context(store.directory(), session_id, context)
}

pub(in crate::native) fn current_claim_token(reader: &Reader) -> Result<Option<String>> {
    read_claim_token(reader.directory())
}

impl Claim {
    pub(in crate::native) fn token(&self) -> &str {
        &self.token
    }
    pub(in crate::native) fn receipt(&self) -> &requests::Receipt {
        &self.receipt
    }
}

/// An adapter's completion handle. Provider identity is explicit: constructing a report
/// must not introduce a manifest read into a provider-verified completion path.
pub(in crate::native) struct Report<'a> {
    store: &'a Store,
    provider: FirstPartyCli,
    claim_token: Option<&'a str>,
    initial: bool,
    provenance: Option<&'a str>,
    usage: Usage,
}

/// What a report records about the provider's own usage: the usage, or the bounded reason
/// there is none. Both absent means the provider's signal carries no usage at all.
#[derive(Clone, Debug, Default)]
struct Usage {
    usage: Option<ProviderUsage>,
    usage_error: Option<String>,
}

impl<'a> Report<'a> {
    pub(in crate::native) fn for_claim(
        store: &'a Store,
        provider: FirstPartyCli,
        claim_token: Option<&'a str>,
    ) -> Self {
        Self {
            store,
            provider,
            claim_token,
            initial: false,
            provenance: None,
            usage: Usage::default(),
        }
    }

    /// Selects the adapter's completion signal; stale reports cannot change the winner.
    pub(in crate::native) fn with_provenance(mut self, provenance: Option<&'a str>) -> Self {
        self.provenance = provenance;
        self
    }

    /// Attaches the usage the provider reported for this turn, or the bounded reason it
    /// could not be recorded. Usage never changes which outcome `complete`, `fail` and
    /// `cancelled` record; a caller whose signal carries no usage leaves both absent.
    pub(in crate::native) fn with_usage(
        mut self,
        usage: Option<ProviderUsage>,
        usage_error: Option<String>,
    ) -> Self {
        self.usage = Usage { usage, usage_error };
        self
    }

    /// Claude's uncorrelated initial hooks are accepted only before its first event.
    pub(in crate::native) fn initial(store: &'a Store, provider: FirstPartyCli) -> Self {
        Self {
            store,
            provider,
            claim_token: None,
            initial: true,
            provenance: None,
            usage: Usage::default(),
        }
    }

    pub(in crate::native) fn monitor_failure(
        store: &Store,
        provider: FirstPartyCli,
        error: &str,
    ) -> Result<()> {
        record_monitor_failure(store.directory(), provider, error)
    }

    pub(in crate::native) fn complete(
        &self,
        message: &str,
        provider_session_id: Option<String>,
        turn_id: Option<String>,
    ) -> Result<()> {
        self.admit(provider_session_id, turn_id, |_| {
            (
                EventOutcome::Success(message.to_owned()),
                self.usage.clone(),
            )
        })
    }

    pub(in crate::native) fn fail(
        &self,
        error: &str,
        provider_session_id: Option<String>,
        turn_id: Option<String>,
    ) -> Result<()> {
        self.failure(error, provider_session_id, turn_id, false)
    }
    pub(in crate::native) fn cancelled(
        &self,
        detail: &str,
        provider_session_id: Option<String>,
        turn_id: Option<String>,
    ) -> Result<()> {
        self.failure(detail, provider_session_id, turn_id, true)
    }

    fn failure(
        &self,
        error: &str,
        provider_session_id: Option<String>,
        turn_id: Option<String>,
        cancellation: bool,
    ) -> Result<()> {
        self.admit(provider_session_id, turn_id, |claim_token| {
            let cancelled = cancellation
                && session::cancel::read(self.store)
                    .ok()
                    .flatten()
                    .is_some_and(|record| record.claim_token == claim_token);
            let error = if cancelled {
                format!("cancelled: {error}")
            } else {
                error.to_owned()
            };
            let error = terminal_safe_text(&error, true);
            let outcome = if cancelled {
                EventOutcome::ConfirmedCancelled(error)
            } else {
                EventOutcome::Failure(error)
            };
            (outcome, self.usage.clone())
        })
    }

    /// The admission step every outcome passes through. Resolves the expected Claim token
    /// (none means nothing to record) and, under the lifecycle lock held until the commit
    /// returns: recovers a pending completion, applies the initial-report gate, then Claim
    /// currency and the duplicate provider-turn scan. Only an admitted report calls `decide`,
    /// with the admitted token, and its outcome is committed against that Claim.
    fn admit(
        &self,
        provider_session_id: Option<String>,
        turn_id: Option<String>,
        decide: impl FnOnce(&str) -> (EventOutcome, Usage),
    ) -> Result<()> {
        let directory = self.store.directory();
        let expected_claim_token = match self.claim_token {
            Some(token) => token.to_owned(),
            None => match read_claim_token(directory)? {
                Some(token) => token,
                None => return Ok(()),
            },
        };
        let claim_path = Reader::open_unchecked(directory)
            .record(CoreRecord::TurnClaim)
            .path()
            .to_owned();
        let _claim_lock = Store::open_unchecked((claim_path).with_file_name("")).lock()?;
        recover_pending_completion_locked(directory, &claim_path)?;
        if self.initial && provider_has_completed_turn(directory, self.provider)? {
            return Ok(());
        }
        if !provider_completion_is_current(
            directory,
            self.provider,
            provider_session_id.as_deref(),
            turn_id.as_deref(),
            &expected_claim_token,
        )? {
            return Ok(());
        }
        let (outcome, usage) = decide(&expected_claim_token);
        let event = outcome.into_event(
            self.provenance.map(str::to_owned),
            self.provider.as_str().to_owned(),
            provider_session_id,
            turn_id,
            unix_ms(),
            usage,
        );
        commit_completion_locked(directory, &claim_path, &expected_claim_token, event)
    }
}

#[cfg(test)]
mod tests;

/// Makes a committed event's directory entry durable before the journal that proves the
/// event is the provider's result can be discarded. A completion that stopped between the
/// event's rename and the sync of `events/` leaves the entry unsynced while the journal
/// still exists; every lifecycle path that discards the journal of a committed event
/// (completion recovery, claim-free recovery, close, interrupted close) syncs `events/`
/// first, so a later crash cannot lose the event together with its evidence. The sync is
/// idempotent when the completion already made the entry durable, and it is a fault
/// boundary like every other sync that follows a rename.
pub(in crate::native) fn sync_committed_event_directory(directory: &Path) -> Result<()> {
    Store::open_unchecked(directory).sync_committed_event_directory()
}

/// Publication over records already read by a query. In particular, a journal can
/// establish publication before its claim is released. Do not replace this with the
/// command wait's claim-release barrier, or re-read records from a retained snapshot.
pub(in crate::native) fn event_published(
    journaled: bool,
    pending_event: Option<&JournaledEventRead>,
    claim_matches_receipt: bool,
) -> bool {
    if journaled {
        return pending_event.is_some_and(|read| read.state == JournaledEventState::Committed);
    }
    !claim_matches_receipt
}

#[cfg(all(test, target_os = "macos"))]
pub(in crate::native) fn require_running_wait_owner(directory: &Path) -> Result<()> {
    running_wait_owner(directory)
}

/// Wait for a delivered turn, converging its journal before observing its result; also end
/// with the error `early_end` returns, asked once a round after neither a result nor the
/// session's end was found.
#[cfg(test)]
pub(in crate::native) fn wait(
    store: &Store,
    baseline: usize,
    expected_turn_id: Option<&str>,
    expected_claim_token: Option<&str>,
    deadline: Instant,
    requested: Duration,
    early_end: &mut dyn FnMut() -> Option<anyhow::Error>,
) -> Result<SessionEvent> {
    wait_for_event_for_turn_until(
        store.directory(),
        baseline,
        None,
        expected_turn_id,
        expected_claim_token,
        deadline,
        requested,
        early_end,
    )
}

/// The wait for the request `held` of `session`: once its Claim (`claim_token`) is released,
/// the answer is that request's named event and never another.
pub(in crate::native) fn wait_for_request(
    store: &Store,
    session: &str,
    held: &HeldRequest<'_>,
    claim_token: &str,
    deadline: Instant,
    requested: Duration,
    early_end: &mut dyn FnMut() -> Option<anyhow::Error>,
) -> Result<SessionEvent> {
    wait_for_event_for_turn_until(
        store.directory(),
        0,
        Some((held, session)),
        held.turn_id,
        Some(claim_token),
        deadline,
        requested,
        early_end,
    )
}

#[cfg(test)]
#[test]
fn round_two_begin_delivery_keeps_the_lock_through_working_publication() {
    let fixture = crate::native::delivery::test_support::Fixture::new();
    let mut claim = fixture.claim(false);
    claim
        .begin_delivery_with(|store| {
            assert!(
                store.try_lock()?.is_none(),
                "begin delivery released the lifecycle lock"
            );
            update_status(store.directory(), SessionState::Working, None, None)
        })
        .unwrap();
    assert_eq!(fixture.store.status().unwrap().state, SessionState::Working);
}

#[cfg(test)]
#[test]
fn round_two_begin_delivery_rejects_closed_status_before_publication() {
    let fixture = crate::native::delivery::test_support::Fixture::new();
    let mut claim = fixture.claim(false);
    let mut status = fixture.store.status().unwrap();
    status.state = SessionState::Closed;
    fixture
        .store
        .record(CoreRecord::Status)
        .write_json(&status)
        .unwrap();
    assert!(fixture.store.closed_if_present().unwrap().is_none());
    let error = claim
        .begin_delivery_with(|_| panic!("closed status reached the publication effect"))
        .unwrap_err();
    assert_eq!(error.to_string(), "delivery refused: the session is closed");
}
