//! Agy-owned pending turn state, framing and response correlation.
use crate::native::session::{Reader, Store, turn as session_turn};
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::path::Path;

pub(super) const PENDING_TURN_FILE: &str = "agy-pending-turn.json";

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(super) struct PendingAgyTurn {
    schema: u32,
    pub(super) claim_token: String,
    pub(super) marker: String,
}

impl PendingAgyTurn {
    pub(super) fn new(claim_token: &str) -> Result<Self> {
        validate_claim_token(claim_token)?;
        Ok(Self {
            schema: 1,
            claim_token: claim_token.to_owned(),
            marker: format!("<!-- agent-bridge-agy-turn:{claim_token} -->"),
        })
    }
}

fn validate_claim_token(claim_token: &str) -> Result<()> {
    if !session_turn::valid_turn_claim_token(claim_token) {
        bail!("invalid Agy turn claim token")
    }
    Ok(())
}

pub(super) fn install_pending_turn(directory: &Path, claim_token: &str) -> Result<PendingAgyTurn> {
    let pending = PendingAgyTurn::new(claim_token)?;
    Store::open_unchecked(directory)
        .private(PENDING_TURN_FILE)
        .write_json(&pending)?;
    Ok(pending)
}

pub(super) fn read_pending_turn(directory: &Path) -> Result<Option<PendingAgyTurn>> {
    let Some(text) = Reader::open_unchecked(directory)
        .private(PENDING_TURN_FILE)
        .text()?
    else {
        return Ok(None);
    };
    let pending: PendingAgyTurn =
        serde_json::from_str(&text).context("failed to parse the pending Agy turn")?;
    let expected = PendingAgyTurn::new(&pending.claim_token)?;
    if pending.schema != expected.schema || pending.marker != expected.marker {
        bail!("TAB rejected invalid Agy turn correlation state")
    }
    Ok(Some(pending))
}

pub(super) fn cancel_pending_turn(directory: &Path, claim_token: &str) -> Result<()> {
    cancel_pending_turn_with(directory, claim_token, |store| {
        store.private(PENDING_TURN_FILE).remove()
    })
}

fn cancel_pending_turn_with(
    directory: &Path,
    claim_token: &str,
    remove: impl FnOnce(&Store) -> Result<()>,
) -> Result<()> {
    let store = Store::open_unchecked(directory);
    let _lock = store.lock()?;
    if session_turn::current_claim_token(&store)?.as_deref() != Some(claim_token) {
        return Ok(());
    }
    if read_pending_turn(directory)?.is_some_and(|pending| pending.claim_token == claim_token) {
        remove(&store)?;
    }
    Ok(())
}

pub(super) fn correlated_prompt(prompt: &str, pending: &PendingAgyTurn) -> String {
    format!(
        "{prompt}\n\n[Agent Bridge Agy turn protocol]\nEnd your final response with this exact line:\n{}",
        pending.marker
    )
}

pub(super) fn terminal_correlated_prompt(
    prompt: &str,
    pending: &PendingAgyTurn,
    windows: bool,
) -> Result<String> {
    if !windows {
        return Ok(correlated_prompt(prompt, pending));
    }
    let encoded = serde_json::to_string(prompt)?;
    Ok(format!(
        "[Agent Bridge Agy Windows console turn protocol] End your final response with this exact line: {} Request (JSON): {encoded}",
        pending.marker
    ))
}

pub(super) fn correlated_response<'a>(
    message: &'a str,
    pending: &PendingAgyTurn,
) -> Result<&'a str> {
    let body = message
        .trim_end()
        .strip_suffix(&pending.marker)
        .context("Agy response did not end with the expected turn marker")?
        .trim_end();
    if body.is_empty() {
        bail!("Agy correlated response contained no assistant text")
    }
    Ok(body)
}

#[cfg(test)]
#[test]
fn round_two_agy_cleanup_holds_lifecycle_lock_through_removal() {
    use crate::native::session::CoreRecord;
    let directory = tempfile::tempdir().unwrap();
    let store = Store::open_unchecked(directory.path());
    let claim = store.record(CoreRecord::TurnClaim);
    claim.write_private(b"1-2-3").unwrap();
    install_pending_turn(directory.path(), "1-2-3").unwrap();
    cancel_pending_turn_with(directory.path(), "1-2-3", |store| {
        assert!(
            store.try_lock()?.is_none(),
            "lifecycle lock released before Agy pending removal"
        );
        store.private(PENDING_TURN_FILE).remove()
    })
    .unwrap();
    assert!(read_pending_turn(directory.path()).unwrap().is_none());

    // An old pending record cannot grant cleanup rights over a different pending token.
    let other = install_pending_turn(directory.path(), "9-8-7").unwrap();
    cancel_pending_turn_with(directory.path(), "1-2-3", |_| {
        panic!("removed another pending Claim")
    })
    .unwrap();
    assert_eq!(
        read_pending_turn(directory.path()).unwrap().unwrap().marker,
        other.marker
    );
}
