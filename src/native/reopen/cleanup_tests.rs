//! The cleanup after a refused reopen and the explicit close, through their production calls, of
//! a session whose live attested owner is a process of this test and whose Herdr terminal the
//! core proves absent. Only an explicit close ends that owner, on every OS.
//!
//! The owner is this test binary run as `owner_probe`, which registers itself as the session's
//! owner and stays live until its input ends. On macOS and Linux it runs as the foreground job
//! of an interactive shell that leads a private PTY, as a wrapper runs in its terminal; on
//! Windows the test holds it by handle.
use super::{
    ReopenGate, close_surface_after_reopen_verification_failure, reopen_refusal,
    reopen_refusal_gate,
};
use crate::native::close::close_session_surface;
use crate::native::process_identity::{Attested, ProcessObservation};
use crate::native::session::owner::attest_owner;
use crate::native::session::{CoreRecord, SessionState, Store, update_status};
use crate::native::terminal::close_authority::CloseCause;
use crate::native::terminal::ownership::NativeSessionOwner;
use crate::native::terminal::scripted_herdr_core::ScriptedHerdrCore;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const SESSION: &str = "session-cleanupowner";
const PROBE_OUT: &str = "TABCLI_TEST_CLEANUP_OWNER_OUT";
const PROBE_TEST: &str = "native::reopen::cleanup_tests::owner_probe";

#[test]
fn owner_probe() {
    let Some(out) = std::env::var_os(PROBE_OUT) else {
        return;
    };
    let answer = crate::native::terminal::ownership::current_native_session_owner(SESSION)
        .map_err(|error| format!("{error:#}"));
    let out = PathBuf::from(out);
    let partial = out.with_extension("partial");
    std::fs::write(&partial, serde_json::to_vec(&answer).unwrap()).unwrap();
    std::fs::rename(&partial, &out).unwrap();
    let _ = std::io::stdin().read(&mut [0]);
}

/// A process this test started: the shell on macOS and Linux with the PTY it leads, the probe
/// itself on Windows. Dropping it ends the probe through its input, a hangup of the PTY on macOS
/// and Linux, and waits for the process, ending it itself after 30 seconds.
struct Probe {
    child: Child,
    #[cfg(unix)]
    master: Option<std::os::fd::OwnedFd>,
}

impl Drop for Probe {
    fn drop(&mut self) {
        #[cfg(unix)]
        drop(self.master.take());
        #[cfg(windows)]
        drop(self.child.stdin.take());
        let waited = Instant::now();
        while matches!(self.child.try_wait(), Ok(None)) {
            if waited.elapsed() > Duration::from_secs(30) {
                let _ = self.child.kill();
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let _ = self.child.wait();
    }
}

/// The probe as a session's owner: the record it registered and its process.
struct Owner {
    record: NativeSessionOwner,
    _probe: Probe,
    _out: tempfile::TempDir,
}

impl Owner {
    fn start() -> Self {
        let out = tempfile::tempdir().unwrap();
        let answer = out.path().join("owner.json");
        let executable = std::env::current_exe().unwrap();
        #[cfg(unix)]
        let mut probe = {
            use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
            use std::os::unix::process::CommandExt;
            let (mut master, mut slave) = (-1, -1);
            assert_eq!(
                unsafe {
                    libc::openpty(
                        &mut master,
                        &mut slave,
                        std::ptr::null_mut(),
                        std::ptr::null_mut(),
                        std::ptr::null_mut(),
                    )
                },
                0,
                "{}",
                std::io::Error::last_os_error()
            );
            let master = unsafe { OwnedFd::from_raw_fd(master) };
            let slave = unsafe { OwnedFd::from_raw_fd(slave) };
            // Only this test holds the master, so that dropping it hangs up the PTY.
            for fd in [master.as_raw_fd(), slave.as_raw_fd()] {
                assert_ne!(
                    unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) },
                    -1,
                    "{}",
                    std::io::Error::last_os_error()
                );
            }
            let mut shell = Command::new("/bin/bash");
            shell
                .args([
                    "--noprofile",
                    "--norc",
                    "-i",
                    "-c",
                    "\"$TABCLI_TEST_PROBE\" --exact \"$TABCLI_TEST_PROBE_NAME\" --test-threads=1; exit 0",
                ])
                .env("TABCLI_TEST_PROBE", &executable)
                .env("TABCLI_TEST_PROBE_NAME", PROBE_TEST)
                .env(PROBE_OUT, &answer)
                .stdin(Stdio::from(slave.try_clone().unwrap()))
                .stdout(Stdio::from(slave.try_clone().unwrap()))
                .stderr(Stdio::from(slave.try_clone().unwrap()));
            let fd = slave.as_raw_fd();
            unsafe {
                shell.pre_exec(move || {
                    if libc::setsid() < 0 || libc::ioctl(fd, libc::TIOCSCTTY as _, 0) < 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
            Probe {
                child: shell.spawn().unwrap(),
                master: Some(master),
            }
        };
        #[cfg(windows)]
        let mut probe = Probe {
            child: Command::new(&executable)
                .args(["--exact", PROBE_TEST, "--test-threads=1"])
                .env(PROBE_OUT, &answer)
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap(),
        };
        let waited = Instant::now();
        while !answer.exists() {
            if let Some(status) = probe.child.try_wait().unwrap() {
                panic!("the owner probe ended before it registered: {status}");
            }
            assert!(
                waited.elapsed() < Duration::from_secs(60),
                "the owner probe registered nothing"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        let registered: Result<NativeSessionOwner, String> =
            serde_json::from_slice(&std::fs::read(&answer).unwrap()).unwrap();
        let record = registered.unwrap_or_else(|error| panic!("owner registration: {error}"));
        Self {
            record,
            _probe: probe,
            _out: out,
        }
    }

    fn live(&self) -> bool {
        match attest_owner(&self.record).process {
            ProcessObservation::Live(Attested::Incarnation) => true,
            ProcessObservation::Gone(_) => false,
            other => panic!("the owner probe cannot be judged: {other:?}"),
        }
    }
}

/// A ready session owned by a live probe, whose Herdr terminal the scripted core no longer holds,
/// or holds `finished`. Its Owner record is the one the probe registered, passed through `record`.
struct Session {
    _root: tempfile::TempDir,
    directory: PathBuf,
    owner: Owner,
    handle: Vec<u8>,
    _core: ScriptedHerdrCore,
}

impl Session {
    fn new() -> Self {
        Self::with(None, |registered| registered)
    }

    fn with(
        terminal: Option<&str>,
        record: impl FnOnce(NativeSessionOwner) -> NativeSessionOwner,
    ) -> Self {
        let owner = Owner::start();
        assert!(owner.live());
        let root = tempfile::tempdir().unwrap();
        let directory = root.path().join(SESSION);
        std::fs::create_dir(&directory).unwrap();
        update_status(&directory, SessionState::Ready, None, None).unwrap();
        let store = Store::open_unchecked(&directory);
        store.write_owner(&record(owner.record.clone())).unwrap();
        let core = ScriptedHerdrCore::start();
        let surface = core.hold_launch(
            &directory,
            terminal.unwrap_or("live"),
            serde_json::json!({}),
        );
        if terminal.is_none() {
            core.remove_launch();
        }
        store.write_terminal(&surface).unwrap();
        let handle = store.record(CoreRecord::Terminal).bytes().unwrap().unwrap();
        Self {
            _root: root,
            directory,
            owner,
            handle,
            _core: core,
        }
    }

    fn store(&self) -> Store {
        Store::open_unchecked(&self.directory)
    }

    fn directory(&self) -> &Path {
        &self.directory
    }

    /// The refused close left the session as it was: ready, its handle, no closed record.
    fn assert_kept(&self, label: &str) {
        let store = self.store();
        assert!(self.owner.live(), "{label}");
        assert_eq!(
            store.status().unwrap().state,
            SessionState::Ready,
            "{label}"
        );
        assert_eq!(
            store.record(CoreRecord::Terminal).bytes().unwrap(),
            Some(self.handle.clone()),
            "{label}"
        );
        assert!(
            !store.record(CoreRecord::Closed).present().unwrap(),
            "{label}"
        );
    }

    /// The explicit close ended the owner and closed the session with the teardown's reason.
    fn assert_ended(&self) {
        let store = self.store();
        assert!(!self.owner.live());
        assert_eq!(store.status().unwrap().state, SessionState::Closed);
        #[cfg(unix)]
        let reason = "the surface was proven absent while its owner was live; the owner was ended"
            .to_owned();
        #[cfg(windows)]
        let reason = format!(
            "Herdr terminal absent; TAB ended no provider process directly: the provider process record is missing; recorded wrapper PID {} was ended by TAB",
            self.owner.record.pid
        );
        assert_eq!(
            store.closed_if_present().unwrap().unwrap().error,
            Some(reason)
        );
    }

    fn report(&self, label: &str, result: &Result<(), String>) {
        let store = self.store();
        println!(
            "{label}: {result:?}\n{label}: owner live {}; status {:?}; handle kept {}; closed reason {:?}",
            self.owner.live(),
            store.status().unwrap().state,
            store.record(CoreRecord::Terminal).bytes().unwrap() == Some(self.handle.clone()),
            store
                .closed_if_present()
                .unwrap()
                .map(|closed| closed.error),
        );
    }

    fn cleanup(&self, label: &str) -> String {
        let error = close_surface_after_reopen_verification_failure(
            self.directory(),
            SESSION,
            reopen_refusal(ReopenGate::ReopenConflict, "a live holder remains".into()),
            deadline(),
        );
        let text = format!("{error:#}");
        self.report(label, &Err(text.clone()));
        assert_eq!(
            reopen_refusal_gate(&error),
            Some(ReopenGate::ReopenConflict)
        );
        text
    }

    fn explicit(&self, label: &str) -> Result<(), String> {
        let result = close_session_surface(
            self.directory(),
            SESSION,
            None,
            CloseCause::Explicit,
            deadline(),
        )
        .map_err(|error| format!("{error:#}"));
        self.report(label, &result);
        result
    }
}

fn refused_cleanup(close_error: &str) -> String {
    format!(
        "the reopened session {SESSION} could not be closed and may still hold the conversation: {close_error}: reopen refused (reopen-conflict): a live holder remains"
    )
}

fn deadline() -> Instant {
    Instant::now() + Duration::from_secs(60)
}

// The cleanup after a refused reopen keeps the ownership proof's error and the handle, and the
// owner runs on. An explicit close of the same session then ends the owner.
#[test]
fn a_cleanup_after_a_refused_reopen_keeps_a_live_owner_whose_herdr_terminal_is_absent() {
    let session = Session::new();
    assert_eq!(
        session.cleanup("cleanup"),
        refused_cleanup("Herdr terminal t7 no longer exists")
    );
    session.assert_kept("cleanup");
    session.explicit("explicit after the cleanup").unwrap();
    session.assert_ended();
}

// An explicit close of such a session ends the owner and settles the session.
#[test]
fn an_explicit_close_ends_a_live_owner_whose_herdr_terminal_is_absent() {
    let session = Session::new();
    session.explicit("explicit").unwrap();
    session.assert_ended();
}

// An Owner record without its control identity (TTY and process groups) attests live, but the
// owner teardown's full proof refuses it once the terminal is proven absent. The cleanup keeps
// that refusal, as an explicit close does; it is not the live attested owner of the rule.
#[cfg(any(target_os = "macos", target_os = "linux"))]
#[test]
fn a_cleanup_keeps_the_full_proofs_refusal_of_an_owner_without_its_control_record() {
    let session = Session::with(None, |registered| NativeSessionOwner {
        terminal_tty: None,
        terminal_tty_device: None,
        process_group: None,
        terminal_process_group: None,
        terminal_shell: None,
        ..registered
    });
    let refusal = "native-session owner birth, TTY, or foreground identity changed";
    assert_eq!(session.cleanup("cleanup"), refused_cleanup(refusal));
    session.assert_kept("cleanup");
    assert_eq!(session.explicit("explicit").unwrap_err(), refusal);
    session.assert_kept("explicit");
}

// A finished Herdr terminal is not an absent one: an explicit close keeps its live owner and the
// ownership proof's error.
#[test]
fn an_explicit_close_keeps_a_live_owner_whose_herdr_terminal_has_finished() {
    let session = Session::with(Some("finished"), |registered| registered);
    assert_eq!(
        session.explicit("explicit").unwrap_err(),
        "Herdr terminal t7 has finished"
    );
    session.assert_kept("explicit");
}
