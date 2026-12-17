use self::turn::{cancel_pending_turn, correlated_prompt, install_pending_turn};
#[cfg(any(not(windows), test))]
use self::turn::{read_pending_turn, terminal_correlated_prompt};
use crate::native::diagnostics::vocabulary::{CheckId, Reason};
mod cancel_request;
#[cfg(test)]
mod claim_records_fixture;
#[cfg(test)]
pub(in crate::native) use claim_records_fixture::ClaimRecordsFixture;
mod credentials;
mod hook;
mod input;
mod launch_decision;
mod monitor;
mod startup;
mod startup_ready;
#[cfg(test)]
mod test_support;
mod turn;
mod usage;
use super::super::terminal;
use super::{
    ActiveWatcher, CompletionWatcher, InitialPromptDisposition, LaunchContext, LaunchPlan,
    NativeProviderAdapter, ReopenSupport,
};
use crate::native::delivery::{
    self, Outcome, Prepared, Readiness, SurfaceInput, Transport, TransportFacts, TurnContext,
};
use crate::native::session::turn as session_turn;
use crate::native::session::{Reader, RecordStore};
use agent_bridge::{
    FirstPartyCli, provider_effort_args, provider_launch_args, provider_model_args,
};
use anyhow::{Context, Result, bail};
use credentials::credential_diagnosis;
use monitor::PiFailureMonitor;
use startup::send_initial_prompt;
use startup_ready::StartupReadiness;
use std::{cell::RefCell, ffi::OsString, path::Path, sync::LazyLock, time::Duration};

pub(super) static ADAPTER: PiAdapter = PiAdapter;

pub(super) struct PiAdapter;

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

// Pi 0.84.4 keeps only transcript files under ~/.pi; no lock, pid, or registry identifies
// a live writer, and a transcript-based heuristic is not ownership evidence. Replace this
// refusal when Pi exposes a live-session registry or a held session lock.
const PI_REOPEN_UNSUPPORTED: &str = "reopen unsupported: Pi exposes no verifiable ownership evidence for a session (no lock, pid, or registry under ~/.pi identifies a live writer)";

#[cfg(any(not(windows), test))]
fn terminal_initial_prompt(turn: &TurnContext<'_>) -> Result<String> {
    let pending = read_pending_turn(turn.directory)?
        .context("Pi initial turn correlation state is missing")?;
    anyhow::ensure!(
        pending.claim_token == turn.claim_token,
        "Pi input does not identify this turn claim"
    );
    terminal_correlated_prompt(turn.prompt, &pending, cfg!(windows))
}

#[cfg(not(windows))]
fn prepare_terminal_follow_up(directory: &Path, prompt: &str, claim_token: &str) -> Result<String> {
    let pending = install_pending_turn(directory, claim_token)?;
    terminal_correlated_prompt(prompt, &pending, cfg!(windows))
}

struct PiInitialPaste<R = input::Console> {
    input: RefCell<R>,
}

impl PiInitialPaste {
    fn new() -> Self {
        Self {
            input: RefCell::new(input::Console::default()),
        }
    }
}

impl<R: input::Runtime> Transport for PiInitialPaste<R> {
    fn facts(&self) -> TransportFacts {
        TransportFacts {
            name: "terminal-paste-fallback",
            readiness: Readiness::AfterLaunch {
                ready_delay: Duration::from_secs(2),
            },
            surface: Some(SurfaceInput {
                submit_count: 1,
                newline: terminal::ConsoleNewline::LineFeed,
            }),
        }
    }
    fn prepare(&self, turn: &TurnContext<'_>) -> Result<Prepared> {
        Ok(Prepared {
            #[cfg(windows)]
            prompt: input::prepare_windows(turn, true)?,
            #[cfg(not(windows))]
            prompt: terminal_initial_prompt(turn)?,
            correlation_id: None,
        })
    }
    fn send(&self, turn: &TurnContext<'_>, prepared: &Prepared, file: Option<&Path>) -> Outcome {
        send_initial_prompt(
            turn,
            prepared,
            file.expect("surface transport has a prompt file"),
            &mut *self.input.borrow_mut(),
        )
        .into()
    }
    fn discard_prepared(&self, _: &TurnContext<'_>, _: Option<&Prepared>) {}
}

// Replace this paste fallback when Pi exposes addressed interactive input.
struct PiPaste<R = input::Console> {
    input: RefCell<R>,
}

impl PiPaste {
    fn new() -> Self {
        Self {
            input: RefCell::new(input::Console::default()),
        }
    }
}

impl<R: input::Runtime> Transport for PiPaste<R> {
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
            #[cfg(windows)]
            prompt: input::prepare_windows(turn, false)?,
            #[cfg(not(windows))]
            prompt: prepare_terminal_follow_up(turn.directory, turn.prompt, turn.claim_token)?,
            correlation_id: None,
        })
    }
    fn send(&self, turn: &TurnContext<'_>, prepared: &Prepared, file: Option<&Path>) -> Outcome {
        #[cfg(windows)]
        return input::send_windows(
            turn,
            prepared,
            file.expect("surface transport has a prompt file"),
            &mut *self.input.borrow_mut(),
        )
        .into();
        #[cfg(not(windows))]
        {
            let _ = prepared;
            input::send_posix(
                turn,
                file.expect("surface transport has a prompt file"),
                &mut *self.input.borrow_mut(),
            )
            .into()
        }
    }
    fn discard_prepared(&self, turn: &TurnContext<'_>, _: Option<&Prepared>) {
        let _ = cancel_pending_turn(turn.directory, turn.claim_token);
    }
}

/// The native Windows follow-up gate decided from the startup record alone: the Windows
/// input preflight's Claim-independent part (`startup_ready::windows_input`). The
/// follow-up carries a schema 2 or 3 record to its new Claim before that preflight, so the
/// Claim match is left to delivery with the per-turn input receipt it then awaits.
fn windows_follow_up_static(reader: &Reader) -> super::FollowUpStatic {
    match startup_ready::windows_input(reader) {
        startup_ready::WindowsInput::Offered(_) => super::FollowUpStatic::Ok {
            unevaluated: &["pi_windows_input_receipt"],
        },
        startup_ready::WindowsInput::Refused(reason) => super::FollowUpStatic::Refused {
            reason: "pi_input_ack_unsupported",
            detail: format!("{}: {reason}", startup_ready::WINDOWS_INPUT_REFUSAL),
        },
        startup_ready::WindowsInput::Unreadable(error) => {
            super::FollowUpStatic::Unknown(format!("{error:#}"))
        }
    }
}

/// How a recorded cancel reaches the installed extension. A schema 2 extension polls the
/// core cancel record, so the recorded intent is already its copy and nothing is forwarded;
/// a schema 3 extension reads only the request record this adapter publishes.
fn cancel_forwarding(intent: startup_ready::CancelIntent) -> super::CancelForwarding {
    match intent {
        startup_ready::CancelIntent::CoreRecord => super::CancelForwarding {
            forwarded: |_, _| Ok(true),
            forward: |_, _| Ok(()),
        },
        startup_ready::CancelIntent::ForwardedRequest => super::CancelForwarding {
            forwarded: cancel_request::forwarded,
            forward: cancel_request::forward,
        },
    }
}

const APPLIED_MARKER: &str = "pi-approve-once";

// A Pi trust-store key as Pi 1.8.0 compares it (`pathsEqual` in `dist/utils/paths.js`):
// `path.resolve`, lowercased on Windows, done here lexically without the filesystem.
// Rust's `to_lowercase` and JavaScript's `toLowerCase` apply the same Unicode default
// mapping, up to the Unicode version each implements. A key whose resolution depends on
// Pi's working directory or drive keeps what is known of it.
#[derive(Debug, PartialEq)]
enum PiKey {
    // `prefix`: the drive (`c:`), the share (`\\server\share`), or empty for the Unix root.
    Absolute {
        prefix: String,
        segments: Vec<String>,
    },
    Relative {
        drive: Option<String>,
        rooted: bool,
        segments: Vec<String>,
    },
}

impl PiKey {
    fn of(text: &str) -> Self {
        let (text, separator) = if cfg!(windows) {
            (text.replace('/', "\\").to_lowercase(), '\\')
        } else {
            (text.to_owned(), '/')
        };
        let mut rest = text.as_str();
        let mut prefix = None;
        let mut drive = None;
        if cfg!(windows) {
            let bytes = rest.as_bytes();
            if let Some(unc) = rest.strip_prefix(r"\\")
                && !unc.starts_with('\\')
            {
                let mut parts = unc.splitn(3, '\\');
                let (server, share) = (parts.next().unwrap_or(""), parts.next().unwrap_or(""));
                // A device path (`\\?\`, `\\.\`) or a share without a name is left relative.
                if !share.is_empty() && server != "?" && server != "." {
                    prefix = Some(format!(r"\\{server}\{share}"));
                    rest = parts.next().unwrap_or("");
                }
            } else if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
                if bytes.get(2) == Some(&b'\\') {
                    prefix = Some(rest[..2].to_owned());
                } else {
                    drive = Some(rest[..2].to_owned());
                }
                rest = &rest[2..];
            }
        } else if rest.starts_with('/') {
            prefix = Some(String::new());
        }
        let rooted = prefix.is_none() && rest.starts_with(separator);
        let mut segments: Vec<String> = Vec::new();
        for segment in rest.split(separator) {
            match segment {
                "" | "." => {}
                ".." if segments.last().is_some_and(|last| last != "..") => {
                    segments.pop();
                }
                ".." if prefix.is_some() || rooted => {}
                segment => segments.push(segment.to_owned()),
            }
        }
        match prefix {
            Some(prefix) => Self::Absolute { prefix, segments },
            None => Self::Relative {
                drive,
                rooted,
                segments,
            },
        }
    }

    // Whether this key names `folder`, an absolute key, or for a relative key could name it.
    fn may_name(&self, folder: &Self) -> bool {
        let Self::Absolute {
            prefix: folder_prefix,
            segments: folder_segments,
        } = folder
        else {
            return false;
        };
        match self {
            Self::Absolute { .. } => self == folder,
            Self::Relative {
                drive,
                rooted,
                segments,
            } => {
                if drive.as_ref().is_some_and(|drive| drive != folder_prefix) {
                    false
                } else if *rooted {
                    segments == folder_segments
                } else {
                    let ups = segments.iter().take_while(|s| *s == "..").count();
                    folder_segments.ends_with(&segments[ups..])
                }
            }
        }
    }
}

// Pi's decisions for one folder: a decline under any key that names it (or, relative, could),
// Pi's trust under a key that names it, and exact trust under the folder's own spelling.
#[derive(Default)]
struct Decision {
    exact: bool,
    trusted: bool,
    declined: bool,
}

fn store_decision(entries: &[(&str, bool, PiKey)], key: &str) -> Decision {
    let folder = PiKey::of(key);
    let mut decision = Decision::default();
    for (entry, value, pi_key) in entries {
        if *value {
            if *pi_key == folder && matches!(folder, PiKey::Absolute { .. }) {
                decision.trusted = true;
                decision.exact |= *entry == key;
            }
        } else if pi_key.may_name(&folder) {
            decision.declined = true;
        }
    }
    decision
}

// Pi's home: `trust.json` under `PI_CODING_AGENT_DIR`, or under `.pi/agent` in the user
// home. An empty override keeps the relative spelling, and the user home is required
// even when the override is set.
#[derive(Debug)]
struct Home {
    trust_store: std::path::PathBuf,
}

impl Home {
    fn resolve(env: &super::super::consent::Environment) -> Result<Self> {
        let home = super::super::consent::user_home(env)?;
        Ok(Self {
            trust_store: env
                .pi_coding_agent_dir
                .as_deref()
                .map(std::path::PathBuf::from)
                .unwrap_or_else(|| std::path::PathBuf::from(home).join(".pi/agent"))
                .join("trust.json"),
        })
    }
}

impl NativeProviderAdapter for PiAdapter {
    fn question_emissions(
        &self,
        _reader: &Reader,
        _receipt: &crate::native::session::requests::Receipt,
    ) -> Option<super::QuestionEmissions> {
        // Pi has no question emission observation today.
        None
    }

    fn completion_observation(&self, _reader: &Reader, _claim: &str) -> Option<serde_json::Value> {
        // Pi has no completion observation today.
        None
    }

    fn initial_wait_observation(&self) -> Option<super::InitialWaitObservation> {
        // No Pi screen is known to show that an argument-delivered request cannot start.
        None
    }

    fn result_timeout_diagnostic(
        &self,
    ) -> Option<super::super::diagnostics::ResultTimeoutDiagnostic> {
        Some(super::super::diagnostics::ResultTimeoutDiagnostic {
            probe: true,
            // Credential configuration belongs to the session, not a submitted request.
            detail: |check, _request_id| {
                (check.id.as_deref() == Some(CheckId::PI_PROVIDER_CREDENTIALS.name()))
                    .then_some(check.detail.as_deref())
                    .flatten()
            },
        })
    }

    fn launch_dialog(&self) -> crate::native::consent::LaunchDialogSupport<'static> {
        crate::native::consent::LaunchDialogSupport::NotAnswered
    }

    fn applied_marker(&self) -> Option<&'static str> {
        Some(APPLIED_MARKER)
    }

    fn follow_up_transport(&self) -> Box<dyn Transport> {
        Box::new(PiPaste::new())
    }

    fn cancel_support(&self, directory: &Path) -> Result<super::CancelSupport> {
        let reader = Reader::open_unchecked(directory);
        // A legacy record is unsupported before the Claim is read, as before this module.
        if let StartupReadiness::Present(ready) = startup_ready::read(&reader)
            && let Some(intent) = ready.cancel_intent()
            && session_turn::current_claim_token(&reader)?
                .is_some_and(|claim| ready.supports_cancel_for(&claim))
        {
            return Ok(super::CancelSupport::Supported(cancel_forwarding(intent)));
        }
        Ok(super::CancelSupport::Unsupported(
            "this session was started by an extension without cancel support; start a new session"
                .to_owned(),
        ))
    }

    fn retire_claim(&self, store: &crate::native::session::Store) -> Result<()> {
        turn::retire(store)
    }

    fn follow_up_static(&self, reader: &Reader) -> super::FollowUpStatic {
        // Only native Windows follow-ups have a record gate; elsewhere the paste has none.
        if cfg!(windows) {
            windows_follow_up_static(reader)
        } else {
            super::FollowUpStatic::Ok { unevaluated: &[] }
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
            None => Home::resolve(env)?.trust_store,
        };
        let Some(text) = consent::read_store(&store)? else {
            return Ok(Trust::Absent);
        };
        // Pi strips a byte order mark before parsing its store.
        let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
        let config: serde_json::Value = serde_json::from_str(text)?;
        let entries = config
            .as_object()
            .context("Pi trust store is not an object")?;
        // Pi rejects the whole store for a value other than a boolean or null, and skips null.
        let mut decisions = Vec::new();
        for (entry, value) in entries {
            match value {
                serde_json::Value::Bool(decision) => {
                    decisions.push((entry.as_str(), *decision, PiKey::of(entry)))
                }
                serde_json::Value::Null => {}
                _ => bail!("unknown Pi trust value"),
            }
        }
        let key = consent::native_key(workspace)?;
        match store_decision(&decisions, &key) {
            Decision { declined: true, .. } => Ok(Trust::Declined),
            Decision { exact: true, .. } => Ok(Trust::Trusted(Evidence {
                provider: "pi".into(),
                store,
                key,
            })),
            // A trust under another spelling is Pi's decision, not exact-workspace consent.
            Decision { trusted: true, .. } => Ok(Trust::Absent),
            Decision { .. } => {
                // A parent's positive decision is not exact-workspace consent; a
                // nearer negative decision still prevents overriding Pi's refusal.
                for parent in workspace.ancestors().skip(1) {
                    match store_decision(&decisions, &consent::native_key(parent)?) {
                        Decision { declined: true, .. } => return Ok(Trust::Declined),
                        Decision { trusted: true, .. } => break,
                        Decision { .. } => {}
                    }
                }
                Ok(Trust::Absent)
            }
        }
    }

    // `workspace_trust` is already store-only: it resolves the store from `env`, reads that
    // file, and compares `workspace` and its lexical ancestors as string keys.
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

    // Pi keeps consent out of no folder beyond its store's decline.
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
        // Pi's descendants and a bundled agent-detection dependency can read caller context:
        // an independent launch drops Codex identity/shutdown context and Claude identity/inbox.
        launch_environment_removals()
    }

    fn diagnose(
        &self,
        context: super::super::diagnostics::Context<'_>,
    ) -> Vec<super::super::diagnostics::Check> {
        use super::super::diagnostics::{Availability::Unknown, Check};
        vec![
            Check::new(
                CheckId::PI_FOLLOW_UP,
                Unknown,
                Reason::PI_TERMINAL_FALLBACK,
                "Pi owns terminal-paste follow-up and a session completion extension. No verified first-party external input path into a running interactive session is integrated.",
                "Inspect the managed owner and terminal. Live input was not tested; replace this fallback when Pi provides the required native path.",
            ),
            credential_diagnosis(context, |path, args, workspace, deadline| {
                super::super::process_env::probe(
                    path,
                    args,
                    Some(workspace),
                    self.probe_environment_removals(),
                    deadline,
                )
            }),
        ]
    }

    fn prepare_launch(&self, context: LaunchContext<'_>) -> Result<LaunchPlan> {
        prepare_launch_for_platform(context, cfg!(windows), super::super::consent::authorized)
    }

    fn reopen(&self) -> Result<&'static dyn ReopenSupport> {
        bail!("{PI_REOPEN_UNSUPPORTED}")
    }

    fn handle_hook(&self, directory: &Path, payload: &serde_json::Value) -> Result<()> {
        turn::handle_hook(directory, payload)
    }

    fn run_control(&self, _arguments: &[String]) -> Result<()> {
        bail!("Pi does not expose TAB provider controls")
    }

    // Pi's turns go through the surface's own transport (a Herdr terminal's `terminal.send`)
    // with Pi-owned readiness and, on Windows, the per-turn input receipt; nothing needs the
    // managed console. The live record is in the Herdr boundary.
    fn surface_support(
        &self,
        _surface: terminal::TerminalKind,
        _version: Option<&str>,
    ) -> super::SurfaceSupport {
        Ok(initial_transport_for_platform(cfg!(windows)))
    }

    // Pi runs on every surface at every supported version.
    fn surface_version_requirement(&self, _surface: terminal::TerminalKind) -> Option<String> {
        None
    }
}

fn initial_transport_for_platform(windows: bool) -> Box<dyn Transport> {
    if windows {
        Box::new(PiInitialPaste::new())
    } else {
        Box::new(delivery::LAUNCH_ARGUMENT)
    }
}

// The complete launch command: the requested policy in Pi's flags (`--approve` only when
// the bypass is requested, then thinking, then model), the result extension, the managed
// name, one more `--approve` when consent authorizes the exact workspace, and off Windows
// the correlated prompt as the positional argument. `authorized` is the consent gate;
// production passes `consent::authorized`, and the applied marker is recorded right after
// a positive answer, before the plan exists.
fn prepare_launch_for_platform(
    context: LaunchContext<'_>,
    windows: bool,
    authorized: fn(&Path, FirstPartyCli) -> Result<bool>,
) -> Result<LaunchPlan> {
    let claim_token =
        session_turn::current_claim_token(&Reader::open_unchecked(context.directory))?
            .context("Pi launch has no native turn claim")?;
    // The launch record comes first: the pending turn, and the cancel request and
    // acceptance that can follow it, exist only after the record on whose evidence a
    // release retires them.
    launch_decision::record(&crate::native::session::Store::open_unchecked(
        context.directory,
    ))?;
    let pending = install_pending_turn(context.directory, &claim_token)?;
    let extension_path = context.directory.join("pi-agent-bridge.js");
    RecordStore::at(&extension_path).write_private(bridge_extension().as_bytes())?;
    let mut arguments = provider_launch_args(FirstPartyCli::Pi, context.yolo)
        .into_iter()
        .map(OsString::from)
        .collect::<Vec<_>>();
    if let Some(effort) = context.effort {
        arguments.extend(
            provider_effort_args(FirstPartyCli::Pi, effort)?
                .into_iter()
                .map(OsString::from),
        );
    }
    if let Some(model) = context.model {
        arguments.extend(
            provider_model_args(FirstPartyCli::Pi, model)
                .into_iter()
                .map(OsString::from),
        );
    }
    arguments.extend([
        OsString::from("--extension"),
        extension_path.into_os_string(),
        OsString::from("--name"),
        OsString::from(context.title),
    ]);
    let mut trust_grant = None;
    if authorized(context.directory, FirstPartyCli::Pi)? {
        // Pi documents --approve as a one-run project-trust override. It is
        // not a tool permission flag and does not persist to trust.json.
        arguments.push(OsString::from("--approve"));
        trust_grant = Some(super::super::consent::apply_option(
            context.directory,
            FirstPartyCli::Pi,
            APPLIED_MARKER,
            context.workspace,
            None,
        )?);
    }
    if !windows {
        arguments.push(OsString::from(correlated_prompt(context.prompt, &pending)));
    }
    Ok(LaunchPlan {
        trust_grant,
        arguments,
        initial_prompt: InitialPromptDisposition::of(
            initial_transport_for_platform(windows).as_ref(),
        ),
        watcher: Box::new(PiHookFailureWatcher),
        environment_removals: launch_environment_removals(),
    })
}

// The unstarted hook-failure watcher a launch plan carries; no thread runs until `start`.
// Replace the local lifecycle extension when Pi exposes a first-party external completion
// callback with turn identity.
#[derive(Debug)]
struct PiHookFailureWatcher;

impl CompletionWatcher for PiHookFailureWatcher {
    fn start(self: Box<Self>, directory: &Path) -> Result<Box<dyn ActiveWatcher>> {
        Ok(Box::new(PiFailureMonitor::start(directory)?))
    }
}

impl ActiveWatcher for PiFailureMonitor {
    fn stop(self: Box<Self>) -> Result<()> {
        PiFailureMonitor::stop(*self)
    }
}

fn bridge_extension() -> &'static str {
    include_str!("../pi_extension.js")
}

#[cfg(test)]
mod input_tests;
#[cfg(test)]
mod tests;
