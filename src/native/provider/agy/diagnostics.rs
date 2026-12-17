use super::delivery::read_log_bytes;
use super::evidence::{only_user_input_carries, transcript_logs};
use super::monitor::{ResultReader, brain_root, parse_conversation_id, pending_turn_log};
use super::readiness::observe_startup;
use super::receipt::{input_receipts, receipt_matches};
use super::trust::{
    TRUST_SETTING_UNVERIFIED, TRUST_SETTING_WITHOUT_CONSENT, TrustRoute, workspace_trust_evidence,
};
use super::turn::read_pending_turn;
use super::{
    AGY_LOG_FILE, FULL_TRANSCRIPT_FILE, TRANSCRIPT_FILE, TRUST_RECOVERY, TRUST_STORE_MISSING,
};
use crate::native::diagnostics::vocabulary::{CheckId, Reason};
use crate::native::session::{Reader, SessionState};
use agent_bridge::FirstPartyCli;
use anyhow::Result;
use std::path::Path;

pub(super) fn workspace_trust_check(
    workspace: &Path,
    env: &super::super::super::consent::Environment,
    directory: &Path,
) -> super::super::super::diagnostics::Check {
    use super::super::super::diagnostics::{
        Availability::{Available, Unavailable, Unknown},
        Check,
    };
    // A caller without a user home has no store to observe; the row says so and the
    // doctor command goes on.
    let home = match super::Home::resolve(env) {
        Ok(home) => home,
        Err(error) => {
            return Check::new(
                CheckId::AGY_WORKSPACE_TRUST,
                Unknown,
                Reason::AGY_TRUST_STORE_UNLOCATED,
                format!("{error:#}"),
                "Inspect the managed terminal; doctor never answers the dialog.",
            );
        }
    };
    const OBSERVATION: &str =
        "Observation only: doctor never answers the dialog or edits Agy's settings.";
    const WITHHELD: &str = "Every paste (the Windows initial prompt and every follow-up) is withheld meanwhile, because a paste onto the dialog is lost and its Enter would approve the folder. On macOS and Linux, TAB passes the initial prompt as a launch argument. Before 1.5.32 Agy runs it behind the trust dialog. From 1.5.32 Agy waits for the answer and exits without running the prompt on a decline.";
    let log_path = Reader::open_unchecked(directory)
        .private(AGY_LOG_FILE)
        .path()
        .to_owned();
    let evidence = workspace_trust_evidence(workspace, env, directory);
    // Whether the session's record says its launch configured the session-only setting: for
    // the row's wording and evidence only, never the evidence that Agy took it.
    let configured =
        super::super::super::consent::observe(directory).records_launch_option(FirstPartyCli::Agy);
    let (availability, reason, detail) = match evidence {
        Ok(Ok(TrustRoute::Setting)) => (
            Available,
            Reason::AGY_WORKSPACE_TRUSTED,
            format!("This session's launch configured Agy's session-only setting that trusts this exact workspace (never saved to Agy's trust store), the workspace's consent still holds, and this session's {AGY_LOG_FILE} shows that it loaded the workspace customizations, so no workspace-trust dialog covers the composer."),
        ),
        Ok(Ok(TrustRoute::Store)) => (
            Available,
            Reason::AGY_WORKSPACE_TRUSTED,
            "Agy's own trust store lists this exact workspace and this session's agy.log shows that it loaded the workspace customizations, so no workspace-trust dialog covers the composer.".to_owned(),
        ),
        Ok(Err(TRUST_STORE_MISSING)) => (
            Unavailable,
            Reason::AGY_WORKSPACE_UNTRUSTED,
            format!("Agy's own trust store does not list this exact workspace, and Agy keeps its workspace-trust dialog over the composer until such a workspace is approved. {WITHHELD}"),
        ),
        Ok(Err(TRUST_SETTING_WITHOUT_CONSENT)) => (
            Unavailable,
            Reason::AGY_WORKSPACE_UNTRUSTED,
            format!("This session's launch configured Agy's session-only setting that trusts this exact workspace, but the workspace's consent no longer holds and Agy's own trust store does not list it, so TAB pastes nothing into this session. {WITHHELD}"),
        ),
        Ok(Err(TRUST_SETTING_UNVERIFIED)) => (
            Unknown,
            Reason::AGY_SESSION_TRUST_UNVERIFIED,
            format!("This session's launch configured Agy's session-only setting that trusts this exact workspace, but its {AGY_LOG_FILE} does not show that this session loaded the workspace customizations. Agy may not have started, or may not have taken the setting and show its workspace-trust dialog, or the log is missing or no longer holds that line. {WITHHELD}"),
        ),
        Ok(Err(_)) => (
            Unknown,
            Reason::AGY_SESSION_TRUST_UNVERIFIED,
            format!("Agy's own trust store lists this exact workspace, but this session's agy.log does not show that this session loaded the workspace customizations. Either this session still shows its own workspace-trust dialog, as it does after the workspace was approved in another session, or the log is missing or no longer holds that line. {WITHHELD}"),
        ),
        Err(error) if configured => (
            Unknown,
            Reason::AGY_TRUST_EVIDENCE_UNREADABLE,
            format!("This session's workspace consent or {AGY_LOG_FILE} could not be read, so the dialog state is unobserved: {error:#}"),
        ),
        Err(error) => (
            Unknown,
            Reason::AGY_TRUST_EVIDENCE_UNREADABLE,
            format!("Agy's trust store or this session's agy.log could not be read, so the dialog state is unobserved: {error:#}"),
        ),
    };
    let next_action = if availability == Available {
        OBSERVATION.to_owned()
    } else if reason == Reason::AGY_TRUST_EVIDENCE_UNREADABLE {
        format!(
            "{OBSERVATION} Repair or restore the file named in the detail (Agy's settings, this session's workspace consent record or its log); TAB pastes nothing into this session while it cannot be read."
        )
    } else {
        format!(
            "{OBSERVATION} {TRUST_RECOVERY}. A later ask applies shared consent itself: exact trust from another provider, or the trust of the main working tree of a verified linked git worktree."
        )
    };
    // The session-only settings files are listed only for a session whose launch configured the
    // setting, so the row of any other session keeps the evidence it always had. A listing that
    // could not be completed says so, never an empty list.
    let mut evidence = serde_json::json!({ "workspace": workspace, "store": home.settings.to_str(), "log": log_path.to_str() });
    if configured {
        evidence["session_settings"] = match super::session_settings_files(directory) {
            Ok(files) => serde_json::json!({
                "complete": true,
                "files": files.iter().map(|file| file.to_str()).collect::<Vec<_>>(),
            }),
            Err(error) => serde_json::json!({ "complete": false, "error": error.to_string() }),
        };
    }
    Check::new(
        CheckId::AGY_WORKSPACE_TRUST,
        availability,
        reason,
        detail,
        next_action,
    )
    .evidence(evidence)
}

pub(super) fn input_receipt_check(
    directory: Option<&Path>,
) -> super::super::super::diagnostics::Check {
    input_receipt_check_for_platform(directory, cfg!(windows))
}

fn input_receipt_check_for_platform(
    directory: Option<&Path>,
    windows: bool,
) -> super::super::super::diagnostics::Check {
    use super::super::super::diagnostics::{Availability::Unknown, Check};
    const CHECK_ID: CheckId = CheckId::AGY_INPUT_RECEIPT;
    const NEXT_ACTION: &str = "Observation only. Every paste first waits until Agy's own trust store lists the exact workspace, or the session's launch configured Agy's session-only setting that trusts it while its consent still holds, and this session's agy.log shows the workspace customization load (agy_workspace_trust). The Windows initial prompt and every macOS and Linux follow-up then also wait for CLI startup completed and a 3.5 s quiet period without reload, redraw, or hooks lines. The Windows console also requires a Full redraw completed after startup. Neither platform waits for the trust reload (Reloading system slash commands and skills stamped at least 1 s after startup and not within 1 s after a Starting new conversation line): Agy logs it only when a trust dialog is approved, so it never comes once the trust evidence holds. The log evidence is re-measured from the new content whenever agy.log disappears, shrinks, or no longer holds the bytes observed earlier (any number of times within the timeout), and the paste follows the read that passed the gate with that read's length as the receipt offset (that read must itself show the workspace customization load; a Windows follow-up takes its offset from one read that must show it, without the startup wait), and the trust evidence is checked once more immediately before the paste; every paste requires a HandleUserInput receipt carrying the complete pending turn marker within 60 s of the paste (Agy logs the receipt when it processes the paste, which took 18 s under load); a missing receipt leaves delivery uncertain with the session working and the reason in status.error, and the paste is never repeated. Inspect the session and close it explicitly or launch a new one.";
    let redraw_required = windows;
    let startup_markers = if windows {
        "CLI startup completed followed by a Full redraw completed"
    } else {
        "CLI startup completed; macOS logs no Full redraw completed and none is required"
    };
    let Some(directory) = directory else {
        return Check::new(
            CHECK_ID,
            Unknown,
            Reason::AGY_LOG_UNAVAILABLE,
            "No session was given, so no agy.log startup readiness or input receipt can be observed.",
            NEXT_ACTION,
        );
    };
    let log_path = Reader::open_unchecked(directory)
        .private(AGY_LOG_FILE)
        .path()
        .to_owned();
    let log = match read_log_bytes(&log_path) {
        Ok(Some(log)) => log,
        Ok(None) => {
            return Check::new(
                CHECK_ID,
                Unknown,
                Reason::AGY_LOG_MISSING,
                "The session has no agy.log yet; startup readiness and input receipts are unobserved.",
                NEXT_ACTION,
            )
            .evidence(serde_json::json!({ "log": log_path.to_str() }));
        }
        Err(error) => {
            return Check::new(
                CHECK_ID,
                Unknown,
                Reason::AGY_LOG_UNREADABLE,
                format!("{error:#}"),
                NEXT_ACTION,
            )
            .evidence(serde_json::json!({ "log": log_path.to_str() }));
        }
    };
    let startup = observe_startup(&log);
    let receipts = input_receipts(&log);
    let pending = read_pending_turn(directory).ok().flatten();
    let last = receipts.last();
    // The doctor has no pre-paste offset, so this only states whether the complete
    // marker appears anywhere in the log.
    let pending_received = pending.as_ref().map(|pending| {
        receipts
            .iter()
            .any(|receipt| receipt_matches(receipt, pending))
    });
    // The doctor reads the log once, so it reports the two startup markers only; the
    // quiet period is timed live by the paste gate and cannot be judged here.
    let gate_rule = if windows {
        "the paste gate also waits for a 3.5 s quiet period without reload, redraw, or hooks lines, after the workspace trust evidence (agy_workspace_trust)"
    } else {
        "the follow-up gate also waits for a 3.5 s quiet period without reload or hooks lines, after the workspace trust evidence (agy_workspace_trust)"
    };
    let (reason, detail) = match (startup.markers_observed(redraw_required), last) {
        (false, _) => (
            Reason::AGY_STARTUP_MARKERS_MISSING,
            format!("agy.log does not yet show the startup markers ({startup_markers}); {gate_rule}."),
        ),
        (true, None) => (
            Reason::AGY_NO_INPUT_RECEIPT,
            "agy.log shows the startup markers but no HandleUserInput receipt.".to_owned(),
        ),
        (true, Some(_)) => (
            Reason::AGY_INPUT_RECEIPT_OBSERVED,
            "agy.log shows the startup markers and at least one HandleUserInput receipt; the evidence states whether any receipt carries the complete pending turn marker.".to_owned(),
        ),
    };
    Check::new(CHECK_ID, Unknown, reason, detail, NEXT_ACTION).evidence(serde_json::json!({
        "log": log_path.to_str(),
        "startup_completed": startup.startup_completed(),
        "redraw_required": redraw_required,
        "redraw_after_startup_observed": startup.redraw_after_startup.is_some(),
        "deferred_reload_after_startup_observed": startup.deferred_reload_after_startup.is_some(),
        "startup_reload_after_startup_ignored": startup.startup_reload_after_startup.is_some(),
        "conversation_reload_after_startup_ignored": startup.conversation_reload_after_startup.is_some(),
        "activity_lines": startup.activity_lines,
        "input_receipts": receipts.len(),
        "last_receipt_text": last.map(|receipt| {
            agent_bridge::terminal_safe_text(&receipt.text.chars().take(160).collect::<String>(), false)
        }),
        "last_receipt_truncated": last.map(|receipt| receipt.truncated),
        "pending_marker": pending.as_ref().map(|pending| pending.marker.as_str()),
        "pending_marker_received": pending_received,
    }))
}

pub(super) fn tool_confirmation_check(
    directory: &Path,
    env: &super::super::super::consent::Environment,
) -> super::super::super::diagnostics::Check {
    use super::super::super::diagnostics::{Availability::Unknown, Check};
    let observation =
        brain_root(env).and_then(|brain| pending_tool_confirmation(directory, &brain));
    let (reason, detail, evidence) = match observation {
        Ok(Some((tool, request_id))) => (
            Reason::AGY_TOOL_CONFIRMATION_OBSERVED,
            format!(
                "This session's {AGY_LOG_FILE} shows the pending turn waiting for user approval of {tool} in the terminal. TAB does not answer it. This is the last observed confirmation, not proof that the dialog is still open."
            ),
            serde_json::json!({"log": directory.join(AGY_LOG_FILE).to_str(), "tool": tool, "request_id": request_id}),
        ),
        Ok(None) => (
            Reason::AGY_TOOL_CONFIRMATION_UNOBSERVED,
            format!(
                "No tool confirmation is attributable to the pending turn in this session's {AGY_LOG_FILE}."
            ),
            serde_json::Value::Null,
        ),
        Err(error) => (
            Reason::AGY_TOOL_CONFIRMATION_UNVERIFIED,
            format!("The pending turn's tool confirmation could not be verified: {error:#}"),
            serde_json::Value::Null,
        ),
    };
    Check::new(CheckId::AGY_TOOL_CONFIRMATION, Unknown, reason, detail,
        "Observation only. Review any approval prompt in the managed terminal yourself; TAB does not approve, resend, or release the turn claim.")
        .evidence(evidence)
}

fn pending_tool_confirmation(directory: &Path, brain: &Path) -> Result<Option<(String, String)>> {
    let reader = Reader::open_unchecked(directory);
    let snapshot = super::super::super::query::observe_snapshot(&reader)?;
    let Some(pending) = read_pending_turn(directory)? else {
        return Ok(None);
    };
    if snapshot.status.state != SessionState::Working
        || snapshot.status.error.is_some()
        || snapshot.pending.is_some()
        || snapshot.claim.as_deref() != Some(&pending.claim_token)
    {
        return Ok(None);
    }
    let Some(receipt) = snapshot
        .receipts
        .iter()
        .find(|r| r.claim_token == pending.claim_token)
    else {
        return Ok(None);
    };
    let Some(log) = reader.private(AGY_LOG_FILE).text()? else {
        return Ok(None);
    };
    let observed = pending_turn_log(log.as_bytes(), &pending);
    let Some(tool) = observed.confirmation.filter(|_| observed.failure.is_none()) else {
        return Ok(None);
    };
    let Some(id) = parse_conversation_id(&log) else {
        return Ok(None);
    };
    let logs = transcript_logs(brain, &id);
    let full = logs.join(FULL_TRANSCRIPT_FILE);
    if !observed.pasted && !only_user_input_carries(&full, brain, &pending.marker)? {
        return Ok(None);
    }
    // A transcript result may precede the monitor's publication. Observe it without
    // running the monitor or publishing anything, using its parser and correlation.
    if (ResultReader {
        full_path: &full,
        brain_root: brain,
    })
    .contains(&[logs.join(TRANSCRIPT_FILE), full.clone()], &pending)?
    {
        return Ok(None);
    }
    Ok(Some((tool, receipt.request_id.clone())))
}

#[cfg(test)]
mod tests;
