mod correlation;
mod diagnose;
mod hooks;
mod launch;
mod launch_decision;
mod question_notice;
pub(super) mod questions;
mod queue;
mod runner;
#[cfg(test)]
mod test_support;
#[cfg(test)]
pub(in crate::native) use test_support::LaunchDecisionFixture;
mod transcript;
mod trust;
mod turn;
use self::correlation::{
    codex_input_correlates, codex_owned_string, codex_string, correlated_prompt,
    correlated_response, established_codex_thread,
};
use self::diagnose::diagnose_codex;
use self::launch::{codex_launch_arguments, send_initial_prompt, workspace_trust_override};
use self::queue::send_native_queue_message;
use super::{
    CrossSessionMessageContext, InitialPromptDisposition, LaunchContext, LaunchPlan,
    NativeProviderAdapter, ReopenSupport,
};
use crate::native::delivery::{
    self, Outcome, Prepared, Readiness, SurfaceInput, Transport, TransportFacts, TurnContext,
};
use crate::native::session::turn as session_turn;
use crate::native::session::{Reader, Store};
use crate::native::terminal;
use agent_bridge::{
    FirstPartyCli, provider_effort_args, provider_launch_args, provider_model_args,
};
use anyhow::{Context, Result, bail};
use semver::Version;
use std::{ffi::OsString, path::Path, sync::LazyLock, time::Duration};

pub(super) static ADAPTER: CodexAdapter = CodexAdapter;

pub(super) struct CodexAdapter;

// Codex 0.166.0 exports the caller's session, thread and tool-call identities to tool
// children; its hooks and legacy notify replay the inherited process environment without
// replacing them. On Windows the socket marker's presence enables a local control-socket
// app-server's PID-checked shutdown route, and the file marker belongs to one updater.
// A TAB launch is an independent session, so these five caller-owned names stay out of
// it. Configuration, install hints and sandbox or proxy context stay: never strip a
// `CODEX_` prefix. The other adapters select this list by reference. Revisit an entry when
// Codex stops exporting it or isolates it across every child path, including hooks, notify
// and nested launches. See docs/verification/2026-10-30-codex-caller-environment-source-notes.md.
pub(super) const CODEX_CALLER_SESSION_MARKERS: &[&str] = &[
    "CODEX_SESSION_ID",
    "CODEX_THREAD_ID",
    "CODEX_TOOL_CALL_ID",
    "CODEX_DAEMON_SHUTDOWN_FILE",
    "CODEX_DAEMON_SHUTDOWN_SOCKET",
];

fn launch_environment_removals() -> &'static [&'static str] {
    static REMOVALS: LazyLock<Vec<&'static str>> = LazyLock::new(|| {
        [
            CODEX_CALLER_SESSION_MARKERS,
            super::claude::caller_identity_markers(),
        ]
        .concat()
    });
    &REMOVALS
}

#[cfg(test)]
use self::turn::PENDING_TURN_FILE;
use self::turn::{PendingCodexTurn, cancel_pending_turn, read_pending_turn, write_pending_turn};

fn codex_version_supports_native_queue(output: &str) -> Result<bool> {
    Ok(codex_version(output)? >= Version::new(0, 149, 0))
}

// One word read as the general probe, and every earlier release here, reads words: its
// surrounding punctuation and one leading `v` removed, then SemVer.
fn word_version(word: &str) -> Option<Version> {
    let trimmed = word.trim_matches(|character: char| !character.is_ascii_alphanumeric());
    Version::parse(trimmed.strip_prefix('v').unwrap_or(trimmed)).ok()
}

// The general probe's reading, which every earlier release also used here: the first word
// that reads as a version (`word_version`). The queue floor, hook eligibility and the
// diagnostics keep it, because launch records were written and admitted under it; the Herdr
// gate reads differently (`herdr_codex_version`).
fn codex_version(output: &str) -> Result<Version> {
    output
        .split_whitespace()
        .find_map(word_version)
        .ok_or_else(|| anyhow::anyhow!("could not parse a semantic Codex version from {output:?}"))
}

const HERDR_VERSION_LABEL: &str = "codex-cli";

// The Herdr gate's reading of a `--version` text, as a grammar. A word is a run of
// non-whitespace characters, and a line is the text between line feeds.
//
//   label   = the word `codex-cli`
//   field   = the word right after the label, on the label's line
//   version = [ "v" ] SemVer 2.0.0, parsed whole: no punctuation is removed
//
// - Labelled text (the label occurs once): the field is read as `version`, and its result,
//   error included, is the answer. Words before the label (a warning line, a timestamp,
//   another program's version) and words after the field (`(runtime 22.0.0)`, more lines) are
//   never read as the version; they are only scanned for a second label.
// - Unlabelled text, one word or more: `unlabelled_codex_version`.
// - A second label, or a label without a field on its line, is refused.
//
// `codex-cli X.Y.Z` is the only `--version` output this repository records for Codex (the
// fixtures in tests/doctor.rs, tests/context_result.rs and tests/native_policy.rs, and
// scripts/share_diagnostics.py, which strips that prefix). `OpenAI Codex (vX.Y.Z)` appears
// only as the TUI's header in screen captures (launch/tests.rs, launch/paste/fixtures), so it
// is not a label.
fn herdr_codex_version(output: &str) -> Result<Version> {
    const LABEL: &str = HERDR_VERSION_LABEL;
    let lines = output
        .lines()
        .map(|line| line.split_whitespace().collect::<Vec<_>>())
        .collect::<Vec<_>>();
    let labels = lines
        .iter()
        .flat_map(|words| {
            words
                .iter()
                .enumerate()
                .filter(|(_, word)| **word == LABEL)
                .map(move |(index, _)| words.get(index + 1).copied())
        })
        .collect::<Vec<_>>();
    let field = match labels.as_slice() {
        [Some(field)] => *field,
        [None] => bail!("the `{LABEL}` label has no version after it on its line in {output:?}"),
        [] => return unlabelled_codex_version(output),
        _ => bail!("found the `{LABEL}` label more than once in {output:?}"),
    };
    field_version(field)
        .with_context(|| format!("Codex version {field:?} is not a semantic version"))
}

// The grammar of a version field: one optional leading `v`, then SemVer 2.0.0, read whole.
fn field_version(field: &str) -> std::result::Result<Version, semver::Error> {
    Version::parse(field.strip_prefix('v').unwrap_or(field))
}

// The Herdr gate's reading of text without the label (owner's decisions 4B and B2, 2026-11-26:
// read it only when exactly one version-like word is present), and the one place of that rule.
// The text is split on whitespace, and a word counts as version-like when it contains three
// dot-separated numbers anywhere in it; no word is exempt:
//
//   exactly one such word -> without its enclosing punctuation (opening brackets and quotes
//                            before it; closing brackets, quotes and . , ; : ! ? after it), it
//                            must read whole as a version field does (`field_version`)
//   none, or two or more  -> the text is not read
//
// `OpenAI Codex (v0.170.0)`, `(0.170.0)`, `Codex 0.170.0.` and `"0.170.0",` are 0.170.0, and
// `0.170.0--` and `0.168.0-rc-.` keep their prerelease. `0.170.0+`, `0.170.0-`, `<0.169.0`,
// `codex/0.168.0`, `v0.168.0.1-rc.1` and `0.168.0.1--` do not read. A banner that also shows an
// address, a URL with a numeric host, a four-part build number or another program's version,
// or the same version twice, has two such words and is not read: the rule refuses whenever
// more than one word could be the version, since a misread version could let a Codex that
// lacks `--no-daemon` start on Herdr, where a detached `ask` can already have reported the
// request accepted. It reads that one word alone: a sole such word is read whatever program it
// names, and a comparison written apart from it (`Codex < 0.169.0`) is not seen. docs/agents/codex.md holds the table of texts that
// `pending_herdr_launches_across_the_wrapper_handoff` checks against this reading.
fn unlabelled_codex_version(output: &str) -> Result<Version> {
    let words = output
        .split_whitespace()
        .filter(|word| version_like(word))
        .collect::<Vec<_>>();
    match words.as_slice() {
        [word] => {
            let inner = word
                .trim_start_matches(['(', '[', '{', '"', '\'', '`'])
                .trim_end_matches([')', ']', '}', '"', '\'', '`', '.', ',', ';', ':', '!', '?']);
            field_version(inner).ok().with_context(|| {
                format!(
                    "found no `{HERDR_VERSION_LABEL}` label, and its one version {word:?} is not a semantic version"
                )
            })
        }
        [] => bail!("found no `{HERDR_VERSION_LABEL}` label and no version in {output:?}"),
        _ => bail!(
            "found no `{HERDR_VERSION_LABEL}` label and {} versions ({}) in {output:?}; TAB does not guess which one is Codex's",
            words.len(),
            words
                .iter()
                .map(|word| format!("{word:?}"))
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

// Whether `word` contains digits "." digits "." digits anywhere; one pass.
fn version_like(word: &str) -> bool {
    let mut numbers = 0;
    let mut in_number = false;
    let mut after_dot = false;
    for byte in word.bytes() {
        if byte.is_ascii_digit() {
            if !in_number {
                numbers = if after_dot { numbers + 1 } else { 1 };
                if numbers >= 3 {
                    return true;
                }
                in_number = true;
                after_dot = false;
            }
        } else if byte == b'.' && in_number {
            in_number = false;
            after_dot = true;
        } else {
            in_number = false;
            after_dot = false;
            numbers = 0;
        }
    }
    false
}

// Reopen needs the thread-writer lock and queued-input gates plus a live resume-while-held check.
// See docs/verification/2026-10-12-reopen-source-notes.md.
const CODEX_REOPEN_UNSUPPORTED: &str = "reopen unsupported: Codex reopen is not implemented in this slice; it requires the thread writer-lock and queued_items gates and a live check of resume-while-held behavior";

fn terminal_initial_prompt(turn: &TurnContext<'_>) -> Result<String> {
    let pending = read_pending_turn(turn.directory)?
        .context("Codex initial turn correlation state is missing")?;
    if pending.claim_token != turn.claim_token {
        bail!("Codex pending turn does not identify this delivery claim");
    }
    Ok(correlated_prompt(turn.prompt, &pending))
}

struct CodexInitialPaste;
impl Transport for CodexInitialPaste {
    fn facts(&self) -> TransportFacts {
        TransportFacts {
            name: "terminal-paste-fallback",
            readiness: Readiness::AfterLaunch {
                // Cold-start MCP/extension redraws can ignore early Returns even
                // after the composer appears; keep the existing readiness delay.
                ready_delay: Duration::from_secs(12),
            },
            // Shift+Return preserves LF only in the default editable composer; replace with a native input API.
            // Custom bindings/modes are outside this fallback; see docs/verification/2026-10-12-windows-0.4.8.md.
            surface: Some(SurfaceInput {
                // Legacy not-injected route only; injected sends explicitly override
                // this with zero and own their single guarded Return (#124).
                submit_count: 2,
                newline: terminal::ConsoleNewline::ShiftReturn,
            }),
        }
    }
    fn prepare(&self, turn: &TurnContext<'_>) -> Result<Prepared> {
        // No timing/UI-independent literal Tab encoding is proven for Codex's
        // console composer. Keep this restriction out of the native queue path.
        if turn.surface.kind == terminal::TerminalKind::WindowsConsole && turn.prompt.contains('\t')
        {
            bail!(
                "Codex Windows console paste cannot preserve tabs; replace tab characters with spaces"
            );
        }
        Ok(Prepared {
            prompt: terminal_initial_prompt(turn)?,
            correlation_id: None,
        })
    }
    fn send(&self, turn: &TurnContext<'_>, _: &Prepared, file: Option<&Path>) -> Outcome {
        send_initial_prompt(turn, file.expect("surface transport has a prompt file")).into()
    }
    fn discard_prepared(&self, _: &TurnContext<'_>, _: Option<&Prepared>) {}
}

// The queue addresses the established thread; it never selects the active TUI thread.
struct CodexQueue;
impl Transport for CodexQueue {
    fn facts(&self) -> TransportFacts {
        TransportFacts {
            name: "provider-native-queue",
            readiness: Readiness::AfterLaunch {
                ready_delay: Duration::ZERO,
            },
            surface: None,
        }
    }
    fn prepare(&self, _: &TurnContext<'_>) -> Result<Prepared> {
        Ok(Prepared {
            prompt: String::new(),
            correlation_id: None,
        })
    }
    fn send(&self, turn: &TurnContext<'_>, _: &Prepared, _: Option<&Path>) -> Outcome {
        send_native_queue_message(
            CrossSessionMessageContext {
                bridge_executable: turn.bridge_executable,
                directory: turn.directory,
                provider_path: turn.provider_path,
                correlation_id: turn.claim_token,
                prompt: turn.prompt,
                deadline: turn.deadline,
            },
            &mut crate::native::clock::SystemClock,
        )
        .map_or_else(|outcome| outcome, |()| Outcome::Sent)
    }
    fn discard_prepared(&self, _: &TurnContext<'_>, _: Option<&Prepared>) {}
}

const APPLIED_MARKER: &str = "codex-config-override";

// Launch-argument launches were bound 2.4 to 5.3 s after their Claim on Linux (64 launches)
// and 0.9 to 10.4 s on macOS (45 launches), recorded on two machines to 2026-12-17.
const INITIAL_WAIT_FIRST_LOOK: Duration = Duration::from_secs(15);
const INITIAL_WAIT_LOOK_EVERY: Duration = Duration::from_secs(5);
// Codex draws the menu within seconds of its start; a long request costs no reads after this.
const INITIAL_WAIT_LOOK_UNTIL: Duration = Duration::from_secs(60);
const SIGNED_OUT: &str = "Codex shows its sign-in screen, so it has not started this request. The request stays pending: Codex goes on with it once someone signs in at that terminal, and its result can be read then. Otherwise close this session, run `codex login` and ask again";

impl NativeProviderAdapter for CodexAdapter {
    fn question_emissions(
        &self,
        reader: &Reader,
        receipt: &crate::native::session::requests::Receipt,
    ) -> Option<super::QuestionEmissions> {
        questions::read(reader, receipt)
    }

    fn completion_observation(&self, _reader: &Reader, _claim: &str) -> Option<serde_json::Value> {
        // Codex has no completion observation today.
        None
    }

    fn result_timeout_diagnostic(
        &self,
    ) -> Option<super::super::diagnostics::ResultTimeoutDiagnostic> {
        None
    }

    // Codex goes on with a launch-argument prompt once someone signs in at its menu, so the
    // request is neither failed nor released: only the waiting caller is told (#500).
    fn initial_wait_observation(&self) -> Option<super::InitialWaitObservation> {
        Some(super::InitialWaitObservation {
            after: INITIAL_WAIT_FIRST_LOOK,
            every: INITIAL_WAIT_LOOK_EVERY,
            until: INITIAL_WAIT_LOOK_UNTIL,
            bound: |reader, token| Ok(turn::binding(reader, token)?.is_some()),
            stalled: |screen| launch::is_sign_in_menu(screen).then_some(SIGNED_OUT),
        })
    }

    fn launch_dialog(&self) -> crate::native::consent::LaunchDialogSupport<'static> {
        crate::native::consent::LaunchDialogSupport::NotAnswered
    }

    fn applied_marker(&self) -> Option<&'static str> {
        Some(APPLIED_MARKER)
    }

    fn follow_up_transport(&self) -> Box<dyn Transport> {
        Box::new(CodexQueue)
    }

    fn cancel_support(&self, _directory: &Path) -> Result<super::CancelSupport> {
        Ok(super::CancelSupport::Unsupported(
            "in this release the TAB integration for codex does not support cancel".to_owned(),
        ))
    }

    fn retire_claim(&self, _store: &crate::native::session::Store) -> Result<()> {
        // Nothing to retire: this adapter forwards no cancel, so none of its records carries
        // authority past the Claim, and the Report refuses a completion for a released Claim.
        Ok(())
    }

    fn follow_up_static(&self, _reader: &Reader) -> super::FollowUpStatic {
        // Not evaluated here (the design defers them): at delivery the queue transport
        // decides the native queue's version floor from the recorded launch version and
        // the established thread from recorded events, before it starts any process.
        super::FollowUpStatic::Ok {
            unevaluated: &["codex_native_queue_version", "codex_thread"],
        }
    }

    fn question_capability(&self, reader: &Reader) -> super::QuestionCapability {
        // Emissions are observed only for turns bound through the injected lifecycle hooks;
        // the launch record says what was configured, not that Codex trusted or ran them.
        let emission =
            match launch_decision::lifecycle(reader.directory()).lifecycle_hooks_injected() {
                Ok(true) => super::EmissionObservation::Configured("hooks_injected_unverified"),
                Ok(false) => super::EmissionObservation::Unavailable("hooks_not_injected"),
                Err(error) => super::EmissionObservation::Unknown(format!("{error:#}")),
            };
        // Codex 0.166.0 has no addressed answer for a question in a running turn. A launch with
        // the notice hook lets the question through and tells the child to end its turn with it,
        // so the caller answers with `tell` once the Request has ended.
        let response = match launch_decision::notice(reader.directory()).notice_hook_injected() {
            Ok(true) => super::QuestionResponse::AnswerAfterTurn("hook_configured_unverified"),
            Ok(false) => super::QuestionResponse::Unsupported(super::NO_ADDRESSED_ANSWER_PATH),
            Err(error) => super::QuestionResponse::Unknown(format!("{error:#}")),
        };
        super::QuestionCapability { emission, response }
    }

    fn workspace_trust(
        &self,
        workspace: &Path,
        env: &super::super::consent::Environment,
        store: Option<&Path>,
    ) -> Result<super::super::consent::Trust> {
        trust::Lookup::Workspace.read(workspace, env, store)
    }

    fn store_lists_trusted(
        &self,
        workspace: &Path,
        env: &super::super::consent::Environment,
        store: Option<&Path>,
    ) -> Result<bool> {
        Ok(matches!(
            trust::Lookup::StoreOnly.read(workspace, env, store)?,
            super::super::consent::Trust::Trusted(_)
        ))
    }

    // Codex keeps consent out of no folder beyond its store's decline.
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
        launch_environment_removals()
    }

    fn diagnose(
        &self,
        context: super::super::diagnostics::Context<'_>,
    ) -> Vec<super::super::diagnostics::Check> {
        diagnose_codex(context)
    }

    fn prepare_launch(&self, context: LaunchContext<'_>) -> Result<LaunchPlan> {
        prepare_launch_for_platform(context, cfg!(windows), super::super::consent::authorized)
    }

    fn reopen(&self) -> Result<&'static dyn ReopenSupport> {
        bail!("{CODEX_REOPEN_UNSUPPORTED}")
    }

    fn handle_hook(&self, directory: &Path, payload: &serde_json::Value) -> Result<()> {
        // A hook payload names its event; a legacy notify payload names none. An event outside
        // TAB's injected set is ignored.
        if let Some(event) = codex_string(payload, "hook_event_name") {
            return match hooks::Hook::from_event(event) {
                Some(hooks::Hook::UserPromptSubmit) => {
                    turn::bind(&Store::open_unchecked(directory), payload)
                }
                Some(hooks::Hook::Stop) => turn::stop(&Store::open_unchecked(directory), payload),
                Some(hooks::Hook::QuestionNotice) => {
                    if let Some(output) = question_notice::pre_tool_use(directory, payload)? {
                        use std::io::Write;
                        let mut stdout = std::io::stdout().lock();
                        writeln!(stdout, "{output}")?;
                        stdout.flush()?;
                    }
                    Ok(())
                }
                None => Ok(()),
            };
        }
        let pending = match turn::notify(&Store::open_unchecked(directory), payload)? {
            turn::Route::Bound | turn::Route::Stale => return Ok(()),
            turn::Route::Unbound(pending) => pending,
        };
        let raw_message = codex_string(payload, "last-assistant-message")
            .map(|message| message.trim())
            .filter(|message| !message.is_empty())
            .ok_or_else(|| anyhow::anyhow!("Codex notify payload has no assistant result"))?;
        let Some(pending) = pending else {
            return Ok(());
        };
        let message = match correlated_response(raw_message, &pending) {
            Ok(message) => message,
            Err(_) if codex_input_correlates(payload, &pending) => raw_message,
            Err(_) => return Ok(()),
        };
        let thread_id = codex_owned_string(payload, "thread-id");
        let established_thread = established_codex_thread(directory)?;
        if established_thread
            .as_deref()
            .is_some_and(|established| thread_id.as_deref() != Some(established))
        {
            return Ok(());
        }
        session_turn::Report::for_claim(
            &Store::open_unchecked(directory),
            FirstPartyCli::Codex,
            Some(&pending.claim_token),
        )
        .with_provenance(Some("codex_notify"))
        .complete(message, thread_id, codex_owned_string(payload, "turn-id"))
        .context("failed to record the correlated Codex result")
    }

    fn run_control(&self, _arguments: &[String]) -> Result<()> {
        bail!("Codex does not expose TAB provider controls")
    }

    // Single surface decision shared with launch planning: native Windows Herdr is refused
    // before resolution, off Windows Herdr requires stable Codex 0.169.0+ once the CLI
    // version is known, and every admitted surface yields its initial-prompt Transport from
    // that same route.
    fn surface_support(
        &self,
        surface: terminal::TerminalKind,
        version: Option<&str>,
    ) -> super::SurfaceSupport {
        surface_route(cfg!(windows), surface, version).map(SurfaceRoute::initial_transport)
    }

    fn surface_version_requirement(&self, surface: terminal::TerminalKind) -> Option<String> {
        surface_version_requirement(cfg!(windows), surface)
    }
}

#[cfg(test)]
pub(super) fn windows_herdr_refusal() -> &'static str {
    CODEX_WINDOWS_HERDR_UNSUPPORTED
}

const HERDR_MINIMUM_VERSION: Version = Version::new(0, 169, 0);

const CODEX_WINDOWS_HERDR_UNSUPPORTED: &str = "Codex's Windows initial prompt is the injected console paste (#124), which writes the text without Return and then sends one Return only against the exact accepted screen; Herdr's terminal.send writes Return after the text and does not compare the screen. The launch-argument route Herdr uses on macOS and Linux would put the framed multi-line prompt on a Windows command line, which holds at most 32,767 characters (8,191 and no line break through an npm codex.cmd), less than a prompt can be with context attached. Choose --terminal windows-console";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum SurfaceRoute {
    /// Initial prompt travels as a positional launch argument after `-C <workspace>`.
    /// `no_daemon` adds `--no-daemon` on Herdr so tool commands run inside the hc terminal.
    LaunchArgument { no_daemon: bool },
    /// Initial prompt is delivered after launch through the Windows console paste transport.
    ConsolePaste,
}

impl SurfaceRoute {
    fn platform_default(windows: bool) -> Self {
        if windows {
            Self::ConsolePaste
        } else {
            Self::LaunchArgument { no_daemon: false }
        }
    }

    fn initial_transport(self) -> Box<dyn Transport> {
        match self {
            Self::LaunchArgument { .. } => Box::new(delivery::LAUNCH_ARGUMENT),
            Self::ConsolePaste => Box::new(CodexInitialPaste),
        }
    }

    fn no_daemon(self) -> bool {
        matches!(self, Self::LaunchArgument { no_daemon: true })
    }

    fn passes_prompt_argument(self) -> bool {
        matches!(self, Self::LaunchArgument { .. })
    }
}

// The one decision for whether Codex runs on a surface and how its initial prompt reaches
// Codex:
// - Native Windows Herdr is refused before any session exists: Codex's Windows initial
//   prompt is the injected console paste (#124), which Herdr's `terminal.send` cannot do,
//   and the launch-argument route would put the multi-line prompt on a Windows command
//   line. The upstream changes that would remove this refusal are in
//   docs/agents/herdr.md (#510).
// - Off Windows, Herdr requires stable Codex 0.169.0 or newer and passes `--no-daemon`,
//   so tool processes retain the hc terminal identity instead of running in the shared
//   app-server. Before the CLI version is probed (`version: None`, e.g. terminal selection
//   or an unprobed doctor check), Herdr is admitted on non-Windows platforms; once a
//   version is known (post-probe admission and launch planning), the 0.169.0 stable floor
//   is enforced on the version `herdr_codex_version` reads.
// - Every other admitted surface uses `SurfaceRoute::platform_default(windows)`: console
//   paste on Windows, launch argument without `--no-daemon` elsewhere.
fn surface_route(
    windows: bool,
    surface: terminal::TerminalKind,
    version: Option<&str>,
) -> std::result::Result<SurfaceRoute, super::SurfaceRefusal> {
    let Ok(decision) = surface_route_with(windows, surface, || {
        Ok::<_, std::convert::Infallible>(version.map(|text| ("version", text.to_owned())))
    });
    decision
}

// The version requirement `surface_route` applies once a version is known: only Herdr off
// Windows has one; Windows Herdr is refused, and every other surface admitted, at every version.
fn surface_version_requirement(windows: bool, surface: terminal::TerminalKind) -> Option<String> {
    (surface == terminal::TerminalKind::Herdr && !windows)
        .then(|| format!("stable Codex {HERDR_MINIMUM_VERSION} or newer"))
}

fn surface_route_with<E>(
    windows: bool,
    surface: terminal::TerminalKind,
    read_version: impl FnOnce() -> std::result::Result<Option<(&'static str, String)>, E>,
) -> std::result::Result<std::result::Result<SurfaceRoute, super::SurfaceRefusal>, E> {
    if surface == terminal::TerminalKind::Herdr {
        if windows {
            return Ok(Err(super::SurfaceRefusal::Platform(
                CODEX_WINDOWS_HERDR_UNSUPPORTED,
            )));
        }
        if let Some((label, version_text)) = read_version()? {
            let parsed = match herdr_codex_version(&version_text) {
                Ok(parsed) => parsed,
                Err(error) => {
                    return Ok(Err(super::SurfaceRefusal::Version(format!(
                        "Herdr requires stable Codex {HERDR_MINIMUM_VERSION} or newer with --no-daemon; {label}: {version_text} ({error:#})"
                    ))));
                }
            };
            if parsed < HERDR_MINIMUM_VERSION || !parsed.pre.is_empty() {
                return Ok(Err(super::SurfaceRefusal::Version(format!(
                    "Herdr requires stable Codex {HERDR_MINIMUM_VERSION} or newer with --no-daemon; {label}: {version_text}"
                ))));
            }
        }
        return Ok(Ok(SurfaceRoute::LaunchArgument { no_daemon: true }));
    }
    Ok(Ok(SurfaceRoute::platform_default(windows)))
}

// Codex's home: `config.toml` under `CODEX_HOME`, or under `.codex` in the user home. An
// empty `CODEX_HOME` keeps the relative spelling, `config.toml` in the caller's working
// directory, and the user home is required even when `CODEX_HOME` is set.
#[derive(Debug)]
struct Home {
    config: std::path::PathBuf,
}

impl Home {
    fn resolve(env: &crate::native::consent::Environment) -> Result<Self> {
        let home = crate::native::consent::user_home(env)?;
        Ok(Self {
            config: env
                .codex_home
                .as_deref()
                .map(std::path::PathBuf::from)
                .unwrap_or_else(|| std::path::PathBuf::from(home).join(".codex"))
                .join("config.toml"),
        })
    }

    // The directory in which Codex keeps its memories and runs its background memory
    // consolidation, beside its `config.toml`.
    fn memory_workspace(&self) -> Result<std::path::PathBuf> {
        Ok(self
            .config
            .parent()
            .context("Codex config path has no parent")?
            .join("memories"))
    }
}

// The Codex memory workspace of the caller's environment. TAB's launch admission
// refuses that workspace by default (issue #216); the location is Codex's, so it is
// declared here.
pub(super) fn memory_workspace(
    env: &crate::native::consent::Environment,
) -> Result<std::path::PathBuf> {
    Home::resolve(env)?.memory_workspace()
}

// The complete launch command: the requested policy in Codex's flags (the bypass only when
// requested, then `--no-daemon` when the decided surface route requires it, then effort,
// then model), then Codex's own arguments with the workspace trust override at their start
// when consent authorizes it. `authorized` is the consent gate; production passes
// `consent::authorized`, and the applied marker is recorded right after a positive answer,
// before the plan exists.
fn prepare_launch_for_platform(
    context: LaunchContext<'_>,
    windows: bool,
    authorized: fn(&Path, FirstPartyCli) -> Result<bool>,
) -> Result<LaunchPlan> {
    let route = recorded_surface_route(context.directory, windows)?;
    let claim_token =
        session_turn::current_claim_token(&Reader::open_unchecked(context.directory))?
            .context("Codex launch has no native turn claim")?;
    let pending = install_pending_turn_for_prompt(context.directory, &claim_token, context.prompt)?;
    let mut arguments = provider_launch_args(FirstPartyCli::Codex, context.yolo)
        .into_iter()
        .map(OsString::from)
        .collect::<Vec<_>>();
    if route.no_daemon() {
        arguments.push(OsString::from("--no-daemon"));
    }
    if let Some(effort) = context.effort {
        arguments.extend(
            provider_effort_args(FirstPartyCli::Codex, effort)?
                .into_iter()
                .map(OsString::from),
        );
    }
    if let Some(model) = context.model {
        arguments.extend(
            provider_model_args(FirstPartyCli::Codex, model)
                .into_iter()
                .map(OsString::from),
        );
    }
    let mut own = codex_launch_arguments(
        context.bridge_executable,
        context.workspace,
        context.prompt,
        &pending,
        route,
    )?;
    let hook_override = hooks::prepare(context.directory, context.bridge_executable)?;
    if let Some(value) = hook_override {
        // Immediately after the unchanged notify override, before a positional prompt.
        own.splice(2..2, [OsString::from("-c"), OsString::from(value)]);
    }
    let mut trust_grant = None;
    if authorized(context.directory, FirstPartyCli::Codex)? {
        // Process-local TOML override through `-c`, which Codex 0.178.0 labels deprecated
        // (docs/agents/codex.md); never edits config.toml or any approval/sandbox setting.
        // Insert before the positional prompt.
        own.splice(
            0..0,
            [
                OsString::from("-c"),
                OsString::from(workspace_trust_override(context.workspace)?),
            ],
        );
        trust_grant = Some(super::super::consent::apply_option(
            context.directory,
            FirstPartyCli::Codex,
            APPLIED_MARKER,
            context.workspace,
            None,
        )?);
    }
    arguments.extend(own);
    Ok(LaunchPlan {
        trust_grant,
        arguments,
        initial_prompt: InitialPromptDisposition::of(route.initial_transport().as_ref()),
        watcher: Box::new(transcript::Watcher),
        environment_removals: launch_environment_removals(),
    })
}

// Decides the launch route from the bound surface record (never an inherited
// `HC_TERMINAL_ID`, which can be stale) and, whenever `surface_route_with` requires a
// version, the manifest's recorded provider version. Fixtures without a bound surface
// record use the platform's non-Herdr default.
fn recorded_surface_route(directory: &Path, windows: bool) -> Result<SurfaceRoute> {
    let reader = Reader::open_unchecked(directory);
    let Some(text) = reader
        .record(crate::native::session::CoreRecord::Terminal)
        .text()?
    else {
        return Ok(SurfaceRoute::platform_default(windows));
    };
    let surface = crate::native::session::record::terminal(&text)?;
    surface_route_with(windows, surface.kind, || {
        reader
            .manifest()
            .map(|manifest| Some(("recorded version", manifest.provider_version)))
    })?
    .map_err(|refusal| super::super::failure_kind::Unsupported::new(refusal.to_string()).into())
}

// A record without prompt sizes, as a binary before them wrote it; the tests use it for
// that shape and for turns whose prompt is not under test.
#[cfg(test)]
fn install_pending_turn(directory: &Path, claim_token: &str) -> Result<PendingCodexTurn> {
    let pending = PendingCodexTurn::new(claim_token)?;
    write_pending_turn(directory, &pending)?;
    Ok(pending)
}

// The initial turn's record, written once with the sizes of the prompt as Codex receives it
// (the launch argument on macOS, the paste on Windows: both are `correlated_prompt`).
fn install_pending_turn_for_prompt(
    directory: &Path,
    claim_token: &str,
    prompt: &str,
) -> Result<PendingCodexTurn> {
    let mut pending = PendingCodexTurn::new(claim_token)?;
    let framed = correlated_prompt(prompt, &pending);
    pending.record_framed_prompt(&framed);
    write_pending_turn(directory, &pending)?;
    Ok(pending)
}

#[cfg(test)]
mod tests;
