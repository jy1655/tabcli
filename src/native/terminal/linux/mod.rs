//! Linux supports tmux and an already running Herdr Core. Every
//! operation goes through the shared POSIX dispatch.
pub(super) mod host;
pub(in crate::native) mod pidfd;
pub(in crate::native) mod process;
pub(in crate::native) mod tmux;
use super::{
    OsTerminals, TerminalKind,
    posix::{Adapters, PosixTerminalAdapter},
};
use anyhow::Result;
use std::path::PathBuf;
pub(super) struct Installed {
    herdr: super::herdr::InstalledAdapter,
}

pub(super) static INSTALLED: Installed = installed_for_launch(None);

pub(super) const fn installed_for_launch(endpoint: Option<PathBuf>) -> Installed {
    Installed {
        herdr: super::herdr::Adapter::installed_with_endpoint(endpoint),
    }
}
static TMUX: tmux::Adapter<tmux::Installed> = tmux::Adapter::installed();
impl Adapters for Installed {
    // A kind Linux does not run gets the refusal every OS gives such a kind.
    fn adapter(&self, kind: TerminalKind) -> Result<&dyn PosixTerminalAdapter> {
        match kind {
            TerminalKind::Tmux => Ok(&TMUX),
            TerminalKind::Herdr => Ok(&self.herdr),
            TerminalKind::Iterm2
            | TerminalKind::AppleTerminal
            | TerminalKind::Ghostty
            | TerminalKind::Warp
            | TerminalKind::WezTerm
            | TerminalKind::WindowsConsole => Err(OsTerminals::LINUX.unavailable(kind)),
        }
    }
}
// The terminal Linux chooses, Herdr's environment aside (`terminal::select_for` applies it
// the same way on every platform): an explicit kind it registers, or tmux.
pub(super) fn select(preferred: Option<TerminalKind>) -> Result<TerminalKind> {
    let kind = preferred.unwrap_or(TerminalKind::Tmux);
    INSTALLED.adapter(kind)?;
    Ok(kind)
}
#[cfg(test)]
mod tests;
