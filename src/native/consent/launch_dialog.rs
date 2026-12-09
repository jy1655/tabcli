use super::authority::{Authority, Consented, authority};
use super::record::{self, LAUNCH_OPTION_UNAVAILABLE, Restore, transition};
use super::store::{Environment, Trust, user_home};
use crate::native::clock::{Clock, SystemClock};
use crate::native::delivery::verify_terminal_surface_ownership_until;
use crate::native::session::{Reader, schema::SessionManifest};
use crate::native::{provider, terminal};
use agent_bridge::FirstPartyCli;
use anyhow::{Result, bail, ensure};
use std::path::Path;
use std::time::{Duration, Instant};

/// Whether the session was launched under the provider's bypass option.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(in crate::native) enum Bypass {
    On,
    Off,
}

/// The facts of one launch that a provider's launch-dialog policy receives, once.
#[derive(Clone, Copy, Debug)]
pub(in crate::native) struct LaunchFacts<'a> {
    pub(in crate::native) directory: &'a Path,
    pub(in crate::native) workspace: &'a Path,
    pub(in crate::native) bypass: Bypass,
}

/// How a provider adapter treats its provider's startup workspace dialog. Each adapter
/// states its own answer; there is no shared default.
pub(in crate::native) enum LaunchDialogSupport<'a> {
    /// The adapter never answers the dialog, and a launch reads no record for it.
    NotAnswered,
    /// The adapter answers the exact dialog that its policy for the launch recognizes.
    Answered(&'a dyn LaunchDialogAnswerer),
}

/// An adapter's launch-dialog policy, built for one launch from that launch's facts.
pub(in crate::native) trait LaunchDialogAnswerer {
    fn policy<'a>(&'a self, launch: LaunchFacts<'a>) -> Box<dyn LaunchDialogPolicy + 'a>;
}

/// One launch's answers about its provider's startup workspace dialog.
pub(in crate::native) trait LaunchDialogPolicy {
    /// The guarded key that answers this exact screen, or `None` for any other screen. A
    /// policy may recognize a dialog variant only under bypass; it never widens what a
    /// variant asks.
    fn dialog_key(&self, screen: &str) -> Option<terminal::DialogKey>;
    /// Whether this provider already trusts the workspace through its own repository entry.
    /// This evidence can stop the wait and grants no dialog response.
    fn repository_is_trusted(&self, env: &Environment) -> bool;
    /// How a launch under bypass learns that the provider started without the dialog.
    /// `None` when the bypass option does not change whether the provider shows it.
    fn bypass_start(&self) -> Option<&dyn BypassStart>;
    /// How long a matching screen must stay unchanged before the one response.
    fn settle(&self) -> Duration;
}

/// The provider's own report, read from the session's records, that it started past its
/// launch dialogs.
pub(in crate::native) trait BypassStart {
    fn started(&self) -> Result<ProviderStart>;
    /// The adapter's diagnostic for a launch that reached its deadline unanswered and
    /// unstarted.
    fn not_started(&self) -> String;
}

/// What a provider's start report says about one launch.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(in crate::native) enum ProviderStart {
    /// This launch has no start report.
    NoSignal,
    /// The provider has not reported its start yet.
    NotStarted,
    /// The provider reported its start: no dialog is open.
    Started,
}

/// Whether a surface takes a guarded dialog key. A launch asks its surface once.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum GuardedKey {
    Taken,
    /// The surface takes no guarded key; `surface` names it in the refusal.
    NotTaken {
        surface: &'static str,
    },
}

// The session record's applied values that the dialog step writes or reads as its own.
const RESPONSE_PENDING: &str = "workspace-dialog-response-pending";
const RESPONSE_CONFIRMED: &str = "provider-workspace-dialog";

// The one guarded response. The pending transition is written only while the record still
// holds the applied value the step assessed (`assessed`), never over a pending value, and under
// the record's lock taken by the step's deadline; the dispatch callback
// asks the authority again after that write.
fn respond_to_workspace_dialog(
    directory: &Path,
    guarded_key: GuardedKey,
    assessed: Option<&str>,
    deadline: Instant,
    input: &terminal::GuardedDialogInput,
    dispatch: impl FnOnce(&terminal::GuardedDialogInput) -> Result<bool>,
) -> Result<bool> {
    if let GuardedKey::NotTaken { surface } = guarded_key {
        bail!(
            "the workspace trust dialog cannot be answered with a guarded key in {surface}; no key was sent; use the provider's own workspace trust prompt, then launch again"
        );
    }
    if assessed == Some(RESPONSE_PENDING)
        || !transition(
            directory,
            assessed,
            Some(RESPONSE_PENDING),
            deadline,
            Instant::now,
        )?
    {
        bail!("workspace consent changed before trust dialog response");
    }
    dispatch(input)
}

pub(in crate::native) fn complete_launch(
    directory: &Path,
    target: FirstPartyCli,
    session: &terminal::TerminalSession,
    expected_claim: &str,
    deadline: Instant,
) -> Result<()> {
    LaunchDialog {
        directory,
        target,
        expected_claim,
        deadline,
    }
    .complete(
        provider::launch_dialog(target),
        &Environment::current(),
        &mut SystemClock,
        &mut TerminalDialogSurface { directory, session },
    )
}

pub(super) trait DialogSurface {
    fn guarded_key(&self) -> GuardedKey;
    // `session_id` is the manifest's id, which the surface's owner record must name.
    fn screen(&mut self, session_id: &str, deadline: Instant) -> Result<String>;
    fn answer(&mut self, input: &terminal::GuardedDialogInput, deadline: Instant) -> Result<bool>;
}

struct TerminalDialogSurface<'a> {
    directory: &'a Path,
    session: &'a terminal::TerminalSession,
}

impl DialogSurface for TerminalDialogSurface<'_> {
    fn guarded_key(&self) -> GuardedKey {
        if terminal::guards_dialog_input(self.session.kind) {
            GuardedKey::Taken
        } else {
            GuardedKey::NotTaken {
                surface: self.session.kind.display_name(),
            }
        }
    }

    fn screen(&mut self, session_id: &str, deadline: Instant) -> Result<String> {
        verify_terminal_surface_ownership_until(
            self.directory,
            session_id,
            self.session,
            deadline,
            deadline.saturating_duration_since(Instant::now()),
        )?;
        terminal::read_screen(self.session, deadline)
    }

    fn answer(&mut self, input: &terminal::GuardedDialogInput, deadline: Instant) -> Result<bool> {
        terminal::guarded_dialog_input(self.directory, self.session, input, deadline)
    }
}

pub(super) struct LaunchDialog<'a> {
    pub(super) directory: &'a Path,
    pub(super) target: FirstPartyCli,
    pub(super) expected_claim: &'a str,
    pub(super) deadline: Instant,
}

// What the wait for an open dialog works with, decided once before it starts.
struct OpenDialog<'a> {
    manifest: &'a SessionManifest,
    policy: &'a dyn LaunchDialogPolicy,
    // Set only for a launch under bypass whose provider has not reported its start yet.
    bypass_start: Option<&'a dyn BypassStart>,
    guarded_key: GuardedKey,
}

// A test's hook that runs at the start of every liveness check of the dialog step, with whether
// the step has responded: a test lets time pass during that check there.
#[cfg(test)]
type LivenessHook = Box<dyn FnMut(bool)>;

#[cfg(test)]
thread_local! {
    static DURING_LIVENESS_CHECK: std::cell::RefCell<Option<LivenessHook>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
pub(super) fn during_liveness_check(hook: Option<LivenessHook>) {
    DURING_LIVENESS_CHECK.with(|slot| *slot.borrow_mut() = hook);
}

fn require_launch_dialog_live(directory: &Path, responded: bool) -> Result<()> {
    #[cfg(test)]
    DURING_LIVENESS_CHECK.with(|slot| {
        if let Some(hook) = slot.borrow_mut().as_mut() {
            hook(responded);
        }
    });
    let status = Reader::open_unchecked(directory)
        .status()
        .map_err(|error| launch_dialog_error(error, responded))?;
    if status.state.ended() {
        let detail = if responded {
            "after the one workspace trust response; the provider may have taken it as No"
        } else {
            "before the workspace trust response"
        };
        return Err(launch_dialog_error(
            format!("the session is {} {detail}", status.state),
            responded,
        ));
    }
    Ok(())
}

impl LaunchDialog<'_> {
    /// The launch's workspace dialog step: whether it waits for the provider's dialog at
    /// all, then the wait and the one guarded response.
    pub(super) fn complete(
        &self,
        support: LaunchDialogSupport<'_>,
        env: &Environment,
        clock: &mut impl Clock,
        surface: &mut dyn DialogSurface,
    ) -> Result<()> {
        let LaunchDialogSupport::Answered(answerer) = support else {
            return Ok(());
        };
        let &Self {
            directory, target, ..
        } = self;
        require_launch_dialog_live(directory, false)?;
        // One typed answer decides the step. A key only for exact consent that the launch did
        // not already apply through the target's own launch option: then the provider was told
        // to trust the workspace and its adapter's input gate waits for its own evidence. Never
        // for inherited consent: it never grants a key that saves provider trust.
        let authority = authority(directory, target, env)?;
        match dialog_consent(&authority, target)
            .map_err(|error| launch_dialog_error(error, false))?
        {
            DialogConsent::Answerable => {}
            DialogConsent::NoKey => return Ok(()),
        }
        let manifest = Reader::open_unchecked(directory).manifest()?;
        let bypass = if manifest.yolo {
            Bypass::On
        } else {
            Bypass::Off
        };
        let policy = answerer.policy(LaunchFacts {
            directory,
            workspace: &manifest.workspace,
            bypass,
        });
        let guarded_key = surface.guarded_key();
        // Under bypass the provider may show no dialog, and then its trust store never
        // changes: only its own start report ends the wait. A launch without that report
        // keeps the dialog unanswered, as before the report existed. A surface that takes
        // no guarded key cannot answer the dialog, and reading it is refused: a launch under
        // bypass there waits for the provider's readiness as it did before the start signal
        // existed, and that wait's diagnostic names the dialog as a possibility.
        let bypass_start = match policy.bypass_start() {
            Some(signal) if bypass == Bypass::On => {
                if guarded_key != GuardedKey::Taken {
                    return Ok(());
                }
                match signal.started()? {
                    ProviderStart::NoSignal | ProviderStart::Started => return Ok(()),
                    ProviderStart::NotStarted => Some(signal),
                }
            }
            _ => None,
        };
        self.wait_and_respond(
            OpenDialog {
                manifest: &manifest,
                policy: policy.as_ref(),
                bypass_start,
                guarded_key,
            },
            env,
            clock,
            surface,
        )
    }

    fn wait_and_respond(
        &self,
        dialog: OpenDialog<'_>,
        env: &Environment,
        clock: &mut impl Clock,
        surface: &mut dyn DialogSurface,
    ) -> Result<()> {
        let &Self {
            directory,
            target,
            expected_claim,
            deadline,
        } = self;
        let OpenDialog {
            manifest,
            policy,
            bypass_start,
            guarded_key,
        } = dialog;
        user_home(env)?;
        let expires_unix_ms = crate::native::session::primitives::unix_ms()
            + deadline.saturating_duration_since(clock.now()).as_millis();
        let settle = policy.settle();
        let mut stable: Option<(String, Instant)> = None;
        let mut responded = false;
        loop {
            require_launch_dialog_live(directory, responded)?;
            let trusted = matches!(
                provider::workspace_trust(target, &manifest.workspace, env, None)
                    .map_err(|error| launch_dialog_error(error, responded))?,
                Trust::Trusted(_)
            ) || (!responded && policy.repository_is_trusted(env));
            // The time of a confirmation is the time of the store read that shows it, taken before
            // the liveness check that follows.
            let confirmed_at = (trusted && responded).then(|| clock.now());
            require_launch_dialog_live(directory, responded)?;
            if trusted {
                if let Some(confirmed_at) = confirmed_at {
                    // Recorded only within the step's deadline: a confirmation first observed at or
                    // after it is reported as
                    // observed late. A confirmation observed in time whose record cannot take it
                    // in time (the lock held until the deadline, or the deadline reached once the
                    // lock is held, on the same clock and boundary as here, also during the
                    // liveness check above) is reported as confirmed with its recording failed.
                    // Nothing is sent again either way, and the pending
                    // marker stays.
                    if confirmed_at >= deadline {
                        bail!(
                            "provider trust was observed confirmed after the step's deadline; the TAB applied marker was not recorded; no input was retried"
                        );
                    }
                    transition(
                        directory,
                        Some(RESPONSE_PENDING),
                        Some(RESPONSE_CONFIRMED),
                        deadline,
                        || clock.now(),
                    )
                    .and_then(|recorded| {
                        ensure!(
                            recorded,
                            "the session's consent record no longer holds this step's pending response"
                        );
                        Ok(())
                    })
                    .map_err(|error| {
                        error.context("provider trust is confirmed; recording the TAB applied marker failed; no input was retried")
                    })?;
                }
                return Ok(());
            }
            if clock.now() >= deadline {
                // Under bypass an unanswered wait is not a trust failure: the provider may
                // show no dialog and never report its start. The delivery cannot say so
                // after the deadline, so the adapter's own diagnostic ends the launch here.
                if let Some(signal) = bypass_start
                    && !responded
                {
                    return Err(launch_dialog_error(signal.not_started(), false));
                }
                return Err(launch_dialog_error(
                    "workspace trust was not confirmed before the deadline; inspect workspace_consent and the managed terminal",
                    responded,
                ));
            }
            if !responded {
                // The provider started without the dialog: nothing to answer, and its
                // store will not change. After a response only the store confirms trust.
                if let Some(signal) = bypass_start
                    && signal
                        .started()
                        .map_err(|error| launch_dialog_error(error, false))?
                        == ProviderStart::Started
                {
                    return Ok(());
                }
                self.require_answerable(env)?;
                let screen = surface
                    .screen(&manifest.id, deadline)
                    .map_err(|error| launch_dialog_error(error, false))?;
                let observed_at = clock.now();
                require_launch_dialog_live(directory, false)?;
                if let Some(key) = policy.dialog_key(&screen) {
                    let since = match &stable {
                        Some((previous, since)) if previous == &screen => *since,
                        _ => {
                            stable = Some((screen.clone(), observed_at));
                            observed_at
                        }
                    };
                    if observed_at.saturating_duration_since(since) < settle {
                        let remaining = deadline.saturating_duration_since(clock.now());
                        clock.sleep(Duration::from_millis(200).min(remaining));
                        continue;
                    }
                    let assessed = self.require_answerable(env)?;
                    require_launch_dialog_live(directory, false)?;
                    if clock.now() >= deadline {
                        continue;
                    }
                    let mut attempted = false;
                    // Every path that proves the key unsent returns the record from this step's
                    // own pending value to what the step assessed; only a
                    // dispatch that may have sent the key keeps it. A record that another writer
                    // already changed is left as it is. A restore that fails (the lock held until
                    // the deadline, the record not writable) ends the step and says so with the
                    // unsent key; the pending value then refuses any later
                    // attempt.
                    // A value another writer put there is kept, and the step stops.
                    let restore = || match record::restore(
                        directory,
                        RESPONSE_PENDING,
                        assessed.as_deref(),
                        deadline,
                    ) {
                        Ok(Restore::Restored | Restore::Assessed) => None,
                        Ok(Restore::ChangedBy(value)) => Some(format!(
                            "the key was not sent, and the pending response marker was changed by another writer (now {})",
                            value.as_deref().unwrap_or("none")
                        )),
                        Err(error) => Some(format!(
                            "the key was not sent, and the pending response marker could not be restored ({error:#})"
                        )),
                    };
                    let unsent = |error: anyhow::Error| match restore() {
                        Some(failed) => error.context(failed),
                        None => error,
                    };
                    responded = respond_to_workspace_dialog(
                        directory,
                        guarded_key,
                        assessed.as_deref(),
                        deadline,
                        &terminal::GuardedDialogInput {
                            screen,
                            key,
                            expected_claim: Some(expected_claim.to_owned()),
                            expires_unix_ms: Some(expires_unix_ms),
                        },
                        |input| {
                            require_launch_dialog_live(directory, false).map_err(unsent)?;
                            if clock.now() >= deadline {
                                return Err(unsent(anyhow::anyhow!(
                                    "workspace trust response deadline expired before dispatch"
                                )));
                            }
                            // The authority's yes is consumed here, after the pending write and
                            // immediately before the key: exact consent with this step's own
                            // pending record. The policy also checks that the captured dialog
                            // still qualifies under the provider's workspace scope rules.
                            let now = authority(directory, target, env).map_err(unsent)?;
                            if now.verdict != Ok(Consented::Exact)
                                || now.applied.as_deref() != Some(RESPONSE_PENDING)
                                || policy.dialog_key(&input.screen) != Some(key)
                            {
                                return Err(unsent(anyhow::anyhow!(
                                    "workspace consent changed before trust dialog response"
                                )));
                            }
                            if clock.now() >= deadline {
                                return Err(unsent(anyhow::anyhow!(
                                    "workspace trust response deadline expired before dispatch"
                                )));
                            }
                            attempted = true;
                            match surface.answer(input, deadline) {
                                // The surface saw a changed screen and sent nothing.
                                Ok(false) => match restore() {
                                    Some(failed) => {
                                        attempted = false;
                                        Err(anyhow::anyhow!(
                                            "the screen changed before the key; {failed}"
                                        ))
                                    }
                                    None => Ok(false),
                                },
                                Err(error) if error.is::<terminal::StaleDialogClaim>() => {
                                    Err(unsent(error))
                                }
                                other => other,
                            }
                        },
                    )
                    .map_err(|error| {
                        let attempted = attempted && !error.is::<terminal::StaleDialogClaim>();
                        launch_dialog_error(error, attempted)
                    })?;
                    if !responded {
                        stable = None;
                    }
                    require_launch_dialog_live(directory, responded)?;
                } else {
                    stable = None;
                }
            }
            let remaining = deadline.saturating_duration_since(clock.now());
            clock.sleep(Duration::from_millis(200).min(remaining));
        }
    }
}

// Whether the launch dialog step may answer the dialog with a key.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum DialogConsent {
    Answerable,
    NoKey,
}

// The step's reading of the one typed authority result, with every applied value handled
// explicitly. No key for no consent or inherited consent, for consent that the launch applied
// through the target's own option, or once the provider confirmed an earlier answer. For a
// target whose adapter declares a launch option, the key remains only for a launch that
// recorded the option as unavailable (a provider positively identified as older); an
// inconclusive launch never falls back to it. Eligibility comes from what the launch recorded,
// never from the dialog step's own pending value: a pending response that this step reads here
// is not its own (it reads the record only before its own write), so it refuses, as do another
// adapter's launch option and a value the step does not know.
fn dialog_consent(authority: &Authority, target: FirstPartyCli) -> Result<DialogConsent> {
    let Ok(consented) = authority.verdict else {
        return Ok(DialogConsent::NoKey);
    };
    let own = provider::applied_marker(target);
    let applied = authority.applied.as_deref();
    let legacy = match applied {
        Some(marker) if own == Some(marker) => return Ok(DialogConsent::NoKey),
        Some(marker) if provider::launch_trust_markers().any(|known| known == marker) => {
            bail!("the session's consent record names another provider's launch option ({marker})")
        }
        Some(RESPONSE_CONFIRMED) => return Ok(DialogConsent::NoKey),
        Some(RESPONSE_PENDING) => bail!(
            "a trust dialog response is already pending for this session (another attempt owns it, or its key may have been sent)"
        ),
        None => false,
        Some(LAUNCH_OPTION_UNAVAILABLE) if own.is_some() => true,
        Some(other) => {
            bail!("the session's consent record holds an unknown launch value ({other})")
        }
    };
    if consented != Consented::Exact || (own.is_some() && !legacy) {
        return Ok(DialogConsent::NoKey);
    }
    Ok(DialogConsent::Answerable)
}

impl LaunchDialog<'_> {
    // Before reading the screen and again before the pending write: the authority still finds
    // exact consent that the step may answer. Returns the applied value it assessed.
    fn require_answerable(&self, env: &Environment) -> Result<Option<String>> {
        let authority = authority(self.directory, self.target, env)
            .map_err(|error| launch_dialog_error(error, false))?;
        let consent = dialog_consent(&authority, self.target)
            .map_err(|error| launch_dialog_error(error, false))?;
        if consent != DialogConsent::Answerable {
            bail!("workspace consent changed before trust dialog response; no response sent");
        }
        Ok(authority.applied)
    }
}

fn launch_dialog_error(error: impl std::fmt::Display, responded: bool) -> anyhow::Error {
    let evidence = if responded {
        "possible response; trust unconfirmed; no input was retried"
    } else {
        "no response sent"
    };
    anyhow::anyhow!("{error:#}; {evidence}")
}

#[cfg(test)]
mod tests;
