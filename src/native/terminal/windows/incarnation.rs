use super::{TerminalSession, WindowsProcessIdentity};
use crate::native::process_identity::{Comparison, Incarnation};
use anyhow::{Context, Result, bail, ensure};

/// Compares incarnations of the same PID. Record and surface handle equality stay exact.
#[derive(Debug)]
pub(in crate::native) struct WindowsIncarnation(pub WindowsProcessIdentity);

#[derive(Debug, PartialEq, Eq)]
pub(in crate::native) enum WindowsIdentityMatch {
    Same,
    Reused,
    ImageConflict,
    IncompleteRecord,
}

impl WindowsIncarnation {
    pub(in crate::native) fn is_complete(recorded: &WindowsProcessIdentity) -> bool {
        recorded.creation_time != 0 && !recorded.executable_path.is_empty()
    }

    /// Creation time identifies the incarnation; the image must agree with it.
    pub(in crate::native) fn compare_observed(
        recorded: &WindowsProcessIdentity,
        live: &WindowsProcessIdentity,
    ) -> WindowsIdentityMatch {
        if !Self::is_complete(recorded) {
            WindowsIdentityMatch::IncompleteRecord
        } else if recorded.creation_time != live.creation_time {
            WindowsIdentityMatch::Reused
        } else if recorded
            .executable_path
            .eq_ignore_ascii_case(&live.executable_path)
        {
            WindowsIdentityMatch::Same
        } else {
            WindowsIdentityMatch::ImageConflict
        }
    }
}

impl Incarnation for WindowsIncarnation {
    fn compare(&self, live: &Self) -> Comparison {
        match Self::compare_observed(&self.0, &live.0) {
            WindowsIdentityMatch::Same => Comparison::Same,
            WindowsIdentityMatch::Reused => Comparison::Another,
            WindowsIdentityMatch::ImageConflict => Comparison::Contradictory(
                "the live process has the recorded creation time and another image",
            ),
            WindowsIdentityMatch::IncompleteRecord => {
                Comparison::Contradictory("the recorded Windows process identity is incomplete")
            }
        }
    }
}

/// Presence of the recorded console root. Other clients can outlive that process.
pub(super) fn console_root_present(
    session: &TerminalSession,
    observe: impl FnOnce(u32) -> Result<Option<WindowsProcessIdentity>>,
) -> Result<bool> {
    let pid: u32 = session.id.parse().context("invalid Windows console pid")?;
    ensure!(pid != 0, "invalid Windows console pid");
    let recorded = session
        .windows_identity()
        .context("Windows console handle is missing its process identity")?;
    ensure!(
        WindowsIncarnation::is_complete(recorded),
        "Windows console handle has an incomplete process identity"
    );
    let Some(live) = observe(pid)? else {
        return Ok(false);
    };
    match WindowsIncarnation::compare_observed(recorded, &live) {
        WindowsIdentityMatch::Same => Ok(true),
        WindowsIdentityMatch::Reused => Ok(false),
        WindowsIdentityMatch::ImageConflict => {
            bail!("Windows console process executable identity changed")
        }
        WindowsIdentityMatch::IncompleteRecord => {
            bail!("Windows console handle has an incomplete process identity")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::native::terminal::{TerminalKind, TerminalSession};

    fn identity() -> WindowsProcessIdentity {
        WindowsProcessIdentity {
            creation_time: 731,
            executable_path: r"C:\Program Files\PowerShell\pwsh.exe".into(),
        }
    }

    fn root() -> TerminalSession {
        TerminalSession::new(TerminalKind::WindowsConsole, std::process::id().to_string())
            .with_windows_identity(Some(identity()))
    }

    #[test]
    fn console_root_presence_accepts_the_same_image_with_different_case() {
        let mut live = identity();
        live.executable_path.make_ascii_uppercase();
        assert!(
            console_root_present(&root(), |pid| {
                assert_eq!(pid, std::process::id());
                Ok(Some(live))
            })
            .unwrap()
        );
    }

    #[test]
    fn console_root_presence_distinguishes_exit_reuse_and_inspection_failure() {
        let handle = root();
        assert!(!console_root_present(&handle, |_| Ok(None)).unwrap());
        let mut reused = identity();
        reused.creation_time += 1;
        assert!(!console_root_present(&handle, |_| Ok(Some(reused))).unwrap());
        let mut conflicting = identity();
        conflicting.executable_path = r"C:\another.exe".into();
        assert_eq!(
            console_root_present(&handle, |_| Ok(Some(conflicting)))
                .unwrap_err()
                .to_string(),
            "Windows console process executable identity changed"
        );
        assert_eq!(
            console_root_present(&handle, |_| anyhow::bail!("open denied"))
                .unwrap_err()
                .to_string(),
            "open denied"
        );
    }

    // Attestation answers the same input as the presence probe above: another creation time
    // is reuse, and another image at the recorded creation time cannot be judged.
    #[test]
    fn attestation_classifies_an_image_conflict_at_the_recorded_creation_time_as_unknown() {
        use crate::native::process_identity::{Attested, Gone, ProcessObservation, classify};
        let observe = |live: WindowsProcessIdentity| {
            classify(
                42,
                Some(&WindowsIncarnation(identity())),
                || panic!("a recorded identity never uses PID-only liveness"),
                || Ok(Some(WindowsIncarnation(live))),
            )
        };
        let mut same = identity();
        same.executable_path.make_ascii_uppercase();
        assert_eq!(
            observe(same),
            ProcessObservation::Live(Attested::Incarnation)
        );
        let mut reused = identity();
        reused.creation_time += 1;
        assert!(matches!(
            observe(reused),
            ProcessObservation::Gone(Gone::Reused(_))
        ));
        let mut reused_elsewhere = identity();
        reused_elsewhere.creation_time += 1;
        reused_elsewhere.executable_path = r"C:\another.exe".into();
        assert!(matches!(
            observe(reused_elsewhere),
            ProcessObservation::Gone(Gone::Reused(_))
        ));
        let mut conflicting = identity();
        conflicting.executable_path = r"C:\another.exe".into();
        assert_eq!(
            observe(conflicting.clone()),
            ProcessObservation::Unknown(format!(
                "process 42 cannot be judged: the live process has the recorded creation time and another image: recorded {:?}, live {:?}",
                WindowsIncarnation(identity()),
                WindowsIncarnation(conflicting)
            ))
        );
    }

    #[test]
    fn console_root_presence_requires_a_recorded_identity_before_observing() {
        for (id, recorded, reason) in [
            ("invalid", Some(identity()), "invalid Windows console pid"),
            ("0", Some(identity()), "invalid Windows console pid"),
            (
                "123",
                None,
                "Windows console handle is missing its process identity",
            ),
            (
                "123",
                Some(WindowsProcessIdentity {
                    creation_time: 0,
                    ..identity()
                }),
                "Windows console handle has an incomplete process identity",
            ),
            (
                "123",
                Some(WindowsProcessIdentity {
                    executable_path: String::new(),
                    ..identity()
                }),
                "Windows console handle has an incomplete process identity",
            ),
        ] {
            let handle = TerminalSession::new(TerminalKind::WindowsConsole, id.into())
                .with_windows_identity(recorded);
            let error = console_root_present(&handle, |_| panic!("invalid handle reached the OS"))
                .unwrap_err();
            assert_eq!(error.to_string(), reason);
        }
    }

    #[cfg(windows)]
    #[test]
    fn console_root_presence_reaches_the_diagnostic_observation() {
        use crate::native::doctor;
        use crate::native::query::observation::{SessionEvidence, judgment::SurfacePresence};
        use crate::native::session::{Reader, Store};
        use crate::native::terminal::windows::query_process_identity;
        use std::time::{Duration, Instant};

        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("session-probe");
        std::fs::create_dir(&dir).unwrap();
        let pid = std::process::id();
        let mut identity = query_process_identity(pid).unwrap();
        // Toggle the executable's ASCII letters even if the path was already uppercase.
        identity.executable_path = identity
            .executable_path
            .chars()
            .map(|c| {
                if c.is_ascii_uppercase() {
                    c.to_ascii_lowercase()
                } else {
                    c.to_ascii_uppercase()
                }
            })
            .collect();
        let handle = TerminalSession::new(TerminalKind::WindowsConsole, pid.to_string())
            .with_binding(Some("session-probe".into()));
        let store = Store::open_unchecked(&dir);
        let reader = Reader::open_unchecked(&dir);
        for (recorded, presence, code) in [
            (
                Some(identity),
                SurfacePresence::Present,
                "terminal_surface_present",
            ),
            (
                None,
                SurfacePresence::Unverified(
                    "Windows console handle is missing its process identity".into(),
                ),
                "terminal_surface_unverified",
            ),
        ] {
            store
                .write_terminal(&handle.clone().with_windows_identity(recorded))
                .unwrap();
            let evidence = SessionEvidence::read(&reader, Ok(false));
            let actual =
                evidence.judge_surface_presence(&reader, Instant::now() + Duration::from_secs(60));
            assert_eq!(*actual, presence);
            assert_eq!(doctor::surface_presence_check(actual).reason_code, code);
        }
    }
}
