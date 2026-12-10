use crate::native::session::primitives::{require_valid_session_id, unix_ms};
use crate::native::session::schema::{SESSION_SCHEMA, SessionManifest};
use crate::native::session::{CoreRecord, Reader, SessionState, Store, launch, update_status};
use agent_bridge::FirstPartyCli;
use anyhow::{Context, Result, bail};
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::str::FromStr;
#[cfg(all(test, windows))]
mod held_child;
#[cfg(test)]
mod tests;

mod args;
mod cancel;
mod clock;
mod close;
mod consent;
mod console_control;
mod context;
mod delivery;
mod describe;
pub(crate) use describe::{command_help, usage_lines};
mod diagnostics;
mod doctor;
mod envelope;
mod failure_kind;
mod failure_policy;
mod hold;
mod hook;
mod preparation_budget;
#[cfg(unix)]
mod private_to_user;
mod process_env;
mod process_identity;
mod provider;
mod provider_installation;
mod provider_process;
mod prune;
mod query;
mod reopen;
use reopen::run_reopen;
mod self_test;
mod session;
mod session_start;
pub(crate) use session_start::AskRequest;
mod sessions;
pub(crate) use sessions::SessionsRequest;

mod settings;
mod tell;
mod terminal;
mod turn_report;
mod turn_run;

const DEFAULT_TIMEOUT_SECS: u64 = 900;

#[derive(Debug)]
pub(crate) enum NativeCommand {
    Describe(describe::Request),
    Consent(Vec<OsString>),
    Settings(Vec<String>),
    Ask(AskRequest),
    SelfTest(self_test::Request),
    Tell(tell::TellRequest),
    Hold(hold::Request),
    Cancel(cancel::Request),
    Reopen(reopen::ReopenRequest),
    Inspect {
        id: String,
        json: bool,
        timeline: bool,
        request: Option<String>,
    },
    Screen(query::screen::ScreenRequest),
    Result(query::ResultRequest),
    Wait(query::wait::WaitRequest),
    Search(query::search::SearchRequest),
    Status(query::status::StatusRequest),
    Doctor(doctor::DoctorRequest),
    Sessions(SessionsRequest),
    Prune(prune::PruneRequest),
    Close(close::CloseRequest),
    RunSession {
        id: String,
    },
    Hook {
        provider: FirstPartyCli,
        payload: Option<String>,
    },
    ProviderControl {
        provider: FirstPartyCli,
        arguments: Vec<String>,
    },
    ConsoleControl {
        request: console_control::ConsoleControlRequest,
        id: String,
    },
    Host(terminal::host::HostCommand),
}

struct CreatedSession {
    id: String,
    directory: PathBuf,
    manifest: SessionManifest,
}

struct SessionSpec {
    provider: FirstPartyCli,
    provider_path: PathBuf,
    provider_version: String,
    workspace: PathBuf,
    title: String,
    model: Option<String>,
    effort: Option<String>,
    yolo: bool,
    prompt: String,
}

pub(crate) struct CommandSpec {
    pub(crate) name: &'static str,
    parse: Parser,
    // A public command is one with a contract, whose synopsis is the only source of its Usage lines.
    contract: Option<&'static describe::Contract>,
    failure: Option<failure_policy::Policy>,
}

enum Parser {
    Text(fn(&str, &[String]) -> Result<NativeCommand>),
    Native(fn(&[OsString]) -> Result<NativeCommand>),
}

impl CommandSpec {
    /// Whether the entry is a public command, which describe, command help and the main help's
    /// Usage cover; every other entry is a hidden helper.
    pub(crate) fn is_public(&self) -> bool {
        self.contract.is_some()
    }
}

pub(crate) const COMMANDS: &[CommandSpec] = &[
    CommandSpec {
        name: "describe",
        parse: Parser::Text(|_, args| describe::parse(args)),
        failure: Some(failure_policy::Policy {
            parse_order: Some(0),
            runtime: failure_policy::RuntimeFailure::Envelope,
            fields: failure_policy::Fields::Empty,
        }),
        contract: Some(&describe::DESCRIBE),
    },
    CommandSpec {
        name: "ask",
        parse: Parser::Native(session_start::parse_ask),
        failure: Some(failure_policy::Policy {
            parse_order: None,
            runtime: failure_policy::RuntimeFailure::TurnReport,
            fields: failure_policy::Fields::Empty,
        }),
        contract: Some(&describe::ASK),
    },
    CommandSpec {
        name: "self-test",
        parse: Parser::Native(self_test::parse),
        failure: Some(failure_policy::Policy {
            parse_order: None,
            runtime: failure_policy::RuntimeFailure::Stderr(6),
            fields: failure_policy::Fields::Empty,
        }),
        contract: Some(&describe::SELF_TEST),
    },
    CommandSpec {
        name: "tell",
        parse: Parser::Native(tell::parse),
        failure: Some(failure_policy::Policy {
            parse_order: None,
            runtime: failure_policy::RuntimeFailure::TurnReport,
            fields: failure_policy::Fields::Empty,
        }),
        contract: Some(&describe::TELL),
    },
    CommandSpec {
        name: "hold",
        parse: Parser::Text(|_, args| hold::parse(args)),
        failure: Some(failure_policy::Policy {
            parse_order: Some(1),
            runtime: failure_policy::RuntimeFailure::Envelope,
            fields: failure_policy::Fields::Empty,
        }),
        contract: Some(&describe::HOLD),
    },
    CommandSpec {
        name: "cancel",
        parse: Parser::Text(|_, args| cancel::parse(args)),
        failure: Some(failure_policy::Policy {
            parse_order: Some(2),
            runtime: failure_policy::RuntimeFailure::Envelope,
            fields: failure_policy::Fields::Empty,
        }),
        contract: Some(&describe::CANCEL),
    },
    CommandSpec {
        name: "reopen",
        parse: Parser::Native(reopen::parse_reopen),
        failure: Some(failure_policy::Policy {
            parse_order: None,
            runtime: failure_policy::RuntimeFailure::TurnReport,
            fields: failure_policy::Fields::Empty,
        }),
        contract: Some(&describe::REOPEN),
    },
    CommandSpec {
        name: "sessions",
        parse: Parser::Native(sessions::parse),
        failure: Some(failure_policy::Policy {
            parse_order: None,
            runtime: failure_policy::RuntimeFailure::Stderr(2),
            fields: failure_policy::Fields::Empty,
        }),
        contract: Some(&describe::SESSIONS),
    },
    CommandSpec {
        name: "status",
        parse: Parser::Native(query::status::parse),
        failure: Some(failure_policy::Policy {
            parse_order: Some(5),
            runtime: failure_policy::RuntimeFailure::Envelope,
            fields: failure_policy::Fields::Sessions,
        }),
        contract: Some(&describe::STATUS),
    },
    CommandSpec {
        name: "inspect",
        parse: Parser::Text(|_, args| query::parse_inspect(args)),
        failure: Some(failure_policy::Policy {
            parse_order: None,
            runtime: failure_policy::RuntimeFailure::Envelope,
            fields: failure_policy::Fields::Empty,
        }),
        contract: Some(&describe::INSPECT),
    },
    CommandSpec {
        name: "screen",
        parse: Parser::Text(|_, args| query::screen::parse(args)),
        failure: Some(failure_policy::Policy {
            parse_order: Some(3),
            runtime: failure_policy::RuntimeFailure::Envelope,
            fields: failure_policy::Fields::Empty,
        }),
        contract: Some(&describe::SCREEN),
    },
    CommandSpec {
        name: "result",
        parse: Parser::Text(|_, args| query::parse_result(args)),
        failure: Some(failure_policy::Policy {
            parse_order: None,
            runtime: failure_policy::RuntimeFailure::Envelope,
            fields: failure_policy::Fields::Empty,
        }),
        contract: Some(&describe::RESULT),
    },
    CommandSpec {
        name: "wait",
        parse: Parser::Text(|_, args| query::wait::parse(args)),
        failure: Some(failure_policy::Policy {
            parse_order: Some(4),
            runtime: failure_policy::RuntimeFailure::Envelope,
            fields: failure_policy::Fields::Wait,
        }),
        contract: Some(&describe::WAIT),
    },
    CommandSpec {
        name: "search",
        parse: Parser::Native(query::search::parse_search),
        failure: Some(failure_policy::Policy {
            parse_order: Some(6),
            runtime: failure_policy::RuntimeFailure::Envelope,
            fields: failure_policy::Fields::Search,
        }),
        contract: Some(&describe::SEARCH),
    },
    CommandSpec {
        name: "doctor",
        parse: Parser::Text(|_, args| doctor::parse_args(args)),
        failure: Some(failure_policy::Policy {
            parse_order: None,
            runtime: failure_policy::RuntimeFailure::Stderr(5),
            fields: failure_policy::Fields::Empty,
        }),
        contract: Some(&describe::DOCTOR),
    },
    CommandSpec {
        name: "consent",
        parse: Parser::Native(parse_consent),
        failure: Some(failure_policy::Policy {
            parse_order: None,
            runtime: failure_policy::RuntimeFailure::Stderr(0),
            fields: failure_policy::Fields::Empty,
        }),
        contract: Some(&describe::CONSENT),
    },
    CommandSpec {
        name: "settings",
        parse: Parser::Text(|_, args| parse_settings(args)),
        failure: Some(failure_policy::Policy {
            parse_order: None,
            runtime: failure_policy::RuntimeFailure::Stderr(1),
            fields: failure_policy::Fields::Empty,
        }),
        contract: Some(&describe::SETTINGS),
    },
    CommandSpec {
        name: "prune-sessions",
        parse: Parser::Text(|_, args| prune::parse(args)),
        failure: Some(failure_policy::Policy {
            parse_order: None,
            runtime: failure_policy::RuntimeFailure::Stderr(3),
            fields: failure_policy::Fields::Empty,
        }),
        contract: Some(&describe::PRUNE),
    },
    CommandSpec {
        name: "close-session",
        parse: Parser::Text(|_, args| close::parse(args)),
        failure: Some(failure_policy::Policy {
            parse_order: None,
            runtime: failure_policy::RuntimeFailure::Stderr(4),
            fields: failure_policy::Fields::Empty,
        }),
        contract: Some(&describe::CLOSE),
    },
    CommandSpec {
        name: "native-session",
        parse: Parser::Text(|_, args| parse_session(args)),
        contract: None,
        failure: None,
    },
    CommandSpec {
        name: "native-hook",
        parse: Parser::Text(|_, args| hook::parse(args)),
        contract: None,
        failure: None,
    },
    CommandSpec {
        name: "native-provider-control",
        parse: Parser::Text(|_, args| parse_provider_control(args)),
        contract: None,
        failure: None,
    },
    CommandSpec {
        name: "native-console-control",
        parse: Parser::Text(|_, args| console_control::parse(args)),
        contract: None,
        failure: None,
    },
    CommandSpec {
        name: terminal::host::CONSOLE_HOST_COMMAND,
        parse: Parser::Text(|command, rest| {
            terminal::host::parse(command, rest).map(NativeCommand::Host)
        }),
        contract: None,
        failure: None,
    },
    CommandSpec {
        name: terminal::host::ITERM2_HOST_COMMAND,
        parse: Parser::Text(|command, rest| {
            terminal::host::parse(command, rest).map(NativeCommand::Host)
        }),
        contract: None,
        failure: None,
    },
    CommandSpec {
        name: terminal::host::APPLE_TERMINAL_HOST_COMMAND,
        parse: Parser::Text(|command, rest| {
            terminal::host::parse(command, rest).map(NativeCommand::Host)
        }),
        contract: None,
        failure: None,
    },
    CommandSpec {
        name: terminal::host::WEZTERM_HOST_COMMAND,
        parse: Parser::Text(|command, rest| {
            terminal::host::parse(command, rest).map(NativeCommand::Host)
        }),
        contract: None,
        failure: None,
    },
    CommandSpec {
        name: terminal::host::HERDR_HOST_COMMAND,
        parse: Parser::Text(|command, rest| {
            terminal::host::parse(command, rest).map(NativeCommand::Host)
        }),
        contract: None,
        failure: None,
    },
    CommandSpec {
        name: terminal::host::GHOSTTY_HOST_COMMAND,
        parse: Parser::Text(|command, rest| {
            terminal::host::parse(command, rest).map(NativeCommand::Host)
        }),
        contract: None,
        failure: None,
    },
    CommandSpec {
        name: terminal::host::WARP_HOST_COMMAND,
        parse: Parser::Text(|command, rest| {
            terminal::host::parse(command, rest).map(NativeCommand::Host)
        }),
        contract: None,
        failure: None,
    },
    CommandSpec {
        name: terminal::host::TMUX_HOST_COMMAND,
        parse: Parser::Text(|command, rest| {
            terminal::host::parse(command, rest).map(NativeCommand::Host)
        }),
        contract: None,
        failure: None,
    },
];

pub(crate) fn is_command(value: &str) -> bool {
    COMMANDS.iter().any(|entry| entry.name == value)
}

pub(crate) fn parse_args<I, S>(args: I) -> Result<NativeCommand>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let args = args
        .into_iter()
        .map(|value| value.as_ref().to_owned())
        .collect::<Vec<_>>();
    let (command, rest) = args.split_first().context("native command is required")?;
    let command = command.to_string_lossy();
    let entry = COMMANDS
        .iter()
        .find(|entry| entry.name == command.as_ref())
        .with_context(|| format!("unknown native command: {command}"))?;
    let text_args = || {
        rest.iter()
            .map(|value| value.to_string_lossy().into_owned())
            .collect::<Vec<_>>()
    };
    let parsed = match entry.parse {
        Parser::Native(parse) => parse(rest),
        Parser::Text(parse) => parse(&command, &text_args()),
    };
    if let Err(error) = &parsed
        && let Some(policy) = entry.failure
        && policy.parse_order.is_some()
    {
        policy.emit_parse_failure(rest, error)?;
    }
    parsed
}

fn parse_consent(rest: &[OsString]) -> Result<NativeCommand> {
    Ok(NativeCommand::Consent(rest.to_vec()))
}

fn parse_settings(rest: &[String]) -> Result<NativeCommand> {
    Ok(NativeCommand::Settings(rest.to_vec()))
}

fn parse_session(rest: &[String]) -> Result<NativeCommand> {
    let id = args::one_positional(rest, "native-session requires one session id")?;
    require_valid_session_id(id)?;
    Ok(NativeCommand::RunSession { id: id.to_owned() })
}

fn parse_provider_control(rest: &[String]) -> Result<NativeCommand> {
    let (provider, arguments) = rest
        .split_first()
        .context("native-provider-control requires a provider")?;
    let provider = FirstPartyCli::from_str(provider).map_err(anyhow::Error::msg)?;
    Ok(NativeCommand::ProviderControl {
        provider,
        arguments: arguments.to_vec(),
    })
}

pub(crate) fn run(command: NativeCommand) -> Result<()> {
    match command {
        NativeCommand::Describe(request) => describe::run(request),
        NativeCommand::Consent(args) => consent::run(&args),
        NativeCommand::Settings(args) => settings::run(&args),
        NativeCommand::Ask(request) => session_start::run_ask(request),
        NativeCommand::SelfTest(request) => self_test::run(request),
        NativeCommand::Tell(request) => tell::run(request),
        NativeCommand::Hold(request) => hold::run(request),
        NativeCommand::Cancel(request) => cancel::run(request),
        NativeCommand::Reopen(request) => run_reopen(request),
        NativeCommand::Inspect {
            id,
            json,
            timeline,
            request,
        } => query::run_inspect(&id, json, timeline, request.as_deref()),
        NativeCommand::Screen(request) => query::screen::run(request),
        NativeCommand::Result(request) => query::run_result(request),
        NativeCommand::Wait(request) => query::wait::run(request),
        NativeCommand::Search(request) => query::search::run_search(request),
        NativeCommand::Doctor(request) => doctor::run(request),
        NativeCommand::Sessions(request) => sessions::run(request),
        NativeCommand::Status(request) => query::status::run(request),
        NativeCommand::Prune(request) => prune::run(request),
        NativeCommand::Close(request) => close::run(request),
        NativeCommand::RunSession { id } => launch::wrapper::run(&id),
        NativeCommand::Hook { provider, payload } => hook::run(provider, payload.as_deref()),
        NativeCommand::ProviderControl {
            provider,
            arguments,
        } => provider::run_control(provider, &arguments),
        NativeCommand::ConsoleControl { request, id } => console_control::run(request, &id),
        NativeCommand::Host(command) => terminal::host::run(command),
    }
}

fn create_session(spec: SessionSpec) -> Result<CreatedSession> {
    create_session_within(&Reader::state_root()?, &Reader::home_directories(), spec)
}

/// [`create_session`] with the directories whose own entries are taken as durable
/// (the user's home directory in production), so the state-root ancestry walk stops
/// there instead of at the filesystem root.
fn create_session_within(
    root: &Path,
    durable_directories: &[PathBuf],
    spec: SessionSpec,
) -> Result<CreatedSession> {
    let (directory, id, ancestry_error) = Store::create_directory(root, durable_directories)?;
    let manifest = SessionManifest {
        schema: SESSION_SCHEMA,
        id: id.clone(),
        provider: spec.provider.as_str().to_owned(),
        provider_path: spec.provider_path,
        provider_version: spec.provider_version,
        workspace: spec.workspace,
        title: spec.title,
        model: spec.model,
        effort: spec.effort,
        yolo: spec.yolo,
        created_unix_ms: unix_ms(),
    };
    Store::open_unchecked(&directory).write_manifest(&manifest)?;
    Store::open_unchecked(&directory)
        .record(CoreRecord::InitialPrompt)
        .write_private(spec.prompt.as_bytes())?;
    // Deadline expiry during ancestry sync already ended creation. Other sync failures
    // reach the launch status and leave the receipt absent for the next creation.
    update_status(&directory, SessionState::Launching, None, ancestry_error)?;
    Ok(CreatedSession {
        id,
        directory,
        manifest,
    })
}

// The caller's prompt as every adapter receives it (#396). TAB adds no shared visible
// framing: the Request source lives in the request receipt, and each provider adapter adds
// only the framing its own correlation needs.
fn delegation_prompt(prompt: &str) -> String {
    prompt.trim().to_owned()
}

fn sanitize_title(value: &str) -> Result<String> {
    let title = value
        .chars()
        .take(80)
        .map(|character| {
            if character.is_control() {
                ' '
            } else {
                character
            }
        })
        .collect::<String>();
    let title = title.split_whitespace().collect::<Vec<_>>().join(" ");
    if title.is_empty() {
        bail!("--title cannot be empty");
    }
    Ok(title)
}
