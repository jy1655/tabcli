//! Follow-up input to a managed session.
use super::args::{
    CommonStartOptions, OptionSet, ValidatedStartOptions, parse_common_start_option, set_once,
    text_option_value, validate_start_options,
};
use crate::native::reopen::{
    read_resumed_from, refuse_follow_up_to_shared_conversation, reopen_refusal_gate,
};
use crate::native::session::primitives::require_valid_session_id;
use crate::native::session::{Reader, Store, turn};
use crate::native::turn_report::TurnReport;
use crate::native::{
    DEFAULT_TIMEOUT_SECS, NativeCommand, context, delegation_prompt, delivery, session, terminal,
    turn_run,
};
use agent_bridge::{FirstPartyCli, checked_deadline_from};
use anyhow::{Context, Result, bail};
use std::ffi::OsString;
use std::str::FromStr;
use std::time::{Duration, Instant};

#[derive(Debug)]
pub(crate) struct TellRequest {
    id: String,
    pub(super) prompt: String,
    pub(super) timeout: Duration,
    detach: bool,
    pub(super) json: bool,
    pub(super) context_results: Vec<context::ContextResultRef>,
}

pub(super) fn parse(args: &[OsString]) -> Result<NativeCommand> {
    let (id, options) = args.split_first().context("tell requires one session id")?;
    let id = id.to_string_lossy();
    require_valid_session_id(&id)?;
    let mut parsed = CommonStartOptions::default();
    let mut context_results = Vec::new();
    let mut context_mode = None;
    let mut index = 0;
    while index < options.len() {
        // A follow-up shapes no session: the session-shaping options are not consumed here
        // and are rejected below as unknown.
        if parse_common_start_option(options, &mut index, &mut parsed, OptionSet::FollowUp)? {
            continue;
        }
        match options[index].to_string_lossy().as_ref() {
            "--context-mode" => set_once(
                &mut context_mode,
                context::parse_mode(&text_option_value(options, &mut index, "--context-mode")?)?,
                "--context-mode",
            )?,
            "--context-result" => context::push_option(
                &mut context_results,
                &text_option_value(options, &mut index, "--context-result")?,
            )?,
            option => bail!("unknown tell option: {option}"),
        }
        index += 1;
    }
    context::apply_mode(&mut context_results, context_mode)?;
    let ValidatedStartOptions {
        prompt,
        timeout,
        detach,
        json,
        ..
    } = validate_start_options(parsed, "tell")?;
    Ok(NativeCommand::Tell(TellRequest {
        id: id.into_owned(),
        prompt,
        timeout: timeout.unwrap_or(Duration::from_secs(DEFAULT_TIMEOUT_SECS)),
        detach,
        json,
        context_results,
    }))
}

pub(super) fn run(request: TellRequest) -> Result<()> {
    let mut report = TurnReport::new(
        request.json,
        serde_json::Map::from_iter([("session".into(), serde_json::json!(request.id))]),
    );
    let outcome = run_tell_inner(request, &mut report);
    let mut extra = serde_json::Map::new();
    if let Some(gate) = outcome.as_ref().err().and_then(reopen_refusal_gate) {
        extra.insert("gate".to_owned(), serde_json::json!(gate));
    }
    report.finish(outcome, extra)
}

fn run_tell_inner(request: TellRequest, report: &mut TurnReport) -> Result<()> {
    let deadline = checked_deadline_from(Instant::now(), request.timeout)?;
    // Attached results are resolved and pinned before the target is recovered, repaired,
    // claimed, or sent to, so a failed resolution leaves every session unchanged.
    let attached = context::resolve(&request.context_results)?;
    let directory = Reader::session_directory(&request.id)?;
    session::hold::permit(&Reader::open_unchecked(&directory), &request.id)?;
    Store::open_unchecked(&directory).converge_until(deadline)?;
    let manifest = Reader::open_unchecked(&directory).manifest()?;
    let provider = FirstPartyCli::from_str(&manifest.provider).map_err(anyhow::Error::msg)?;
    let terminal_session = delivery::follow_up_surface(
        &Reader::open_unchecked(&directory),
        &request.id,
        deadline,
        request.timeout,
        terminal::ownership::verify_terminal_surface_ownership_with_timeout,
    )?;
    let previous_state =
        session::hold::follow_up_admission(&Reader::open_unchecked(&directory), &request.id)?;
    let prompt = delegation_prompt(&attached.prompt_with_attachments(&request.prompt));
    let resumed_from = read_resumed_from(&directory)?;
    let (mut claim, baseline) = turn::claim_ready(
        &Store::open_unchecked(&directory),
        &request.id,
        &attached.sources,
    )?;
    report.addressed(request.id.clone(), claim.receipt().request_id.clone());
    refuse_follow_up_to_shared_conversation(
        provider,
        &directory,
        &request.id,
        resumed_from.as_ref(),
        deadline,
        &mut claim,
        &previous_state,
    )?;
    turn_run::run_follow_up(
        report,
        claim,
        &prompt,
        &turn_run::TurnRun {
            facts: turn_run::SessionFacts {
                id: &request.id,
                directory: &directory,
                provider,
                provider_path: &manifest.provider_path,
                surface: &terminal_session,
            },
            timing: turn_run::Timing {
                deadline,
                requested: request.timeout,
            },
            output: turn_run::Output {
                detach: request.detach,
                json: request.json,
            },
            extra: &serde_json::Map::new(),
            baseline,
        },
        // Delivery already marked an uncertain follow-up's own context.
        |undelivered| undelivered.error,
    )
}
