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

/// The probe as a session's owner: the process, the record it registered, and on macOS and Linux
/// the PTY it runs on.
struct Owner {
    record: NativeSessionOwner,
    // The shell on macOS and Linux, the probe itself on Windows.
    child: Child,
    #[cfg(unix)]
    master: Option<std::os::fd::OwnedFd>,
    _out: tempfile::TempDir,
}

impl Owner {
    fn start() -> Self {
        let out = tempfile::tempdir().unwrap();
        let answer = out.path().join("owner.json");
        let executable = std::env::current_exe().unwrap();
        #[cfg(unix)]
        let (child, master) = {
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
            // Only this test holds the master, so that dropping it hangs up the PTY.
            for fd in [master, slave] {
                assert_ne!(
                    unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) },
                    -1,
                    "{}",
                    std::io::Error::last_os_error()
                );
            }
            let master = unsafe { OwnedFd::from_raw_fd(master) };
            let slave = unsafe { OwnedFd::from_raw_fd(slave) };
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
            (shell.spawn().unwrap(), Some(master))
        };
        #[cfg(windows)]
        let child = Command::new(&executable)
            .args(["--exact", PROBE_TEST, "--test-threads=1"])
            .env(PROBE_OUT, &answer)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let waited = Instant::now();
        while !answer.exists() {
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
            child,
            #[cfg(unix)]
            master,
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

impl Drop for Owner {
    // Ends the probe through its input, a hangup of its PTY on macOS and Linux, and waits for
    // the process the test started, ending that process itself after 30 seconds.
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

/// A ready session owned by a live probe, whose Herdr terminal the scripted core no longer holds.
struct Session {
    _root: tempfile::TempDir,
    directory: PathBuf,
    owner: Owner,
    handle: Vec<u8>,
    _core: ScriptedHerdrCore,
}

impl Session {
    fn new() -> Self {
        let owner = Owner::start();
        assert!(owner.live());
        let root = tempfile::tempdir().unwrap();
        let directory = root.path().join(SESSION);
        std::fs::create_dir(&directory).unwrap();
        update_status(&directory, SessionState::Ready, None, None).unwrap();
        let store = Store::open_unchecked(&directory);
        store.write_owner(&owner.record).unwrap();
        let core = ScriptedHerdrCore::start();
        let surface = core.hold_launch(&directory, "live", serde_json::json!({}));
        core.remove_launch();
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
}

fn deadline() -> Instant {
    Instant::now() + Duration::from_secs(60)
}

// The cleanup after a refused reopen keeps the ownership proof's error and the handle, and the
// owner runs on.
#[test]
fn a_cleanup_after_a_refused_reopen_keeps_a_live_owner_whose_herdr_terminal_is_absent() {
    let session = Session::new();
    let error = close_surface_after_reopen_verification_failure(
        session.directory(),
        SESSION,
        reopen_refusal(ReopenGate::ReopenConflict, "a live holder remains".into()),
        deadline(),
    );
    let text = format!("{error:#}");
    let store = session.store();
    println!(
        "cleanup: {text}\ncleanup: owner live {}; status {:?}; handle kept {}; closed record {}",
        session.owner.live(),
        store.status().unwrap().state,
        store.record(CoreRecord::Terminal).bytes().unwrap() == Some(session.handle.clone()),
        store.record(CoreRecord::Closed).present().unwrap(),
    );
    assert_eq!(
        reopen_refusal_gate(&error),
        Some(ReopenGate::ReopenConflict)
    );
    assert_eq!(
        text,
        format!(
            "the reopened session {SESSION} could not be closed and may still hold the conversation: Herdr terminal t7 no longer exists: reopen refused (reopen-conflict): a live holder remains"
        )
    );
    assert!(session.owner.live());
    assert_eq!(store.status().unwrap().state, SessionState::Ready);
    assert_eq!(
        store.record(CoreRecord::Terminal).bytes().unwrap(),
        Some(session.handle.clone())
    );
    assert!(!store.record(CoreRecord::Closed).present().unwrap());
}

// An explicit close of the same session ends the owner and settles the session.
#[test]
fn an_explicit_close_ends_a_live_owner_whose_herdr_terminal_is_absent() {
    let session = Session::new();
    let result = close_session_surface(
        session.directory(),
        SESSION,
        None,
        CloseCause::Explicit,
        deadline(),
    );
    let store = session.store();
    let closed = store.closed_if_present().unwrap();
    println!(
        "explicit: {:?}\nexplicit: owner live {}; status {:?}; closed reason {:?}",
        result.as_ref().map_err(|error| format!("{error:#}")),
        session.owner.live(),
        store.status().unwrap().state,
        closed.as_ref().map(|closed| closed.error.clone()),
    );
    result.unwrap();
    assert!(!session.owner.live());
    assert_eq!(store.status().unwrap().state, SessionState::Closed);
    #[cfg(unix)]
    let reason =
        "the surface was proven absent while its owner was live; the owner was ended".to_owned();
    #[cfg(windows)]
    let reason = format!(
        "Herdr terminal absent; TAB ended no provider process directly: the provider process record is missing; recorded wrapper PID {} was ended by TAB",
        session.owner.record.pid
    );
    assert_eq!(closed.unwrap().error, Some(reason));
}
