use crate::native::session::{self, CoreRecord, Reader, launch};
use crate::native::terminal::ownership::{NativeSessionOwner, OwnerBinding};
use anyhow::{Context, Result, bail};
use std::path::{Path, PathBuf};

// What this probe requires of the owner record is stated over its attestation by
// `SurfaceProbe::owner_requirement` in `terminal::ownership`; its parity tests hold the two
// together.
#[cfg(windows)]
pub(in crate::native) fn verified_windows_native_owner(
    directory: &Path,
    expected_session_id: &str,
) -> Result<NativeSessionOwner> {
    let owner = session::owner::observe(&Reader::open_unchecked(directory))
        .decoded()?
        .with_context(|| "Windows terminal ownership requires a live native-session owner")?
        .owner;
    if owner.binding(expected_session_id) != OwnerBinding::Bound {
        bail!("native-session owner is not bound to this managed session")
    }
    let identity = owner
        .windows_process_identity
        .as_ref()
        .context("Windows native-session owner is missing its process identity")?;
    super::verify_process_identity(owner.pid, identity.creation_time, &identity.executable_path)
        .context("Windows native-session owner identity changed")?;
    Ok(owner)
}

/// The session's owner as a close of its managed console finds it. The wrapper is attached to
/// the console that the root created and can outlive the root there, so a close whose root has
/// ended reaches the console through the owner while the owner runs (#460). Only a record
/// bound to the session counts, as in the close decision.
pub(in crate::native) enum OwnerAtClose {
    /// No owner of the session is recorded (no record, or one bound to no or another session),
    /// or its recorded incarnation has ended.
    Ended,
    /// The owner record could not be read or decoded, so it may name a live owner.
    Unread(String),
    /// The process with the owner's PID may be the owner, but its recorded incarnation cannot
    /// be verified.
    Unverified { pid: u32, reason: String },
    /// The owner's verified live incarnation, held open so that its PID names it until the
    /// handle is dropped.
    Live {
        pid: u32,
        identity: super::WindowsProcessIdentity,
        process: std::os::windows::io::OwnedHandle,
    },
}

pub(in crate::native) fn owner_at_close(directory: &Path) -> OwnerAtClose {
    owner_at_close_with(directory, super::observe_process_identity)
}

// `observe` is the Windows process observer: `None` only for a PID that no process has, an
// error for one it could not inspect.
fn owner_at_close_with(
    directory: &Path,
    observe: impl FnOnce(u32) -> Result<Option<super::WindowsProcessIdentity>>,
) -> OwnerAtClose {
    use crate::native::process_identity::ProcessObservation;
    use session::owner::OwnerRecord;
    let recorded = match session::owner::observe(&Reader::open_unchecked(directory)) {
        OwnerRecord::Absent => return OwnerAtClose::Ended,
        OwnerRecord::Unreadable(error) => return OwnerAtClose::Unread(format!("{error:#}")),
        OwnerRecord::Malformed { path, error } => {
            return OwnerAtClose::Unread(format!("invalid JSON in {}: {error}", path.display()));
        }
        OwnerRecord::Recorded(recorded) => recorded,
    };
    if recorded.binding != OwnerBinding::Bound {
        return OwnerAtClose::Ended;
    }
    let owner = recorded.owner;
    let pid = owner.pid;
    let unverified = |reason: String| OwnerAtClose::Unverified { pid, reason };
    // Attestation answers Unknown for a record with another platform's identity.
    if let ProcessObservation::Unknown(reason) = session::owner::attest_owner(&owner).process {
        return unverified(reason);
    }
    // A record with just a PID: only the observer's confirmed absence ends the owner. The
    // liveness check that attestation uses for such a record reads a process it could not
    // inspect as one that has exited.
    let Some(identity) = owner.windows_process_identity else {
        return match observe(pid) {
            Ok(None) => OwnerAtClose::Ended,
            Ok(Some(_)) => unverified(format!(
                "The recorded owner PID {pid} is live, but its process identity was not recorded"
            )),
            Err(error) => unverified(format!("{error:#}")),
        };
    };
    // A recorded Windows identity is judged on the process held open: attestation reads an
    // identity without its creation time or image as another creation, and the owner can
    // end, and its PID be reused, after the attestation.
    match super::open_recorded_incarnation(pid, &identity) {
        Ok(Some(process)) => OwnerAtClose::Live {
            pid,
            identity,
            process,
        },
        Ok(None) => OwnerAtClose::Ended,
        Err(error) => unverified(format!("{error:#}")),
    }
}

// The console root runs the wrapper, and the wrapper records itself as the owner before
// it asks to spawn the provider. Without that record and without a spawn attempt in the
// launch receipt, the root has not run its command. Only a missing owner record is absent:
// a linked, dangling or otherwise unreadable one may have been written by the root. A
// receipt that cannot be read proves nothing.
pub(in crate::native) fn windows_console_root_never_ran(directory: &Path) -> bool {
    session::owner::absent(&Reader::open_unchecked(directory))
        && match launch::read(&Reader::open_unchecked(directory)) {
            Ok(None) => true,
            Ok(Some(record)) => record.phase == launch::Phase::Pending,
            Err(_) => false,
        }
}

/// The handle a console control request reads: the claimed close handle for a close that
/// finds one, the active handle otherwise. A link or another non-regular entry at the close
/// handle's path is refused, not passed over.
pub(in crate::native) fn windows_console_handle_path(
    directory: &Path,
    close_requested: bool,
) -> Result<PathBuf> {
    let reader = Reader::open_unchecked(directory);
    let closing = reader.record(CoreRecord::TerminalClosing);
    Ok(if close_requested && closing.present()? {
        closing.path().to_owned()
    } else {
        reader.record(CoreRecord::Terminal).path().to_owned()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::native::session::owner::damaged_tests::{
        Damaged, owner_path, read_error, write_damaged_owner,
    };
    use crate::native::session::test_support::lifecycle::link_directory;
    use crate::native::terminal::close_authority::{CloseObservation, Production};
    use std::fs;

    fn owner() -> NativeSessionOwner {
        NativeSessionOwner {
            pid: std::process::id(),
            managed_session_id: Some("session-a".to_owned()),
            ..NativeSessionOwner::default()
        }
    }

    // Close ends a never-started root alone only when no owner record is there at all: a
    // linked, dangling or unreadable record may have been written by the root.
    #[test]
    fn only_a_missing_owner_record_lets_the_root_count_as_never_run() {
        let root = tempfile::tempdir().unwrap();
        let directory = root.path().join("session-a");
        fs::create_dir(&directory).unwrap();
        let path = owner_path(&directory);
        assert!(windows_console_root_never_ran(&directory));
        for damaged in [Damaged::Directory, Damaged::NonUtf8, Damaged::Oversized] {
            let _ = fs::remove_dir(&path);
            write_damaged_owner(&directory, &owner(), damaged);
            assert!(!windows_console_root_never_ran(&directory), "{damaged:?}");
        }
        fs::remove_file(&path).unwrap();
        let target = root.path().join("owner-target");
        fs::create_dir(&target).unwrap();
        if !link_directory(&target, &path) {
            eprintln!("skipped: this environment cannot create a directory link");
            return;
        }
        assert!(!windows_console_root_never_ran(&directory), "linked");
        fs::remove_dir(&target).unwrap();
        assert!(!windows_console_root_never_ran(&directory), "dangling");
    }

    // A close whose console root has ended counts only an owner record bound to the session,
    // and reaches the console only through an owner whose live incarnation is verified.
    #[test]
    fn an_owner_at_close_is_live_only_when_bound_and_verified() {
        use crate::native::session::Store;
        use crate::native::terminal::windows::query_process_identity;
        let root = tempfile::tempdir().unwrap();
        let directory = root.path().join("session-a");
        fs::create_dir(&directory).unwrap();
        let store = Store::open_unchecked(&directory);
        let ended = |case: &str| {
            assert!(
                matches!(owner_at_close(&directory), OwnerAtClose::Ended),
                "{case}"
            )
        };
        ended("no record");

        let pid = std::process::id();
        let identity = query_process_identity(pid).unwrap();
        let bound = NativeSessionOwner {
            windows_process_identity: Some(identity.clone()),
            ..owner()
        };
        for session in [None, Some("session-b")] {
            store
                .write_owner(&NativeSessionOwner {
                    managed_session_id: session.map(str::to_owned),
                    ..bound.clone()
                })
                .unwrap();
            ended(&format!("bound to {session:?}"));
        }
        store.write_owner(&bound).unwrap();
        let OwnerAtClose::Live {
            pid: live,
            identity: verified,
            ..
        } = owner_at_close(&directory)
        else {
            panic!("the verified live owner was not found");
        };
        assert_eq!((live, verified), (pid, identity.clone()));

        let mut reused = identity.clone();
        reused.creation_time += 1;
        store
            .write_owner(&NativeSessionOwner {
                windows_process_identity: Some(reused),
                ..bound.clone()
            })
            .unwrap();
        ended("reused PID");
        // Held by `child`, so that its PID names no other process after it has ended. Created
        // suspended, so that it starts nothing before it is ended.
        use std::os::windows::process::CommandExt;
        let mut child = std::process::Command::new("cmd.exe")
            .args(["/d", "/c", "exit 0"])
            .creation_flags(windows_sys::Win32::System::Threading::CREATE_SUSPENDED)
            .spawn()
            .unwrap();
        // The child is ended before the query's result is unwrapped, so that a failed query
        // leaves no suspended process behind.
        let queried = query_process_identity(child.id());
        child.kill().unwrap();
        child.wait().unwrap();
        let exited = NativeSessionOwner {
            pid: child.id(),
            windows_process_identity: Some(queried.unwrap()),
            ..owner()
        };
        store.write_owner(&exited).unwrap();
        ended("exited");
        // No process has the PID: the owner has ended, whatever the record holds.
        let mut incomplete = exited.clone();
        incomplete
            .windows_process_identity
            .as_mut()
            .unwrap()
            .creation_time = 0;
        store.write_owner(&incomplete).unwrap();
        ended("exited, recorded without its creation time");

        let mut incomplete = identity.clone();
        incomplete.creation_time = 0;
        for (record, expected) in [
            (
                NativeSessionOwner {
                    windows_process_identity: None,
                    ..bound.clone()
                },
                format!(
                    "The recorded owner PID {pid} is live, but its process identity was not recorded"
                ),
            ),
            (
                NativeSessionOwner {
                    terminal_tty: Some("/dev/ttys001".into()),
                    ..bound.clone()
                },
                "owner record contains fields for another platform".to_owned(),
            ),
            // Attestation reads it as another creation; it proves nothing about the process.
            (
                NativeSessionOwner {
                    windows_process_identity: Some(incomplete),
                    ..bound.clone()
                },
                format!("the recorded process identity of PID {pid} is incomplete"),
            ),
        ] {
            store.write_owner(&record).unwrap();
            let OwnerAtClose::Unverified {
                pid: unverified,
                reason,
            } = owner_at_close(&directory)
            else {
                panic!("{expected}: the owner was not left unverified");
            };
            assert_eq!((unverified, reason), (pid, expected));
        }

        // A record that cannot be read or decoded may name a live owner.
        let path = owner_path(&directory);
        for damaged in [Damaged::Directory, Damaged::NonUtf8, Damaged::Oversized] {
            write_damaged_owner(&directory, &bound, damaged);
            let OwnerAtClose::Unread(reason) = owner_at_close(&directory) else {
                panic!("{damaged:?}: the record was not reported unread");
            };
            assert_eq!(reason, read_error(&path, damaged), "{damaged:?}");
            let _ = fs::remove_dir(&path);
        }
        fs::write(&path, b"{").unwrap();
        let OwnerAtClose::Unread(reason) = owner_at_close(&directory) else {
            panic!("a malformed record was not reported unread");
        };
        assert!(
            reason.starts_with(&format!("invalid JSON in {}: ", path.display())),
            "{reason}"
        );
    }

    // A record with just a PID names an owner that has ended only when the Windows process
    // observer confirms that no process has the PID. One it could not inspect is unverified,
    // although the liveness check reads it as exited.
    #[test]
    fn a_pid_only_owner_has_ended_only_on_confirmed_absence() {
        use crate::native::session::Store;
        use crate::native::terminal::windows::query_process_identity;
        let root = tempfile::tempdir().unwrap();
        let directory = root.path().join("session-a");
        fs::create_dir(&directory).unwrap();
        // Held by `child`, so that its PID names no other process after it has exited.
        let mut child = std::process::Command::new("cmd.exe")
            .args(["/d", "/c", "exit 0"])
            .spawn()
            .unwrap();
        let pid = child.id();
        child.wait().unwrap();
        Store::open_unchecked(&directory)
            .write_owner(&NativeSessionOwner { pid, ..owner() })
            .unwrap();
        let observed = |observation: Result<Option<super::super::WindowsProcessIdentity>>| {
            owner_at_close_with(&directory, move |seen| {
                assert_eq!(seen, pid);
                observation
            })
        };

        assert!(matches!(observed(Ok(None)), OwnerAtClose::Ended));
        let OwnerAtClose::Unverified { reason, .. } =
            observed(Err(anyhow::anyhow!("the process could not be inspected")))
        else {
            panic!("an owner that could not be inspected was not left unverified");
        };
        assert_eq!(reason, "the process could not be inspected");
        let live = query_process_identity(std::process::id()).unwrap();
        let OwnerAtClose::Unverified { reason, .. } = observed(Ok(Some(live))) else {
            panic!("a live owner without its identity was not left unverified");
        };
        assert_eq!(
            reason,
            format!(
                "The recorded owner PID {pid} is live, but its process identity was not recorded"
            )
        );
        // The installed observer confirms that the ended process is gone.
        assert!(matches!(owner_at_close(&directory), OwnerAtClose::Ended));
    }

    // The surface-ownership probe and the close authority's presence check read the owner
    // under the one read policy.
    #[test]
    fn owner_readers_refuse_records_the_read_policy_refuses() {
        let session: crate::native::terminal::TerminalSession =
            serde_json::from_value(serde_json::json!({"terminal": "windows-console",
                "session_id": "1", "managed_session_id": "session-a"}))
            .unwrap();
        for damaged in [Damaged::Directory, Damaged::NonUtf8, Damaged::Oversized] {
            let root = tempfile::tempdir().unwrap();
            let directory = root.path().join("session-a");
            fs::create_dir(&directory).unwrap();
            let path = owner_path(&directory);
            write_damaged_owner(&directory, &owner(), damaged);
            let expected = read_error(&path, damaged);
            assert_eq!(
                format!(
                    "{:#}",
                    verified_windows_native_owner(&directory, "session-a").unwrap_err()
                ),
                expected,
                "{damaged:?}"
            );
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
            assert_eq!(
                format!(
                    "{:#}",
                    Production::new(&directory, "session-a", &session, deadline)
                        .owner_present()
                        .unwrap_err()
                ),
                expected,
                "{damaged:?}"
            );
        }
    }
}
