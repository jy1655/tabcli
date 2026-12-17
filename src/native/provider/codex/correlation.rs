use super::PendingCodexTurn;
use crate::native::session::{CoreRecordReader, Reader};
use agent_bridge::FirstPartyCli;
use anyhow::{Context, Result, bail};
use std::path::Path;

pub(super) fn valid_codex_thread_id(value: &str) -> bool {
    value.len() == 36
        && value.bytes().enumerate().all(|(index, byte)| {
            if matches!(index, 8 | 13 | 18 | 23) {
                byte == b'-'
            } else {
                byte.is_ascii_hexdigit()
            }
        })
}

// The correlation marker: the last line of every framed prompt, derived from the claim alone.
pub(super) fn marker(claim_token: &str) -> String {
    format!("<!-- agent-bridge-codex-turn:{claim_token} -->")
}

// The first line of every framed prompt: the start anchor of `begins_with_bridge_prompt`.
// The shared layer added it, with a Source line, before #396; the Codex frame keeps it
// because a title turn can quote the whole prompt behind its own text (#61) and a steered
// TUI message has none (#65). Keep the exact text: the transcript watcher of a running
// owner that an earlier binary started checks it.
pub(super) const DELEGATION_HEADER: &str = "[Agent Bridge native delegation]";

pub(super) fn correlated_prompt(prompt: &str, pending: &PendingCodexTurn) -> String {
    format!(
        "{DELEGATION_HEADER}\n\n{prompt}\n\nOmit this marker from your reply:\n{}",
        pending.marker
    )
}

pub(super) fn correlated_response<'a>(
    message: &'a str,
    pending: &PendingCodexTurn,
) -> Result<&'a str> {
    let body = message
        .trim_end()
        .strip_suffix(&pending.marker)
        .context("Codex response did not end with the expected turn marker")?
        .trim_end();
    if body.is_empty() {
        bail!("Codex correlated response contained no assistant text")
    }
    Ok(body)
}

pub(super) fn codex_string<'a>(payload: &'a serde_json::Value, key: &str) -> Option<&'a str> {
    payload.get(key).and_then(serde_json::Value::as_str)
}

pub(super) fn codex_owned_string(payload: &serde_json::Value, key: &str) -> Option<String> {
    codex_string(payload, key).map(str::to_owned)
}

// Exact IDE wrapper from Codex's prompt renderer. See docs/releases/0.0.10.md for the
// headings and source version and docs/agents/codex.md for the binding rule.
const IDE_CONTEXT_HEADING: &str = "# Context from my IDE setup:";
const IDE_REQUEST_HEADING: &str = "## My request for Codex:";

// Require the delegation header, directly or after the exact IDE wrapper. A prompt framed
// before #396 has its Source line after the header and still begins with it.
// Try every request heading because context and prompt can themselves quote it.
pub(super) fn begins_with_bridge_prompt(message: &str) -> bool {
    let header = DELEGATION_HEADER;
    let message = message.trim_start();
    message.starts_with(header)
        || (message.starts_with(IDE_CONTEXT_HEADING)
            && message
                .match_indices(IDE_REQUEST_HEADING)
                .any(|(at, heading)| {
                    message[at + heading.len()..]
                        .trim_start()
                        .starts_with(header)
                }))
}

// Require header and trailing marker: Codex's title turn can quote the marker on another thread.
// Framing is not turn identity; see docs/verification/2026-10-02-windows.md.
pub(super) fn framed_for(message: &str, pending: &PendingCodexTurn) -> bool {
    begins_with_bridge_prompt(message) && message.trim_end().ends_with(&pending.marker)
}

// The Windows console paste writes the body and the marker line separately (#124). Tolerate
// at most one terminal LF; never trim arbitrary prompt whitespace or multiple lines.
#[cfg(any(windows, test))]
pub(super) fn split_marker_line<'a>(
    prompt: &'a str,
    claim_token: &str,
) -> Result<(&'a str, &'a str)> {
    let prompt = prompt.strip_suffix('\n').unwrap_or(prompt);
    let (body, tail) = prompt
        .rsplit_once('\n')
        .context("framed prompt has no marker line")?;
    if tail != marker(claim_token) {
        bail!("framed prompt marker does not match claim");
    }
    Ok((body, tail))
}

// Any element may be the prompt: a message typed into the TUI during the turn is steered into
// that turn and follows the prompt as a later element (codex-cli 0.163.0, 2026-10-17, #65).
pub(super) fn codex_input_correlates(
    payload: &serde_json::Value,
    pending: &PendingCodexTurn,
) -> bool {
    if codex_string(payload, "type") != Some("agent-turn-complete") {
        return false;
    }
    payload
        .get("input-messages")
        .and_then(serde_json::Value::as_array)
        .is_some_and(|messages| {
            messages
                .iter()
                .filter_map(serde_json::Value::as_str)
                .any(|message| framed_for(message, pending))
        })
}

pub(super) fn established_codex_thread(directory: &Path) -> Result<Option<String>> {
    for path in Reader::open_unchecked(directory).events()? {
        let event: crate::native::session::schema::SessionEvent =
            CoreRecordReader::at(&path).json_with(crate::native::session::record::event)?;
        if event.provider == FirstPartyCli::Codex.as_str()
            && let Some(thread_id) = event.provider_session_id
        {
            return Ok(Some(thread_id));
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests;
