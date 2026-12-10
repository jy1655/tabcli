//! An explicit close of a managed Windows console through the public command (#460). Each
//! console here is a console of its own created without a window (`CREATE_NO_WINDOW`), so no
//! test shows a window or starts a terminal application. A `cmd.exe` attached to it stands in
//! for the wrapper that owns the session, and the `ping.exe` it starts in the same console for
//! the provider. The tab form adds the record of a Windows Terminal tab host that has stalled
//! outside the console. No provider, terminal or real state root is touched.
#![cfg(windows)]
mod support;

use serde_json::{Value, json};
use std::{
    fs,
    os::windows::{
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
        process::CommandExt,
    },
    path::PathBuf,
    process::{Child, Command, Output, Stdio},
    time::{Duration, Instant},
};
use windows_sys::Win32::{
    Foundation::{FILETIME, HANDLE, INVALID_HANDLE_VALUE, WAIT_OBJECT_0},
    System::{
        Diagnostics::ToolHelp::{
            CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
            TH32CS_SNAPPROCESS,
        },
        Threading::{
            CREATE_NO_WINDOW, CREATE_SUSPENDED, GetExitCodeProcess, GetProcessTimes, OpenProcess,
            PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE, PROCESS_TERMINATE,
            QueryFullProcessImageNameW, TerminateProcess, WaitForSingleObject,
        },
    },
};

const SESSION: &str = "session-console";
// Long enough for any close to finish, short enough that nothing outlives a failed test for long.
const PING: &str = "ping -n 120 127.0.0.1 >nul";

struct Fixture {
    root: tempfile::TempDir,
    directory: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let directory = root.path().join(SESSION);
        fs::create_dir_all(directory.join("events")).unwrap();
        support::write(
            &directory.join("manifest.json"),
            &support::manifest(
                SESSION,
                "codex",
                "codex".as_ref(),
                "0.0.0",
                &root.path().canonicalize().unwrap(),
                "console owner close fixture",
            ),
        );
        support::write(
            &directory.join("status.json"),
            &support::status("ready", 2, None),
        );
        Self { root, directory }
    }

    fn write(&self, name: &str, value: Value) {
        support::write(&self.directory.join(name), &value);
    }

    // The console root, as the launch records it.
    fn bind_root(&self, root: &Process) {
        self.bind_root_identity(root.pid, root.identity());
    }

    fn bind_root_identity(&self, pid: u32, identity: Value) {
        self.write(
            "terminal.json",
            json!({
                "terminal": "windows-console",
                "session_id": pid.to_string(),
                "managed_session_id": SESSION,
                "windows_process_identity": identity,
            }),
        );
    }

    // The wrapper, as it records itself before it starts the provider.
    fn bind_owner(&self, owner: &Process) {
        self.write(
            "native-session.json",
            json!({
                "pid": owner.pid,
                "managed_session_id": SESSION,
                "windows_process_identity": owner.identity(),
            }),
        );
    }

    // The tab host, as it records itself in the session directory.
    fn bind_tab_host(&self, host: &Process) {
        self.write(
            "console-host-process.json",
            json!({ "schema": 1, "pid": host.pid, "identity": host.identity() }),
        );
    }

    fn close(&self) -> Value {
        let output: Output = Command::new(env!("CARGO_BIN_EXE_tabcli"))
            .args(["close-session", SESSION, "--explicit", "--json"])
            .env("AGENT_BRIDGE_NATIVE_STATE_DIR", self.root.path())
            .env_remove("AGENT_BRIDGE_NATIVE_SESSION_ID")
            .stdin(Stdio::null())
            .output()
            .unwrap();
        support::success(output)
    }

    fn state(&self) -> Value {
        let status: Value =
            serde_json::from_slice(&fs::read(self.directory.join("status.json")).unwrap()).unwrap();
        status["state"].clone()
    }
}

/// A process held open by this test, so that its PID names it until the test drops it, and
/// ended then if it still runs.
struct Process {
    pid: u32,
    handle: OwnedHandle,
}

impl Process {
    /// A process this test created, held by the handle from its creation.
    fn of(child: Child) -> Self {
        Self {
            pid: child.id(),
            handle: OwnedHandle::from(child),
        }
    }

    /// The process with `pid` if it is a child of `parent`. `cmd.exe` creates `ping.exe`, so
    /// this test has no handle from its creation and opens it by its PID. By then Windows can
    /// have given that PID to another process, and a process started by an earlier holder of
    /// the parent's PID names the same parent. The handle is kept only for a process created
    /// no earlier than `parent`, which this test holds, that names `parent` while the handle
    /// holds its PID: a child of `parent`. Any other handle is closed without ending anything.
    fn child_of(parent: &Process, pid: u32) -> Option<Self> {
        let handle = unsafe {
            // allow-end-by-pid: cmd.exe creates ping.exe; only the held shell's child is kept.
            OpenProcess(
                PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE | PROCESS_TERMINATE,
                0,
                pid,
            )
        };
        if handle.is_null() {
            return None;
        }
        let handle = unsafe { OwnedHandle::from_raw_handle(handle) };
        let child = creation_time(handle.as_raw_handle()) >= creation_time(parent.raw())
            && processes()
                .iter()
                .any(|(listed, of, _)| *listed == pid && *of == parent.pid);
        if child {
            Some(Self { pid, handle })
        } else {
            None
        }
    }

    fn raw(&self) -> HANDLE {
        self.handle.as_raw_handle()
    }

    fn identity(&self) -> Value {
        let mut path = vec![0u16; 32768];
        let mut length = path.len() as u32;
        assert_ne!(
            unsafe { QueryFullProcessImageNameW(self.raw(), 0, path.as_mut_ptr(), &mut length) },
            0
        );
        json!({
            "creation_time": creation_time(self.raw()),
            "executable_path": String::from_utf16(&path[..length as usize]).unwrap(),
        })
    }

    /// The exit code once the process has ended, or None if it still runs after `wait`.
    fn exit_code_within(&self, wait: Duration) -> Option<u32> {
        if unsafe { WaitForSingleObject(self.raw(), wait.as_millis() as u32) } != WAIT_OBJECT_0 {
            return None;
        }
        let mut code = 0;
        assert_ne!(unsafe { GetExitCodeProcess(self.raw(), &mut code) }, 0);
        Some(code)
    }

    fn end(&self) {
        unsafe { TerminateProcess(self.raw(), 1) };
        self.exit_code_within(Duration::from_secs(10));
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        self.end();
    }
}

/// A console without a window, held by a `cmd.exe` that has started `ping.exe` in it.
fn console() -> (Process, Process) {
    let shell = Process::of(
        Command::new(std::env::var_os("ComSpec").unwrap())
            .args(["/d", "/c", PING])
            .creation_flags(CREATE_NO_WINDOW)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let ping = processes()
            .into_iter()
            .filter(|(_, parent, image)| {
                *parent == shell.pid && image.eq_ignore_ascii_case("ping.exe")
            })
            .find_map(|(pid, _, _)| Process::child_of(&shell, pid));
        if let Some(ping) = ping {
            return (shell, ping);
        }
        assert!(Instant::now() < deadline, "cmd.exe started no ping.exe");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// When the process was created, in the units of `FILETIME`.
fn creation_time(process: HANDLE) -> u64 {
    let mut creation = FILETIME::default();
    let mut other = [FILETIME::default(); 3];
    let [exit, kernel, user] = &mut other;
    assert_ne!(
        unsafe { GetProcessTimes(process, &mut creation, exit, kernel, user) },
        0
    );
    (u64::from(creation.dwHighDateTime) << 32) | u64::from(creation.dwLowDateTime)
}

/// Every process Windows lists now: its PID, the PID it names as its parent, and its image name.
fn processes() -> Vec<(u32, u32, String)> {
    let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
    assert_ne!(snapshot, INVALID_HANDLE_VALUE);
    let snapshot = unsafe { OwnedHandle::from_raw_handle(snapshot) };
    let mut entry = PROCESSENTRY32W {
        dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
        ..Default::default()
    };
    let mut listed = Vec::new();
    let mut more = unsafe { Process32FirstW(snapshot.as_raw_handle(), &mut entry) } != 0;
    while more {
        let length = entry
            .szExeFile
            .iter()
            .position(|unit| *unit == 0)
            .unwrap_or(entry.szExeFile.len());
        listed.push((
            entry.th32ProcessID,
            entry.th32ParentProcessID,
            String::from_utf16_lossy(&entry.szExeFile[..length]),
        ));
        more = unsafe { Process32NextW(snapshot.as_raw_handle(), &mut entry) } != 0;
    }
    listed
}

// A process that does not end on its own and is in no console of the session.
fn suspended() -> Process {
    Process::of(
        Command::new(std::env::var_os("ComSpec").unwrap())
            .args(["/d", "/c", "exit 0"])
            .creation_flags(CREATE_SUSPENDED)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    )
}

// The fixture keeps a process it opened by PID only if it is the given parent's child, and
// closes the handle to any other process without ending it.
#[test]
fn a_process_opened_by_pid_is_kept_only_as_its_parents_child() {
    let parent = suspended();
    let other = suspended();
    assert!(Process::child_of(&parent, other.pid).is_none());
    assert_eq!(
        other.exit_code_within(Duration::ZERO),
        None,
        "a process that is not the parent's child was ended"
    );
}

// The root has ended while the wrapper that it started still runs in the console with its
// provider: it exited, or its PID now names a process created at another time. The close
// reaches the console through the wrapper, ends both and then the tab host the session
// recorded, and the session is closed; the console window and the tab give the same result.
// The process that has the root's PID is another process, and is left running.
#[test]
fn a_live_owner_whose_root_has_ended_is_closed_through_its_console() {
    for (reused, in_tab) in [(false, false), (false, true), (true, false), (true, true)] {
        let case = format!("reused {reused}, in tab {in_tab}");
        let fixture = Fixture::new();
        // Held open, so that its PID stays its own after it has ended.
        let root = suspended();
        if reused {
            // The recorded root was created at another time than the process with its PID.
            let mut identity = root.identity();
            identity["creation_time"] = json!(identity["creation_time"].as_u64().unwrap() - 1);
            fixture.bind_root_identity(root.pid, identity);
        } else {
            fixture.bind_root(&root);
            root.end();
        }
        let (owner, provider) = console();
        fixture.bind_owner(&owner);
        let host = in_tab.then(|| {
            let host = suspended();
            fixture.bind_tab_host(&host);
            host
        });

        let closed = fixture.close();

        assert_eq!(closed["closed"], true, "{case}: {closed}");
        let wait = Duration::from_secs(10);
        assert_eq!(
            provider.exit_code_within(wait),
            Some(1),
            "{case}: the provider still runs"
        );
        assert_eq!(
            owner.exit_code_within(wait),
            Some(1),
            "{case}: the owner still runs"
        );
        if let Some(host) = &host {
            // Without a failure code, so that Windows Terminal closes the tab.
            assert_eq!(host.exit_code_within(wait), Some(0), "{case}");
        }
        if reused {
            assert_eq!(
                root.exit_code_within(Duration::ZERO),
                None,
                "{case}: the process with the root's PID was ended"
            );
        }
        assert_eq!(fixture.state(), "closed", "{case}");
    }
}

// The same close while the root runs: it reaches the console through the root and ends the
// owner and then the root.
#[test]
fn a_live_owner_and_its_root_are_closed_through_the_roots_console() {
    let fixture = Fixture::new();
    let (root, owner) = console();
    fixture.bind_root(&root);
    fixture.bind_owner(&owner);

    let closed = fixture.close();

    assert_eq!(closed["closed"], true, "{closed}");
    let wait = Duration::from_secs(10);
    assert_eq!(
        owner.exit_code_within(wait),
        Some(1),
        "the owner still runs"
    );
    assert_eq!(root.exit_code_within(wait), Some(1), "the root still runs");
    assert_eq!(fixture.state(), "closed");
}
