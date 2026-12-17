//! Observations and advice only. No recovery, delivery, terminal control, or settings writes.
use super::args::{option_value, set_flag_once, set_once, unicode_workspace};
use super::diagnostics::{Availability, Check, Context};
use super::query::observation::judgment::{
    self, ActiveHandle, BoundOwner, Cancel, Hold, Lifecycle, OwnerJudgment, ResultCandidate,
    Surface, SurfacePresence, SurfaceSource, Turn,
};
use super::query::observation::{Observation, PartialObservation, SessionEvidence};
use super::{NativeCommand, consent, provider, query, reopen, session_start, terminal};
use crate::native::clock::SystemClock;
use crate::native::diagnostics::vocabulary::{CheckId, Reason};
use crate::native::process_env::{PROBE_TIMEOUT, probe};
use crate::native::provider_installation::{
    Executable, read_installed_version, read_version_probe, resolve_provider,
};
use crate::native::query::request::RequestState;
use crate::native::session::Reader;
use crate::native::session::launch;
use crate::native::session::origin::{OriginEnvironment, OriginObservation, SourceKind};
use crate::native::session::primitives::{require_valid_session_id, unix_ms};
use crate::native::session::schema::SessionManifest;
use agent_bridge::PUBLIC_COMMAND;
use agent_bridge::{FirstPartyCli, terminal_safe_text};
use anyhow::{Result, bail};
use installation::{
    VersionOutcome, VersionProbe, executable_check, version_check, version_outcome, workspace_check,
};
use serde_json::{Value, json};
use std::fs;
use std::str::FromStr;
use std::time::Instant;

mod installation;
mod shell_startup;

#[derive(Debug)]
pub(crate) struct DoctorRequest {
    session: Option<String>,
    provider: Option<FirstPartyCli>,
    probe: bool,
    json: bool,
}

pub(super) fn parse_args(args: &[String]) -> Result<NativeCommand> {
    let mut request = DoctorRequest {
        session: None,
        provider: None,
        probe: false,
        json: false,
    };
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--provider" => {
                let value = option_value(args, &mut index, "--provider")?;
                set_once(
                    &mut request.provider,
                    FirstPartyCli::from_str(value).map_err(anyhow::Error::msg)?,
                    "--provider",
                )?;
            }
            "--probe" => set_flag_once(&mut request.probe, "--probe")?,
            "--json" => set_flag_once(&mut request.json, "--json")?,
            value if !value.starts_with('-') => {
                require_valid_session_id(value)?;
                set_once(&mut request.session, value.to_owned(), "session")?;
            }
            value => bail!("unknown doctor option: {value}"),
        }
        index += 1;
    }
    if request.session.is_some() == request.provider.is_some() {
        bail!("doctor requires either one session id or --provider <codex|claude|agy|pi>");
    }
    Ok(NativeCommand::Doctor(request))
}

pub(super) fn run(request: DoctorRequest) -> Result<()> {
    let started = unix_ms();
    let deadline = Instant::now() + PROBE_TIMEOUT;
    let diagnosis = assemble_checks(&request, deadline)?;
    render_report(&request, started, diagnosis)
}

struct Diagnosis {
    provider: Option<FirstPartyCli>,
    manifest: Option<SessionManifest>,
    scope: Value,
    observations: Value,
    checks: Vec<Check>,
}

// The tmux executable used for sessions on the Linux tmux surface. Its version is
// read only with --probe, like a provider's. TAB runs tmux by its path without writing it as
// text, so a path that is not Unicode text stays usable and its evidence `path` is null.
#[cfg(target_os = "linux")]
fn tmux_check(probe: bool, deadline: Instant) -> Check {
    tmux_check_with(
        crate::native::terminal::linux::pidfd::open_own(),
        probe,
        deadline,
    )
}

// `pidfd` is the outcome of opening a pidfd on this process, which a tmux session needs.
#[cfg(target_os = "linux")]
fn tmux_check_with(pidfd: std::io::Result<()>, probe: bool, deadline: Instant) -> Check {
    use crate::native::terminal::linux::tmux::{
        InstalledVersion, MINIMUM_VERSION, installed_version, resolve_tmux,
    };
    use Availability::*;
    if let Err(error) = pidfd {
        return Check::new(
            CheckId::TMUX,
            Unavailable,
            Reason::TMUX_UNAVAILABLE,
            format!(
                "{:#}",
                crate::native::terminal::linux::pidfd::tmux_unsupported(error)
            ),
            "Use tmux sessions on Linux 5.3 or later.",
        );
    }
    let install = format!(
        "Install tmux {}.{} or later and check absolute PATH entries.",
        MINIMUM_VERSION.0, MINIMUM_VERSION.1
    );
    let path = match resolve_tmux() {
        Ok(path) => path,
        Err(error) => {
            return Check::new(
                CheckId::TMUX,
                Unavailable,
                Reason::TMUX_UNAVAILABLE,
                format!("{error:#}"),
                install,
            );
        }
    };
    let attach = "Each tmux session starts its own server; ask and inspect print the command that attaches to it.";
    if !probe {
        return Check::new(
            CheckId::TMUX,
            Available,
            Reason::TMUX_FOUND,
            "tmux executable was resolved; its version was not read without --probe.",
            attach,
        )
        .evidence(json!({"path": path.to_str()}));
    }
    match installed_version(&path, deadline) {
        Ok(InstalledVersion::Supported(version)) => Check::new(
            CheckId::TMUX,
            Available,
            Reason::TMUX_FOUND,
            format!("{version} was resolved."),
            attach,
        )
        .evidence(json!({"path": path.to_str(), "version": version})),
        Ok(InstalledVersion::TooOld(version)) => Check::new(
            CheckId::TMUX,
            Unavailable,
            Reason::TMUX_TOO_OLD,
            format!("{version} is older than managed sessions require."),
            install,
        )
        .evidence(json!({"path": path.to_str(), "version": version})),
        Err(error) => Check::new(
            CheckId::TMUX,
            Unavailable,
            Reason::TMUX_UNAVAILABLE,
            format!("{error:#}"),
            install,
        )
        .evidence(json!({"path": path.to_str()})),
    }
}

// The provider-installation rows, and what they observed: the executable a probe may run,
// the version text a --probe read, and the outcome of that probe.
struct Installation {
    executable_row: Check,
    executable: Option<std::path::PathBuf>,
    version_row: Check,
    version: Option<String>,
    outcome: VersionOutcome,
}

// How doctor runs a provider's `--version` probe.
#[derive(Clone, Copy)]
enum VersionRun {
    // Isolated like doctor's other `--version` probes (`process_env::probe`): a scratch
    // directory, and `AGENT_BRIDGE_NATIVE_SESSION_DIR` removed besides the adapter's removals.
    Isolated,
    // As the launch runs it, because its version decides the Surface `ask` would choose: the
    // launch's own command and reading (`read_installed_version`), in the invoking directory
    // and environment, under doctor's diagnostic limits (`process_env::probe_output`).
    Launch,
}

// The executable is the manifest's in session mode and a PATH lookup otherwise; its version
// is read only with --probe, within the shared deadline, as `run` says.
fn observe_installation(
    provider: FirstPartyCli,
    manifest: Option<&SessionManifest>,
    probe_requested: bool,
    run: VersionRun,
    deadline: Instant,
) -> Installation {
    let resolved = match manifest {
        Some(manifest) => Ok(manifest.provider_path.clone()),
        None => resolve_provider(provider),
    };
    let (executable_row, executable) = executable_check(resolved.map(Executable::observe));
    let version_probe = if !probe_requested {
        VersionProbe::NotRequested
    } else if let Some(path) = &executable {
        let report = match run {
            VersionRun::Isolated => probe(
                path,
                &["--version"],
                None,
                provider::probe_environment_removals(provider),
                deadline,
            )
            .map(|output| read_version_probe(provider, &output)),
            VersionRun::Launch => read_installed_version(provider, path, |command, _| {
                crate::native::process_env::probe_output(command, deadline)
            }),
        };
        match report {
            Ok(report) => VersionProbe::Completed(report),
            Err(error) => VersionProbe::Failed(error),
        }
    } else {
        VersionProbe::NoExecutable
    };
    let outcome = version_outcome(&version_probe);
    let (version_row, version) = version_check(provider, version_probe);
    Installation {
        executable_row,
        executable,
        version_row,
        version,
        outcome,
    }
}

// The Surface `ask` would start `provider` on without `--terminal`, decided by the decision
// `ask` makes (`session_start::automatic_surface`, then `admit_choice` with the version), and
// that Surface when one is known. Where the provider's version decides it, `version` is the
// outcome of the launch's own version probe. The caller check of an automatic Herdr choice is
// not run: doctor opens no connection to a core.
fn terminal_selection_check(
    provider: FirstPartyCli,
    chosen: Result<(terminal::Selection, session_start::EarlyChoice)>,
    version: Option<&VersionOutcome>,
) -> (Check, Option<terminal::TerminalKind>) {
    use Availability::*;
    use session_start::EarlyChoice;
    const DEFAULT: &str =
        "Default terminal selection from the launch adapter; no app was opened or controlled.";
    const NEXT: &str = "An explicit ask --terminal can select another supported host; live surface availability has not been tested.";
    const CALLER: &str =
        "ask also verifies that it runs in the calling Herdr terminal, which doctor does not check";
    let failed = |error: anyhow::Error| {
        (
            Check::new(
                CheckId::TERMINAL_SELECTION,
                Unavailable,
                Reason::TERMINAL_SELECTION_FAILED,
                DEFAULT,
                NEXT,
            )
            .evidence(json!({"error": format!("{error:#}")})),
            None,
        )
    };
    let (selection, admitted, by_version) = match chosen {
        Err(error) => return failed(error),
        Ok((selection, EarlyChoice::Known(admitted))) => (selection, admitted, false),
        Ok((
            selection,
            EarlyChoice::ByVersion {
                fallback,
                requirement,
            },
        )) => {
            let undecided = |availability, reason, why: &str, next: String| {
                (
                    Check::new(
                        CheckId::TERMINAL_SELECTION,
                        availability,
                        reason,
                        format!(
                            "Inside Herdr the automatic choice is Herdr where the installed version is {requirement}, and {} otherwise; {why}. No app was opened or controlled.",
                            fallback.display_name()
                        ),
                        next,
                    )
                    .evidence(json!({
                        "terminal": null,
                        "fallback": fallback,
                        "herdr_requires": requirement,
                    })),
                    None,
                )
            };
            match version {
                Some(VersionOutcome::Supported(text)) => {
                    match session_start::admit_choice(provider, selection, Some(text)) {
                        Ok(admitted) => (selection, admitted, true),
                        Err(error) => return failed(error),
                    }
                }
                None | Some(VersionOutcome::NotRequested) => {
                    return undecided(
                        Unknown,
                        Reason::PROBE_NOT_REQUESTED,
                        "the version was not read",
                        format!(
                            "Add --probe to read the provider version as ask reads it, from the directory you launch from. {NEXT}"
                        ),
                    );
                }
                Some(VersionOutcome::NoExecutable) => {
                    return undecided(
                        Unknown,
                        Reason::EXECUTABLE_UNAVAILABLE,
                        "no executable could be probed, and ask fails before it chooses a terminal",
                        "Inspect the provider_executable check.".to_owned(),
                    );
                }
                Some(VersionOutcome::Failed) => {
                    return undecided(
                        Unknown,
                        Reason::VERSION_PROBE_FAILED,
                        "the version probe produced no version, and ask's own probe decides before it chooses a terminal",
                        "Inspect the provider_version check.".to_owned(),
                    );
                }
                Some(VersionOutcome::Refused { too_old }) => {
                    return undecided(
                        if *too_old { Unavailable } else { Unknown },
                        if *too_old {
                            Reason::VERSION_UNSUPPORTED
                        } else {
                            Reason::VERSION_UNRECOGNIZED
                        },
                        "ask refuses the version read here before it chooses a terminal",
                        "Inspect the provider_version check.".to_owned(),
                    );
                }
            }
        }
    };
    let kind = admitted.kind;
    let (availability, reason) = if kind.supported_on_this_platform() {
        (Available, Reason::TERMINAL_SELECTED)
    } else {
        (Unavailable, Reason::TERMINAL_UNSUPPORTED)
    };
    let mut evidence = json!({"terminal": kind});
    let detail = match selection {
        terminal::Selection::Kind(_) => DEFAULT.to_owned(),
        terminal::Selection::Herdr { fallback } => {
            evidence["fallback"] = json!(fallback);
            match (admitted.herdr_refusal, by_version) {
                (Some(refusal), _) => format!(
                    "Inside Herdr the automatic choice is {}, the terminal chosen outside Herdr, because {refusal:#}. No app was opened or controlled.",
                    fallback.display_name()
                ),
                (None, true) => format!(
                    "Inside Herdr the automatic choice is Herdr for the version read here; {CALLER}. No app was opened or controlled."
                ),
                (None, false) => format!(
                    "Inside Herdr the automatic choice is Herdr for this provider; {CALLER}. No app was opened or controlled."
                ),
            }
        }
    };
    (
        Check::new(
            CheckId::TERMINAL_SELECTION,
            availability,
            reason,
            detail,
            NEXT,
        )
        .evidence(evidence),
        Some(kind),
    )
}

pub(in crate::native) fn state_root_check() -> Check {
    state_root_diagnosis(crate::native::session::root_privacy::inspect_selected())
}

pub(in crate::native) fn state_root_diagnosis(result: Result<bool>) -> Check {
    use crate::native::session::root_privacy::{Diagnosis, RootStatus};
    match result {
        Ok(_) => Check::new(
            CheckId::STATE_ROOT,
            Availability::Available,
            Reason::STATE_ROOT_PRIVATE,
            "State root has private permissions.",
            "No action is needed.",
        ),
        Err(error) => {
            let diagnosis = error.downcast_ref::<Diagnosis>();
            let (availability, reason) = match diagnosis.map(|d| d.status) {
                Some(RootStatus::NotPrivate) => {
                    (Availability::Unavailable, Reason::STATE_ROOT_NOT_PRIVATE)
                }
                Some(RootStatus::Absent) => (Availability::Unknown, Reason::STATE_ROOT_ABSENT),
                _ => (Availability::Unknown, Reason::STATE_ROOT_UNREADABLE),
            };
            Check::new(
                CheckId::STATE_ROOT,
                availability,
                reason,
                format!("{error:#}"),
                diagnosis.map(|d| d.remedy.as_str()).unwrap_or_default(),
            )
        }
    }
}

// Keep record reads and probes interleaved in their original order. record_checks
// releases its snapshot before any surface or provider probe uses the shared deadline.
fn assemble_checks(request: &DoctorRequest, deadline: Instant) -> Result<Diagnosis> {
    use Availability::*;
    let mut checks = vec![Check::new(
        CheckId::PLATFORM,
        if cfg!(any(target_os = "macos", target_os = "linux", windows)) {
            Available
        } else {
            Unavailable
        },
        if cfg!(any(target_os = "macos", target_os = "linux", windows)) {
            Reason::PLATFORM_SUPPORTED
        } else {
            Reason::PLATFORM_UNSUPPORTED
        },
        format!("Managed terminals on {}", std::env::consts::OS),
        "Managed launch and delivery require a supported platform; stored records can still be inspected.",
    )];
    let directory = request
        .session
        .as_ref()
        .and_then(|id| match Reader::session_directory(id) {
            Ok(directory) => Some(directory),
            Err(error) => {
                checks.push(Check::new(
                    CheckId::SESSION_RECORDS,
                    Unavailable,
                    Reason::SESSION_UNAVAILABLE,
                    format!("{error:#}"),
                    "Check the explicit session id and state directory.",
                ));
                unknown_session_checks(id, Reason::SESSION_UNAVAILABLE, &mut checks);
                cancel_check(
                    &Cancel::Unreadable("session unavailable".to_owned()),
                    id,
                    &mut checks,
                );
                unobserved_origin_check(id, &mut checks);
                hold_check(
                    &Hold::Unreadable("session unavailable".to_owned()),
                    id,
                    &mut checks,
                );
                None
            }
        });
    let mut observations = json!({});
    let mut selected_terminal = None;
    let mut installation = None;
    if let Some(provider) = request.provider {
        let chosen = session_start::automatic_surface(provider);
        // Where the provider's version decides the Surface (inside hc), provider-only mode
        // observes the executable and, with --probe, reads its version first, through the
        // launch's own probe. Everywhere else the probe keeps its place and its isolation. The
        // rows keep their places in the report.
        if matches!(
            chosen,
            Ok((_, session_start::EarlyChoice::ByVersion { .. }))
        ) {
            installation = Some(observe_installation(
                provider,
                None,
                request.probe,
                VersionRun::Launch,
                deadline,
            ));
        }
        let (check, selected) = terminal_selection_check(
            provider,
            chosen,
            installation.as_ref().map(|observed| &observed.outcome),
        );
        selected_terminal = selected;
        checks.push(check);
        #[cfg(windows)]
        checks.push(match terminal::windows_powershell_executable() {
            Ok(path) => Check::new(
                CheckId::POWERSHELL,
                Available,
                Reason::POWERSHELL_FOUND,
                "PowerShell 7 executable was resolved.",
                "The managed console is created only by ask.",
            )
            .evidence(json!({"path": path})),
            Err(error) => Check::new(
                CheckId::POWERSHELL,
                Unavailable,
                Reason::POWERSHELL_UNAVAILABLE,
                format!("{error:#}"),
                "Install PowerShell 7 and check absolute PATH entries.",
            ),
        });
        #[cfg(target_os = "linux")]
        if selected_terminal == Some(terminal::TerminalKind::Tmux) {
            checks.push(tmux_check(request.probe, deadline));
        }
    }
    let mut session_terminal = None;
    let mut copied_session = false;
    let manifest = directory.as_ref().and_then(|directory| {
        let mut clock = SystemClock;
        let (manifest, evidence, launch_host) = record_checks(
            &Reader::open_unchecked(directory),
            request.session.as_deref().unwrap(),
            deadline,
            &mut checks,
            &mut observations,
            &mut OriginEnvironment::production(&mut clock),
        );
        if request.probe {
            surface_check(
                &evidence,
                &Reader::open_unchecked(directory),
                deadline,
                &mut checks,
            );
        }
        copied_session = evidence.owner.copy.is_some()
            || evidence
                .surface_presence
                .get()
                .is_some_and(|(_, copy)| copy.is_some());
        reopen::marker_check(
            &Reader::open_unchecked(directory),
            request.session.as_deref().unwrap(),
            &mut checks,
        );
        session_terminal =
            recorded_terminal(&Reader::open_unchecked(directory), launch_host, &evidence);
        manifest
    });
    let provider = match manifest
        .as_ref()
        .map(|m| FirstPartyCli::from_str(&m.provider))
    {
        Some(Ok(provider)) => Some(provider),
        Some(Err(error)) => {
            checks.push(Check::new(
                CheckId::PROVIDER,
                Unknown,
                Reason::PROVIDER_UNRECOGNIZED,
                error,
                "Inspect the recorded provider; do not guess a replacement.",
            ));
            None
        }
        None => request.provider,
    };
    let mut executable = None;
    let mut current_version = None;
    let mut scope_workspace = None;
    let mut consent_state = Value::Null;
    if let Some(provider) = provider {
        if !copied_session {
            let observed = match installation.take() {
                Some(observed) => observed,
                None => observe_installation(
                    provider,
                    manifest.as_ref(),
                    request.probe,
                    VersionRun::Isolated,
                    deadline,
                ),
            };
            checks.push(observed.executable_row);
            executable = observed.executable;
            checks.push(observed.version_row);
            current_version = observed.version;
        }
        let workspace = manifest
            .as_ref()
            .map(|m| m.workspace.clone())
            .map_or_else(current_workspace, Ok)?;
        checks.push(workspace_check(
            &workspace,
            fs::metadata(&workspace).map(|metadata| metadata.is_dir()),
        ));
        if let Some(directory) = &directory {
            let consent = consent::observe(directory);
            consent_state = consent.value()["state"].clone();
            let availability = if consent.state() == Some(consent::ConsentState::Verified) {
                Available
            } else {
                Unknown
            };
            checks.push(Check::new(CheckId::WORKSPACE_CONSENT, availability, Reason::RECORDED_WORKSPACE_CONSENT,
                "Launch-time workspace consent and its provider-owned source. This is historical evidence, not a new trust grant.",
                "Inspect workspace_consent; consent revoke disables sharing, and consent reset permits fresh provider evidence on a later ask.").evidence(consent.into_value()));
        }
        if !copied_session {
            let environment = consent::Environment::current();
            checks.extend(provider::diagnose(
                provider,
                Context {
                    directory: directory.as_deref(),
                    manifest: manifest.as_ref(),
                    executable: executable.as_deref(),
                    current_version: current_version.as_deref(),
                    workspace: &workspace,
                    probe: request.probe,
                    deadline,
                    environment: &environment,
                },
            ));
        }
        scope_workspace = Some(workspace);
    }
    if !copied_session {
        let probe_context = if !request.probe {
            shell_startup::ProbeContext::NotRequested
        } else if request.session.is_some() {
            session_terminal.map_or(
                shell_startup::ProbeContext::Unknown,
                shell_startup::ProbeContext::Terminal,
            )
        } else {
            selected_terminal.map_or(
                shell_startup::ProbeContext::Undecided,
                shell_startup::ProbeContext::Terminal,
            )
        };
        checks.push(shell_startup::shell_environment_check(
            probe_context,
            || shell_startup::run_probe(deadline),
        ));
    }
    let workspace = scope_workspace
        .or_else(|| manifest.as_ref().map(|m| m.workspace.clone()))
        .or_else(|| current_workspace().ok());
    let scope = json!({
        "session": request.session,
        "provider": provider.map(|p| p.as_str()),
        "executable": executable,
        "executable_source": executable.as_ref().map(|_| {
            if manifest.is_some() { "launch_record" } else { "resolved_path" }
        }),
        "current_version": current_version,
        "model": manifest.as_ref().and_then(|m| m.model.as_deref()),
        "effort": manifest.as_ref().and_then(|m| m.effort.as_deref()),
        "workspace": workspace,
        "probe": request.probe,
        "probe_budget_ms": PROBE_TIMEOUT.as_millis(),
        "consent_state": consent_state,
    });
    checks.push(state_root_check());
    Ok(Diagnosis {
        provider,
        manifest,
        scope,
        observations,
        checks,
    })
}

// When no session manifest names the workspace, doctor diagnoses the current directory, which
// it refuses as `ask` would when its path, or the directory it resolves to, is not Unicode text.
// A Windows junction keeps its own Unicode spelling in the current directory.
fn current_workspace() -> Result<std::path::PathBuf> {
    let directory = std::env::current_dir()?;
    if let Ok(resolved) = directory.canonicalize() {
        unicode_workspace(resolved)?;
    }
    unicode_workspace(directory)
}

/// The launch host record bound to the receipt takes precedence over the surface records.
/// `launch_host` is the host record that the session's Observation judged. Its terminal
/// never changes once written. When no Observation could be read, the host record is read
/// here, after the snapshot attempt, without its lock.
fn recorded_terminal(
    reader: &Reader,
    launch_host: Option<launch::host::HostObservation>,
    evidence: &SessionEvidence,
) -> Option<terminal::TerminalKind> {
    let launch_host = launch_host.unwrap_or_else(|| {
        let receipt = launch::read(reader).ok().flatten();
        launch::host::observe(reader, receipt.as_ref())
    });
    if let launch::host::HostObservation::Recorded(host) = launch_host {
        return Some(host.terminal);
    }
    surface_kind(evidence)
}

/// Active and closing handles supply their effective kind. A close tombstone supplies
/// a kind only when its `terminal` field names one.
fn surface_kind(evidence: &SessionEvidence) -> Option<terminal::TerminalKind> {
    match &evidence.surface {
        query::observation::SurfaceRecord::Active(Ok(Some(surface)))
        | query::observation::SurfaceRecord::Closing(Ok(surface)) => Some(surface.kind),
        query::observation::SurfaceRecord::Closed(Ok(tombstone)) => {
            serde_json::from_value(tombstone.get("terminal")?.clone()).ok()
        }
        _ => None,
    }
}

fn render_report(request: &DoctorRequest, started: u128, diagnosis: Diagnosis) -> Result<()> {
    use Availability::*;
    let Diagnosis {
        provider,
        manifest,
        scope,
        observations,
        checks,
    } = diagnosis;
    let report = json!({
        "schema_version": 1, "ok": true, "session": request.session,
        "provider": provider.map(|p| p.as_str()), "probe": request.probe,
        "scope": scope,
        "started_unix_ms": started, "finished_unix_ms": unix_ms(),
        "configured": manifest.as_ref().map(|m| json!({
            "workspace": m.workspace, "provider_path": m.provider_path,
            "provider_version_at_launch": m.provider_version,
            "model": m.model, "effort": m.effort, "yolo": m.yolo,
        })),
        "observations": observations, "checks": checks,
    });
    if request.json {
        println!("{}", serde_json::to_string_pretty(&report)?);
        return Ok(());
    }
    println!(
        "scope: {}",
        terminal_safe_text(&report["scope"].to_string(), false)
    );
    println!(
        "doctor: {}",
        request
            .session
            .as_deref()
            .unwrap_or_else(|| provider.map_or("unknown", |p| p.as_str()))
    );
    for key in ["configured", "observations"] {
        if !report[key].is_null() {
            println!(
                "{key}: {}",
                terminal_safe_text(&report[key].to_string(), false)
            );
        }
    }
    for check in &checks {
        println!(
            "[{}] {} ({})\n  {}\n  next: {}",
            match check.availability {
                Available => "available",
                Unavailable => "unavailable",
                Unknown => "unknown",
            },
            check.id,
            check.reason_code,
            terminal_safe_text(&check.detail, false),
            terminal_safe_text(&check.next_action, false)
        );
        if !check.evidence.is_null() {
            println!(
                "  evidence: {}",
                terminal_safe_text(&check.evidence.to_string(), false)
            );
        }
        if let Some(command) = &check.next_command {
            println!(
                "  command argv: {}",
                terminal_safe_text(&serde_json::to_string(command)?, false)
            );
        }
    }
    Ok(())
}

/// The session's record checks. Returns the manifest, the evidence, and the launch host
/// record that the Observation judged (`None` when no Observation could be read).
pub(super) fn record_checks(
    reader: &Reader,
    id: &str,
    deadline: Instant,
    checks: &mut Vec<Check>,
    observations: &mut Value,
    environment: &mut OriginEnvironment<'_>,
) -> (
    Option<SessionManifest>,
    SessionEvidence,
    Option<launch::host::HostObservation>,
) {
    let (manifest, evidence, surface, hold, launch_host) = match Observation::read(reader) {
        Ok(observation) => {
            session_checks(&observation, checks, observations);
            checks.push(shell_startup::launch_stage_check(
                &observation.launch_host,
                surface_kind(&observation.evidence),
                shell_startup::LaterEvidence {
                    owner_recorded: matches!(
                        observation.evidence.owner.record,
                        crate::native::session::owner::OwnerRecord::Recorded(_)
                    ),
                },
                id,
            ));
            cancel_check(&observation.judgments.cancel, id, checks);
            let origin = observation.observe_origin(reader, Some(deadline), environment);
            origin.add_fields(observations);
            origin_check(
                &origin,
                observation.judgments.lifecycle == Lifecycle::Closed,
                id,
                checks,
            );
            let Observation {
                records,
                evidence,
                judgments,
                launch_host,
                ..
            } = observation;
            (
                Some(records.manifest),
                evidence,
                judgments.surface,
                judgments.hold,
                Some(launch_host),
            )
        }
        Err(error) => {
            let reason = if error.is::<query::SnapshotBusy>() {
                Reason::RECORDS_BUSY
            } else {
                Reason::RECORDS_UNREADABLE
            };
            checks.push(Check::new(CheckId::SESSION_RECORDS, Availability::Unknown, reason, format!("{error:#}"), "Inspect the records without deleting locks or resending a request; retry if a writer is active."));
            unknown_session_checks(id, reason, checks);
            checks.push(Check::new(CheckId::LAUNCH_STAGE, Availability::Unknown, reason,
                "No consistent session snapshot was available, so the launch host record was not judged.",
                format!("{PUBLIC_COMMAND} inspect {id} --timeline")));
            let PartialObservation {
                manifest,
                evidence,
                cancel,
                surface,
                hold,
            } = PartialObservation::read(reader, id);
            cancel_check(&cancel, id, checks);
            unobserved_origin_check(id, checks);
            (manifest, evidence, surface, hold, None)
        }
    };
    owner_check(evidence.judge_owner(), checks);
    terminal_check(&surface, checks);
    hold_check(&hold, id, checks);
    (manifest, evidence, launch_host)
}

fn cancel_check(cancel: &Cancel, id: &str, checks: &mut Vec<Check>) {
    let (availability, reason, detail) = match cancel {
        Cancel::Absent => (
            Availability::Available,
            Reason::CANCEL_ABSENT,
            "No cancel request is recorded.",
        ),
        Cancel::Unreadable(_) => (
            Availability::Unknown,
            Reason::CANCEL_UNREADABLE,
            "The cancel request cannot be read reliably; published results remain independent.",
        ),
        Cancel::Recorded(_) => (
            Availability::Available,
            Reason::CANCEL_RECORDED,
            "A cancel request is recorded; only a correlated provider result confirms interruption.",
        ),
    };
    checks.push(Check::new(
        CheckId::CANCEL,
        availability,
        reason,
        detail,
        format!("{PUBLIC_COMMAND} inspect {id} --json"),
    ));
}

/// The session's Origin as its records show it. Never a close authority: an ended Origin
/// only suggests an explicit close of this session when the user no longer needs it.
fn origin_check(
    origin: &OriginObservation,
    session_closed: bool,
    id: &str,
    checks: &mut Vec<Check>,
) {
    let inspect = format!("{PUBLIC_COMMAND} inspect {id} --json");
    let check = match (origin.reference.kind, origin.ended) {
        (SourceKind::External, _) => Check::new(CheckId::ORIGIN,
            Availability::Available,
            Reason::ORIGIN_EXTERNAL,
            "The initial request came from outside TAB; there is no managed origin to observe.",
            "No action is needed.",
        ),
        (_, Some(false)) => Check::new(CheckId::ORIGIN,
            Availability::Available,
            Reason::ORIGIN_LIVE,
            "The origin session's records and its attested owner show it has not ended.",
            "No action is needed.",
        ),
        (_, Some(true)) if session_closed => Check::new(CheckId::ORIGIN,
            Availability::Available,
            Reason::ORIGIN_ENDED_SESSION_CLOSED,
            "The origin session has ended, and this session is already closed.",
            "No action is needed.",
        ),
        (_, Some(true)) => Check::new(CheckId::ORIGIN,
            Availability::Unavailable,
            Reason::ORIGIN_ENDED,
            "The origin session has ended in its records; this session is not closed. This is not evidence of an open surface.",
            "If this session is no longer needed, close it explicitly; the origin observation grants no close authority.",
        )
        .command(vec![
            PUBLIC_COMMAND.to_owned(),
            "close-session".to_owned(),
            id.to_owned(),
            "--explicit".to_owned(),
        ]),
        (_, None) => Check::new(CheckId::ORIGIN,
            Availability::Unknown,
            Reason::ORIGIN_UNVERIFIED,
            format!(
                "Whether the origin has ended could not be verified ({}).",
                origin.reason
            ),
            inspect,
        ),
    };
    let mut evidence = json!({});
    origin.add_fields(&mut evidence);
    checks.push(check.evidence(evidence));
}

fn hold_check(hold: &Hold, id: &str, checks: &mut Vec<Check>) {
    let check = match hold {
        Hold::NotHeld => Check::new(
            CheckId::HOLD,
            Availability::Available,
            Reason::NOT_HELD,
            "No follow-up hold is recorded.",
            "No hold release is needed.",
        ),
        Hold::Held { release_allowed } => Check::new(
            CheckId::HOLD,
            Availability::Unavailable,
            Reason::SESSION_HELD,
            "The user's hold refuses follow-ups whose delivery has not begun.",
            if *release_allowed {
                format!("{PUBLIC_COMMAND} hold {id} --release")
            } else {
                "Preserve the hold record; inspect the session's recorded lifecycle before taking action.".to_owned()
            },
        ),
        Hold::Unreadable(reason) => Check::new(
            CheckId::HOLD,
            Availability::Unknown,
            Reason::HOLD_UNREADABLE,
            reason.clone(),
            format!("{PUBLIC_COMMAND} inspect {id} --json"),
        ),
    };
    checks.push(check);
}

/// The origin check when no consistent snapshot of this session could be read.
fn unobserved_origin_check(id: &str, checks: &mut Vec<Check>) {
    checks.push(Check::new(
        CheckId::ORIGIN,
        Availability::Unknown,
        Reason::ORIGIN_UNVERIFIED,
        "No consistent session snapshot was available, so the origin was not observed.",
        format!("{PUBLIC_COMMAND} inspect {id} --json"),
    ));
}

fn unknown_session_checks(id: &str, reason: Reason, checks: &mut Vec<Check>) {
    for check_id in [CheckId::SESSION_STATE, CheckId::TURN, CheckId::COMPLETION] {
        checks.push(Check::new(check_id, Availability::Unknown, reason,
            "No consistent session snapshot was available; missing evidence is not a ready or completed state.",
            format!("{PUBLIC_COMMAND} result {id} --list --json")));
    }
}

fn session_checks(observation: &Observation, checks: &mut Vec<Check>, observations: &mut Value) {
    use Availability::*;
    let snapshot = &observation.records;
    let judgments = &observation.judgments;
    let active = observation.active_request();
    // Doctor decodes no latest event: every candidate but the active Request is the list.
    let result_action = match judgment::result_candidate(snapshot, None) {
        ResultCandidate::ActiveRequest(request) => format!(
            "{PUBLIC_COMMAND} result {} --request {request} --json",
            snapshot.manifest.id
        ),
        ResultCandidate::ClaimOnly | ResultCandidate::LatestDecoded(_) | ResultCandidate::None => {
            format!(
                "{PUBLIC_COMMAND} result {} --list --json",
                snapshot.manifest.id
            )
        }
    };
    let request_state = judgments.active_state.as_ref().map(|state| {
        state
            .as_ref()
            .map(|state| state.name())
            .unwrap_or(RequestState::Unknown.name())
    });
    *observations = json!({"stored_state": snapshot.status.state, "generation": snapshot.status.generation,
        "updated_unix_ms": snapshot.status.updated_unix_ms, "session_error": snapshot.status.error,
        "active_request_id": active.map(|r| &r.request_id), "active_request_state": request_state,
        "recovery_required": judgments.recovery_required});
    if judgments.claim_without_receipt {
        checks.push(Check::new(CheckId::ACTIVE_REQUEST, Unknown, Reason::ACTIVE_REQUEST_UNKNOWN, "The active claim has no readable request receipt; its public request identity is unknown.", &result_action));
    }
    checks.push(Check::new(
        CheckId::SESSION_RECORDS,
        Available,
        Reason::RECORDS_READ,
        "Observed stored state without recovery; this is not a live delivery check.",
        "Use inspect for recorded launch and result details.",
    ));
    checks.push(Check::new(
        CheckId::SESSION_STATE,
        if judgments.lifecycle == Lifecycle::Ready {
            Available
        } else {
            Unavailable
        },
        Reason::STORED_STATE,
        format!("Stored state: {}", snapshot.status.state),
        &result_action,
    ));
    let (availability, reason, detail) = match &judgments.turn {
        Turn::LaunchFailed { verdict, detail } => (
            Unavailable,
            match verdict {
                launch::Verdict::Uncertain => Reason::LAUNCH_UNCERTAIN,
                launch::Verdict::Failed => Reason::LAUNCH_FAILED,
                launch::Verdict::Timeout => Reason::LAUNCH_TIMEOUT,
            },
            detail.as_str(),
        ),
        Turn::DeliveryUnconfirmed => (
            Unknown,
            Reason::DELIVERY_UNCONFIRMED,
            "A turn remains claimed with an error. Delivery may have occurred; do not resend.",
        ),
        Turn::TurnInProgress => (
            Unavailable,
            Reason::TURN_IN_PROGRESS,
            "A turn is claimed; wait for the same request result instead of sending another turn.",
        ),
        Turn::NoActiveTurn => (
            Available,
            Reason::NO_ACTIVE_TURN,
            "No active turn claim was observed.",
        ),
    };
    checks.push(Check::new(
        CheckId::TURN,
        availability,
        reason,
        detail,
        &result_action,
    ));
    let mut completion = Check::new(
        CheckId::COMPLETION,
        if judgments.recovery_required {
            Unavailable
        } else {
            Available
        },
        if judgments.recovery_required {
            Reason::RECOVERY_REQUIRED
        } else {
            Reason::NO_PENDING_COMPLETION
        },
        "Completion journal observation; doctor never publishes or repairs a result.",
        if judgments.recovery_required {
            "The suggested sessions command changes state: it recovers completion and can close dead-owner sessions in that workspace. Run it explicitly, then query the same request."
        } else {
            "Retrieve recorded results with result."
        },
    );
    if judgments.recovery_required {
        completion = completion.command(vec![
            PUBLIC_COMMAND.to_owned(),
            "sessions".to_owned(),
            "--workspace".to_owned(),
            snapshot.manifest.workspace.to_string_lossy().into_owned(),
            "--json".to_owned(),
        ]);
    }
    checks.push(completion);
    if let Some(index) = &judgments.request_index {
        checks.push(Check::new(CheckId::REQUEST_INDEX, Unknown, Reason::REQUEST_INDEX_INCOMPLETE, "Some request references could not be read; absence is not proof that no request exists.", "Use an exact event id when known; preserve damaged request records.")
            .evidence(json!({"unreadable_requests": index.unreadable, "error": index.error})));
    }
}

fn surface_check(
    evidence: &SessionEvidence,
    reader: &Reader,
    deadline: Instant,
    checks: &mut Vec<Check>,
) {
    checks.push(surface_presence_check(
        evidence.judge_surface_presence(reader, deadline),
    ));
}

/// The doctor mapping of the on-request surface presence judgment.
pub(in crate::native) fn surface_presence_check(presence: &SurfacePresence) -> Check {
    use Availability::*;
    let (availability, reason, detail) = match presence {
        SurfacePresence::Present => (Available, Reason::TERMINAL_SURFACE_PRESENT, "Recorded terminal surface is present; this does not prove provider readiness or delivery.".to_owned()),
        SurfacePresence::Missing => (Unavailable, Reason::TERMINAL_SURFACE_MISSING, "Recorded terminal surface is absent; a provider process may still survive it.".to_owned()),
        SurfacePresence::Unverified(reason) => (Unknown, Reason::TERMINAL_SURFACE_UNVERIFIED, format!("Surface presence could not be verified: {reason}")),
    };
    Check::new(
        CheckId::TERMINAL_SURFACE,
        availability,
        reason,
        detail,
        "Inspect the launch log and exact request; this read-only probe does not release a claim or resend input.",
    )
}

fn owner_check(owner: &OwnerJudgment, checks: &mut Vec<Check>) {
    use Availability::*;
    let (availability, reason, detail, evidence) = match owner {
        OwnerJudgment::Bound(attestation) => {
            // An Unknown attestation is unverified whatever its PID hint (B3).
            let (availability, reason) = match BoundOwner::of(attestation) {
                BoundOwner::Exited => (Unavailable, Reason::OWNER_EXITED),
                BoundOwner::Reused | BoundOwner::ControlChanged => {
                    (Unavailable, Reason::OWNER_IDENTITY_MISMATCH)
                }
                BoundOwner::Verified => (Available, Reason::OWNER_IDENTITY_OBSERVED),
                BoundOwner::Uncompared | BoundOwner::Unknown => (Unknown, Reason::OWNER_UNVERIFIED),
            };
            (
                availability,
                reason,
                "Owner observation is separate from terminal surface or provider readiness."
                    .to_owned(),
                json!(owner.observation()),
            )
        }
        OwnerJudgment::Foreign(_) => (
            Unavailable,
            Reason::OWNER_SESSION_MISMATCH,
            "Owner record belongs to another managed session.".to_owned(),
            Value::Null,
        ),
        OwnerJudgment::UnboundLegacy(_) => (Unknown, Reason::OWNER_UNBOUND_LEGACY, "A legacy owner record has no managed-session binding; process observation is not proof of control authority.".to_owned(), json!(owner.observation())),
        OwnerJudgment::Absent => (
            Unknown,
            Reason::OWNER_UNVERIFIED,
            "No owner record bound to this managed session was observed.".to_owned(),
            Value::Null,
        ),
        OwnerJudgment::Unreadable(error) => (
            Unknown,
            Reason::OWNER_UNREADABLE,
            error.clone(),
            Value::Null,
        ),
    };
    checks.push(Check::new(CheckId::OWNER, availability, reason, detail, "Inspect the exact request result; do not infer delivery or resend from owner liveness.").evidence(evidence));
}

fn terminal_check(surface: &Surface, checks: &mut Vec<Check>) {
    use Availability::*;
    const ACTIVE_NEXT: &str = "Only tell/close revalidate their target surface; this observation grants no control authority.";
    let check = match surface {
        Surface::Closed { consumed } => Check::new(
            CheckId::TERMINAL_RECORD,
            if *consumed { Unavailable } else { Unknown },
            if *consumed {
                Reason::TERMINAL_CONSUMED
            } else {
                Reason::TERMINAL_TOMBSTONE_UNREADABLE
            },
            "A terminal tombstone is recorded; a consumed handle cannot be reused.",
            "Inspect retained results; doctor does not reopen or delete terminal records.",
        ),
        Surface::Unreadable {
            source: SurfaceSource::ClosedTombstone,
            reason,
        } => Check::new(
            CheckId::TERMINAL_RECORD,
            Unknown,
            Reason::TERMINAL_TOMBSTONE_UNREADABLE,
            reason.clone(),
            "Preserve the terminal records and inspect the close attempt.",
        ),
        Surface::Closing { bound } => Check::new(
            CheckId::TERMINAL_RECORD,
            if *bound { Unavailable } else { Unknown },
            if *bound {
                Reason::TERMINAL_CLOSE_IN_PROGRESS
            } else {
                Reason::TERMINAL_BINDING_UNVERIFIED
            },
            "A claimed close handle remains; the close may still be running or require explicit recovery.",
            "Inspect the prior close attempt. Finishing it requires an explicit close request and ownership verification.",
        ),
        Surface::Unreadable {
            source: SurfaceSource::ClosingHandle,
            reason,
        } => Check::new(
            CheckId::TERMINAL_RECORD,
            Unknown,
            Reason::TERMINAL_RECORD_UNREADABLE,
            reason.clone(),
            "Preserve and inspect the close handle.",
        ),
        Surface::Active {
            kind,
            supported,
            bound,
            empty_id,
        } => {
            let (availability, reason) = match ActiveHandle::of(*supported, *bound, *empty_id) {
                ActiveHandle::Unsupported => (Unavailable, Reason::TERMINAL_UNSUPPORTED),
                ActiveHandle::BindingUnverified => (Unknown, Reason::TERMINAL_BINDING_UNVERIFIED),
                ActiveHandle::Bound => (Available, Reason::TERMINAL_RECORD_FOUND),
            };
            Check::new(
                CheckId::TERMINAL_RECORD,
                availability,
                reason,
                "Stored terminal metadata only; no live surface control was attempted.",
                ACTIVE_NEXT,
            )
            .evidence(json!({"terminal": kind}))
        }
        Surface::Missing => Check::new(
            CheckId::TERMINAL_RECORD,
            Unavailable,
            Reason::TERMINAL_RECORD_MISSING,
            "No active terminal handle is recorded.",
            ACTIVE_NEXT,
        ),
        Surface::Unreadable {
            source: SurfaceSource::ActiveHandle,
            reason,
        } => Check::new(
            CheckId::TERMINAL_RECORD,
            Unknown,
            Reason::TERMINAL_RECORD_UNREADABLE,
            reason.clone(),
            ACTIVE_NEXT,
        ),
    };
    checks.push(check);
}

#[cfg(test)]
mod attestation_tests {
    use super::*;
    use crate::native::process_identity::{Attested, Gone, ProcessObservation};
    use crate::native::query::observation::judgment::{self, tests::attestation};
    use crate::native::session::owner::ControlAttestation;
    use crate::native::session::owner::tests::reused_attestation;

    /// The owner check as [availability, reason, evidence facts], the facts as an array.
    fn owner_row(owner: &OwnerJudgment) -> Value {
        let mut checks = vec![];
        owner_check(owner, &mut checks);
        assert_eq!(checks.len(), 1);
        let check = serde_json::to_value(&checks[0]).unwrap();
        let evidence = &check["evidence"];
        let facts = if evidence.is_null() {
            Value::Null
        } else {
            json!([
                evidence["process_alive"],
                evidence["identity_matches"],
                evidence["error"]
            ])
        };
        json!([check["availability"], check["reason_code"], facts])
    }

    /// A session directory named `session-test` holding an owner bound to it.
    fn bound_store(dir: &tempfile::TempDir) -> crate::native::session::Store {
        let directory = dir.path().join("session-test");
        std::fs::create_dir(&directory).unwrap();
        crate::native::session::Store::open_unchecked(directory)
    }

    fn bound_evidence(store: &crate::native::session::Store) -> SessionEvidence {
        store
            .write_owner(&crate::native::terminal::ownership::NativeSessionOwner {
                pid: 4242,
                managed_session_id: Some("session-test".into()),
                terminal_tty_device: Some(9),
                process_start_seconds: cfg!(target_os = "macos").then_some(10),
                process_start_microseconds: cfg!(target_os = "macos").then_some(20),
                ..Default::default()
            })
            .unwrap();
        SessionEvidence::read(store, Ok(false))
    }

    fn observation(records: crate::native::query::Snapshot) -> Observation {
        use crate::native::query::observation::judgment::tests::{SESSION, evidence};
        let evidence = evidence();
        let judgments =
            judgment::Judgments::of(&records, &evidence, None, &Ok(None), None, None, SESSION);
        Observation {
            origin: crate::native::session::origin::reference(&records),
            cancel: None,
            records,
            evidence,
            resumed_from: Ok(None),
            workspace_consent: consent::SessionConsentObservation::default(),
            judgments,
            launch_host: crate::native::session::launch::host::HostObservation::NotRecorded,
        }
    }

    fn find<'a>(checks: &'a [Check], id: &str) -> Option<&'a Check> {
        checks.iter().find(|check| check.id == id)
    }

    /// A check as [availability, reason].
    fn row(check: &Check) -> Value {
        json!([
            serde_json::to_value(check.availability).unwrap(),
            check.reason_code
        ])
    }

    #[test]
    fn doctor_maps_each_judgment_to_its_documented_check() {
        use crate::native::query::observation::judgment::tests::{
            CLAIM, SESSION, receipt, snapshot,
        };
        use crate::native::query::observation::judgment::{
            CancelState, IndexIncomplete, SurfacePresence,
        };
        use crate::native::query::request::RequestState;
        use crate::native::terminal::TerminalKind;
        use ControlAttestation::*;

        // session_checks: the turn, the completion, the index, the claim and the actions.
        let mut records = snapshot(crate::native::session::SessionState::Working);
        records.claim = Some(CLAIM.to_owned());
        records.receipts.push(receipt(CLAIM));
        let mut observation = observation(records);
        let session = |observation: &Observation| {
            let mut checks = Vec::new();
            let mut observations = json!({});
            session_checks(observation, &mut checks, &mut observations);
            (checks, observations)
        };
        for (turn, expected, detail) in [
            (
                Turn::LaunchFailed {
                    verdict: launch::Verdict::Uncertain,
                    detail: "spawn interrupted".into(),
                },
                json!(["unavailable", "launch_uncertain"]),
                "spawn interrupted",
            ),
            (
                Turn::LaunchFailed {
                    verdict: launch::Verdict::Failed,
                    detail: "provider launch failed".into(),
                },
                json!(["unavailable", "launch_failed"]),
                "provider launch failed",
            ),
            (
                Turn::LaunchFailed {
                    verdict: launch::Verdict::Timeout,
                    detail: "deadline expired".into(),
                },
                json!(["unavailable", "launch_timeout"]),
                "deadline expired",
            ),
            (
                Turn::DeliveryUnconfirmed,
                json!(["unknown", "delivery_unconfirmed"]),
                "A turn remains claimed with an error. Delivery may have occurred; do not resend.",
            ),
            (
                Turn::TurnInProgress,
                json!(["unavailable", "turn_in_progress"]),
                "A turn is claimed; wait for the same request result instead of sending another turn.",
            ),
            (
                Turn::NoActiveTurn,
                json!(["available", "no_active_turn"]),
                "No active turn claim was observed.",
            ),
        ] {
            observation.judgments.turn = turn.clone();
            let (checks, _) = session(&observation);
            let turn_check = find(&checks, "turn").unwrap();
            assert_eq!(row(turn_check), expected, "{turn:?}");
            assert_eq!(turn_check.detail, detail, "{turn:?}");
            assert!(
                turn_check
                    .next_action
                    .ends_with(&format!("result {SESSION} --request request-test --json"))
            );
        }
        for (recovery, expected, command) in [
            (true, json!(["unavailable", "recovery_required"]), true),
            (false, json!(["available", "no_pending_completion"]), false),
        ] {
            observation.judgments.recovery_required = recovery;
            let (checks, observations) = session(&observation);
            let completion = find(&checks, "completion").unwrap();
            assert_eq!(row(completion), expected, "{recovery}");
            assert_eq!(completion.next_command.is_some(), command);
            assert_eq!(observations["recovery_required"], recovery);
        }
        observation.judgments.request_index = Some(IndexIncomplete {
            unreadable: 2,
            error: Some("requests: not a directory".into()),
        });
        let (checks, _) = session(&observation);
        let index = find(&checks, "request_index").unwrap();
        assert_eq!(row(index), json!(["unknown", "request_index_incomplete"]));
        assert_eq!(
            index.evidence,
            json!({"unreadable_requests": 2, "error": "requests: not a directory"})
        );
        observation.judgments.request_index = None;
        assert!(find(&session(&observation).0, "request_index").is_none());
        for (state, expected) in [
            (None, Value::Null),
            (Some(Ok(RequestState::Completed)), json!("completed")),
            (
                Some(Err(anyhow::anyhow!("event: invalid"))),
                json!("unknown"),
            ),
        ] {
            observation.judgments.active_state = state;
            let (_, observations) = session(&observation);
            assert_eq!(observations["active_request_state"], expected);
            assert_eq!(observations["active_request_id"], "request-test");
        }
        assert!(find(&session(&observation).0, "active_request").is_none());
        observation.judgments.claim_without_receipt = true;
        observation.records.receipts.clear();
        let (checks, observations) = session(&observation);
        let active = find(&checks, "active_request").unwrap();
        assert_eq!(row(active), json!(["unknown", "active_request_unknown"]));
        assert!(
            active
                .next_action
                .ends_with(&format!("result {SESSION} --list --json"))
        );
        assert_eq!(observations["active_request_id"], Value::Null);
        assert_eq!(
            row(find(&checks, "session_state").unwrap()),
            json!(["unavailable", "stored_state"])
        );
        for (lifecycle, availability) in [
            (Lifecycle::Closed, "unavailable"),
            (Lifecycle::Failed, "unavailable"),
            (Lifecycle::Exited, "unavailable"),
            (Lifecycle::Other, "unavailable"),
            (Lifecycle::Ready, "available"),
        ] {
            observation.judgments.lifecycle = lifecycle;
            let (checks, _) = session(&observation);
            let check = find(&checks, "session_state").unwrap();
            assert_eq!(row(check), json!([availability, "stored_state"]));
            assert_eq!(check.detail, "Stored state: working");
        }

        // cancel_check
        for (cancel, expected) in [
            (Cancel::Absent, json!(["available", "cancel_absent"])),
            (
                Cancel::Recorded(Some(CancelState::RequestedActive)),
                json!(["available", "cancel_recorded"]),
            ),
            (
                Cancel::Recorded(Some(CancelState::NotApplied)),
                json!(["available", "cancel_recorded"]),
            ),
            (
                Cancel::Recorded(None),
                json!(["available", "cancel_recorded"]),
            ),
            (
                Cancel::Unreadable("x".into()),
                json!(["unknown", "cancel_unreadable"]),
            ),
        ] {
            let mut checks = Vec::new();
            cancel_check(&cancel, SESSION, &mut checks);
            assert_eq!(row(&checks[0]), expected, "{cancel:?}");
            assert_eq!(
                checks[0].next_action,
                format!("{PUBLIC_COMMAND} inspect {SESSION} --json")
            );
        }

        // hold_check: the release command only when the judgment allows it.
        for (hold, expected, release) in [
            (Hold::NotHeld, json!(["available", "not_held"]), false),
            (
                Hold::Held {
                    release_allowed: true,
                },
                json!(["unavailable", "session_held"]),
                true,
            ),
            (
                Hold::Held {
                    release_allowed: false,
                },
                json!(["unavailable", "session_held"]),
                false,
            ),
            (
                Hold::Unreadable("hold.json: invalid".into()),
                json!(["unknown", "hold_unreadable"]),
                false,
            ),
        ] {
            let mut checks = Vec::new();
            hold_check(&hold, SESSION, &mut checks);
            assert_eq!(row(&checks[0]), expected, "{hold:?}");
            assert_eq!(
                checks[0].next_action == format!("{PUBLIC_COMMAND} hold {SESSION} --release"),
                release,
                "{hold:?}"
            );
            if let Hold::Unreadable(reason) = &hold {
                assert_eq!(&checks[0].detail, reason);
            }
        }

        // terminal_check: the eight reasons from the surface judgment alone.
        let kind = TerminalKind::Ghostty;
        let active = |supported, bound, empty_id| Surface::Active {
            kind,
            supported,
            bound,
            empty_id,
        };
        let unreadable = |source| Surface::Unreadable {
            source,
            reason: "record: invalid".into(),
        };
        for (surface, expected, evidence) in [
            (
                Surface::Closed { consumed: true },
                json!(["unavailable", "terminal_consumed"]),
                Value::Null,
            ),
            (
                Surface::Closed { consumed: false },
                json!(["unknown", "terminal_tombstone_unreadable"]),
                Value::Null,
            ),
            (
                unreadable(SurfaceSource::ClosedTombstone),
                json!(["unknown", "terminal_tombstone_unreadable"]),
                Value::Null,
            ),
            (
                Surface::Closing { bound: true },
                json!(["unavailable", "terminal_close_in_progress"]),
                Value::Null,
            ),
            (
                Surface::Closing { bound: false },
                json!(["unknown", "terminal_binding_unverified"]),
                Value::Null,
            ),
            (
                unreadable(SurfaceSource::ClosingHandle),
                json!(["unknown", "terminal_record_unreadable"]),
                Value::Null,
            ),
            // The binding, the same on every OS, is judged before this OS's support.
            (
                active(false, false, false),
                json!(["unknown", "terminal_binding_unverified"]),
                json!({"terminal": "ghostty"}),
            ),
            (
                active(false, true, false),
                json!(["unavailable", "terminal_unsupported"]),
                json!({"terminal": "ghostty"}),
            ),
            (
                active(true, false, false),
                json!(["unknown", "terminal_binding_unverified"]),
                json!({"terminal": "ghostty"}),
            ),
            (
                active(true, true, true),
                json!(["unknown", "terminal_binding_unverified"]),
                json!({"terminal": "ghostty"}),
            ),
            (
                active(true, true, false),
                json!(["available", "terminal_record_found"]),
                json!({"terminal": "ghostty"}),
            ),
            (
                Surface::Missing,
                json!(["unavailable", "terminal_record_missing"]),
                Value::Null,
            ),
            (
                unreadable(SurfaceSource::ActiveHandle),
                json!(["unknown", "terminal_record_unreadable"]),
                Value::Null,
            ),
        ] {
            let mut checks = Vec::new();
            terminal_check(&surface, &mut checks);
            assert_eq!(checks[0].id, "terminal_record");
            assert_eq!(row(&checks[0]), expected, "{surface:?}");
            assert_eq!(checks[0].evidence, evidence, "{surface:?}");
            if let Surface::Unreadable { reason, .. } = &surface {
                assert_eq!(&checks[0].detail, reason);
            }
        }

        // surface_presence_check
        for (presence, expected) in [
            (
                SurfacePresence::Present,
                json!(["available", "terminal_surface_present"]),
            ),
            (
                SurfacePresence::Missing,
                json!(["unavailable", "terminal_surface_missing"]),
            ),
            (
                SurfacePresence::Unverified("probe deadline exhausted".into()),
                json!(["unknown", "terminal_surface_unverified"]),
            ),
        ] {
            let check = surface_presence_check(&presence);
            assert_eq!(check.id, "terminal_surface");
            assert_eq!(row(&check), expected, "{presence:?}");
            if let SurfacePresence::Unverified(reason) = &presence {
                assert!(check.detail.ends_with(reason));
            }
        }

        // owner_check: an Unknown attestation is unverified whatever its PID hint (B3).
        let live = |control| {
            OwnerJudgment::Bound(attestation(
                ProcessObservation::Live(Attested::Incarnation),
                control,
                Some(true),
            ))
        };
        let rows = [
            (
                OwnerJudgment::Bound(attestation(
                    ProcessObservation::Gone(Gone::Exited),
                    NotRecorded,
                    Some(false),
                )),
                json!(["unavailable", "owner_exited", [false, null, null]]),
            ),
            (
                OwnerJudgment::Bound(reused_attestation()),
                json!([
                    "unavailable",
                    "owner_identity_mismatch",
                    [true, false, null]
                ]),
            ),
            (
                live(Changed("owner TTY changed".into())),
                json!([
                    "unavailable",
                    "owner_identity_mismatch",
                    [true, false, null]
                ]),
            ),
            (
                live(Verified),
                json!(["available", "owner_identity_observed", [true, true, null]]),
            ),
            (
                live(NotRecorded),
                json!(["unknown", "owner_unverified", [true, null, null]]),
            ),
            (
                OwnerJudgment::Bound(attestation(
                    ProcessObservation::Live(Attested::PidOnly),
                    NotRecorded,
                    Some(true),
                )),
                json!(["unknown", "owner_unverified", [true, null, null]]),
            ),
            (
                live(Unknown("no TTY".into())),
                json!(["unknown", "owner_unverified", [true, null, "no TTY"]]),
            ),
            (
                OwnerJudgment::Bound(attestation(
                    ProcessObservation::Unknown("denied".into()),
                    NotRecorded,
                    Some(false),
                )),
                json!(["unknown", "owner_unverified", [false, null, "denied"]]),
            ),
            // A record not bound to this session reports its liveness only.
            (
                OwnerJudgment::UnboundLegacy(attestation(
                    ProcessObservation::Gone(Gone::Exited),
                    NotRecorded,
                    Some(false),
                )),
                json!(["unknown", "owner_unbound_legacy", [false, null, null]]),
            ),
            (
                OwnerJudgment::UnboundLegacy(reused_attestation()),
                json!(["unknown", "owner_unbound_legacy", [true, false, null]]),
            ),
            (
                OwnerJudgment::UnboundLegacy(attestation(
                    ProcessObservation::Live(Attested::Incarnation),
                    Verified,
                    Some(true),
                )),
                json!(["unknown", "owner_unbound_legacy", [true, null, null]]),
            ),
            (
                OwnerJudgment::UnboundLegacy(attestation(
                    ProcessObservation::Unknown("denied".into()),
                    NotRecorded,
                    Some(false),
                )),
                json!(["unknown", "owner_unbound_legacy", [false, null, "denied"]]),
            ),
            (
                OwnerJudgment::Foreign(attestation(
                    ProcessObservation::Live(Attested::PidOnly),
                    NotRecorded,
                    Some(true),
                )),
                json!(["unavailable", "owner_session_mismatch", null]),
            ),
            (
                OwnerJudgment::Foreign(attestation(
                    ProcessObservation::Gone(Gone::Exited),
                    NotRecorded,
                    Some(false),
                )),
                json!(["unavailable", "owner_session_mismatch", null]),
            ),
            (
                OwnerJudgment::Absent,
                json!(["unknown", "owner_unverified", null]),
            ),
            (
                OwnerJudgment::Unreadable("invalid JSON".into()),
                json!(["unknown", "owner_unreadable", null]),
            ),
        ];
        for (owner, expected) in rows {
            assert_eq!(owner_row(&owner), expected, "{owner:?}");
        }
        assert_eq!(observation.judgments.lifecycle, Lifecycle::Ready);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn correction_a3_intermediate_owner_doctor_distinguishes_changed_unknown_and_verified() {
        use crate::native::session::owner::tests::intermediate_attestation;
        let dir = tempfile::tempdir().unwrap();
        let store = bound_store(&dir);
        for (control, availability, reason) in [
            ("changed", "unavailable", "owner_identity_mismatch"),
            ("unknown", "unknown", "owner_unverified"),
            ("verified", "available", "owner_identity_observed"),
        ] {
            let evidence = bound_evidence(&store);
            let owner = evidence.judge_owner_with(&judgment::Observers {
                attest: &|_| intermediate_attestation(control),
            });
            let row = owner_row(owner);
            assert_eq!(row[0], availability, "{control}");
            assert_eq!(row[1], reason, "{control}");
        }
    }

    #[test]
    fn origin_with_incomplete_windows_identity_suggests_inspection() {
        use crate::native::session::origin::OriginReference;
        let process =
            crate::native::session::owner::tests::incomplete_windows_attestation().process;
        let ProcessObservation::Unknown(reason) = process else {
            panic!("incomplete Windows identity was judged: {process:?}");
        };
        let origin = OriginObservation {
            reference: OriginReference {
                kind: SourceKind::Managed,
                id: Some("session-origin".into()),
                request_id: None,
                reason: "test".into(),
                detail: None,
            },
            stored_state: Some("ready".into()),
            ended: None,
            reason: "owner_unverified".into(),
            detail: Some(reason),
        };
        for closed in [false, true] {
            let mut checks = Vec::new();
            origin_check(&origin, closed, "session-child", &mut checks);
            assert_eq!(checks[0].reason_code, "origin_unverified");
            assert_eq!(
                checks[0].next_action,
                format!("{PUBLIC_COMMAND} inspect session-child --json")
            );
            assert!(checks[0].next_command.is_none());
        }
    }

    #[test]
    fn r1_c6_reused_owner_is_unavailable_with_mismatch_reason() {
        let dir = tempfile::tempdir().unwrap();
        let store = bound_store(&dir);
        let evidence = bound_evidence(&store);
        let owner = evidence.judge_owner_with(&judgment::Observers {
            attest: &|_| reused_attestation(),
        });
        let row = owner_row(owner);
        assert_eq!(row[0], "unavailable");
        assert_eq!(row[1], "owner_identity_mismatch");
    }
}

#[cfg(test)]
mod launch_host_tests {
    use super::*;
    use crate::native::session::launch::host;
    use crate::native::session::launch::test_support::{Change, apply, pending_launch};
    use crate::native::session::{CoreRecord, Store};
    use crate::native::terminal::TerminalKind;
    use std::time::Duration;

    /// The launch_stage check as [availability, reason, detail, evidence], and the terminal
    /// the probe would run for, as doctor derives both for one session.
    fn launch_view(reader: &Reader) -> (Value, Option<TerminalKind>) {
        let mut checks = Vec::new();
        let mut observations = json!({});
        let mut clock = SystemClock;
        let (_, evidence, launch_host) = record_checks(
            reader,
            "session-view",
            Instant::now() + Duration::from_secs(5),
            &mut checks,
            &mut observations,
            &mut OriginEnvironment::production(&mut clock),
        );
        let stage = checks
            .iter()
            .find(|check| check.id == "launch_stage")
            .unwrap();
        let stage = serde_json::to_value(stage).unwrap();
        let evidence_terminal = match (
            &stage["evidence"]["record"]["terminal"],
            &stage["evidence"]["terminal"],
        ) {
            (Value::Null, terminal) => terminal.clone(),
            (terminal, _) => terminal.clone(),
        };
        (
            json!([
                stage["availability"],
                stage["reason_code"],
                stage["detail"],
                evidence_terminal
            ]),
            recorded_terminal(reader, launch_host, &evidence),
        )
    }

    fn surface(store: &Store, kind: TerminalKind) {
        store
            .write_terminal(
                &terminal::TerminalSession::new(kind, "1".into()).with_binding(Some(
                    store
                        .directory()
                        .file_name()
                        .unwrap()
                        .to_str()
                        .unwrap()
                        .into(),
                )),
            )
            .unwrap();
    }

    #[test]
    fn launch_stage_and_probe_terminal_come_from_the_host_record_then_the_surface() {
        let root = tempfile::tempdir().unwrap();
        let mut actual = Vec::new();
        for case in [
            "iterm2",
            "wezterm",
            "none",
            "ghostty surface",
            "iterm2 with ghostty surface",
            "identity mismatch",
            "snapshot unreadable",
            "snapshot and host unreadable",
        ] {
            let (directory, store, token) =
                pending_launch("session-", root.path(), Duration::from_secs(30));
            crate::native::session::test_support::write_test_manifest(directory.path(), "codex");
            match case {
                "iterm2"
                | "iterm2 with ghostty surface"
                | "identity mismatch"
                | "snapshot unreadable"
                | "snapshot and host unreadable" => {
                    host::initialize(&store, &token, TerminalKind::Iterm2).unwrap()
                }
                "wezterm" => host::initialize(&store, &token, TerminalKind::WezTerm).unwrap(),
                _ => {}
            }
            match case {
                "ghostty surface" | "iterm2 with ghostty surface" => {
                    surface(&store, TerminalKind::Ghostty)
                }
                "identity mismatch" => apply(&store, &[Change::ReceiptToken]),
                "snapshot unreadable" => apply(&store, &[Change::StatusDamaged]),
                "snapshot and host unreadable" => {
                    apply(&store, &[Change::StatusDamaged]);
                    std::fs::write(store.record(CoreRecord::LaunchHost).path(), b"{").unwrap();
                }
                _ => {}
            }
            let (stage, terminal) = launch_view(&Reader::open_unchecked(directory.path()));
            actual.push(format!("{case}: {stage} {terminal:?}"));
        }
        const EARLIER: &str =
            "A retained earlier stage does not prove that the step is still running.";
        const UNJUDGED: &str = r#"["unknown","records_unreadable","No consistent session snapshot was available, so the launch host record was not judged.",null]"#;
        let none = if cfg!(target_os = "macos") {
            r#"["unknown","launch_host_not_recorded","No launch host record is retained. A session from an earlier release, another terminal, or a launch that did not reach surface creation has none; absence is not evidence that the host never started.",null]"#
        } else {
            r#"["unavailable","launch_stage_not_applicable","macOS iTerm2, WezTerm and Herdr record capture stages. Linux and Windows Herdr record bound startup failures.",null]"#
        };
        let expected = [
            format!(
                r#"iterm2: ["unknown","launch_stage_observed","The last recorded stage of the iTerm2 launch host is awaiting_host. {EARLIER}","iterm2"] Some(Iterm2)"#
            ),
            format!(
                r#"wezterm: ["unknown","launch_stage_observed","The last recorded stage of the WezTerm launch host is awaiting_host. {EARLIER}","wezterm"] Some(WezTerm)"#
            ),
            format!("none: {none} None"),
            r#"ghostty surface: ["unavailable","launch_stage_not_applicable","macOS iTerm2, WezTerm and Herdr record capture stages. Linux and Windows Herdr record bound startup failures.","ghostty"] Some(Ghostty)"#.to_owned(),
            format!(
                r#"iterm2 with ghostty surface: ["unknown","launch_stage_observed","The last recorded stage of the iTerm2 launch host is awaiting_host. {EARLIER}","iterm2"] Some(Iterm2)"#
            ),
            r#"identity mismatch: ["unknown","launch_host_identity_mismatch","The launch host record does not name this session's launch receipt, so it says nothing about this launch.",null] None"#.to_owned(),
            // Without a snapshot the probe's terminal still comes from the host record.
            format!("snapshot unreadable: {UNJUDGED} Some(Iterm2)"),
            format!("snapshot and host unreadable: {UNJUDGED} None"),
        ];
        assert_eq!(actual, expected);
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tmux_tests {
    use super::*;

    // Where this system refuses pidfd_open, tmux is unavailable whatever tmux is installed:
    // a launch would be refused before tmux runs.
    #[test]
    fn tmux_is_unavailable_without_pidfd_open() {
        let refused = std::io::Error::from_raw_os_error(libc::ENOSYS);
        let check = tmux_check_with(Err(refused), false, Instant::now());
        assert_eq!(check.id, "tmux");
        assert!(matches!(check.availability, Availability::Unavailable));
        assert_eq!(check.reason_code, "tmux_unavailable");
        assert!(
            check
                .detail
                .starts_with("tmux sessions need pidfd_open (Linux 5.3 or later)"),
            "{}",
            check.detail
        );
    }
}
