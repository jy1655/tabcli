use self::delivery::{Console, Io, Runtime, deliver_terminal_turn};
use self::diagnostics::{input_receipt_check, tool_confirmation_check, workspace_trust_check};
use self::readiness::ReadinessTiming;
use self::turn::{
    cancel_pending_turn, correlated_prompt, install_pending_turn, read_pending_turn,
    terminal_correlated_prompt,
};
use crate::native::delivery as native_delivery;
use crate::native::delivery::{
    Outcome, Prepared, Readiness, SurfaceInput, Transport, TransportFacts, TurnContext,
};
use crate::native::diagnostics::vocabulary::{CheckId, Reason};
use crate::native::provider::{
    ActiveWatcher, CompletionWatcher, InitialPromptDisposition, LaunchContext, LaunchPlan,
    NativeProviderAdapter, ReopenSupport,
};
use crate::native::session::{Reader, turn as session_turn};
use crate::native::terminal;
use agent_bridge::{
    FirstPartyCli, provider_effort_args, provider_launch_args, provider_model_args,
};
use anyhow::{Context, Result, bail};
use monitor::AgyMonitor;
use std::cell::RefCell;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::Duration;

mod delivery;
mod diagnostics;
mod evidence;
mod log;
mod monitor;
mod readiness;
mod receipt;
mod trust;
mod turn;

#[cfg(test)]
mod test_support;

pub(super) static ADAPTER: AgyAdapter = AgyAdapter;

// Agy's home: its settings, which hold the trust store, under the user home. The brain
// root beside them is resolved by the monitor with its own requirement.
#[derive(Debug)]
struct Home {
    settings: PathBuf,
}

impl Home {
    fn resolve(env: &super::super::consent::Environment) -> Result<Self> {
        let home = super::super::consent::user_home(env)?;
        Ok(Self {
            settings: PathBuf::from(home).join(".gemini/antigravity-cli/settings.json"),
        })
    }
}

pub(super) struct AgyAdapter;

fn launch_environment_removals() -> &'static [&'static str] {
    static REMOVALS: LazyLock<Vec<&'static str>> = LazyLock::new(|| {
        [
            super::codex::CODEX_CALLER_SESSION_MARKERS,
            super::claude::caller_identity_markers(),
        ]
        .concat()
    });
    &REMOVALS
}

const TRANSCRIPT_FILE: &str = "transcript.jsonl";
const FULL_TRANSCRIPT_FILE: &str = "transcript_full.jsonl";

// Accept only the known model-family footer after the exact trust dialog; other trailing text
// leaves it to the user. See docs/verification/2026-10-01-bug-triage.md.
const AGY_MODEL_LABEL_PREFIXES: [&str; 3] = ["Gemini ", "Claude ", "GPT-"];

// The dialog answer is the fallback for an Agy older than `SESSION_SETTINGS_FLOOR` launched with
// exact consent: answer only the exact managed dialog and verify the saved decision. A launch
// that applied the session-only settings, or whose consent is inherited, takes no key. Remove
// this fallback once the supported Agy versions all take the settings.
fn agy_trust_prompt_key(screen: &str, workspace: &Path) -> Option<terminal::DialogKey> {
    let lines: Vec<_> = screen
        .lines()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    let start = lines.iter().rposition(|s| *s == "Accessing workspace:")?;
    let lines = &lines[start..];
    let key = super::super::consent::native_key(workspace).ok()?;
    if lines.len() < 7
        || lines[1] != key
        || lines[2] != "Do you trust the contents of this project?"
        || lines[3] != "Antigravity CLI requires permission to read, edit, and execute files here."
        || lines[4] != "> Yes, I trust this folder"
        || lines[5] != "No, exit"
        || lines[6] != "↑/↓ Navigate · enter Confirm"
        || lines[7..].iter().any(|line| {
            !AGY_MODEL_LABEL_PREFIXES
                .iter()
                .any(|prefix| line.starts_with(prefix))
        })
    {
        return None;
    }
    Some(terminal::DialogKey::Enter)
}

// Agy's launch-dialog policy: Agy answers its exact workspace trust prompt. The bypass option
// does not decide whether Agy shows that prompt and Agy reports no start of its own, so a
// launch under `--yolo` checks the prompt as one without, answering at its first observation.
struct AgyLaunchDialog;

impl crate::native::consent::LaunchDialogAnswerer for AgyLaunchDialog {
    // The policy reads only the screen and the launch workspace at the dialog: nothing to record
    // before spawn.
    fn before_spawn(&self, _launch: crate::native::consent::LaunchFacts<'_>) -> Result<()> {
        Ok(())
    }

    fn policy<'a>(
        &'a self,
        launch: crate::native::consent::LaunchFacts<'a>,
    ) -> Box<dyn crate::native::consent::LaunchDialogPolicy + 'a> {
        Box::new(AgyDialogPolicy {
            workspace: launch.workspace,
        })
    }
}

struct AgyDialogPolicy<'a> {
    workspace: &'a Path,
}

impl crate::native::consent::LaunchDialogPolicy for AgyDialogPolicy<'_> {
    fn dialog_key(&self, screen: &str) -> Option<terminal::DialogKey> {
        agy_trust_prompt_key(screen, self.workspace)
    }

    fn repository_is_trusted(&self, _env: &crate::native::consent::Environment) -> bool {
        false
    }

    fn bypass_start(&self) -> Option<&dyn crate::native::consent::BypassStart> {
        None
    }

    fn settle(&self) -> Duration {
        Duration::ZERO
    }
}

// Agy 1.2.10 writes a presence lock for every conversation but no running process holds it,
// so presence cannot prove ownership, and the transcript monitor binds only to a newly
// created conversation. Replace this refusal when Agy exposes a live-session registry or
// held lock and a resumable transcript marker.
const AGY_REOPEN_UNSUPPORTED: &str = "reopen unsupported: Agy exposes no verifiable ownership evidence for a conversation (presence locks are not held by the running process) and its transcript monitor binds only to a newly created conversation";

fn send_initial_prompt<R: Runtime>(
    turn: &TurnContext<'_>,
    prompt_path: &Path,
    runtime: &mut R,
) -> terminal::TerminalSendResult {
    if cfg!(windows) {
        deliver_terminal_turn(
            turn,
            prompt_path,
            Some(WINDOWS_STARTUP_READINESS_TIMING),
            runtime,
        )
    } else {
        // Unreachable while the initial Transport is `LAUNCH_ARGUMENT` off
        // Windows; kept as the plain paste so the transport decision stays in one
        // place.
        let (clock, io) = runtime.split();
        delivery::check_before_input(turn.input_claim(), turn.deadline, clock)
            .map_err(terminal::TerminalSendFailure::not_sent)?;
        io.send(turn, prompt_path)
    }
}

fn terminal_initial_prompt(turn: &TurnContext<'_>) -> Result<String> {
    let pending = read_pending_turn(turn.directory)?
        .context("Agy initial turn correlation state is missing")?;
    delivery::check_pending_claim(&pending, turn.input_claim())?;
    terminal_correlated_prompt(turn.prompt, &pending, cfg!(windows))
}

fn send_terminal_follow_up<R: Runtime>(
    turn: &TurnContext<'_>,
    prompt_path: &Path,
    runtime: &mut R,
) -> terminal::TerminalSendResult {
    if cfg!(windows) {
        // The Windows initial paste already waited for startup readiness, so a
        // follow-up waits only for the trust evidence, as every paste does, then takes its
        // receipt offset and pastes.
        deliver_terminal_turn(turn, prompt_path, None, runtime)
    } else {
        // An argument prompt takes no paste evidence; each macOS follow-up needs trust, readiness
        // and a receipt before it can count as delivered. See docs/agents/agy.md.
        deliver_terminal_turn(
            turn,
            prompt_path,
            Some(MACOS_FOLLOW_UP_READINESS_TIMING),
            runtime,
        )
    }
}

fn prepare_terminal_follow_up(directory: &Path, prompt: &str, claim_token: &str) -> Result<String> {
    let pending = install_pending_turn(directory, claim_token)?;
    terminal_correlated_prompt(prompt, &pending, cfg!(windows))
}

struct AgyInitialPaste<R = Console> {
    runtime: RefCell<R>,
}
impl AgyInitialPaste<Console> {
    fn new() -> Self {
        Self {
            runtime: RefCell::new(Console::new()),
        }
    }
}
impl<R: Runtime> Transport for AgyInitialPaste<R> {
    fn facts(&self) -> TransportFacts {
        TransportFacts {
            name: "terminal-paste-fallback",
            readiness: Readiness::AfterLaunch {
                ready_delay: Duration::from_secs(0),
            },
            surface: Some(SurfaceInput {
                submit_count: 1,
                newline: terminal::ConsoleNewline::LineFeed,
            }),
        }
    }
    fn prepare(&self, turn: &TurnContext<'_>) -> Result<Prepared> {
        Ok(Prepared {
            prompt: terminal_initial_prompt(turn)?,
            correlation_id: None,
        })
    }
    fn send(&self, turn: &TurnContext<'_>, _: &Prepared, file: Option<&Path>) -> Outcome {
        send_initial_prompt(
            turn,
            file.expect("surface transport has a prompt file"),
            &mut *self.runtime.borrow_mut(),
        )
        .into()
    }
    fn discard_prepared(&self, _: &TurnContext<'_>, _: Option<&Prepared>) {}
}

// Replace this paste fallback when Agy exposes addressed interactive input.
struct AgyPaste<R = Console> {
    runtime: RefCell<R>,
}
impl AgyPaste<Console> {
    fn new() -> Self {
        Self {
            runtime: RefCell::new(Console::new()),
        }
    }
}
impl<R: Runtime> Transport for AgyPaste<R> {
    fn facts(&self) -> TransportFacts {
        TransportFacts {
            name: "terminal-paste-fallback",
            readiness: Readiness::AfterLaunch {
                ready_delay: Duration::ZERO,
            },
            surface: Some(SurfaceInput {
                submit_count: 1,
                newline: terminal::ConsoleNewline::LineFeed,
            }),
        }
    }
    fn prepare(&self, turn: &TurnContext<'_>) -> Result<Prepared> {
        Ok(Prepared {
            prompt: prepare_terminal_follow_up(turn.directory, turn.prompt, turn.claim_token)?,
            correlation_id: None,
        })
    }
    fn send(&self, turn: &TurnContext<'_>, _: &Prepared, file: Option<&Path>) -> Outcome {
        send_terminal_follow_up(
            turn,
            file.expect("surface transport has a prompt file"),
            &mut *self.runtime.borrow_mut(),
        )
        .into()
    }
    fn discard_prepared(&self, turn: &TurnContext<'_>, _: Option<&Prepared>) {
        let _ = cancel_pending_turn(turn.directory, turn.claim_token);
    }
}

impl NativeProviderAdapter for AgyAdapter {
    fn question_emissions(
        &self,
        _reader: &Reader,
        _receipt: &crate::native::session::requests::Receipt,
    ) -> Option<super::QuestionEmissions> {
        // Agy has no question emission observation today.
        None
    }

    fn completion_observation(&self, _reader: &Reader, _claim: &str) -> Option<serde_json::Value> {
        // Agy has no completion observation today.
        None
    }

    fn initial_wait_observation(&self) -> Option<super::InitialWaitObservation> {
        // Agy 1.5.32 or newer holds an argument-delivered request behind the trust dialog, but
        // no screen of that state has been measured. See docs/agents/agy.md.
        None
    }

    fn result_timeout_diagnostic(
        &self,
    ) -> Option<super::super::diagnostics::ResultTimeoutDiagnostic> {
        Some(super::super::diagnostics::ResultTimeoutDiagnostic {
            probe: false,
            detail: |check, request_id| {
                (check.reason_code.as_deref()
                    == Some(Reason::AGY_TOOL_CONFIRMATION_OBSERVED.name())
                    && check.request_id.as_deref() == Some(request_id))
                .then_some(check.detail.as_deref())
                .flatten()
            },
        })
    }

    fn launch_dialog(&self) -> crate::native::consent::LaunchDialogSupport<'static> {
        crate::native::consent::LaunchDialogSupport::Answered(&AgyLaunchDialog)
    }

    fn applied_marker(&self) -> Option<&'static str> {
        Some(APPLIED_MARKER)
    }

    fn follow_up_transport(&self) -> Box<dyn Transport> {
        Box::new(AgyPaste::new())
    }

    fn cancel_support(&self, _directory: &Path) -> Result<super::CancelSupport> {
        Ok(super::CancelSupport::Unsupported(
            "in this release the TAB integration for agy does not support cancel".to_owned(),
        ))
    }

    fn retire_claim(&self, _store: &crate::native::session::Store) -> Result<()> {
        // Nothing to retire: this adapter forwards no cancel, so none of its records carries
        // authority past the Claim, and the Report refuses a completion for a released Claim.
        Ok(())
    }

    fn follow_up_static(&self, _reader: &Reader) -> super::FollowUpStatic {
        // No record gate: workspace trust and log readiness are waited for at delivery.
        super::FollowUpStatic::Ok {
            unevaluated: &["agy_trust_store", "agy_log_readiness"],
        }
    }

    fn question_capability(&self, _reader: &Reader) -> super::QuestionCapability {
        super::QuestionCapability {
            emission: super::EmissionObservation::Unsupported("no_question_plugin"),
            response: super::QuestionResponse::Unsupported(super::NO_ADDRESSED_ANSWER_PATH),
        }
    }

    fn workspace_trust(
        &self,
        workspace: &Path,
        env: &super::super::consent::Environment,
        store: Option<&Path>,
    ) -> Result<super::super::consent::Trust> {
        use super::super::consent::{self, Evidence, Trust};
        let store = match store {
            Some(store) => store.to_path_buf(),
            None => Home::resolve(env)?.settings,
        };
        let Some(text) = consent::read_store(&store)? else {
            return Ok(Trust::Absent);
        };
        let config: serde_json::Value = serde_json::from_str(&text)?;
        let config = config
            .as_object()
            .context("Agy settings is not an object")?;
        let Some(entries) = config.get("trustedWorkspaces") else {
            return Ok(Trust::Absent);
        };
        let entries = entries
            .as_array()
            .context("Agy trustedWorkspaces is not an array")?;
        let key = consent::native_key(workspace)?;
        let entries = entries
            .iter()
            .map(|v| v.as_str().context("unknown Agy trustedWorkspaces entry"))
            .collect::<Result<Vec<_>>>()?;
        Ok(if entries.contains(&key.as_str()) {
            Trust::Trusted(Evidence {
                provider: "agy".into(),
                store,
                key,
            })
        } else {
            Trust::Absent
        })
    }

    // `workspace_trust` is already store-only: it resolves the store from `env`, reads that
    // file, and compares `workspace` as a string key.
    fn store_lists_trusted(
        &self,
        workspace: &Path,
        env: &super::super::consent::Environment,
        store: Option<&Path>,
    ) -> Result<bool> {
        Ok(matches!(
            self.workspace_trust(workspace, env, store)?,
            super::super::consent::Trust::Trusted(_)
        ))
    }

    // Agy keeps consent out of no folder beyond its store's answer.
    fn consent_target(
        &self,
        workspace: &Path,
        env: &super::super::consent::Environment,
    ) -> Result<super::super::consent::ConsentTarget> {
        Ok(super::super::consent::ConsentTarget::from_store(
            self.workspace_trust(workspace, env, None)?,
        ))
    }

    fn probe_environment_removals(&self) -> &'static [&'static str] {
        // An independent Agy launch and its descendants must not carry the caller's
        // Codex identity/shutdown context or Claude identity/inbox.
        launch_environment_removals()
    }

    fn diagnose(
        &self,
        context: super::super::diagnostics::Context<'_>,
    ) -> Vec<super::super::diagnostics::Check> {
        use super::super::diagnostics::{Availability::Unknown, Check};
        let mut checks = vec![
            Check::new(
                CheckId::AGY_FOLLOW_UP,
                Unknown,
                Reason::AGY_TERMINAL_FALLBACK,
                "Agy owns terminal-paste follow-up and transcript result monitoring. No verified first-party input path into a running interactive session is integrated. The Windows initial prompt and every macOS and Linux follow-up wait for Agy's own log to show startup readiness; a Windows follow-up skips that wait. Every paste requires a HandleUserInput receipt and waits until Agy's own trust store lists the exact workspace, or the session's launch configured Agy's session-only setting that trusts it while its consent still holds, and the session's own log shows that it loaded the workspace customizations; the trust is checked again immediately before the paste. On macOS and Linux, TAB passes the initial prompt as a launch argument. Before 1.5.32 Agy runs it behind the trust dialog. From 1.5.32 Agy waits for the answer and exits without running the prompt on a decline.",
                "Inspect the managed owner and terminal; retain this fallback until Agy offers a verified native path.",
            ),
            input_receipt_check(context.directory),
        ];
        // Session-scoped: only a launched session has a managed terminal that can
        // still show the trust dialog.
        if let Some(directory) = context.directory {
            checks.push(workspace_trust_check(
                context.workspace,
                context.environment,
                directory,
            ));
            checks.push(tool_confirmation_check(directory, context.environment));
        }
        checks
    }

    fn prepare_launch(&self, context: LaunchContext<'_>) -> Result<LaunchPlan> {
        prepare_launch_for_platform(context, cfg!(windows), &mut |directory| {
            super::super::consent::authority(
                directory,
                FirstPartyCli::Agy,
                &super::super::consent::Environment::current(),
            )
        })
    }

    fn reopen(&self) -> Result<&'static dyn ReopenSupport> {
        bail!("{AGY_REOPEN_UNSUPPORTED}")
    }

    fn handle_hook(&self, _directory: &Path, _payload: &serde_json::Value) -> Result<()> {
        bail!("Agy does not use native result hooks")
    }

    fn run_control(&self, _arguments: &[String]) -> Result<()> {
        bail!("Agy does not expose TAB provider controls")
    }

    // Agy's pastes go through the surface's own transport (a Herdr terminal's
    // `terminal.send`), each behind Agy's own log readiness and receipt; nothing needs the
    // managed console. On native Windows the readiness rule also needs `Full redraw
    // completed`, measured on the console only: without it in an hc terminal the paste is
    // withheld and reported not sent. Windows Herdr has no live evidence yet.
    fn surface_support(
        &self,
        _surface: terminal::TerminalKind,
        _version: Option<&str>,
    ) -> super::SurfaceSupport {
        Ok(initial_transport_for_platform(cfg!(windows)))
    }

    // Agy runs on every surface at every supported version.
    fn surface_version_requirement(&self, _surface: terminal::TerminalKind) -> Option<String> {
        None
    }
}

fn initial_transport_for_platform(windows: bool) -> Box<dyn Transport> {
    if windows {
        Box::new(AgyInitialPaste::new())
    } else {
        Box::new(native_delivery::LAUNCH_ARGUMENT)
    }
}

// The complete launch command: the requested policy in Agy's flags (the bypass only when
// requested, then effort, then model), Agy's session-only settings file that trusts the exact
// workspace when the Agy the wrapper just probed takes it and consent holds, the private log
// file, and off Windows the correlated prompt as the interactive prompt argument. `authority`
// is consent's one answer; production passes `consent::authority`. The applied marker is
// recorded right after the settings file, before the plan exists.
fn prepare_launch_for_platform(
    context: LaunchContext<'_>,
    windows: bool,
    authority: &mut dyn FnMut(&Path) -> Result<super::super::consent::Authority>,
) -> Result<LaunchPlan> {
    let claim_token =
        session_turn::current_claim_token(&Reader::open_unchecked(context.directory))?
            .context("Agy launch has no native turn claim")?;
    let pending = install_pending_turn(context.directory, &claim_token)?;
    let log_path = Reader::open_unchecked(context.directory)
        .private(AGY_LOG_FILE)
        .path()
        .to_owned();
    let mut arguments = provider_launch_args(FirstPartyCli::Agy, context.yolo)
        .into_iter()
        .map(OsString::from)
        .collect::<Vec<_>>();
    if let Some(effort) = context.effort {
        arguments.extend(
            provider_effort_args(FirstPartyCli::Agy, effort)?
                .into_iter()
                .map(OsString::from),
        );
    }
    if let Some(model) = context.model {
        arguments.extend(
            provider_model_args(FirstPartyCli::Agy, model)
                .into_iter()
                .map(OsString::from),
        );
    }
    let mut trust_grant = None;
    if let Some((settings, grant)) = session_trust_settings(&context, authority)? {
        arguments.extend([OsString::from("--settings"), settings.into_os_string()]);
        trust_grant = Some(grant);
    }
    arguments.extend([
        OsString::from("--log-file"),
        log_path.as_os_str().to_owned(),
    ]);
    if !windows {
        arguments.extend([
            OsString::from("--prompt-interactive"),
            OsString::from(correlated_prompt(context.prompt, &pending)),
        ]);
    }
    Ok(LaunchPlan {
        trust_grant,
        arguments,
        initial_prompt: InitialPromptDisposition::of(
            initial_transport_for_platform(windows).as_ref(),
        ),
        watcher: Box::new(AgyTranscriptWatcher { log_path }),
        environment_removals: launch_environment_removals(),
    })
}

// The consent applied marker of an Agy launch that hands Agy the exact workspace through its
// session-only settings.
const APPLIED_MARKER: &str = "agy-settings-override";

// Agy's `--settings` takes "a JSON object of" its settings keys, "inline or as a file path",
// for that process only and never saved. TAB passes a private file in the session directory, one
// per granted plan (`agy-session-trust-<random>.json`):
// the workspace path then needs no quoting through a Windows command shim, and the argument is
// a path like the log file's. Measured only with Agy 1.5.17 on macOS (2026-11-26): standalone,
// with the exact canonical folder in `trustedWorkspaces`, inline or as a file, it showed no
// trust dialog, logged the workspace customization load off the main goroutine and left its
// own trust store unchanged, also across a settings change (`/thinking`) that rewrote that
// store; through TAB on Herdr the same for a new worktree. The 1.5.8 changelog already names
// `--settings`, but earlier releases were not measured with `trustedWorkspaces`, and an Agy
// without the option fails on it, so an earlier version launches as before. Lower this floor
// only with a measurement, and delete the file when Agy offers a trust option of its own.
const SESSION_SETTINGS_PREFIX: &str = "agy-session-trust-";
const SESSION_SETTINGS_FLOOR: semver::Version = semver::Version::new(1, 5, 17);

// What the version text of this launch's wrapper probe says about the session-only setting.
// Agy prints its version alone; any other text, such as a banner naming more than one version,
// identifies nothing.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum SettingSupport {
    Supported,
    // Positively identified as older than the setting: the only launch that keeps the guarded
    // dialog answer for exact consent.
    Older,
    Unknown,
}

fn setting_support(version: &str) -> SettingSupport {
    let version = version.trim();
    match semver::Version::parse(version.strip_prefix('v').unwrap_or(version)) {
        Ok(version) if version >= SESSION_SETTINGS_FLOOR => SettingSupport::Supported,
        Ok(_) => SettingSupport::Older,
        Err(_) => SettingSupport::Unknown,
    }
}

// When the Agy the wrapper probed takes the setting and consent holds for the workspace now
// (exact trust from another provider's store, or inherited by a verified worktree; owner's
// decisions, 2026-11-26), the session-only settings file that trusts the workspace, written
// before the applied marker. The version is judged first, so an older Agy does no consent work
// here; it records only that the option is unavailable, which alone keeps the guarded dialog
// answer for it. A version that identifies nothing, a refusal or any other inconclusive
// check writes nothing, so no key is sent either.
fn session_trust_settings(
    context: &LaunchContext<'_>,
    authority: &mut dyn FnMut(&Path) -> Result<super::super::consent::Authority>,
) -> Result<Option<(PathBuf, super::super::consent::LaunchGrant)>> {
    match setting_support(context.provider_version) {
        SettingSupport::Supported => {}
        SettingSupport::Older => {
            // An older launch keeps running as before even if this record cannot be written;
            // without it the dialog step only withholds its key.
            let _ = super::super::consent::option_unavailable(context.directory);
            return Ok(None);
        }
        SettingSupport::Unknown => return Ok(None),
    }
    if authority(context.directory)?.verdict.is_err() {
        return Ok(None);
    }
    // The command's workspace is checked against the consent record before
    // anything is published, and this plan's settings file is its own: created new under a random
    // name, private, never replaced by another plan, and named in the grant with its bytes, which
    // the spawn fence checks again. The plan owns the file from its
    // exclusive creation until the grant is made. A write that fails after the file exists, or a
    // grant that is not made, removes it, and a removal that fails is reported with its path.
    super::super::consent::check_command_workspace(context.directory, context.workspace)?;
    let key = super::super::consent::native_key(context.workspace)?;
    let bytes = serde_json::to_vec_pretty(&serde_json::json!({ "trustedWorkspaces": [key] }))?;
    let (created, file) = new_session_settings(context.directory)?;
    let granted = crate::native::session::primitives::fill_private(created, &file, &bytes)
        .and_then(|()| {
            super::super::consent::apply_option(
                context.directory,
                FirstPartyCli::Agy,
                APPLIED_MARKER,
                context.workspace,
                Some((&file, &bytes)),
            )
        });
    match granted {
        Ok(grant) => Ok(Some((file, grant))),
        Err(error) => Err(discard_ungranted(&file, error)),
    }
}

// A new file in the session directory, `agy-session-trust-<random>.json`, created only if no
// file has that name, and still empty: the caller owns it from here on.
fn new_session_settings(directory: &Path) -> Result<(std::fs::File, PathBuf)> {
    let created = tempfile::Builder::new()
        .prefix(SESSION_SETTINGS_PREFIX)
        .suffix(".json")
        .rand_bytes(12)
        // The plan removes the file itself, and reports a removal that fails.
        .disable_cleanup(true)
        .make_in(directory, |path| {
            crate::native::session::primitives::create_private(path).map_err(|error| {
                match error.downcast::<std::io::Error>() {
                    Ok(error) => error,
                    Err(error) => std::io::Error::other(format!("{error:#}")),
                }
            })
        })?;
    let (file, path) = created.into_parts();
    Ok((file, path.to_path_buf()))
}

// Removes a settings file that no plan was granted, durably (the session directory is synced
// after the unlink), and returns the plan's `error`, naming the file when
// it could not be removed or its removal could not be made durable, as the removal itself says: no
// Agy was started with it, and a file left stays with the session's
// records until `prune-sessions` removes the session directory.
fn discard_ungranted(file: &Path, error: anyhow::Error) -> anyhow::Error {
    use crate::native::session::primitives::{RemovalFailure, remove_file_durably};
    let (outcome, removal) = match remove_file_durably(file) {
        Ok(()) => return error,
        Err(RemovalFailure::NotRemoved(removal)) => ("could not be removed", removal),
        Err(RemovalFailure::NotDurable(removal)) => (
            "was removed, but its removal could not be made durable",
            removal,
        ),
    };
    error.context(format!(
        "the settings file {} that no plan was granted {outcome} ({removal:#}); no Agy was started with it",
        file.display()
    ))
}

// The single settings file of a session that this change's earlier build (a52af49) launched,
// before each granted plan had a file of its own; listed by doctor only.
const FORMER_SESSION_SETTINGS_FILE: &str = "agy-session-trust.json";

// The settings files that launches of this session wrote, sorted: one per granted plan, and
// the former single file. Only regular files count, never a link or a directory with such a
// name. An entry that cannot be read makes the listing an error, never a shorter list.
pub(super) fn session_settings_files(directory: &Path) -> std::io::Result<Vec<PathBuf>> {
    let mut files = Vec::new();
    for entry in std::fs::read_dir(directory)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        let settings = name == FORMER_SESSION_SETTINGS_FILE
            || (name.starts_with(SESSION_SETTINGS_PREFIX) && name.ends_with(".json"));
        if settings && entry.file_type()?.is_file() {
            files.push(entry.path());
        }
    }
    files.sort();
    Ok(files)
}

// The unstarted transcript watcher a launch plan carries: Agy's own log file of the
// session, which the monitor follows to the conversation's transcript. Nothing runs and
// no brain root is resolved until `start`. Replace transcript polling when Agy exposes a
// first-party per-turn completion callback with session and turn identity.
#[derive(Debug)]
struct AgyTranscriptWatcher {
    log_path: PathBuf,
}

impl CompletionWatcher for AgyTranscriptWatcher {
    fn start(self: Box<Self>, directory: &Path) -> Result<Box<dyn ActiveWatcher>> {
        Ok(Box::new(AgyMonitor::start(directory, &self.log_path)?))
    }
}

impl ActiveWatcher for AgyMonitor {
    fn stop(self: Box<Self>) -> Result<()> {
        AgyMonitor::stop(*self)
    }
}

const AGY_LOG_FILE: &str = "agy.log";

const HOOKS_LOADED_SOURCE: &str = "hooks_manager.go";

// Observed post-login reload bursts arrive about 3.0 seconds apart; the quiet period
// must outlast that cadence so the paste does not land between two of them.
const STARTUP_QUIET_PERIOD: Duration = Duration::from_millis(3500);

// After workspace trust, require startup, a Windows console redraw, and the quiet
// period. See docs/agents/agy.md for the trust and readiness evidence.
const WINDOWS_STARTUP_READINESS_TIMING: ReadinessTiming = ReadinessTiming {
    quiet_period: STARTUP_QUIET_PERIOD,
    redraw_required: true,
};
// The macOS follow-up uses the same quiet period but no redraw marker, which Agy
// never logs on macOS. Workspace trust is checked before this gate.
const MACOS_FOLLOW_UP_READINESS_TIMING: ReadinessTiming = ReadinessTiming {
    quiet_period: STARTUP_QUIET_PERIOD,
    redraw_required: false,
};
const STARTUP_POLL_INTERVAL: Duration = Duration::from_millis(100);
// Agy processes pasted input late under load; cap receipt waiting by the caller's deadline.
// Missing receipts stay uncertain; see docs/verification/2026-10-01-bug-triage.md.
const INPUT_RECEIPT_WINDOW: Duration = Duration::from_secs(60);

const TRUST_STORE_MISSING: &str = "Agy's trust store does not list the exact workspace, and Agy keeps its trust dialog over the composer until such a workspace is approved";

const TRUST_RECOVERY: &str = "If the managed terminal shows the trust dialog, approve it there and send the prompt again; if it shows the composer or the prompt is still withheld afterwards, close this session and start a new one";

#[cfg(test)]
mod tests;

#[cfg(test)]
mod transport_tests;
