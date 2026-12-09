//! The Pi adapter's launch decision: the record that this adapter installed its extension
//! for the session's provider process, and which startup schema that extension has. It is
//! written once, before anything else the launch installs and before Pi is spawned, and it
//! is never rewritten. Only this adapter reads it. It records configuration, not evidence
//! that Pi loaded or ran the extension.
//!
//! The record is the one thing that decides whether a release of the session's Claim
//! retires this adapter's records (`turn::retire`). Nothing else in the directory does: not
//! the manifest, not a completion journal, not the startup record the extension writes. A
//! session without the record, or with anything else at its path, is one this version did
//! not launch with its extension: another provider's session, or a Pi session launched by
//! an earlier binary, which keeps the lifecycle its records had then.
use crate::native::session::primitives::read_regular_record;
use crate::native::session::{Reader, Store};
use anyhow::Result;
use serde::{Deserialize, Serialize};

pub(super) const LAUNCH_DECISION_FILE: &str = "pi-launch-decision.json";

/// The startup schema of the extension this version installs.
pub(super) const INSTALLED_EXTENSION_SCHEMA: u32 = 3;

#[derive(Debug, Deserialize, Serialize)]
struct LaunchDecision {
    schema: u32,
    extension_schema: u32,
}

fn installed() -> Result<Vec<u8>> {
    Ok(serde_json::to_vec_pretty(&LaunchDecision {
        schema: 1,
        extension_schema: INSTALLED_EXTENSION_SCHEMA,
    })?)
}

/// Records, before the launch installs anything else, that this session gets this version's
/// extension. A record that already says so is left as it is.
pub(super) fn record(store: &Store) -> Result<()> {
    if extension_installed(store) {
        return Ok(());
    }
    store
        .private(LAUNCH_DECISION_FILE)
        .write_json(&LaunchDecision {
            schema: 1,
            extension_schema: INSTALLED_EXTENSION_SCHEMA,
        })
}

/// Whether the record says that this version's extension was installed for the session: a
/// regular file whose bytes are exactly what [`record`] writes. Anything else (nothing, a
/// link, another kind of entry, an empty or different file, a path that cannot be read) is
/// not that evidence, and is never an error: a release must not fail, or act, on a file
/// that only has this record's name.
///
/// The read is bounded by the record's own length, not by the inspection before it: a
/// file that has become longer since is given up after one byte more.
pub(super) fn extension_installed(reader: &Reader) -> bool {
    let Ok(expected) = installed() else {
        return false;
    };
    let record = reader.private(LAUNCH_DECISION_FILE);
    let regular_of_that_length = std::fs::symlink_metadata(record.path())
        .is_ok_and(|metadata| metadata.is_file() && metadata.len() == expected.len() as u64);
    regular_of_that_length
        && read_regular_record(record.path(), Some(expected.len() as u64))
            .is_ok_and(|read| read.is_ok_and(|bytes| bytes == expected))
}

#[cfg(test)]
mod tests;
