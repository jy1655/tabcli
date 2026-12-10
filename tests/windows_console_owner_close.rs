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
    ffi::OsString,
    fs,
    os::windows::{
        ffi::OsStrExt,
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
        process::CommandExt,
    },
    path::{Path, PathBuf},
    process::{Child, Command, Output, Stdio},
    time::{Duration, Instant},
};
use windows_sys::Win32::{
    Foundation::{
        FILETIME, HANDLE, HANDLE_FLAG_INHERIT, INVALID_HANDLE_VALUE, SetHandleInformation, TRUE,
        WAIT_OBJECT_0,
    },
    System::{
        Diagnostics::ToolHelp::{
            CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
            TH32CS_SNAPPROCESS,
        },
        JobObjects::{
            CreateJobObjectW, IsProcessInJob, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
            JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
            SetInformationJobObject,
        },
        Threading::{
            CREATE_NO_WINDOW, CREATE_SUSPENDED, CreateProcessW, DeleteProcThreadAttributeList,
            EXTENDED_STARTUPINFO_PRESENT, GetExitCodeProcess, GetProcessTimes,
            InitializeProcThreadAttributeList, LPPROC_THREAD_ATTRIBUTE_LIST, OpenProcess,
            PROC_THREAD_ATTRIBUTE_JOB_LIST, PROCESS_INFORMATION, PROCESS_QUERY_LIMITED_INFORMATION,
            PROCESS_SYNCHRONIZE, QueryFullProcessImageNameW, STARTF_USESTDHANDLES, STARTUPINFOEXW,
            TerminateProcess, UpdateProcThreadAttribute, WaitForSingleObject,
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
/// ended then if it still runs and this test may end it.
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

    /// The process with `pid` if it is in `job`, held only to observe it: the handle carries no
    /// right to end it. `cmd.exe` creates `ping.exe`, so this test has no handle from its
    /// creation and opens it by its PID. The handle keeps that PID on the process it names, and
    /// only the shell was put in the job, so a member of the job is the shell's own. The job ends
    /// it.
    fn in_job(job: &OwnedHandle, pid: u32) -> Option<Self> {
        let handle = unsafe {
            OpenProcess(
                PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
                0,
                pid,
            )
        };
        if handle.is_null() {
            return None;
        }
        let handle = unsafe { OwnedHandle::from_raw_handle(handle) };
        let mut member = 0;
        assert_ne!(
            unsafe { IsProcessInJob(handle.as_raw_handle(), job.as_raw_handle(), &mut member) },
            0,
            "{}",
            std::io::Error::last_os_error()
        );
        if member != 0 {
            Some(Self { pid, handle })
        } else {
            None
        }
    }

    fn raw(&self) -> HANDLE {
        self.handle.as_raw_handle()
    }

    fn identity(&self) -> Value {
        let mut creation = FILETIME::default();
        let mut other = [FILETIME::default(); 3];
        let [exit, kernel, user] = &mut other;
        assert_ne!(
            unsafe { GetProcessTimes(self.raw(), &mut creation, exit, kernel, user) },
            0
        );
        let mut path = vec![0u16; 32768];
        let mut length = path.len() as u32;
        assert_ne!(
            unsafe { QueryFullProcessImageNameW(self.raw(), 0, path.as_mut_ptr(), &mut length) },
            0
        );
        json!({
            "creation_time": (u64::from(creation.dwHighDateTime) << 32)
                | u64::from(creation.dwLowDateTime),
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

    /// Ends the process and waits for it, when the handle has the right to end it. A handle that
    /// only observes, or a process that has already ended, has its request refused.
    fn end(&self) {
        if unsafe { TerminateProcess(self.raw(), 1) } != 0 {
            self.exit_code_within(Duration::from_secs(10));
        }
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        self.end();
    }
}

/// A console without a window: the `cmd.exe` that holds it, and the `ping.exe` that it has
/// started in it. Both are in a job of this test's own, which ends what still runs of them when
/// it is dropped.
struct Console {
    job: OwnedHandle,
    shell: Process,
    ping: Process,
}

fn console() -> Console {
    let job = kill_on_close_job();
    let shell = shell_in_job(&job);
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let ping = processes()
            .into_iter()
            .filter(|(_, parent, image)| {
                *parent == shell.pid && image.eq_ignore_ascii_case("ping.exe")
            })
            .find_map(|(pid, _, _)| Process::in_job(&job, pid));
        if let Some(ping) = ping {
            return Console { job, shell, ping };
        }
        assert!(
            Instant::now() < deadline,
            "cmd.exe started no ping.exe in its job"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// A job that ends every process in it when its last handle is closed.
fn kill_on_close_job() -> OwnedHandle {
    let job = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
    assert!(!job.is_null(), "{}", std::io::Error::last_os_error());
    let job = unsafe { OwnedHandle::from_raw_handle(job) };
    let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    assert_ne!(
        unsafe {
            SetInformationJobObject(
                job.as_raw_handle(),
                JobObjectExtendedLimitInformation,
                std::ptr::addr_of!(limits).cast(),
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            )
        },
        0,
        "{}",
        std::io::Error::last_os_error()
    );
    job
}

/// Starts `cmd.exe /d /c PING` as `std::process::Command` would with `CREATE_NO_WINDOW` and null
/// standard handles (a console of its own without a window, the null device inherited as each
/// standard handle), but created in `job` (`PROC_THREAD_ATTRIBUTE_JOB_LIST`, as
/// `src/native/terminal/windows/mod.rs` creates a console root): it is in the job from its
/// creation, and so is every process it starts. The test holds it by its creation handle.
/// It relies on the serial test harness the repository requires: it lets the shell inherit
/// handles outside the lock that `Command` takes around its own spawns, so a spawn running at the
/// same time in this test process could have its inheritable handles inherited by the shell.
fn shell_in_job(job: &OwnedHandle) -> Process {
    let mut shell = PathBuf::from(std::env::var_os("ComSpec").unwrap());
    if shell.parent() == Some(Path::new("")) {
        // A bare name, which `Command` would have searched for: the system's own `cmd.exe`.
        shell = PathBuf::from(std::env::var_os("SystemRoot").unwrap()).join(r"System32\cmd.exe");
    }
    let application = shell
        .as_os_str()
        .encode_wide()
        .chain(Some(0))
        .collect::<Vec<u16>>();
    let mut command_line = OsString::from("\"");
    command_line.push(&shell);
    command_line.push(format!("\" /d /c \"{PING}\""));
    let mut command_line = command_line
        .encode_wide()
        .chain(Some(0))
        .collect::<Vec<u16>>();
    let null = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open("NUL")
        .unwrap();
    assert_ne!(
        unsafe {
            SetHandleInformation(
                null.as_raw_handle(),
                HANDLE_FLAG_INHERIT,
                HANDLE_FLAG_INHERIT,
            )
        },
        0,
        "{}",
        std::io::Error::last_os_error()
    );
    let mut size = 0;
    // The first call only reports the size.
    unsafe { InitializeProcThreadAttributeList(std::ptr::null_mut(), 1, 0, &mut size) };
    let mut buffer = vec![0usize; size.div_ceil(std::mem::size_of::<usize>())];
    let list: LPPROC_THREAD_ATTRIBUTE_LIST = buffer.as_mut_ptr().cast();
    assert_ne!(
        unsafe { InitializeProcThreadAttributeList(list, 1, 0, &mut size) },
        0,
        "{}",
        std::io::Error::last_os_error()
    );
    let jobs = [job.as_raw_handle()];
    let mut startup = STARTUPINFOEXW::default();
    startup.StartupInfo.cb = std::mem::size_of::<STARTUPINFOEXW>() as u32;
    startup.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
    startup.StartupInfo.hStdInput = null.as_raw_handle();
    startup.StartupInfo.hStdOutput = null.as_raw_handle();
    startup.StartupInfo.hStdError = null.as_raw_handle();
    startup.lpAttributeList = list;
    let mut process = PROCESS_INFORMATION::default();
    let created = unsafe {
        UpdateProcThreadAttribute(
            list,
            0,
            PROC_THREAD_ATTRIBUTE_JOB_LIST as usize,
            jobs.as_ptr().cast(),
            std::mem::size_of_val(&jobs),
            std::ptr::null_mut(),
            std::ptr::null(),
        ) != 0
            && CreateProcessW(
                application.as_ptr(),
                command_line.as_mut_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                TRUE,
                CREATE_NO_WINDOW | EXTENDED_STARTUPINFO_PRESENT,
                std::ptr::null(),
                std::ptr::null(),
                &startup.StartupInfo,
                &mut process,
            ) != 0
    };
    let error = std::io::Error::last_os_error();
    unsafe { DeleteProcThreadAttributeList(list) };
    assert!(created, "{error}");
    drop(unsafe { OwnedHandle::from_raw_handle(process.hThread) });
    Process {
        pid: process.dwProcessId,
        handle: unsafe { OwnedHandle::from_raw_handle(process.hProcess) },
    }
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
        let Console {
            job: _job,
            shell: owner,
            ping: provider,
        } = console();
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
    let Console {
        job: _job,
        shell: root,
        ping: owner,
    } = console();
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
