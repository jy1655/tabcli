use super::{
    ActiveWatcher, CompletionWatcher, InitialPromptDisposition, LaunchContext, LaunchPlan,
    NativeProviderAdapter, NoWatcher, ReopenSupport, ResumeContext, ResumePlan,
    ResumedSessionContext,
};
#[cfg(test)]
use crate::native::delivery::Readiness;
use crate::native::delivery::Transport;
use crate::native::diagnostics::vocabulary::{CheckId, Reason};
#[cfg(test)]
use crate::native::session::SessionState;
use crate::native::session::{CoreRecord, Reader, RecordReader, RecordStore, record};
use agent_bridge::{
    FirstPartyCli, provider_effort_args, provider_launch_args, provider_model_args,
};
use anyhow::{Context, Result, bail};
#[cfg(test)]
use std::process::Command;
use std::sync::LazyLock;
use std::time::Instant;
use std::{
    ffi::OsString,
    path::{Path, PathBuf},
};

mod completion;
// Tests outside the completion module write its records without spelling them.
#[cfg(test)]
pub(in crate::native) use completion::CompletionRecordFixture;
mod messenger;
mod registry;
mod trust;
#[cfg(test)]
pub(in crate::native) use trust::record_dialog_scope;
mod turn;

use messenger::{ClaudeMessage, run_message_guard, run_message_receipt};

#[cfg(test)]
pub(in crate::native) use registry::override_session_registry_for_test;
use registry::{
    claude_sessions_registry_dir, live_conversation_writer, live_process_creation_time,
    recheck_resumed_conversation_holders, wait_for_resumed_conversation_holders,
};

pub(super) static ADAPTER: ClaudeAdapter = ClaudeAdapter;

pub(super) struct ClaudeAdapter;

// Drop caller-session markers from managed and messenger launches, preserving user configuration; nested children have no inbox.
// Remove when Claude stops deriving identity from inherited markers; see docs/verification/2026-10-11-macos-0.4.1.md.
// The two CODEX_COMPANION_ names are set by the Claude Code Codex plugin's SessionStart hook
// (openai-codex/codex 1.0.6, scripts/session-lifecycle-hook.mjs) to the caller's session id and
// transcript path, and its tracked-jobs runtime reads the id to attribute jobs to the current
// session (#149). The plugin's app-server endpoint, pid-file and log-file names are user
// configuration and stay.
const CLAUDE_CODE_SESSION_MARKERS: &[&str] = &[
    "AI_AGENT",
    "CLAUDE_CODE_BRIDGE_SESSION_ID",
    "CLAUDE_CODE_CHILD_SESSION",
    "CLAUDECODE",
    "CLAUDE_CODE_SESSION_ID",
    "CLAUDE_PID",
    "CLAUDE_CODE_MESSAGING_SOCKET",
    "CLAUDE_CODE_MESSAGING_TOKEN",
    "CLAUDE_CODE_SESSION_ATTENDED",
    "CLAUDE_CODE_ENTRYPOINT",
    "CLAUDE_CODE_EXECPATH",
    "CLAUDE_EFFORT",
    "CODEX_COMPANION_SESSION_ID",
    "CODEX_COMPANION_TRANSCRIPT_PATH",
];

// Other providers need the caller's identity and inbox removed (#335), not Claude's
// execution hints. Keep ownership here and preserve Claude's full launch/diagnostic list.
// SESSION_ATTENDED describes the caller's session, so it stays in the identity subset.
// Revisit this subset when Claude isolates caller identity across directly spawned children.
pub(super) fn caller_identity_markers() -> &'static [&'static str] {
    static MARKERS: LazyLock<Vec<&'static str>> = LazyLock::new(|| {
        CLAUDE_CODE_SESSION_MARKERS
            .iter()
            .copied()
            .filter(|marker| {
                !matches!(
                    *marker,
                    "AI_AGENT"
                        | "CLAUDE_CODE_ENTRYPOINT"
                        | "CLAUDE_CODE_EXECPATH"
                        | "CLAUDE_EFFORT"
                )
            })
            .collect()
    });
    &MARKERS
}

// Launches, probes and messengers also drop the Codex caller markers that the Codex adapter
// owns. Only the Claude markers above are evidence that the caller runs inside Claude Code.
static LAUNCH_ENVIRONMENT_REMOVALS: LazyLock<Vec<&'static str>> = LazyLock::new(|| {
    [
        CLAUDE_CODE_SESSION_MARKERS,
        super::codex::CODEX_CALLER_SESSION_MARKERS,
    ]
    .concat()
});

fn launch_environment_removals() -> &'static [&'static str] {
    &LAUNCH_ENVIRONMENT_REMOVALS
}

fn inherited_claude_markers(present: impl Fn(&str) -> bool) -> Vec<&'static str> {
    CLAUDE_CODE_SESSION_MARKERS
        .iter()
        .copied()
        .filter(|marker| present(marker))
        .collect()
}

impl NativeProviderAdapter for ClaudeAdapter {
    fn question_emissions(
        &self,
        reader: &Reader,
        receipt: &crate::native::session::requests::Receipt,
    ) -> Option<super::QuestionEmissions> {
        completion::question_emissions(reader, receipt)
    }

    fn completion_observation(&self, reader: &Reader, claim: &str) -> Option<serde_json::Value> {
        completion::observe_candidate(reader, claim)
    }

    fn result_timeout_diagnostic(
        &self,
    ) -> Option<super::super::diagnostics::ResultTimeoutDiagnostic> {
        None
    }

    fn launch_dialog(&self) -> crate::native::consent::LaunchDialogSupport<'static> {
        crate::native::consent::LaunchDialogSupport::Answered(&trust::ClaudeLaunchDialog)
    }

    fn applied_marker(&self) -> Option<&'static str> {
        None
    }

    fn follow_up_transport(&self) -> Box<dyn Transport> {
        Box::new(ClaudeMessage)
    }

    fn cancel_support(&self, _directory: &Path) -> Result<super::CancelSupport> {
        Ok(super::CancelSupport::Unsupported(
            "in this release the TAB integration for claude does not support cancel".to_owned(),
        ))
    }

    fn retire_claim(&self, _store: &crate::native::session::Store) -> Result<()> {
        // Nothing to retire: this adapter forwards no cancel, so none of its records carries
        // authority past the Claim, and the Report refuses a completion for a released Claim.
        Ok(())
    }

    fn follow_up_static(&self, reader: &Reader) -> super::FollowUpStatic {
        completion::follow_up_static(reader.directory(), cfg!(windows))
    }

    fn question_capability(&self, reader: &Reader) -> super::QuestionCapability {
        super::QuestionCapability {
            emission: completion::emission_observation(reader.directory()),
            // Claude Code 2.1.318 has no official addressed answer for an open TUI dialog. A
            // launch with deflection returns a refused question in the Result instead.
            response: completion::question_response(reader.directory()),
        }
    }

    fn workspace_trust(
        &self,
        workspace: &Path,
        env: &super::super::consent::Environment,
        store: Option<&Path>,
    ) -> Result<super::super::consent::Trust> {
        trust::workspace_trust(workspace, env, store)
    }

    // The worktree screen needs only the store entry, even for a listed workspace.
    fn store_lists_trusted(
        &self,
        workspace: &Path,
        env: &super::super::consent::Environment,
        store: Option<&Path>,
    ) -> Result<bool> {
        Ok(matches!(
            trust::store_trust(workspace, env, store)?,
            super::super::consent::Trust::Trusted(_)
        ))
    }

    fn consent_target(
        &self,
        workspace: &Path,
        env: &super::super::consent::Environment,
    ) -> Result<super::super::consent::ConsentTarget> {
        trust::consent_target(workspace, env)
    }

    fn probe_environment_removals(&self) -> &'static [&'static str] {
        // A `claude --version` or doctor probe is not an interactive session, but it is
        // still a `claude` started by TAB: it drops the same markers so that no
        // TAB-run Claude process is classified by an inherited session identity.
        launch_environment_removals()
    }

    fn diagnose(
        &self,
        context: super::super::diagnostics::Context<'_>,
    ) -> Vec<super::super::diagnostics::Check> {
        use super::super::diagnostics::{
            Availability::{Available, Unknown},
            Check,
        };
        let setting = context.directory.map(|directory| {
            RecordReader::at(&directory.join("claude-settings.json"))
                .optional_json::<serde_json::Value>()
        });
        let (availability, reason, detail) = match setting {
            Some(Ok(Some(value))) if value.get("crossSessionInbound").and_then(serde_json::Value::as_str) == Some("accept") =>
                (Available, Reason::CLAUDE_INBOUND_CONFIGURED, "The session settings record crossSessionInbound=accept. This does not prove the running CLI loaded it.".to_owned()),
            Some(Ok(Some(_))) => (Unknown, Reason::CLAUDE_INBOUND_UNVERIFIED, "The session file does not establish inbound acceptance; effective provider policy is unknown.".to_owned()),
            Some(Err(error)) => (Unknown, Reason::CLAUDE_SETTINGS_UNREADABLE, format!("{error:#}")),
            _ => (Unknown, Reason::CLAUDE_SETTINGS_UNAVAILABLE, "No managed session settings were observed.".to_owned()),
        };
        let inherited_markers =
            inherited_claude_markers(|marker| std::env::var_os(marker).is_some());
        let (markers_availability, markers_reason, markers_detail) = if inherited_markers.is_empty()
        {
            (
                Available,
                Reason::CLAUDE_CALLER_MARKERS_ABSENT,
                "The doctor process inherited no Claude Code session markers.".to_owned(),
            )
        } else {
            (
                Available,
                Reason::CLAUDE_CALLER_MARKERS_REMOVED_AT_LAUNCH,
                format!(
                    "The caller is running inside a Claude Code session ({}). Managed launches and messengers drop these markers so the managed session registers as an independent top-level session; an unmanaged nested claude inherits them and stays undiscoverable.",
                    inherited_markers.join(", ")
                ),
            )
        };
        let mut checks = vec![
            Check::new(CheckId::CLAUDE_INBOUND_SETTING,
                availability,
                reason,
                detail,
                "Inspect the session settings and provider policy; doctor does not change either.",
            ),
            Check::new(CheckId::CLAUDE_CALLER_MARKERS,
                markers_availability,
                markers_reason,
                markers_detail,
                "No action; this observes the doctor's own environment, not the running managed session.",
            )
            .evidence(serde_json::json!({ "inherited": inherited_markers })),
            Check::new(CheckId::CLAUDE_MESSAGING,
                Unknown,
                Reason::CLAUDE_RUNTIME_GATES_UNVERIFIED,
                "Follow-up uses official ListAgents/SendMessage. Backend, feature flags, policy, and live discovery have not been verified; --probe only reads the CLI version.",
                "Use the official provider's availability diagnostics. Doctor never calls a messenger/model or substitutes terminal injection.",
            ),
        ];
        checks.extend(completion::doctor_checks(context.directory));
        if let Some(check) = context
            .directory
            .and_then(resumed_conversation_holders_check)
        {
            checks.push(check);
        }
        checks
    }

    fn prepare_launch(&self, context: LaunchContext<'_>) -> Result<LaunchPlan> {
        prepare_launch_for_platform(context, cfg!(windows))
    }

    fn reopen(&self) -> Result<&'static dyn ReopenSupport> {
        Ok(&CLAUDE_REOPEN)
    }

    fn handle_hook(&self, directory: &Path, payload: &serde_json::Value) -> Result<()> {
        handle_hook(directory, payload)
    }

    fn run_control(&self, arguments: &[String]) -> Result<()> {
        match arguments {
            [action, request @ ..] if action == "message-guard" => run_message_guard(request),
            [action, request_id] if action == "message-receipt" => run_message_receipt(request_id),
            _ => bail!("unsupported Claude TAB provider control"),
        }
    }

    // Claude takes every turn through its own messaging (ListAgents and SendMessage), and
    // its registry checks read process identities, not the surface. Its workspace dialog is
    // answered only on a surface that takes a guarded key; on Herdr the user answers it, as
    // on macOS and Linux. Nothing needs the managed console; Windows Herdr has no live
    // evidence yet.
    fn surface_support(
        &self,
        _surface: crate::native::terminal::TerminalKind,
        _version: Option<&str>,
    ) -> super::SurfaceSupport {
        Ok(Box::new(ClaudeMessage))
    }

    // Claude runs on every surface at every supported version.
    fn surface_version_requirement(
        &self,
        _surface: crate::native::terminal::TerminalKind,
    ) -> Option<String> {
        None
    }
}

struct ClaudeReopen;
static CLAUDE_REOPEN: ClaudeReopen = ClaudeReopen;

#[cfg(test)]
thread_local! {
    static REOPEN_AVAILABLE_FOR_TEST: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Lets a test resolve a Claude reopen past its platform gate where reopen is not implemented
/// (macOS, Linux), as on native Windows; nothing after the resolution is reached this way.
#[cfg(all(test, any(target_os = "macos", target_os = "linux", windows)))]
pub(in crate::native) fn allow_reopen_for_test(allow: bool) {
    REOPEN_AVAILABLE_FOR_TEST.with(|cell| cell.set(allow));
}

fn reopen_platform() -> bool {
    #[cfg(test)]
    if REOPEN_AVAILABLE_FOR_TEST.with(std::cell::Cell::get) {
        return true;
    }
    cfg!(windows)
}

impl ReopenSupport for ClaudeReopen {
    fn verify_available(&self, provider_session_id: &str) -> Result<()> {
        verify_reopen_available_for_platform(provider_session_id, reopen_platform())?;
        let registry =
            claude_sessions_registry_dir(&super::super::consent::Environment::current())?;
        if let Some(pid) =
            live_conversation_writer(&registry, provider_session_id, live_process_creation_time)?
        {
            bail!(
                "reopen unsupported: Claude conversation {provider_session_id} is held by live Claude Code process {pid} registered under {}",
                registry.display()
            )
        }
        Ok(())
    }

    fn prepare(&self, context: ResumeContext<'_>) -> Result<ResumePlan> {
        prepare_resume_for_platform(context, cfg!(windows))
    }

    fn other_holders_after_registration(
        &self,
        context: ResumedSessionContext<'_>,
        deadline: Instant,
    ) -> Result<Vec<u32>> {
        verify_reopen_available_for_platform(context.provider_session_id, cfg!(windows))?;
        let registry =
            claude_sessions_registry_dir(&super::super::consent::Environment::current())?;
        let managed_name = managed_session_name(context.directory)?;
        wait_for_resumed_conversation_holders(
            &registry,
            context.provider_session_id,
            &managed_name,
            live_process_creation_time,
            deadline,
        )
    }

    fn other_holders_now(&self, context: ResumedSessionContext<'_>) -> Result<Vec<u32>> {
        verify_reopen_available_for_platform(context.provider_session_id, cfg!(windows))?;
        let registry =
            claude_sessions_registry_dir(&super::super::consent::Environment::current())?;
        let managed_name = managed_session_name(context.directory)?;
        recheck_resumed_conversation_holders(
            &registry,
            context.provider_session_id,
            &managed_name,
            live_process_creation_time,
        )
    }
}

// The requested policy, in Claude's flags, ahead of every adapter argument: the bypass
// only when requested, then effort, then model.
fn policy_arguments(
    yolo: bool,
    model: Option<&str>,
    effort: Option<&str>,
) -> Result<Vec<OsString>> {
    let mut arguments = provider_launch_args(FirstPartyCli::Claude, yolo)
        .into_iter()
        .map(OsString::from)
        .collect::<Vec<_>>();
    if let Some(effort) = effort {
        arguments.extend(
            provider_effort_args(FirstPartyCli::Claude, effort)?
                .into_iter()
                .map(OsString::from),
        );
    }
    if let Some(model) = model {
        arguments.extend(
            provider_model_args(FirstPartyCli::Claude, model)
                .into_iter()
                .map(OsString::from),
        );
    }
    Ok(arguments)
}

#[derive(Debug)]
struct ClaudeLaunchWatcher {
    workspace: PathBuf,
}

impl CompletionWatcher for ClaudeLaunchWatcher {
    fn start(self: Box<Self>, directory: &Path) -> Result<Box<dyn ActiveWatcher>> {
        trust::record_dialog_scope(directory, &self.workspace)?;
        Ok(Box::new(NoWatcher))
    }
}

// Initial input must wait for the completion module's actual readiness, so argv carries no prompt.
fn prepare_launch_for_platform(context: LaunchContext<'_>, windows: bool) -> Result<LaunchPlan> {
    let completion_arguments = completion::prepare(context.directory, windows)?;
    let settings_path = context.directory.join("claude-settings.json");
    RecordStore::at(&settings_path).write_json(&completion::settings(context.bridge_executable))?;
    let mut arguments = policy_arguments(context.yolo, context.model, context.effort)?;
    arguments.extend([
        OsString::from("--settings"),
        settings_path.into_os_string(),
        OsString::from("--name"),
        OsString::from(managed_session_name(context.directory)?),
    ]);
    arguments.extend(completion_arguments);
    Ok(LaunchPlan {
        trust_grant: None,
        arguments,
        initial_prompt: InitialPromptDisposition::of(&ClaudeMessage),
        watcher: Box::new(ClaudeLaunchWatcher {
            workspace: context.workspace.to_owned(),
        }),
        environment_removals: launch_environment_removals(),
    })
}

// Forward only explicitly requested policy flags; Claude owns restored policy and defaults.
// Holder scans detect conflicts only at boundaries; see docs/verification/2026-10-12-reopen-source-notes.md.
// The plan carries no prompt: the reopened session receives it through the initial
// transport, exactly as a fresh launch does.
fn prepare_resume_for_platform(context: ResumeContext<'_>, windows: bool) -> Result<ResumePlan> {
    verify_reopen_available_for_platform(context.provider_session_id, windows)?;
    let completion_arguments = completion::prepare(context.directory, windows)?;
    let settings_path = context.directory.join("claude-settings.json");
    RecordStore::at(&settings_path).write_json(&completion::settings(context.bridge_executable))?;
    let mut arguments = policy_arguments(context.yolo, context.model, context.effort)?;
    arguments.extend([
        OsString::from("--resume"),
        OsString::from(context.provider_session_id),
        OsString::from("--settings"),
        settings_path.into_os_string(),
        OsString::from("--name"),
        OsString::from(managed_session_name(context.directory)?),
    ]);
    arguments.extend(completion_arguments);
    Ok(ResumePlan {
        arguments,
        initial_prompt: InitialPromptDisposition::of(&ClaudeMessage),
        watcher: Box::new(ClaudeLaunchWatcher {
            workspace: context.workspace.to_owned(),
        }),
        environment_removals: launch_environment_removals(),
    })
}

// Removable per platform once the macOS ownership check against the session registry has
// been verified live; the Windows check reuses the process creation-time identity that the
// console transport already verifies.
fn verify_reopen_available_for_platform(provider_session_id: &str, windows: bool) -> Result<()> {
    if !valid_claude_conversation_id(provider_session_id) {
        bail!(
            "reopen unsupported: recorded Claude conversation id {provider_session_id:?} is not a Claude session UUID"
        )
    }
    if !windows {
        bail!(
            "reopen unsupported: Claude reopen is implemented only for native Windows in this slice; the macOS check of ~/.claude/sessions ownership has not been verified live"
        )
    }
    Ok(())
}

fn valid_claude_conversation_id(value: &str) -> bool {
    value.len() == 36
        && value.char_indices().all(|(index, character)| match index {
            8 | 13 | 18 | 23 => character == '-',
            _ => character.is_ascii_hexdigit(),
        })
}

// Doctor scans other live holders now, with the delivery gate's best-effort check.
// It proves nothing between scans; non-resumed sessions return None.
fn resumed_conversation_holders_check(
    directory: &Path,
) -> Option<super::super::diagnostics::Check> {
    use super::super::diagnostics::{
        Availability::{Available, Unavailable, Unknown},
        Check,
    };
    // The manifest's optional `resumed_from` projection, read as the manifest is read.
    let manifest = Reader::open_unchecked(directory)
        .record(CoreRecord::Manifest)
        .bytes()
        .ok()
        .flatten()
        .and_then(|bytes| record::decode::<serde_json::Value>(&bytes).ok())?;
    let provider_session_id = manifest
        .get("resumed_from")?
        .get("provider_session_id")?
        .as_str()?
        .to_owned();
    let managed_name = managed_session_name(directory).ok()?;
    let scan = claude_sessions_registry_dir(&super::super::consent::Environment::current())
        .and_then(|registry| {
            recheck_resumed_conversation_holders(
                &registry,
                &provider_session_id,
                &managed_name,
                live_process_creation_time,
            )
        });
    let next_action = "Detection is best-effort and taken only at launch, before each delivery, and now; a foreign claude --resume can still interleave between checks. Close the other holder before the next tell, or accept the shared transcript.";
    Some(match scan {
        Ok(others) if others.is_empty() => Check::new(CheckId::CLAUDE_RESUMED_CONVERSATION_HOLDERS,
            Available,
            Reason::CLAUDE_RESUMED_CONVERSATION_EXCLUSIVE_NOW,
            format!(
                "No other live Claude Code process is registered for resumed conversation {provider_session_id} at this moment."
            ),
            next_action,
        )
        .evidence(serde_json::json!({ "provider_session_id": provider_session_id, "other_holders": [] })),
        Ok(others) => Check::new(CheckId::CLAUDE_RESUMED_CONVERSATION_HOLDERS,
            Unavailable,
            Reason::CLAUDE_RESUMED_CONVERSATION_SHARED,
            format!(
                "Resumed conversation {provider_session_id} is also held by live Claude Code process(es) {}; the next tell to this session will be refused with gate reopen-conflict while they stay registered.",
                others
                    .iter()
                    .map(u32::to_string)
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            next_action,
        )
        .evidence(serde_json::json!({ "provider_session_id": provider_session_id, "other_holders": others })),
        Err(error) => Check::new(CheckId::CLAUDE_RESUMED_CONVERSATION_HOLDERS,
            Unknown,
            Reason::CLAUDE_RESUMED_CONVERSATION_UNVERIFIED,
            format!(
                "The registry scan for resumed conversation {provider_session_id} failed: {error:#}; the next tell to this session will be refused with gate reopen-verification-failed until it succeeds."
            ),
            next_action,
        )
        .evidence(serde_json::json!({ "provider_session_id": provider_session_id })),
    })
}

fn managed_session_name(directory: &Path) -> Result<String> {
    let recipient = directory
        .file_name()
        .and_then(|name| name.to_str())
        .context("Claude managed session id is not UTF-8")?
        .to_owned();
    super::super::require_valid_session_id(&recipient)?;
    Ok(recipient)
}

fn claude_string<'a>(payload: &'a serde_json::Value, key: &str) -> Option<&'a str> {
    payload.get(key).and_then(serde_json::Value::as_str)
}

fn claude_owned_string(payload: &serde_json::Value, key: &str) -> Option<String> {
    claude_string(payload, key).map(str::to_owned)
}

fn handle_hook(directory: &Path, payload: &serde_json::Value) -> Result<()> {
    if payload.get("agent_bridge_claude_mod").is_some() {
        return completion::receive(directory, payload);
    }
    if completion::native_mode(directory)? {
        return Ok(());
    }
    match payload
        .get("hook_event_name")
        .and_then(serde_json::Value::as_str)
    {
        Some("StopFailure") => turn::on_stop_failure(
            &crate::native::session::Store::open_unchecked(directory),
            payload,
        ),
        Some("Stop") => turn::on_stop(
            &crate::native::session::Store::open_unchecked(directory),
            payload,
        ),
        Some(event) => bail!("unsupported Claude hook event: {event}"),
        None => bail!("Claude hook payload has no hook_event_name"),
    }
}

#[cfg(test)]
mod tests;
