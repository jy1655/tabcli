use std::{path::Path, time::Instant};

use anyhow::Result;

use super::{CloseOutcome, TerminalKind, TerminalSession};
use crate::native::failure_kind::Unsupported;

const REFUSAL: &str = "visible terminal sessions are not supported on this operating system";

// A real platform capability gate, so the refusal carries the unsupported hint.
fn refusal() -> anyhow::Error {
    anyhow::Error::new(Unsupported::new(REFUSAL))
}

pub(super) fn select(_preferred: Option<TerminalKind>) -> Result<TerminalKind> {
    Err(refusal())
}

pub(super) fn open_tab(_kind: TerminalKind, _command: &str) -> Result<TerminalSession> {
    Err(refusal())
}

pub(super) fn send_file(
    _session: &TerminalSession,
    _prompt_path: &Path,
    _deadline: Instant,
) -> Result<()> {
    Err(refusal())
}

pub(super) fn close_session(_session: &TerminalSession) -> Result<CloseOutcome> {
    Err(refusal())
}

pub(super) fn close_session_until(
    _directory: &Path,
    session: &TerminalSession,
    _deadline: std::time::Instant,
) -> Result<CloseOutcome> {
    close_session(session)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::native::failure_kind::{FailureKind, classify};

    // Compiled into every test build, so the text of another operating system is tested on
    // every CI target, although none of them selects this module.
    #[test]
    fn every_refusal_keeps_its_text_and_is_unsupported() {
        let session = TerminalSession::new(TerminalKind::Iterm2, String::new());
        let errors = [
            select(None).unwrap_err(),
            open_tab(TerminalKind::Iterm2, "command").unwrap_err(),
            send_file(&session, Path::new("prompt"), Instant::now()).unwrap_err(),
            close_session(&session).unwrap_err(),
            close_session_until(Path::new("session"), &session, Instant::now()).unwrap_err(),
        ];
        for error in errors {
            assert_eq!(format!("{error:#}"), REFUSAL);
            assert_eq!(format!("{error:#?}"), format!("{REFUSAL:?}"));
            assert_eq!(classify(&error), Some(FailureKind::Unsupported));
        }
    }
}
