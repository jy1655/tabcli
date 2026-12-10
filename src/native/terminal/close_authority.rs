//! Close authority: one decision over one observation seam, dispatched to the actions.
//!
//! The decision consults nothing but `CloseObservation`: the Owner record as the close
//! transaction read it after claiming the handle, the session's other Records (read when the
//! decision asks, in the order it asks), and the OS and surface observations. It judges the
//! Owner record once (`close_owner`) and keeps a decided attestation of its process for the
//! rest of the decision; an undecided one is asked again.
//! `Production` is the adapter that reads the session directory and observes the system;
//! tests use the in-memory adapter in `test_support`. The actions stay in `ownership`
//! (Terminal.app owner teardown) and the platform adapters (surface close).
use super as terminal;
#[cfg(any(target_os = "macos", target_os = "linux"))]
use super::CloseOutcome;
use super::TerminalSession;
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
use super::ownership::NativeSessionOwner;
use super::ownership::verify_terminal_surface_ownership_with_timeout;
#[cfg(any(target_os = "macos", target_os = "linux"))]
use super::ownership::{
    owner_group_gone, teardown_absent_owner_with, terminate_owned_foreground_group_until,
};
#[cfg(any(target_os = "macos", target_os = "linux"))]
use super::posix::OwnedSurfaceClose;
#[cfg(any(target_os = "macos", target_os = "linux"))]
use super::posix_ownership::verified_posix_terminal_owner;
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
use crate::native::process_identity::ProcessObservation;
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
use crate::native::session::SessionStatus;
use crate::native::session::close::budget::close_remaining;
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
use crate::native::session::owner::{OwnerAttestation, attest_owner};
#[cfg(any(target_os = "macos", target_os = "linux"))]
use crate::native::session::{self, Store};
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
use crate::native::session::{Reader, SessionState, launch};
#[cfg(any(target_os = "macos", target_os = "linux"))]
use agent_bridge::process_is_alive;
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
use anyhow::Context;
use anyhow::{Result, bail};
use std::{path::Path, time::Instant};

#[cfg(any(target_os = "macos", target_os = "linux", windows))]
mod close_owner;
pub(in crate::native) mod owner_exit;
#[cfg(test)]
pub(in crate::native) mod test_support;
#[cfg(any(windows, all(test, any(target_os = "macos", target_os = "linux"))))]
pub(in crate::native::terminal) mod windows_herdr;

#[derive(Debug, Eq, PartialEq)]
pub(in crate::native) enum TerminalCloseAuthority {
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    LiveOwner,
    #[cfg(windows)]
    WindowsHerdrTeardown(Box<NativeSessionOwner>),
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    OwnerTeardown,
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    TeardownComplete(String),
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    SurfaceOnly,
    /// The kind's core keeps its terminals and no live owner of this session holds the
    /// surface to close with. This is evidence, not a decision: the adapter's one granting
    /// function decides what may be sent from it and from its own observation of the terminal.
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    CreatedSurface(CreationEvidence),
    #[cfg(windows)]
    AbsentConsoleWithGoneOwner(u32),
    Absent,
}

#[cfg_attr(
    not(any(target_os = "macos", target_os = "linux", windows)),
    allow(unused_imports)
)]
pub(in crate::native) use owner_exit::CreationEvidence;

/// The Owner record as `CloseObservation::read_owner` hands it over: one read under the
/// record's read policy, with the error that reports each way of finding no recorded owner.
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
#[derive(Debug)]
pub(in crate::native) enum OwnerReading {
    /// No record: `failed to read {path}`, with the platform's report of the absence.
    Absent(anyhow::Error),
    /// The bytes are not an Owner record: `invalid JSON in {path}`, with the decoder's report.
    Malformed(anyhow::Error),
    /// The read policy refused the record, or its I/O failed.
    Unreadable(anyhow::Error),
    Recorded(Box<NativeSessionOwner>),
}

#[cfg(any(target_os = "macos", target_os = "linux", windows))]
impl From<crate::native::session::owner::Reading> for OwnerReading {
    fn from(reading: crate::native::session::owner::Reading) -> Self {
        use crate::native::session::owner::Unrecorded;
        match reading.recorded() {
            Ok(recorded) => Self::Recorded(Box::new(recorded.owner)),
            Err((Unrecorded::Absent, error)) => Self::Absent(error),
            Err((Unrecorded::Malformed, error)) => Self::Malformed(error),
            Err((Unrecorded::Unreadable, error)) => Self::Unreadable(error),
        }
    }
}

/// Why a close runs. Only `close-session --explicit` (and the sessions it lists with
/// `--with-started-from`) may act on a gone owner's terminal by its creation record or end a live
/// attested owner whose surface is proven absent; a close that cleans up after another command
/// keeps the earlier authorities only.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(in crate::native) enum CloseCause {
    Explicit,
    Cleanup,
}

// Everything the decision consults. `read_owner` hands over the Owner record the close
// transaction read; the other Record accessors read when they are called, so the decision's
// call order is their read order. The observations are the distinct OS and surface proofs that
// the production adapter keeps apart.
pub(in crate::native) trait CloseObservation {
    /// Why the close runs, as its caller states it.
    #[cfg_attr(
        not(any(target_os = "macos", target_os = "linux", windows)),
        allow(dead_code)
    )]
    fn cause(&self) -> CloseCause {
        CloseCause::Explicit
    }
    /// Some only for a kind declaring BridgeCreatedHost: this observation proves the
    /// whole recorded host incarnation, independent of owner or intent. Unknown refuses.
    /// It never treats a missing endpoint or pane as an absent host.
    #[cfg_attr(
        not(any(target_os = "macos", target_os = "linux", windows)),
        allow(dead_code)
    )]
    fn created_host_incarnation(
        &self,
    ) -> Result<Option<crate::native::process_identity::ProcessObservation>> {
        Ok(None)
    }
    /// The saved teardown intent, validated against `current`, the recorded owner, which it
    /// asks only for a kind whose core does not keep its terminals.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    fn teardown_intent(
        &self,
        current: &dyn Fn() -> Result<NativeSessionOwner>,
    ) -> Result<Option<session::close::TerminalTeardownIntent>>;
    /// The Owner record as the close transaction read it after claiming the handle.
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    fn read_owner(&self) -> OwnerReading;
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    fn launch(&self) -> Result<Option<launch::Record>>;
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    fn status(&self) -> Result<SessionStatus>;
    /// Whether the close intent of a close that ended its owner names `current`, the recorded
    /// owner (an unreadable record is its read's error), with this exact handle.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    fn close_intent_names(&self, current: Result<Option<&NativeSessionOwner>>) -> Result<bool>;
    fn surface_present(&self) -> Result<bool>;
    fn ownership_proof(&self) -> Result<()>;
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    fn observe_owner_record(&self, owner: &NativeSessionOwner) -> OwnerAttestation;
    #[cfg(windows)]
    fn console_owner(&self, owner: &NativeSessionOwner) -> ProcessObservation;
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    fn pid_alive(&self, pid: u32) -> bool;
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    fn attest_owner(&self) -> Result<()>;
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    fn group_gone(&self, group: u32) -> Result<bool>;
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    fn evidence(&self) -> &dyn terminal::close_evidence::CloseEvidence;
}

// The production adapter: the session directory, read at each call, and the system. It holds
// only the Owner record the close transaction read after claiming the handle, and takes no
// lock; the closer constructs it after the handle claim.
pub(in crate::native) struct Production<'a> {
    directory: &'a Path,
    expected_session_id: &'a str,
    session: &'a TerminalSession,
    deadline: Instant,
    cause: CloseCause,
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    owner: std::cell::RefCell<Option<OwnerReading>>,
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    posix_adapters: &'a dyn terminal::posix::Adapters,
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    observe_owner: &'a dyn Fn(&NativeSessionOwner) -> OwnerAttestation,
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    pid_is_alive: &'a dyn Fn(u32) -> bool,
    #[cfg(all(test, any(target_os = "macos", target_os = "linux")))]
    scripted_dead_owner: bool,
}

impl<'a> Production<'a> {
    pub(in crate::native) fn new(
        directory: &'a Path,
        expected_session_id: &'a str,
        session: &'a TerminalSession,
        deadline: Instant,
    ) -> Self {
        Self {
            directory,
            expected_session_id,
            session,
            deadline,
            cause: CloseCause::Explicit,
            #[cfg(any(target_os = "macos", target_os = "linux", windows))]
            owner: std::cell::RefCell::new(None),
            #[cfg(any(target_os = "macos", target_os = "linux"))]
            posix_adapters: terminal::posix_installed(),
            #[cfg(any(target_os = "macos", target_os = "linux"))]
            observe_owner: &attest_owner,
            #[cfg(any(target_os = "macos", target_os = "linux"))]
            pid_is_alive: &process_is_alive,
            #[cfg(all(test, any(target_os = "macos", target_os = "linux")))]
            scripted_dead_owner: false,
        }
    }

    pub(in crate::native) fn for_cause(mut self, cause: CloseCause) -> Self {
        self.cause = cause;
        self
    }

    /// The Owner record as the close transaction read it after claiming the handle. An adapter
    /// given none reads the session directory when the decision first consults the Owner.
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    pub(in crate::native) fn with_owner_reading(self, reading: OwnerReading) -> Self {
        *self.owner.borrow_mut() = Some(reading);
        self
    }

    #[cfg(all(test, any(target_os = "macos", target_os = "linux")))]
    pub(in crate::native::terminal) fn with_posix_dead_owner_observations(
        mut self,
        adapters: &'a dyn terminal::posix::Adapters,
        observe: &'a dyn Fn(&NativeSessionOwner) -> OwnerAttestation,
        pid_is_alive: &'a dyn Fn(u32) -> bool,
    ) -> Self {
        // Herdr's presence evidence does not probe an app or host incarnation.
        assert_eq!(self.session.kind, terminal::TerminalKind::Herdr);
        self.posix_adapters = adapters;
        self.observe_owner = observe;
        self.pid_is_alive = pid_is_alive;
        self.scripted_dead_owner = true;
        self
    }

    #[cfg(all(test, any(target_os = "macos", target_os = "linux")))]
    fn require_installed_observation(&self, operation: &str) {
        assert!(
            !self.scripted_dead_owner,
            "scripted Herdr dead-owner Close cannot {operation}"
        );
    }

    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    fn reader(&self) -> Reader {
        Reader::open_unchecked(self.directory)
    }
}

impl CloseObservation for Production<'_> {
    fn cause(&self) -> CloseCause {
        self.cause
    }

    fn created_host_incarnation(
        &self,
    ) -> Result<Option<crate::native::process_identity::ProcessObservation>> {
        terminal::close_evidence::created_host_incarnation(self.expected_session_id, self.session)
    }
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    fn teardown_intent(
        &self,
        current: &dyn Fn() -> Result<NativeSessionOwner>,
    ) -> Result<Option<session::close::TerminalTeardownIntent>> {
        session::close::terminal_teardown_intent(&self.reader(), self.session, current)
    }

    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    fn read_owner(&self) -> OwnerReading {
        let handed_over = self.owner.borrow_mut().take();
        handed_over.unwrap_or_else(|| crate::native::session::owner::reading(&self.reader()).into())
    }

    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    fn launch(&self) -> Result<Option<launch::Record>> {
        launch::read(&self.reader())
    }

    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    fn status(&self) -> Result<SessionStatus> {
        self.reader().status()
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    fn close_intent_names(&self, current: Result<Option<&NativeSessionOwner>>) -> Result<bool> {
        session::close::terminal_close_intent_names(
            &self.reader(),
            self.session,
            terminal::surface_outlives_owner(self.session),
            current,
        )
    }

    fn surface_present(&self) -> Result<bool> {
        let remaining = close_remaining(self.deadline)?;
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        return terminal::posix::surface_present(
            self.posix_adapters,
            self.directory,
            self.session,
            remaining,
        );
        #[cfg(not(any(target_os = "macos", target_os = "linux")))]
        terminal::surface_present(self.directory, self.session, remaining)
    }

    fn ownership_proof(&self) -> Result<()> {
        #[cfg(all(test, any(target_os = "macos", target_os = "linux")))]
        self.require_installed_observation("verify live ownership");
        verify_terminal_surface_ownership_with_timeout(
            self.directory,
            self.expected_session_id,
            self.session,
            Some(close_remaining(self.deadline)?),
        )
    }

    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    fn observe_owner_record(&self, owner: &NativeSessionOwner) -> OwnerAttestation {
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        return (self.observe_owner)(owner);
        #[cfg(windows)]
        attest_owner(owner)
    }

    #[cfg(windows)]
    fn console_owner(&self, owner: &NativeSessionOwner) -> ProcessObservation {
        use crate::native::process_identity::{Attested, Gone};
        use terminal::{WindowsIdentityMatch, WindowsIncarnation};
        // A verified live wrapper only needs limited query access, as in the owned close.
        // The stronger synchronized observation distinguishes exit from inspection failure
        // when that proof is unavailable, including for PID-only records.
        if let Some(identity) = &owner.windows_process_identity
            && WindowsIncarnation::is_complete(identity)
            && terminal::windows::verify_process_identity(owner.pid, identity).is_ok()
        {
            return ProcessObservation::Live(Attested::Incarnation);
        }
        match terminal::observe_windows_process_identity(owner.pid) {
            Err(error) => ProcessObservation::Unknown(format!("{error:#}")),
            Ok(None) => ProcessObservation::Gone(Gone::Exited),
            Ok(Some(live)) => match &owner.windows_process_identity {
                None => ProcessObservation::Live(Attested::PidOnly),
                Some(recorded) => match WindowsIncarnation::compare_observed(recorded, &live) {
                    WindowsIdentityMatch::Same => ProcessObservation::Live(Attested::Incarnation),
                    WindowsIdentityMatch::Reused => ProcessObservation::Gone(Gone::Reused(
                        format!("owner PID {} was reused", owner.pid),
                    )),
                    WindowsIdentityMatch::ImageConflict => ProcessObservation::Unknown(
                        "The recorded Windows owner executable identity changed".into(),
                    ),
                    WindowsIdentityMatch::IncompleteRecord => ProcessObservation::Unknown(
                        "The recorded Windows owner has an incomplete process identity".into(),
                    ),
                },
            },
        }
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    fn pid_alive(&self, pid: u32) -> bool {
        (self.pid_is_alive)(pid)
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    fn attest_owner(&self) -> Result<()> {
        #[cfg(test)]
        self.require_installed_observation("verify the live owner");
        verified_posix_terminal_owner(self.directory, self.expected_session_id, self.session, None)
            .map(|_| ())
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    fn group_gone(&self, group: u32) -> Result<bool> {
        #[cfg(test)]
        self.require_installed_observation("probe the owner's process group");
        owner_group_gone(group)
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    fn evidence(&self) -> &dyn terminal::close_evidence::CloseEvidence {
        terminal::close_evidence(self.session.kind)
    }
}

#[cfg(any(target_os = "macos", target_os = "linux", windows))]
const ABSENCE_CONTEXT: &str =
    "could not prove absence of the recorded terminal surface; no close was sent";

/// An ordinary unowned surface grants only settlement on positive absence. The adapter
/// may use a trustworthy recorded app identity, even if the wrapper itself has exited.
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
fn unowned_close(
    observation: &dyn CloseObservation,
    id: &str,
    session: &TerminalSession,
    owner: Option<&NativeSessionOwner>,
    surface_present: impl FnOnce() -> Result<bool>,
) -> Result<TerminalCloseAuthority> {
    session.verify_managed_session(id)?;
    #[cfg(unix)]
    let absent = observation
        .evidence()
        .surface_absent(owner, Box::new(surface_present))
        .context(ABSENCE_CONTEXT)?;
    #[cfg(windows)]
    let absent = {
        let _ = observation;
        !surface_present().context(ABSENCE_CONTEXT)?
    };
    if absent {
        #[cfg(windows)]
        if let Some(owner) = owner {
            return Ok(TerminalCloseAuthority::AbsentConsoleWithGoneOwner(
                owner.pid,
            ));
        }
        return Ok(TerminalCloseAuthority::Absent);
    }
    bail!(
        "The recorded {} surface is still present. End it, then run `tabcli close-session {id} --explicit` again.",
        session.kind.display_name()
    )
}

/// A live attested owner whose ownership proof failed: whether the close may end it because its
/// surface is proven absent. Only an explicit close may, on every OS; any other close keeps the
/// proof's error, and `absent` is not asked.
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
pub(in crate::native::terminal) fn live_owner_teardown(
    proof: Result<()>,
    cause: CloseCause,
    absent: impl FnOnce() -> Result<bool>,
) -> Result<bool> {
    match proof {
        Ok(()) => Ok(false),
        Err(_) if cause == CloseCause::Explicit && matches!(absent(), Ok(true)) => Ok(true),
        Err(error) => Err(error),
    }
}

// The decision. It consults the Owner record the close transaction read only where it needs
// the Owner, and judges it once: none on the created-host route, and for a kind whose core
// keeps its terminals none before the handle's binding is verified (`owner_exit::core_kept`).
// A decided attestation of the recorded process is kept for the rest of the decision; an
// undecided one is asked again (`close_owner`). The other Records are read in the order the
// decision asks: teardown intent first, the launch record before the failed-start tests, then
// status in that branch, the close intent before the dead-owner rules, and status only in the
// no-owner branch.
pub(in crate::native) fn decide(
    observation: &dyn CloseObservation,
    expected_session_id: &str,
    session: &terminal::TerminalSession,
    deadline: std::time::Instant,
) -> Result<TerminalCloseAuthority> {
    close_remaining(deadline)?;
    let surface_present = || {
        close_remaining(deadline)?;
        let result = observation.surface_present();
        close_remaining(deadline)?;
        result
    };
    let ownership_proof = || {
        close_remaining(deadline)?;
        let result = observation.ownership_proof();
        close_remaining(deadline)?;
        result
    };
    let _ = (expected_session_id, session, &surface_present);
    // This is independent close authority, not resumability: missing/mismatched
    // owner intents cannot weaken the creation-proven whole-host identity. A foreign
    // handle is still refused before observing any host. No current macOS kind selects it.
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    if let Some(host) = observation.created_host_incarnation()? {
        close_remaining(deadline)?;
        session.verify_managed_session(expected_session_id)?;
        return match host {
            ProcessObservation::Live(crate::native::process_identity::Attested::Incarnation) => {
                Ok(TerminalCloseAuthority::SurfaceOnly)
            }
            ProcessObservation::Gone(_) => Ok(TerminalCloseAuthority::Absent),
            ProcessObservation::Unknown(reason) => {
                bail!("cannot verify TAB-created host: {reason}")
            }
            ProcessObservation::Live(crate::native::process_identity::Attested::PidOnly) => {
                bail!("TAB-created host requires an incarnation")
            }
        };
    }

    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    {
        let close_owner = close_owner::CloseOwner::new(observation, expected_session_id);
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        let teardown_intent = observation.teardown_intent(&|| close_owner.required().cloned())?;
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        let has_teardown_intent = teardown_intent.is_some();
        #[cfg(windows)]
        let has_teardown_intent = false;
        let core_kept_owner = if owner_exit::core_retains_finished(session.kind) {
            match owner_exit::core_kept(observation, &close_owner, expected_session_id, session)? {
                owner_exit::CoreKept::Created(evidence) => {
                    return Ok(TerminalCloseAuthority::CreatedSurface(evidence));
                }
                owner_exit::CoreKept::LiveOwner(observed) => {
                    #[cfg(any(target_os = "macos", target_os = "linux"))]
                    if let Some(intent) = &teardown_intent {
                        intent.verify_owner(&observed.0)?;
                    }
                    Some(*observed)
                }
            }
        } else {
            None
        };
        let ordinary = observation.cause() == CloseCause::Explicit
            && core_kept_owner.is_none()
            && !has_teardown_intent;
        let unowned = |owner: Option<&NativeSessionOwner>| {
            unowned_close(
                observation,
                expected_session_id,
                session,
                owner,
                surface_present,
            )
        };
        if core_kept_owner.is_some()
            || match close_owner.present() {
                Err(_) if ordinary => return unowned(None),
                present => present?,
            }
        {
            // An explicit close may reclaim the exact startup surface after its wrapper
            // died, including an uncertain spawn. This is not automatic failure cleanup:
            // neither a live/unknown owner nor an unbound/foreign handle gains authority.
            // Terminal.app, Warp and WezTerm gain none here: a failed launch is no close
            // intent, and the dead-owner rules below apply to them.
            if core_kept_owner.is_none()
                && let Some(launch) = observation.launch()?
                && !has_teardown_intent
                && launch.phase != launch::Phase::Spawned
                && terminal::facts(session.kind).failed_start_identity
            {
                let status: SessionStatus = observation.status()?;
                if let Err(error) = close_owner.required() {
                    return if ordinary { unowned(None) } else { Err(error) };
                }
                if ordinary && !close_owner.bound() {
                    return unowned(None);
                }
                let observed = close_owner.attestation();
                if status.state == SessionState::Failed
                    && close_owner.bound()
                    && matches!(observed.process, ProcessObservation::Gone(_))
                {
                    session.verify_managed_session(expected_session_id)?;
                    return Ok(TerminalCloseAuthority::SurfaceOnly);
                }
            }
            // The close that recorded the intent may finish without signalling anything
            // again, and only once the incarnation it verified no longer exists. A live
            // incarnation or one that cannot be judged keeps the rules below; a reused PID alone
            // grants nothing outside this exact-intent route. A kind whose core keeps its
            // terminals needs no intent: a gone owner's close proves the terminal by its
            // creation record on every OS (`owner_exit`).
            #[cfg(any(target_os = "macos", target_os = "linux"))]
            if core_kept_owner.is_none()
                && !has_teardown_intent
                && observation.close_intent_names(close_owner.recorded())?
                && matches!(
                    close_owner.attestation().process,
                    ProcessObservation::Gone(_)
                )
            {
                session.verify_managed_session(expected_session_id)?;
                return Ok(
                    match observation.evidence().resumable_authority(
                        &|| close_owner.required().cloned(),
                        Box::new(surface_present),
                    )? {
                        terminal::close_evidence::ResumableAuthority::Absent => {
                            TerminalCloseAuthority::Absent
                        }
                        terminal::close_evidence::ResumableAuthority::SurfaceOnly => {
                            TerminalCloseAuthority::SurfaceOnly
                        }
                    },
                );
            }
            #[cfg(any(target_os = "macos", target_os = "linux"))]
            {
                let (owner, attestation) = match core_kept_owner {
                    Some(observed) => observed,
                    None => {
                        let owner = match close_owner.required() {
                            Err(_) if ordinary => return unowned(None),
                            owner => owner?.clone(),
                        };
                        if ordinary && !close_owner.controls_terminal() {
                            return unowned(None);
                        }
                        (owner, close_owner.attestation())
                    }
                };
                if ordinary {
                    use crate::native::process_identity::Attested;
                    match &attestation.process {
                        ProcessObservation::Gone(_) => return unowned(Some(&owner)),
                        ProcessObservation::Unknown(_)
                        | ProcessObservation::Live(Attested::PidOnly) => return unowned(None),
                        ProcessObservation::Live(Attested::Incarnation) => {}
                    }
                }
                if let ProcessObservation::Unknown(reason) = &attestation.process {
                    bail!("{reason}");
                }
                if let crate::native::session::owner::ControlAttestation::Changed(reason)
                | crate::native::session::owner::ControlAttestation::Unknown(reason) =
                    &attestation.control
                {
                    bail!("{reason}")
                }
                if matches!(attestation.process, ProcessObservation::Gone(_)) {
                    return owner_exit::explicit_close(
                        observation,
                        expected_session_id,
                        session,
                        &owner,
                        attestation.process,
                        teardown_intent,
                        surface_present,
                    );
                }
                // Keep the existing app-incarnation guard as part of the live proof.
                // Only its ended-incarnation refusal moves to the absent-surface row.
                let ended = observation.evidence().incarnation_ended(&owner)?;
                let proof = if ended {
                    Err(anyhow::anyhow!(
                        "Terminal.app ended while its native owner remained; no close was sent"
                    ))
                } else {
                    ownership_proof()
                };
                if proof.is_err() {
                    close_remaining(deadline)?;
                }
                if live_owner_teardown(proof, observation.cause(), || {
                    observation
                        .evidence()
                        .surface_absent(Some(&owner), Box::new(surface_present))
                })? {
                    observation.attest_owner()?;
                    return Ok(TerminalCloseAuthority::OwnerTeardown);
                }
                return Ok(TerminalCloseAuthority::LiveOwner);
            }
            #[cfg(windows)]
            {
                if ordinary && session.kind == terminal::TerminalKind::WindowsConsole {
                    let owner = match close_owner.required() {
                        Ok(owner) if close_owner.bound() => owner,
                        _ => return unowned(None),
                    };
                    let reason = match observation.console_owner(owner) {
                        ProcessObservation::Gone(_) => return unowned(Some(owner)),
                        ProcessObservation::Unknown(reason) => reason,
                        ProcessObservation::Live(
                            crate::native::process_identity::Attested::PidOnly,
                        ) => format!(
                            "The recorded owner PID {} is live, but its process identity was not recorded",
                            owner.pid
                        ),
                        ProcessObservation::Live(_) if !close_owner.trusted() => {
                            "The recorded owner has conflicting platform identities".to_owned()
                        }
                        ProcessObservation::Live(_) => {
                            ownership_proof()?;
                            return Ok(TerminalCloseAuthority::LiveOwner);
                        }
                    };
                    session.verify_managed_session(expected_session_id)?;
                    if surface_present().context(ABSENCE_CONTEXT)? {
                        bail!(
                            "The recorded Windows Console surface is still present, and the recorded owner cannot be verified: {reason}. End the console, then run `tabcli close-session {expected_session_id} --explicit` again once process {} has ended.",
                            owner.pid
                        );
                    }
                    bail!("{reason}");
                }
                if let Some((owner, _)) = core_kept_owner
                    && session.kind == terminal::TerminalKind::Herdr
                {
                    return Ok(
                        if live_owner_teardown(ownership_proof(), observation.cause(), || {
                            surface_present().map(|present| !present)
                        })? {
                            TerminalCloseAuthority::WindowsHerdrTeardown(Box::new(owner))
                        } else {
                            TerminalCloseAuthority::LiveOwner
                        },
                    );
                }
                ownership_proof()?;
                return Ok(TerminalCloseAuthority::LiveOwner);
            }
        }
        let status: SessionStatus = observation.status()?;
        if !matches!(status.state, SessionState::Launching | SessionState::Failed) {
            if ordinary {
                return unowned(None);
            }
            bail!(
                "terminal close requires a live native-session owner while the session is {}",
                status.state
            );
        }
        // Startup can fail after the exact surface handle is durably bound but before the
        // provider wrapper writes native-session.json. Explicit close may recover only that
        // bound launch surface; the adapter still targets its stable native identifiers.
        session.verify_managed_session(expected_session_id)?;
        // A Terminal.app window and tty are identities only inside the app incarnation
        // that no wrapper recorded here, so nothing is closed: the handle is consumed
        // once the window is proven gone.
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        if !terminal::facts(session.kind).failed_start_identity {
            if observation
                .evidence()
                .startup_surface_absent(Box::new(surface_present))?
            {
                return Ok(TerminalCloseAuthority::Absent);
            }
            bail!(observation.evidence().startup_retained_reason());
        }
        if !terminal::facts(session.kind).failed_start_identity {
            bail!("startup surface has no supported native close identity; its handle is retained");
        }
        Ok(TerminalCloseAuthority::SurfaceOnly)
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
    refuse_without_transport(ownership_proof)
}

// Other Unix targets have no visible terminal transport. The ownership proof still runs
// first, so its own refusal wins. Compiled into every test build so that CI runs it.
#[cfg(any(not(any(target_os = "macos", target_os = "linux", windows)), test))]
fn refuse_without_transport<T>(
    ownership_proof: impl FnOnce() -> Result<T>,
) -> Result<TerminalCloseAuthority> {
    ownership_proof()?;
    bail!(
        "this platform has no visible terminal transport (#6); no close was sent and the surface handle is retained"
    )
}

/// `owner` is the Owner record as the close transaction read it after claiming the handle.
pub(in crate::native) fn close_owned_surface(
    directory: &Path,
    id: &str,
    session: &TerminalSession,
    cause: CloseCause,
    deadline: std::time::Instant,
    owner: crate::native::session::owner::Reading,
) -> Result<terminal::CloseResult> {
    // Check the binding before refusing an unavailable surface.
    if let Some(os) = terminal::OsTerminals::CURRENT
        && !os.runs(session.kind)
    {
        close_remaining(deadline)?;
        session.verify_managed_session(id)?;
        return Err(os.unavailable(session.kind));
    }
    let observation = Production::new(directory, id, session, deadline).for_cause(cause);
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    let observation = observation.with_owner_reading(owner.into());
    #[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
    let _ = owner;
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    return observation.close_posix_surface();
    #[cfg(windows)]
    return close_windows_owned_surface_with(
        || decide(&observation, id, session, deadline),
        terminal::windows_installed(),
        directory,
        session,
        deadline,
    );
    #[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
    {
        let authority = decide(&observation, id, session, deadline)?;
        if authority == TerminalCloseAuthority::Absent {
            return Ok(terminal::CloseOutcome::Missing.into());
        }
        terminal::close_session_until(directory, session, deadline).map(Into::into)
    }
}

/// Windows: the authority's action through the one Windows lookup. Compiled into the test
/// builds of macOS and Linux as well, so that the mapping runs over scripted adapters on every
/// CI target; the targets without a terminal transport have no `CreatedSurface` to map.
#[cfg(any(windows, all(test, any(target_os = "macos", target_os = "linux"))))]
pub(in crate::native) fn close_windows_owned_surface_with(
    authority: impl FnOnce() -> Result<TerminalCloseAuthority>,
    adapters: &dyn terminal::windows_dispatch::Adapters,
    directory: &Path,
    session: &TerminalSession,
    deadline: std::time::Instant,
) -> Result<terminal::CloseResult> {
    use terminal::windows_dispatch;
    close_remaining(deadline)?;
    let authority = authority()?;
    close_remaining(deadline)?;
    let gone_owner: Option<u32> = match authority {
        TerminalCloseAuthority::Absent => None,
        #[cfg(windows)]
        TerminalCloseAuthority::AbsentConsoleWithGoneOwner(pid) => Some(pid),
        #[cfg(windows)]
        TerminalCloseAuthority::WindowsHerdrTeardown(owner) => {
            return windows_herdr::teardown(
                &Reader::open_unchecked(directory),
                &owner,
                || {
                    windows_dispatch::surface_present(
                        adapters,
                        directory,
                        session,
                        close_remaining(deadline)?,
                    )
                },
                terminal::windows::pin_teardown_process,
                deadline,
            );
        }
        TerminalCloseAuthority::CreatedSurface(evidence) => {
            let generated = evidence.generated_reason();
            return windows_dispatch::close_created_surface(
                adapters, directory, session, evidence, deadline,
            )
            .map(|outcome| terminal::CloseResult::keeping_diagnosis(outcome, generated));
        }
        // Kept as a refusal: falling through would run the live-owner close
        // (`close_session_until`), which can end a running terminal.
        TerminalCloseAuthority::SurfaceOnly if owner_exit::core_retains_finished(session.kind) => {
            return Err(owner_exit::surface_only_refusal(session.kind));
        }
        _ => {
            return windows_dispatch::close_session_until(adapters, directory, session, deadline)
                .map(Into::into);
        }
    };
    if session.kind == terminal::TerminalKind::WindowsConsole {
        adapters
            .adapter(session.kind)?
            .end_recorded_tab_host(directory, deadline)?;
        close_remaining(deadline)?;
        return Ok(terminal::CloseResult::keeping_diagnosis(
            terminal::CloseOutcome::Missing,
            gone_owner.map(crate::native::session::close::gone_owner_reason),
        ));
    }
    Ok(terminal::CloseOutcome::Missing.into())
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
impl Production<'_> {
    pub(in crate::native::terminal) fn close_posix_surface(&self) -> Result<terminal::CloseResult> {
        let Self {
            directory,
            expected_session_id: id,
            session,
            deadline,
            ..
        } = *self;
        close_owned_surface_with(
            || decide(self, id, session, deadline),
            || {
                #[cfg(test)]
                self.require_installed_observation("tear down the owner");
                teardown_absent_owner_with(
                    &Store::open_unchecked(directory),
                    id,
                    session,
                    || verified_posix_terminal_owner(directory, id, session, None),
                    |group| {
                        terminate_owned_foreground_group_until(group, deadline).context(
                            "could not confirm disappearance of the absent surface owner's group",
                        )
                    },
                    deadline,
                )
            },
            |close| {
                terminal::posix::close_owned_session(
                    self.posix_adapters,
                    directory,
                    id,
                    session,
                    close,
                    deadline,
                )
            },
            deadline,
        )
    }
}

// Production and interruption tests share the authority-to-action dispatch.
// Only observations and external actions are replaceable; result mapping is not.
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub(in crate::native::terminal) fn close_owned_surface_with(
    authority: impl FnOnce() -> Result<TerminalCloseAuthority>,
    teardown: impl FnOnce() -> Result<terminal::CloseResult>,
    close_surface: impl FnOnce(OwnedSurfaceClose) -> Result<CloseOutcome>,
    deadline: std::time::Instant,
) -> Result<terminal::CloseResult> {
    close_remaining(deadline)?;
    let authority = authority()?;
    close_remaining(deadline)?;
    match authority {
        TerminalCloseAuthority::OwnerTeardown => teardown(),
        TerminalCloseAuthority::TeardownComplete(reason) => Ok(terminal::CloseResult {
            reason: Some(reason),
            ..CloseOutcome::Missing.into()
        }),
        TerminalCloseAuthority::Absent => Ok(CloseOutcome::Missing.into()),
        TerminalCloseAuthority::LiveOwner => {
            close_surface(OwnedSurfaceClose::LiveOwner).map(Into::into)
        }
        TerminalCloseAuthority::SurfaceOnly => {
            close_surface(OwnedSurfaceClose::SurfaceOnly).map(Into::into)
        }
        TerminalCloseAuthority::CreatedSurface(evidence) => {
            let generated = evidence.generated_reason();
            close_surface(OwnedSurfaceClose::CreatedSurface(evidence))
                .map(|outcome| terminal::CloseResult::keeping_diagnosis(outcome, generated))
        }
    }
}

// Apple Terminal close-evidence fixtures; the shared rows run on Linux through the tmux kind.
#[cfg(all(test, target_os = "macos"))]
mod tests;

#[cfg(all(test, any(windows, target_os = "macos", target_os = "linux")))]
mod close_owner_tests;

#[cfg(all(test, any(windows, target_os = "macos", target_os = "linux")))]
mod projected_authority_tests {
    use super::test_support::{RecordValues, TestObservation};
    use super::*;
    use crate::native::process_identity::{Attested, Gone};
    #[cfg(windows)]
    use crate::native::session;
    use crate::native::session::CoreRecord;
    use crate::native::session::launch;
    use crate::native::session::owner::ControlAttestation;

    #[test]
    fn other_unix_refusal_runs_the_proof_first_and_sends_no_close() {
        let error =
            refuse_without_transport(|| -> Result<()> { bail!("proof refused") }).unwrap_err();
        assert_eq!(error.to_string(), "proof refused");
        let error = refuse_without_transport(|| Ok(())).unwrap_err();
        assert_eq!(
            error.to_string(),
            "this platform has no visible terminal transport (#6); no close was sent and the surface handle is retained"
        );
    }

    /// Where a failed start goes after the first attestation of its live owner.
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    enum FailedStart {
        /// The owner is gone: the startup surface alone.
        Shortcut,
        /// The fresh ownership proof decides; `kept` when the first answer is decided and is
        /// not asked again.
        Proof { kept: bool },
        /// A live owner with only its PID recorded: on macOS and Linux the ordinary close
        /// without a verified owner, which needs the surface proven absent.
        PidOnly,
    }

    // The first attestation is the row's; an owner asked again answers live and verified.
    fn assert_failed_start_route(attestation: impl Fn() -> OwnerAttestation, route: FailedStart) {
        for kind in [
            terminal::TerminalKind::Iterm2,
            terminal::TerminalKind::Ghostty,
            terminal::TerminalKind::WindowsConsole,
        ] {
            for proof_succeeds in [false, true] {
                let surface = TerminalSession::new(kind, "4242".into())
                    .with_binding(Some("session-test".into()));
                let owner = owner_record(Record::Bound).unwrap();
                #[cfg(unix)]
                let owner = NativeSessionOwner {
                    terminal_tty: Some("/dev/test".into()),
                    terminal_tty_device: Some(1),
                    process_group: Some(4242),
                    terminal_process_group: Some(4242),
                    ..owner
                };
                let asked = std::cell::Cell::new(0);
                let observation = TestObservation::from_values(RecordValues {
                    owner: Some(owner),
                    state: SessionState::Failed,
                    launch: Some(launch::Record {
                        schema: 1,
                        claim_token: "claim-test".into(),
                        deadline_unix_ms: 1,
                        phase: launch::Phase::Spawning,
                    }),
                })
                .with_owner_record(|_| {
                    asked.set(asked.get() + 1);
                    if asked.get() == 1 {
                        attestation()
                    } else {
                        OwnerAttestation {
                            process: ProcessObservation::Live(Attested::Incarnation),
                            control: ControlAttestation::Verified,
                            pid_alive: Some(true),
                        }
                    }
                })
                .with_presence(|| Ok(true))
                .with_proof(|| {
                    if proof_succeeds {
                        Ok(())
                    } else {
                        bail!("injected full ownership proof failure")
                    }
                });
                #[cfg(windows)]
                let observation = observation
                    .with_console_owner(|_| ProcessObservation::Live(Attested::Incarnation));
                #[cfg(any(target_os = "macos", target_os = "linux"))]
                let observation = observation.with_evidence(terminal::close_evidence(kind));
                let result = observation.decide(
                    "session-test",
                    &surface,
                    crate::native::session::close::budget::close_deadline(),
                );
                let mut calls = vec![];
                #[cfg(any(target_os = "macos", target_os = "linux"))]
                calls.push("teardown-intent");
                calls.extend(["read-owner", "launch", "status", "owner-record"]);
                #[cfg(windows)]
                let route = match route {
                    FailedStart::PidOnly => FailedStart::Proof { kept: true },
                    route => route,
                };
                match route {
                    FailedStart::Shortcut => {}
                    FailedStart::PidOnly => calls.extend(["close-intent", "presence"]),
                    FailedStart::Proof { kept } => {
                        #[cfg(any(target_os = "macos", target_os = "linux"))]
                        {
                            calls.push("close-intent");
                            if !kept {
                                calls.push("owner-record");
                            }
                        }
                        #[cfg(windows)]
                        {
                            let _ = kept;
                            if kind == terminal::TerminalKind::WindowsConsole {
                                calls.push("console-owner");
                            }
                        }
                        calls.push("proof");
                        if !proof_succeeds && !cfg!(windows) {
                            calls.push("presence");
                        }
                    }
                }
                assert_eq!(
                    observation.calls(),
                    calls,
                    "{kind:?}, {:?}, proof succeeds {proof_succeeds}: {result:?}",
                    attestation()
                );
                match route {
                    FailedStart::Shortcut => {
                        assert_eq!(result.unwrap(), TerminalCloseAuthority::SurfaceOnly)
                    }
                    FailedStart::PidOnly => assert_eq!(
                        result.unwrap_err().to_string(),
                        format!(
                            "The recorded {} surface is still present. End it, then run `tabcli close-session session-test --explicit` again.",
                            kind.display_name()
                        )
                    ),
                    FailedStart::Proof { .. } if proof_succeeds => {
                        assert_eq!(result.unwrap(), TerminalCloseAuthority::LiveOwner)
                    }
                    FailedStart::Proof { .. } => assert_eq!(
                        result.unwrap_err().to_string(),
                        "injected full ownership proof failure"
                    ),
                }
            }
        }
    }

    #[test]
    fn failed_start_typed_evidence_selects_shortcut_or_fresh_proof() {
        for (control, kept) in [
            (
                (|| ControlAttestation::Verified) as fn() -> ControlAttestation,
                true,
            ),
            (|| ControlAttestation::NotRecorded, true),
            (
                || ControlAttestation::Changed("owner TTY changed".into()),
                false,
            ),
            (
                || ControlAttestation::Unknown("control inspection failed".into()),
                false,
            ),
        ] {
            assert_failed_start_route(
                || OwnerAttestation {
                    process: ProcessObservation::Live(Attested::Incarnation),
                    control: control(),
                    pid_alive: Some(true),
                },
                FailedStart::Proof { kept },
            );
        }
        assert_failed_start_route(
            || OwnerAttestation {
                process: ProcessObservation::Live(Attested::PidOnly),
                control: ControlAttestation::NotRecorded,
                pid_alive: Some(true),
            },
            FailedStart::PidOnly,
        );
        for pid_alive in [Some(false), Some(true), None] {
            assert_failed_start_route(
                || OwnerAttestation {
                    process: ProcessObservation::Unknown("owner identity inspection failed".into()),
                    control: ControlAttestation::NotRecorded,
                    pid_alive,
                },
                FailedStart::Proof { kept: false },
            );
        }
        assert_failed_start_route(
            || OwnerAttestation {
                process: ProcessObservation::Gone(Gone::Exited),
                control: ControlAttestation::NotRecorded,
                pid_alive: Some(false),
            },
            FailedStart::Shortcut,
        );
        assert_failed_start_route(
            crate::native::session::owner::tests::reused_attestation,
            FailedStart::Shortcut,
        );
    }

    /// The owner record a row starts from.
    #[derive(Clone, Copy, Debug)]
    enum Record {
        /// No owner record at all.
        Absent,
        /// A record that cannot be decoded.
        Damaged,
        Unreadable,
        /// Bound to this session, naming an incarnation this platform can produce.
        Bound,
        /// Bound, with another platform's birth beside its own: attestation answers Unknown.
        Conflicting,
        /// Bound, with a third platform's incarnation fields beside its own.
        ConflictingUnread,
        /// Bound, with another platform's identity nested in the record: on Windows and Linux a
        /// Terminal.app incarnation, on macOS a shell recorded with a Linux birth.
        ConflictingNested,
        /// Bound, PID only.
        PidOnly,
        Unbound,
        Foreign,
    }

    fn owner_record(record: Record) -> Option<NativeSessionOwner> {
        let mut owner = NativeSessionOwner {
            pid: 4242,
            managed_session_id: Some("session-test".into()),
            ..Default::default()
        };
        let incarnation = |owner: &mut NativeSessionOwner| {
            #[cfg(target_os = "macos")]
            {
                owner.process_start_seconds = Some(1_790_000_000);
                owner.process_start_microseconds = Some(42);
            }
            #[cfg(target_os = "linux")]
            {
                owner.linux_birth = Some(crate::native::terminal::LinuxBirth {
                    boot_id: "00112233-4455-6677-8899-aabbccddeeff".parse().unwrap(),
                    starttime_ticks: 42,
                });
            }
            #[cfg(windows)]
            {
                owner.windows_process_identity =
                    Some(crate::native::terminal::WindowsProcessIdentity {
                        creation_time: 42,
                        executable_path: r"C:\tabcli\tabcli.exe".into(),
                    });
            }
        };
        match record {
            Record::Absent | Record::Damaged | Record::Unreadable => return None,
            Record::Bound | Record::Unbound | Record::Foreign => incarnation(&mut owner),
            Record::Conflicting => {
                incarnation(&mut owner);
                #[cfg(any(target_os = "macos", windows))]
                {
                    owner.linux_birth = Some(crate::native::terminal::LinuxBirth {
                        boot_id: "00112233-4455-6677-8899-aabbccddeeff".parse().unwrap(),
                        starttime_ticks: 42,
                    });
                }
                #[cfg(target_os = "linux")]
                {
                    owner.process_start_seconds = Some(1_790_000_000);
                }
            }
            Record::ConflictingNested => {
                incarnation(&mut owner);
                #[cfg(any(target_os = "linux", windows))]
                {
                    owner.terminal_app =
                        Some(crate::native::terminal::ownership::MacTerminalAppIdentity {
                            pid: 501,
                            start_seconds: 1_790_000_000,
                            start_microseconds: 7,
                        });
                }
                #[cfg(target_os = "macos")]
                {
                    owner.terminal_shell =
                        Some(crate::native::terminal::ownership::TerminalShellIdentity {
                            pid: 4241,
                            process_group: 4241,
                            terminal_tty_device: 42,
                            process_start_seconds: 0,
                            process_start_microseconds: 0,
                            linux_birth: Some(crate::native::terminal::LinuxBirth {
                                boot_id: "00112233-4455-6677-8899-aabbccddeeff".parse().unwrap(),
                                starttime_ticks: 41,
                            }),
                        });
                }
            }
            Record::ConflictingUnread => {
                incarnation(&mut owner);
                #[cfg(any(target_os = "macos", target_os = "linux"))]
                {
                    owner.windows_process_identity =
                        Some(crate::native::terminal::WindowsProcessIdentity {
                            creation_time: 42,
                            executable_path: r"C:\tabcli\tabcli.exe".into(),
                        });
                }
                #[cfg(windows)]
                {
                    owner.process_start_seconds = Some(1_790_000_000);
                    owner.process_start_microseconds = Some(42);
                }
            }
            Record::PidOnly => {}
        }
        match record {
            Record::Unbound => owner.managed_session_id = None,
            Record::Foreign => owner.managed_session_id = Some("session-foreign".into()),
            _ => {}
        }
        Some(owner)
    }

    fn attestation(process: fn() -> ProcessObservation) -> OwnerAttestation {
        OwnerAttestation {
            process: process(),
            control: ControlAttestation::NotRecorded,
            pid_alive: None,
        }
    }

    #[test]
    fn ordinary_close_without_verified_owner_requires_positive_absence() {
        use crate::native::session::Store;
        #[cfg(windows)]
        let kinds = [terminal::TerminalKind::WindowsConsole];
        #[cfg(unix)]
        let kinds = [
            terminal::TerminalKind::Ghostty,
            terminal::TerminalKind::Iterm2,
            terminal::TerminalKind::Warp,
            terminal::TerminalKind::WezTerm,
        ];
        for kind in kinds {
            for (record, process) in [
                (
                    Record::Absent,
                    (|| ProcessObservation::Gone(Gone::Exited)) as fn() -> _,
                ),
                (Record::Damaged, || ProcessObservation::Gone(Gone::Exited)),
                (Record::Unreadable, || {
                    ProcessObservation::Gone(Gone::Exited)
                }),
                (Record::Foreign, || {
                    ProcessObservation::Live(Attested::Incarnation)
                }),
                (Record::Foreign, || ProcessObservation::Gone(Gone::Exited)),
                (Record::Unbound, || {
                    ProcessObservation::Live(Attested::Incarnation)
                }),
                (Record::Bound, || {
                    ProcessObservation::Gone(Gone::Reused("different birth".into()))
                }),
                (Record::Bound, || {
                    ProcessObservation::Unknown("owner inspection denied".into())
                }),
                (Record::PidOnly, || {
                    ProcessObservation::Live(Attested::PidOnly)
                }),
                (Record::ConflictingNested, || {
                    ProcessObservation::Live(Attested::Incarnation)
                }),
            ] {
                for presence in [Some(false), Some(true), None] {
                    let dir = tempfile::tempdir().unwrap();
                    let store = Store::open_unchecked(dir.path());
                    if let Some(owner) = owner_record(record) {
                        store.write_owner(&owner).unwrap();
                    } else if matches!(record, Record::Damaged) {
                        std::fs::write(store.record(CoreRecord::Owner).path(), b"{").unwrap();
                    } else if matches!(record, Record::Unreadable) {
                        std::fs::create_dir(store.record(CoreRecord::Owner).path()).unwrap();
                    }
                    let surface = TerminalSession::new(kind, "4242".into())
                        .with_binding(Some("session-test".into()));
                    let deadline = crate::native::session::close::budget::close_deadline();
                    let observation =
                        TestObservation::on_records(dir.path(), "session-test", &surface, deadline)
                            .with_launch(|| Ok(None))
                            .with_status(|| {
                                Ok(SessionStatus {
                                    state: SessionState::Ready,
                                    generation: 0,
                                    updated_unix_ms: 1,
                                    exit_code: None,
                                    error: None,
                                    residual_surface: None,
                                })
                            })
                            .with_presence(|| {
                                presence
                                    .ok_or_else(|| anyhow::anyhow!("terminal inspection denied"))
                            })
                            .with_proof(|| {
                                panic!("ordinary ownerless close cannot call owned close")
                            });
                    #[cfg(windows)]
                    let observation = observation.with_console_owner(|_| process());
                    #[cfg(unix)]
                    let observation = observation
                        .with_owner_record(|_| attestation(process))
                        .with_evidence(terminal::close_evidence(kind))
                        .with_pid_alive(|_| true);
                    let result = observation.decide("session-test", &surface, deadline);
                    #[cfg(windows)]
                    let result = match result {
                        Err(error) => {
                            // An R7 refusal must reach neither the helper nor the tab host.
                            struct NoCalls;
                            impl terminal::windows_dispatch::Adapters for NoCalls {
                                fn adapter(
                                    &self,
                                    _: terminal::TerminalKind,
                                ) -> Result<&dyn terminal::windows_dispatch::WindowsTerminalAdapter>
                                {
                                    panic!("refused console close reached an adapter");
                                }
                            }
                            Err(close_windows_owned_surface_with(
                                || Err(error),
                                &NoCalls,
                                dir.path(),
                                &surface,
                                deadline,
                            )
                            .unwrap_err())
                        }
                        ok => ok,
                    };
                    let label = format!("{kind:?} {record:?} {:?} {presence:?}", process());
                    match presence {
                        None => {
                            let error = result.unwrap_err();
                            assert_eq!(
                                error.to_string(),
                                "could not prove absence of the recorded terminal surface; no close was sent",
                                "{label}"
                            );
                            assert_eq!(
                                error
                                    .chain()
                                    .skip(1)
                                    .map(ToString::to_string)
                                    .collect::<Vec<_>>(),
                                ["terminal inspection denied"],
                                "{label}"
                            );
                        }
                        #[cfg(windows)]
                        Some(present)
                            if matches!(process(), ProcessObservation::Unknown(_))
                                || matches!(
                                    record,
                                    Record::PidOnly | Record::ConflictingNested
                                ) =>
                        {
                            let reason = match record {
                                Record::PidOnly => {
                                    "The recorded owner PID 4242 is live, but its process identity was not recorded"
                                }
                                Record::ConflictingNested => {
                                    "The recorded owner has conflicting platform identities"
                                }
                                _ => "owner inspection denied",
                            };
                            let expected = if present {
                                format!(
                                    "The recorded Windows Console surface is still present, and the recorded owner cannot be verified: {reason}. End the console, then run `tabcli close-session session-test --explicit` again once process 4242 has ended."
                                )
                            } else {
                                reason.to_owned()
                            };
                            assert_eq!(result.unwrap_err().to_string(), expected, "{label}");
                        }
                        Some(true) => assert_eq!(
                            result.unwrap_err().to_string(),
                            format!(
                                "The recorded {} surface is still present. End it, then run `tabcli close-session session-test --explicit` again.",
                                kind.display_name()
                            ),
                            "{label}"
                        ),
                        #[cfg(windows)]
                        Some(false) if matches!(record, Record::Bound) => assert_eq!(
                            result.unwrap(),
                            TerminalCloseAuthority::AbsentConsoleWithGoneOwner(4242),
                            "{label}"
                        ),
                        Some(false) => {
                            assert_eq!(result.unwrap(), TerminalCloseAuthority::Absent, "{label}")
                        }
                    }
                }
            }
        }
    }

    #[cfg(windows)]
    #[test]
    fn record_backed_console_close_decision_uses_installed_owner_classifier() {
        let dir = tempfile::tempdir().unwrap();
        let pid = std::process::id();
        let identity = terminal::windows_process_identity(pid).unwrap();
        let surface = TerminalSession::new(terminal::TerminalKind::WindowsConsole, pid.to_string())
            .with_binding(Some("session-test".into()))
            .with_windows_identity(Some(identity.clone()));
        let store = session::Store::open_unchecked(dir.path());
        store
            .write_owner(&NativeSessionOwner {
                pid,
                managed_session_id: Some("session-test".into()),
                windows_process_identity: Some(identity),
                ..Default::default()
            })
            .unwrap();
        let deadline = session::close::budget::close_deadline();
        let production = Production::new(dir.path(), "session-test", &surface, deadline);
        let observation =
            TestObservation::on_records(dir.path(), "session-test", &surface, deadline)
                .with_console_owner(|owner| production.console_owner(owner))
                .with_proof(|| Ok(()))
                .with_presence(|| panic!("matching Owner must select owned Close"));
        assert_eq!(
            observation
                .decide("session-test", &surface, deadline)
                .unwrap(),
            TerminalCloseAuthority::LiveOwner
        );
        assert_eq!(
            observation.calls(),
            ["read-owner", "launch", "console-owner", "proof"]
        );
    }

    #[cfg(windows)]
    #[test]
    fn an_incomplete_live_owner_grants_no_failed_start_close() {
        let dir = tempfile::tempdir().unwrap();
        let pid = std::process::id();
        let identity = terminal::windows_process_identity(pid).unwrap();
        let surface = TerminalSession::new(terminal::TerminalKind::WindowsConsole, pid.to_string())
            .with_binding(Some("session-test".into()))
            .with_windows_identity(Some(identity.clone()));
        let store = session::Store::open_unchecked(dir.path());
        store
            .write_owner(&NativeSessionOwner {
                pid,
                managed_session_id: Some("session-test".into()),
                windows_process_identity: Some(terminal::WindowsProcessIdentity {
                    creation_time: 0,
                    ..identity
                }),
                ..Default::default()
            })
            .unwrap();
        session::update_status(dir.path(), SessionState::Failed, None, None).unwrap();
        store
            .record(CoreRecord::Launch)
            .write_json(&launch::Record {
                schema: 1,
                claim_token: "claim-test".into(),
                deadline_unix_ms: 1,
                phase: launch::Phase::Spawning,
            })
            .unwrap();
        let deadline = session::close::budget::close_deadline();
        let observation = Production::new(dir.path(), "session-test", &surface, deadline);
        assert_eq!(
            decide(&observation, "session-test", &surface, deadline)
                .unwrap_err()
                .to_string(),
            format!(
                "The recorded Windows Console surface is still present, and the recorded owner cannot be verified: The recorded Windows owner has an incomplete process identity. End the console, then run `tabcli close-session session-test --explicit` again once process {pid} has ended."
            )
        );
    }

    #[cfg(windows)]
    #[test]
    fn managed_console_live_owner_keeps_owned_close_even_when_its_root_is_gone() {
        let surface = TerminalSession::new(terminal::TerminalKind::WindowsConsole, "73".into())
            .with_binding(Some("session-test".into()));
        let observation = TestObservation::from_values(RecordValues {
            owner: owner_record(Record::Bound),
            state: SessionState::Ready,
            launch: None,
        })
        .with_console_owner(|_| ProcessObservation::Live(Attested::Incarnation))
        .with_proof(|| Ok(()))
        .with_presence(|| Ok(false));
        assert_eq!(
            observation
                .decide(
                    "session-test",
                    &surface,
                    crate::native::session::close::budget::close_deadline()
                )
                .unwrap(),
            TerminalCloseAuthority::LiveOwner
        );
        assert!(!observation.calls().contains(&"presence"));
    }

    #[test]
    fn failed_spawning_malformed_owner_observes_absence_without_startup_grant() {
        use crate::native::session::Store;
        use terminal::TerminalKind::*;
        #[cfg(windows)]
        let kinds = [WindowsConsole];
        #[cfg(unix)]
        let kinds = [Ghostty, Iterm2, AppleTerminal, Warp, WezTerm];
        for kind in kinds {
            let surface =
                TerminalSession::new(kind, "42".into()).with_binding(Some("session-test".into()));
            for malformed in [false, true] {
                let directory = tempfile::tempdir().unwrap();
                let store = Store::open_unchecked(directory.path());
                let terminal_record = store.record(CoreRecord::Terminal);
                terminal_record.write_json(&surface).unwrap();
                let handle = terminal_record.bytes().unwrap();
                if malformed {
                    std::fs::write(store.record(CoreRecord::Owner).path(), b"{").unwrap();
                }
                for (state, phase) in [
                    (SessionState::Launching, launch::Phase::Pending),
                    (SessionState::Launching, launch::Phase::Spawning),
                    (SessionState::Failed, launch::Phase::Pending),
                    (SessionState::Failed, launch::Phase::Spawning),
                ] {
                    crate::native::session::update_status(directory.path(), state, None, None)
                        .unwrap();
                    store
                        .record(CoreRecord::Launch)
                        .write_json(&launch::Record {
                            schema: 1,
                            claim_token: "claim".into(),
                            deadline_unix_ms: 1,
                            phase,
                        })
                        .unwrap();
                    for presence in [Some(true), Some(false), None] {
                        check_startup_owner_read(directory.path(), &surface, malformed, presence);
                        assert_eq!(terminal_record.bytes().unwrap(), handle);
                    }
                }
            }
        }
    }

    fn check_startup_owner_read(
        directory: &std::path::Path,
        surface: &TerminalSession,
        malformed: bool,
        presence: Option<bool>,
    ) {
        use terminal::TerminalKind::*;
        let kind = surface.kind;
        let deadline = crate::native::session::close::budget::close_deadline();
        let stable_id = matches!(kind, Ghostty | Iterm2 | WindowsConsole);
        let stable_start = !malformed && stable_id;
        let trace = std::cell::RefCell::new(Vec::new());
        #[cfg(target_os = "macos")]
        let apple = terminal::macos::apple_terminal::close_evidence::with_observations(
            |_| panic!("no trusted app identity"),
            || {
                trace
                    .borrow_mut()
                    .push(test_support::Call::new("instances", ""));
                Ok(vec![])
            },
        );
        let observation = TestObservation::on_records(directory, "session-test", surface, deadline)
            .with_trace(&trace)
            .with_presence(|| {
                assert!(!stable_start);
                presence.ok_or_else(|| anyhow::anyhow!("surface read failed"))
            });
        #[cfg(target_os = "macos")]
        let observation = observation.with_evidence(if kind == AppleTerminal {
            &apple
        } else {
            terminal::close_evidence(kind)
        });
        let result = observation.decide("session-test", surface, deadline);
        if stable_start {
            assert_eq!(
                result.as_ref().unwrap(),
                &TerminalCloseAuthority::SurfaceOnly
            );
        } else {
            match presence {
                Some(false) => {
                    assert_eq!(result.as_ref().unwrap(), &TerminalCloseAuthority::Absent)
                }
                None => assert_eq!(
                    result.as_ref().unwrap_err().root_cause().to_string(),
                    "surface read failed"
                ),
                Some(true) => {
                    let expected = if malformed {
                        format!(
                            "The recorded {} surface is still present. End it, then run `tabcli close-session session-test --explicit` again.",
                            kind.display_name()
                        )
                    } else if cfg!(target_os = "macos") && kind == AppleTerminal {
                        "Terminal.app startup has no native owner/app incarnation and its window is not proven gone; no close was sent and the surface handle is retained".into()
                    } else {
                        "startup has no native owner or close intent and its surface is not proven gone; no close was sent and the surface handle is retained".into()
                    };
                    assert_eq!(result.as_ref().unwrap_err().to_string(), expected);
                }
            }
        }
        #[cfg(unix)]
        if !stable_start {
            let closed = close_owned_surface_with(
                || result,
                || panic!("read-only startup evidence authorized owner teardown"),
                |_| panic!("read-only startup evidence reached a terminal adapter"),
                deadline,
            );
            match presence {
                Some(false) => {
                    assert_eq!(closed.unwrap().outcome, CloseOutcome::Missing)
                }
                _ => assert!(closed.is_err()),
            }
        }

        let mut calls = Vec::new();
        #[cfg(unix)]
        calls.push("teardown-intent");
        calls.push("read-owner");
        if malformed {
            calls.extend(["launch", if stable_id { "status" } else { "close-intent" }]);
        } else {
            calls.push("status");
        }
        if !stable_start {
            if cfg!(target_os = "macos") && kind == AppleTerminal {
                calls.push("instances");
            }
            calls.push("presence");
            if cfg!(target_os = "macos") && kind == AppleTerminal && presence.is_some() {
                calls.push("instances");
            }
        }
        assert_eq!(observation.calls(), calls);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn tmux_startup_with_a_malformed_owner_depends_only_on_the_created_server() {
        let directory = tempfile::tempdir().unwrap();
        let store = crate::native::session::Store::open_unchecked(directory.path());
        std::fs::write(store.record(CoreRecord::Owner).path(), b"{").unwrap();
        let surface = TerminalSession::new(terminal::TerminalKind::Tmux, "pane".into())
            .with_binding(Some("session-test".into()));
        for (state, phase) in [
            (SessionState::Launching, launch::Phase::Pending),
            (SessionState::Failed, launch::Phase::Spawning),
        ] {
            crate::native::session::update_status(directory.path(), state, None, None).unwrap();
            store
                .record(CoreRecord::Launch)
                .write_json(&launch::Record {
                    schema: 1,
                    claim_token: "claim".into(),
                    deadline_unix_ms: 1,
                    phase,
                })
                .unwrap();
            for (host, expected) in [
                (
                    ProcessObservation::Gone(Gone::Exited),
                    TerminalCloseAuthority::Absent,
                ),
                (
                    ProcessObservation::Live(Attested::Incarnation),
                    TerminalCloseAuthority::SurfaceOnly,
                ),
            ] {
                let mut host = Some(host);
                let deadline = crate::native::session::close::budget::close_deadline();
                let observation = TestObservation::on_records(
                    directory.path(),
                    "session-test",
                    &surface,
                    deadline,
                )
                .with_created_host(|| Ok(host.take()));
                assert_eq!(
                    observation
                        .decide("session-test", &surface, deadline)
                        .unwrap(),
                    expected
                );
                assert!(
                    observation.calls().is_empty(),
                    "the created server decides before reading the owner"
                );
            }
        }
    }

    // The owner exits between the two reads of its attestation. A shared decision test: the
    // Ghostty kind is its fixture on Linux too. The explicit close needs the surface's
    // absence, and the cleanup close the dead-owner close's checks.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn owner_disappearing_during_control_attestation_requires_independent_absence() {
        use crate::native::session::owner::tests::exited_between_reads;
        let kind = terminal::TerminalKind::Ghostty;
        let surface =
            TerminalSession::new(kind, "42".into()).with_binding(Some("session-test".into()));
        let owner = NativeSessionOwner {
            terminal_tty: Some("/dev/test".into()),
            terminal_tty_device: Some(1),
            process_group: Some(4242),
            terminal_process_group: Some(4242),
            ..owner_record(Record::Bound).unwrap()
        };
        for cause in [CloseCause::Explicit, CloseCause::Cleanup] {
            let observation = TestObservation::from_values(RecordValues {
                owner: Some(owner.clone()),
                state: SessionState::Ready,
                launch: None,
            })
            .with_cause(cause)
            .with_pid_alive(|_| false)
            .with_owner_record(exited_between_reads)
            .with_evidence(terminal::close_evidence(kind))
            .with_presence(|| Ok(false));
            assert_eq!(
                observation
                    .decide(
                        "session-test",
                        &surface,
                        crate::native::session::close::budget::close_deadline()
                    )
                    .map_err(|error| format!("{error:#}")),
                Ok(TerminalCloseAuthority::Absent),
                "{cause:?}"
            );
        }
    }

    // A failed launch, its receipt not confirmed, whose bound owner exits between the two reads
    // of its attestation: the failed-start route reads the owner gone and grants the startup
    // surface alone, as for an owner the first read finds gone.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn a_failed_start_whose_owner_exits_between_its_two_reads_closes_its_startup_surface() {
        use crate::native::session::owner::tests::exited_between_reads;
        for kind in [
            terminal::TerminalKind::Ghostty,
            terminal::TerminalKind::Iterm2,
        ] {
            let surface =
                TerminalSession::new(kind, "4242".into()).with_binding(Some("session-test".into()));
            let owner = NativeSessionOwner {
                terminal_tty: Some("/dev/test".into()),
                terminal_tty_device: Some(1),
                process_group: Some(4242),
                terminal_process_group: Some(4242),
                ..owner_record(Record::Bound).unwrap()
            };
            let observation = TestObservation::from_values(RecordValues {
                owner: Some(owner),
                state: SessionState::Failed,
                launch: Some(launch::Record {
                    schema: 1,
                    claim_token: "claim-test".into(),
                    deadline_unix_ms: 1,
                    phase: launch::Phase::Spawning,
                }),
            })
            .with_owner_record(exited_between_reads)
            .with_evidence(terminal::close_evidence(kind))
            .with_presence(|| Ok(true))
            .with_proof(|| panic!("a gone owner gives no ownership proof"));
            assert_eq!(
                observation
                    .decide(
                        "session-test",
                        &surface,
                        crate::native::session::close::budget::close_deadline()
                    )
                    .map_err(|error| format!("{error:#}")),
                Ok(TerminalCloseAuthority::SurfaceOnly),
                "{kind:?}"
            );
        }
    }

    #[test]
    fn cleanup_gains_no_absence_authority_for_a_ready_session_without_an_owner() {
        let kind = if cfg!(windows) {
            terminal::TerminalKind::WindowsConsole
        } else {
            terminal::TerminalKind::Ghostty
        };
        let surface =
            TerminalSession::new(kind, "42".into()).with_binding(Some("session-test".into()));
        let observation = TestObservation::from_values(RecordValues {
            owner: None,
            state: SessionState::Ready,
            launch: None,
        })
        .with_cause(CloseCause::Cleanup)
        .with_presence(|| panic!("cleanup has no independent absence grant"));
        assert_eq!(
            observation
                .decide(
                    "session-test",
                    &surface,
                    crate::native::session::close::budget::close_deadline()
                )
                .unwrap_err()
                .to_string(),
            "terminal close requires a live native-session owner while the session is ready"
        );
    }

    /// What the decision answers for a row.
    #[derive(Debug, Eq, PartialEq)]
    enum Answer {
        /// A close on the creation record, explicit or not, and whether the closed record gets
        /// the generated diagnosis (this session's owner observed gone). Neither permits ending
        /// a running terminal.
        Created {
            explicit: bool,
            diagnosed: bool,
        },
        LiveOwner,
        Refused,
    }

    // os-parity: every branch of the decision for a kind whose core keeps its terminals, on
    // every OS, against the one function that chooses (`owner_exit::core_kept`). Each OS reaches
    // it through its own owner observation. Only a record bound to this session, whose fields do
    // not contradict each other, with an attested live incarnation reaches the live-owner rules.
    // Every other row is a close on the creation record, which never ends a running terminal
    // (the owner's decision of 2026-11-26); an owner observed gone only adds the closed record's
    // diagnosis. A cleanup's evidence is never explicit. The ownership proof and
    // the presence query are asked only on the live-owner row.
    #[test]
    fn every_herdr_branch_returns_evidence_from_one_function_on_every_os() {
        let exited = || ProcessObservation::Gone(Gone::Exited);
        let reused = || ProcessObservation::Gone(Gone::Reused("different birth".into()));
        let live = || ProcessObservation::Live(Attested::Incarnation);
        let live_pid = || ProcessObservation::Live(Attested::PidOnly);
        let unknown = || ProcessObservation::Unknown("owner inspection failed".into());
        let created = |diagnosed| Answer::Created {
            explicit: true,
            diagnosed,
        };
        type Row = (
            &'static str,
            Record,
            fn() -> ProcessObservation,
            SessionState,
            Option<launch::Phase>,
            CloseCause,
            Answer,
        );
        let rows: Vec<Row> = vec![
            (
                "no owner record",
                Record::Absent,
                exited,
                SessionState::Failed,
                None,
                CloseCause::Explicit,
                created(false),
            ),
            (
                "no owner record, the session ended",
                Record::Absent,
                exited,
                SessionState::Exited,
                None,
                CloseCause::Explicit,
                created(false),
            ),
            (
                "damaged owner record",
                Record::Damaged,
                exited,
                SessionState::Ready,
                None,
                CloseCause::Explicit,
                created(false),
            ),
            (
                "damaged owner during launch",
                Record::Damaged,
                exited,
                SessionState::Launching,
                Some(launch::Phase::Pending),
                CloseCause::Explicit,
                created(false),
            ),
            (
                "damaged owner after failed startup",
                Record::Damaged,
                exited,
                SessionState::Failed,
                Some(launch::Phase::Spawning),
                CloseCause::Explicit,
                created(false),
            ),
            (
                "bound, live",
                Record::Bound,
                live,
                SessionState::Ready,
                None,
                CloseCause::Explicit,
                Answer::LiveOwner,
            ),
            (
                "bound, exited",
                Record::Bound,
                exited,
                SessionState::Ready,
                None,
                CloseCause::Explicit,
                created(true),
            ),
            (
                "bound, reused",
                Record::Bound,
                reused,
                SessionState::Ready,
                None,
                CloseCause::Explicit,
                created(true),
            ),
            (
                "conflicting record",
                Record::Conflicting,
                unknown,
                SessionState::Ready,
                None,
                CloseCause::Explicit,
                created(false),
            ),
            (
                "PID-only, exited",
                Record::PidOnly,
                exited,
                SessionState::Ready,
                None,
                CloseCause::Explicit,
                created(true),
            ),
            (
                "PID-only, a live process",
                Record::PidOnly,
                live_pid,
                SessionState::Ready,
                None,
                CloseCause::Explicit,
                created(false),
            ),
            (
                "unbound, exited",
                Record::Unbound,
                exited,
                SessionState::Ready,
                None,
                CloseCause::Explicit,
                created(false),
            ),
            (
                "another session's live owner",
                Record::Foreign,
                live,
                SessionState::Ready,
                None,
                CloseCause::Explicit,
                created(false),
            ),
            (
                "another session's owner, the session ended",
                Record::Foreign,
                live,
                SessionState::Exited,
                None,
                CloseCause::Explicit,
                created(false),
            ),
            (
                "failed start, bound, exited",
                Record::Bound,
                exited,
                SessionState::Failed,
                Some(launch::Phase::Spawning),
                CloseCause::Explicit,
                created(true),
            ),
            (
                "failed start, PID-only",
                Record::PidOnly,
                exited,
                SessionState::Failed,
                Some(launch::Phase::Spawning),
                CloseCause::Explicit,
                created(true),
            ),
            // This session's owner that cannot be inspected decides
            // nothing; the creation record removes a finished terminal and settles an absent one.
            (
                "uninspectable owner",
                Record::Bound,
                unknown,
                SessionState::Ready,
                None,
                CloseCause::Explicit,
                created(false),
            ),
            // A record that carries another platform's incarnation
            // fields contradicts itself, even with a matching live local incarnation.
            (
                "contradictory record, another platform's birth, live",
                Record::Conflicting,
                live,
                SessionState::Ready,
                None,
                CloseCause::Explicit,
                created(false),
            ),
            (
                "contradictory record, a third platform's incarnation, live",
                Record::ConflictingUnread,
                live,
                SessionState::Ready,
                None,
                CloseCause::Explicit,
                created(false),
            ),
            // The whole decoded record, nested identities included.
            (
                "contradictory record, another platform's nested identity, live",
                Record::ConflictingNested,
                live,
                SessionState::Ready,
                None,
                CloseCause::Explicit,
                created(false),
            ),
            // Another session's or an unbound record's process is not inspected.
            (
                "another session's owner, uninspectable",
                Record::Foreign,
                unknown,
                SessionState::Ready,
                None,
                CloseCause::Explicit,
                created(false),
            ),
            (
                "unbound owner, uninspectable",
                Record::Unbound,
                unknown,
                SessionState::Ready,
                None,
                CloseCause::Explicit,
                created(false),
            ),
            // A verified live owner of this session still permits the cleanup after a refused
            // reopen, through the close with a live owner; only the creation record refuses it.
            (
                "cleanup, bound, live",
                Record::Bound,
                live,
                SessionState::Ready,
                None,
                CloseCause::Cleanup,
                Answer::LiveOwner,
            ),
            (
                "cleanup, bound, exited",
                Record::Bound,
                exited,
                SessionState::Ready,
                None,
                CloseCause::Cleanup,
                Answer::Created {
                    explicit: false,
                    diagnosed: true,
                },
            ),
            (
                "cleanup, failed start",
                Record::Bound,
                exited,
                SessionState::Failed,
                Some(launch::Phase::Spawning),
                CloseCause::Cleanup,
                Answer::Created {
                    explicit: false,
                    diagnosed: true,
                },
            ),
        ];
        let surface = TerminalSession::new(terminal::TerminalKind::Herdr, "t7".into())
            .with_binding(Some("session-test".into()));
        for (label, record, process, state, phase, cause, expected) in rows {
            let observation = TestObservation::from_values(RecordValues {
                owner: owner_record(record),
                state,
                launch: phase.map(|phase| launch::Record {
                    schema: 1,
                    claim_token: "claim-test".into(),
                    deadline_unix_ms: 1,
                    phase,
                }),
            })
            .with_cause(cause)
            .with_owner_record(move |_| OwnerAttestation {
                control: if matches!(process(), ProcessObservation::Live(Attested::Incarnation)) {
                    ControlAttestation::Verified
                } else {
                    ControlAttestation::NotRecorded
                },
                ..attestation(process)
            })
            .with_presence(|| panic!("no Herdr row asks presence"));
            let observation = if matches!(record, Record::Damaged) {
                observation.with_read_owner(|| {
                    OwnerReading::Malformed(anyhow::anyhow!("invalid JSON in the owner record"))
                })
            } else {
                observation
            };
            let live_owner_row = matches!(expected, Answer::LiveOwner);
            let observation = observation.with_proof(move || {
                assert!(
                    live_owner_row,
                    "only a live owner's close asks the ownership proof"
                );
                Ok(())
            });
            #[cfg(any(target_os = "macos", target_os = "linux"))]
            let observation = observation
                .with_evidence(terminal::close_evidence(terminal::TerminalKind::Herdr))
                .with_pid_alive(|_| panic!("the PID probe decides nothing for a Herdr terminal"));
            let answer = match observation.decide(
                "session-test",
                &surface,
                crate::native::session::close::budget::close_deadline(),
            ) {
                Ok(TerminalCloseAuthority::CreatedSurface(evidence)) => Answer::Created {
                    explicit: evidence.explicit(),
                    diagnosed: evidence.generated_reason().is_some(),
                },
                Ok(TerminalCloseAuthority::LiveOwner) => Answer::LiveOwner,
                Ok(other) => panic!("{label}: {other:?}"),
                Err(_) => Answer::Refused,
            };
            assert_eq!(answer, expected, "{label}");
        }

        // Another session's handle is refused before anything is read about its owner.
        let foreign = surface.clone().with_binding(Some("session-other".into()));
        let observation = TestObservation::from_values(RecordValues {
            owner: owner_record(Record::Bound),
            state: SessionState::Ready,
            launch: None,
        })
        .with_owner_record(|_| panic!("a foreign handle observes no owner"))
        .with_presence(|| panic!("a foreign handle asks no presence"))
        .with_proof(|| panic!("a foreign handle asks no proof"));
        assert!(
            observation
                .decide(
                    "session-test",
                    &foreign,
                    crate::native::session::close::budget::close_deadline(),
                )
                .is_err()
        );
        assert!(
            !observation.calls().contains(&"read-owner"),
            "{:?}",
            observation.calls()
        );
    }

    #[test]
    fn r1_c6_windows_surface_failed_start_consumes_mismatch_projection() {
        let root = tempfile::tempdir().unwrap();
        let store = crate::native::session::Store::open_unchecked(root.path());
        store
            .write_owner(&NativeSessionOwner {
                pid: 4242,
                managed_session_id: Some("session-test".into()),
                ..Default::default()
            })
            .unwrap();
        crate::native::session::update_status(root.path(), SessionState::Failed, None, None)
            .unwrap();
        store
            .record(CoreRecord::Launch)
            .write_json(&launch::Record {
                schema: 1,
                claim_token: "claim-test".into(),
                deadline_unix_ms: 1,
                phase: launch::Phase::Spawning,
            })
            .unwrap();
        let surface: TerminalSession = serde_json::from_value(serde_json::json!({
            "terminal":"windows-console", "session_id":"4242", "managed_session_id":"session-test"
        }))
        .unwrap();
        let deadline = crate::native::session::close::budget::close_deadline();
        let observation =
            TestObservation::on_records(root.path(), "session-test", &surface, deadline)
                .with_presence(|| panic!("projection does not inspect surface"))
                .with_owner_record(|_| crate::native::session::owner::tests::reused_attestation())
                .with_proof(|| panic!("failed-start route"));
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        let observation = observation
            .with_pid_alive(|_| panic!("failed-start route"))
            .with_close_intent(|| panic!("failed-start route"))
            .with_attest(|| panic!("failed-start route"))
            .with_group_gone(|_| panic!("failed-start route"));
        let authority = observation
            .decide("session-test", &surface, deadline)
            .unwrap();
        assert_eq!(authority, TerminalCloseAuthority::SurfaceOnly);
        // The failed-start projection consults the Owner record, then reads the launch record
        // and the status in that order, from the real Records, and observes the owner once.
        let mut reads = vec![];
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        reads.push("teardown-intent");
        reads.extend(["read-owner", "launch", "status", "owner-record"]);
        assert_eq!(observation.calls(), reads);
    }

    // The close transaction hands the decision the Owner record it read after claiming the
    // handle. A writer that ignores the lifecycle lock replaces the record while the decision
    // runs: the decision keeps the record it was handed, and the fresh ownership proof, which
    // reads the record again, refuses the replacement before any action. The handle stays for a
    // retry. On Linux no kind outside a core that keeps its terminals reaches the close
    // transaction without being a copy.
    #[cfg(any(windows, target_os = "macos"))]
    #[test]
    fn a_record_replaced_during_the_close_fails_its_fresh_proof() {
        use crate::native::session::Store;
        const ID: &str = "session-test";
        let root = tempfile::tempdir().unwrap();
        let directory = root.path().join(ID);
        std::fs::create_dir(&directory).unwrap();
        let store = Store::open_unchecked(&directory);
        crate::native::session::update_status(&directory, SessionState::Ready, None, None).unwrap();
        #[cfg(windows)]
        let kind = terminal::TerminalKind::WindowsConsole;
        #[cfg(target_os = "macos")]
        let kind = terminal::TerminalKind::Ghostty;
        let owner = owner_record(Record::Bound).unwrap();
        #[cfg(target_os = "macos")]
        let owner = NativeSessionOwner {
            terminal_tty: Some("/dev/test".into()),
            terminal_tty_device: Some(1),
            process_group: Some(4242),
            terminal_process_group: Some(4242),
            ..owner
        };
        store.write_owner(&owner).unwrap();
        let surface = TerminalSession::new(kind, "42".into()).with_binding(Some(ID.into()));
        store
            .record(CoreRecord::Terminal)
            .write_json(&surface)
            .unwrap();
        let handle = store.record(CoreRecord::Terminal).bytes().unwrap();
        let foreign = NativeSessionOwner {
            managed_session_id: Some("session-foreign".into()),
            ..owner.clone()
        };
        let live = || OwnerAttestation {
            process: ProcessObservation::Live(Attested::Incarnation),
            control: ControlAttestation::Verified,
            pid_alive: Some(true),
        };
        let deadline = crate::native::session::close::budget::close_deadline();
        let error = crate::native::session::close::close_for_cause(
            &store,
            None,
            CloseCause::Explicit,
            deadline,
            |_| live(),
            |surface, reading| {
                let mut reading = Some(reading);
                // The decision's observation of the owner's process is where the record changes.
                let replace = || store.write_owner(&foreign).unwrap();
                let observation = TestObservation::on_records(&directory, ID, surface, deadline)
                    .with_read_owner(move || {
                        reading
                            .take()
                            .expect("the decision consults its Owner once")
                            .into()
                    })
                    .with_presence(|| Ok(false));
                #[cfg(windows)]
                {
                    struct NoCalls;
                    impl terminal::windows_dispatch::Adapters for NoCalls {
                        fn adapter(
                            &self,
                            _: terminal::TerminalKind,
                        ) -> Result<&dyn terminal::windows_dispatch::WindowsTerminalAdapter>
                        {
                            panic!("a refused close reached an adapter");
                        }
                    }
                    let observation = observation
                        .with_console_owner(|_| {
                            replace();
                            ProcessObservation::Live(Attested::Incarnation)
                        })
                        .with_proof(|| {
                            terminal::ownership::verified_windows_native_owner(&directory, ID)
                                .map(|_| ())
                        });
                    close_windows_owned_surface_with(
                        || decide(&observation, ID, surface, deadline),
                        &NoCalls,
                        &directory,
                        surface,
                        deadline,
                    )
                }
                #[cfg(target_os = "macos")]
                {
                    use terminal::ownership::{NativeProcessIdentity, ProcessBirth};
                    use terminal::posix_ownership::{
                        ProcessReads, verified_posix_terminal_owner_with,
                    };
                    let identity = |pid| {
                        Ok(NativeProcessIdentity {
                            pid,
                            parent_pid: 1,
                            terminal_tty_device: 1,
                            process_group: 4242,
                            terminal_process_group: 4242,
                            birth: ProcessBirth::Macos(1_790_000_000, 42),
                        })
                    };
                    let tty_device = |_: &Path| Ok(1);
                    let reads = ProcessReads {
                        identity: &identity,
                        tty_device: &tty_device,
                    };
                    let verify = || {
                        verified_posix_terminal_owner_with(&directory, ID, surface, None, reads)
                            .map(|_| ())
                    };
                    let observation = observation
                        .with_owner_record(|_| {
                            replace();
                            live()
                        })
                        .with_evidence(terminal::close_evidence(kind))
                        .with_proof(verify)
                        .with_attest(verify);
                    close_owned_surface_with(
                        || decide(&observation, ID, surface, deadline),
                        || panic!("a refused close ended no owner"),
                        |_| panic!("a refused close reached an adapter"),
                        deadline,
                    )
                }
            },
        )
        .unwrap_err();
        assert_eq!(
            format!("{error:#}"),
            "native-session owner is not bound to this managed session"
        );
        assert_eq!(store.record(CoreRecord::Terminal).bytes().unwrap(), handle);
        assert!(
            store
                .record(CoreRecord::TerminalClosing)
                .bytes()
                .unwrap()
                .is_none()
        );
    }

    // A kind whose core keeps its terminals consults the Owner record the close transaction read
    // once. One that could not be read verifies no live owner, so the close takes the creation
    // record, with the read's failure kept for the refusal of a running terminal.
    #[test]
    fn a_core_kept_terminal_consults_its_owner_record_once() {
        let root = tempfile::tempdir().unwrap();
        let store = crate::native::session::Store::open_unchecked(root.path());
        crate::native::session::update_status(root.path(), SessionState::Ready, None, None)
            .unwrap();
        std::fs::create_dir(store.record(CoreRecord::Owner).path()).unwrap();
        let surface = TerminalSession::new(terminal::TerminalKind::Herdr, "t7".into())
            .with_binding(Some("session-test".into()));
        let deadline = crate::native::session::close::budget::close_deadline();
        let observation =
            TestObservation::on_records(root.path(), "session-test", &surface, deadline)
                .with_presence(|| panic!("an unreadable owner record asks no presence"))
                .with_proof(|| panic!("an unreadable owner record asks no proof"));
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        let observation =
            observation.with_evidence(terminal::close_evidence(terminal::TerminalKind::Herdr));
        let result = observation.decide("session-test", &surface, deadline);
        let Ok(TerminalCloseAuthority::CreatedSurface(evidence)) = &result else {
            panic!("{result:?}");
        };
        let unverified = evidence.unverified().unwrap_or_default();
        assert!(
            unverified.contains("its owner record could not be read"),
            "{unverified}"
        );
        let calls = observation.calls();
        assert_eq!(
            calls.iter().filter(|call| **call == "read-owner").count(),
            1,
            "{calls:?}"
        );
    }
}
