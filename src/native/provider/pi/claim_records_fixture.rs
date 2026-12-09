//! Test-only: the Pi records that exist only for an installed Claim, and the launch record
//! on which a release retires them, staged and listed for lifecycle tests outside this
//! adapter so that they name none of its records.
use super::cancel_request::{self, CANCEL_REQUEST_FILE};
use super::startup_ready::{STARTUP_READY_FILE, StartupReady};
use super::turn::{CANCEL_ACCEPTED_FILE, PENDING_TURN_FILE, PendingPiTurn};
use crate::native::session::Store;
use crate::native::session::cancel::Cancel;
use std::path::Path;

pub(in crate::native) struct ClaimRecordsFixture;

impl ClaimRecordsFixture {
    /// The names of the records a Claim's retirement removes.
    pub(in crate::native) const ALL: [&'static str; 3] =
        [CANCEL_REQUEST_FILE, CANCEL_ACCEPTED_FILE, PENDING_TURN_FILE];

    /// Marks the session as one this version launched with its extension, through the
    /// adapter's own launch record: the evidence on which a release retires these records.
    pub(in crate::native) fn launched(directory: &Path) {
        super::launch_decision::record(&Store::open_unchecked(directory)).unwrap();
    }

    /// Stages the pending turn of `claim_token` with this adapter's own record type, as
    /// installation writes it.
    pub(in crate::native) fn stage_pending(directory: &Path, claim_token: &str) {
        Store::open_unchecked(directory)
            .private(PENDING_TURN_FILE)
            .write_json(&PendingPiTurn::new(claim_token).unwrap())
            .unwrap();
    }

    /// Stages all three records of `claim_token`: the pending turn, the cancel request through
    /// this adapter's own forwarding, and the acceptance record as the extension writes it.
    pub(in crate::native) fn stage(directory: &Path, claim_token: &str) {
        let store = Store::open_unchecked(directory);
        Self::stage_pending(directory, claim_token);
        cancel_request::forward(
            &store,
            &Cancel {
                schema: 1,
                request_id: "request-fixture".to_owned(),
                claim_token: claim_token.to_owned(),
                created_unix_ms: 1,
            },
        )
        .unwrap();
        // The extension's own bytes: compact JSON, as it writes them after calling abort.
        std::fs::write(
            directory.join(CANCEL_ACCEPTED_FILE),
            format!(r#"{{"schema":1,"claim_token":"{claim_token}"}}"#),
        )
        .unwrap();
    }

    /// The extension's startup record for `claim_token`, as an extension of `schema` writes it.
    pub(in crate::native) fn stage_startup(directory: &Path, schema: u32, claim_token: &str) {
        Store::open_unchecked(directory)
            .private(STARTUP_READY_FILE)
            .write_json(&StartupReady {
                schema,
                claim_token: claim_token.to_owned(),
                session_id: "native".to_owned(),
                input_ack_schema: None,
            })
            .unwrap();
    }

    /// Which of [`Self::ALL`] are present.
    pub(in crate::native) fn remaining(directory: &Path) -> Vec<&'static str> {
        Self::ALL
            .into_iter()
            .filter(|name| directory.join(name).exists())
            .collect()
    }

    /// Whether the forwarded cancel request is present.
    pub(in crate::native) fn request_present(directory: &Path) -> bool {
        directory.join(CANCEL_REQUEST_FILE).exists()
    }

    /// Removes the forwarded cancel request alone: the state a `cancel` that stopped between
    /// its two writes leaves.
    pub(in crate::native) fn remove_request(directory: &Path) {
        std::fs::remove_file(directory.join(CANCEL_REQUEST_FILE)).unwrap();
    }

    /// Where the extension's startup record and this adapter's launch record live, for a
    /// test that puts something else there.
    pub(in crate::native) fn startup_path(directory: &Path) -> std::path::PathBuf {
        directory.join(STARTUP_READY_FILE)
    }
    pub(in crate::native) fn launch_decision_path(directory: &Path) -> std::path::PathBuf {
        directory.join(super::launch_decision::LAUNCH_DECISION_FILE)
    }

    /// Where the forwarded cancel request lives, for a test that puts something else there.
    pub(in crate::native) fn request_path(directory: &Path) -> std::path::PathBuf {
        directory.join(CANCEL_REQUEST_FILE)
    }

    /// A request for `claim_token` with the members the adapter writes, in compact form:
    /// not the bytes the adapter writes.
    pub(in crate::native) fn request_of(claim_token: &str) -> Vec<u8> {
        format!(r#"{{"schema":1,"claim_token":"{claim_token}"}}"#).into_bytes()
    }
}
