//! The cancel request a schema 3 extension reads: this adapter's copy of a recorded cancel
//! intent, published under the lifecycle lock while the intent's Claim is installed and
//! removed when that Claim is retired (`turn::retire`). No other module reads it.
use super::turn::validate_claim_token;
use crate::native::session::cancel::Cancel;
use crate::native::session::primitives::read_regular_record;
use crate::native::session::{Reader, Store};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

pub(super) const CANCEL_REQUEST_FILE: &str = "pi-cancel-request.json";

/// The record as the extension reads it. Serde attributes are the wire contract with
/// `pi_extension.js`.
#[derive(Debug, Deserialize, Serialize)]
struct CancelRequest {
    schema: u32,
    claim_token: String,
}

fn request_for(cancel: &Cancel) -> CancelRequest {
    CancelRequest {
        schema: 1,
        claim_token: cancel.claim_token.clone(),
    }
}

/// Whether the extension's copy of `cancel` is published: a regular file whose bytes are
/// exactly the request [`forward`] writes for this intent. The extension accepts the record
/// only in that form, so anything else at the path (nothing, a link, another kind of entry,
/// a file of another length or content) is not this intent's copy, and [`forward`] replaces
/// it. A path that cannot be inspected, or a file of the right length that cannot be read
/// within that length, is an error.
pub(super) fn forwarded(reader: &Reader, cancel: &Cancel) -> Result<bool> {
    let record = reader.private(CANCEL_REQUEST_FILE);
    let published = serde_json::to_vec_pretty(&request_for(cancel))?;
    // One inspection of the entry itself, never of what a link points at: a file of another
    // length is not the request.
    let metadata = match std::fs::symlink_metadata(record.path()) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => {
            return Err(error)
                .with_context(|| format!("failed to inspect {}", record.path().display()));
        }
    };
    if !metadata.is_file() || metadata.len() != published.len() as u64 {
        return Ok(false);
    }
    // The read is bounded by the request's own length, not by that inspection: a file that
    // has become longer since is given up after one byte more, as a file that cannot be read.
    Ok(
        read_regular_record(record.path(), Some(published.len() as u64))?
            .is_ok_and(|bytes| bytes == published),
    )
}

/// Publishes the extension's copy of `cancel`. The caller holds the lifecycle lock and has
/// verified the intent's Claim as current. Forwarding the same intent again writes the same
/// bytes.
pub(super) fn forward(store: &Store, cancel: &Cancel) -> Result<()> {
    validate_claim_token(&cancel.claim_token)?;
    store
        .private(CANCEL_REQUEST_FILE)
        .write_json(&request_for(cancel))
}
