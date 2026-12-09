//! The real wrapper (`run`), in a console of its own, is ended at the first point at which its
//! provider exists. Whatever the wrapper has started by then must end with it. The provider is
//! a `.ps1` shim that runs this test binary and waits for the test, so that only the
//! wrapper's job can end it before the test lets it go.
use crate::native::session::primitives::{STATE_DIR_ENV, with_step_at};
use std::{
    ffi::OsString,
    fs,
    os::windows::{
        ffi::OsStrExt,
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
    },
    path::{Path, PathBuf},
    time::{Duration, Instant},
};
use windows_sys::Win32::{
    Foundation::WAIT_OBJECT_0,
    Storage::FileSystem::SYNCHRONIZE,
    System::{
        Diagnostics::ToolHelp::{
            CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
            TH32CS_SNAPPROCESS,
        },
        Threading::{
            CREATE_NO_WINDOW, CREATE_UNICODE_ENVIRONMENT, CreateProcessW, OpenProcess,
            PROCESS_INFORMATION, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_TERMINATE,
            STARTUPINFOW, TerminateProcess, WaitForSingleObject,
        },
    },
};

const ROLE: &str = "TABCLI_TEST_ORDER_ROLE";
const SHARED: &str = "TABCLI_TEST_ORDER_DIR";
const CHILD_TEST: &str = concat!(module_path!(), "::order_child");
const SESSION: &str = "session-providerorder";
const CLAIM: &str = "123-456-0";
// The label of the point in the wrapper's spawn at which the provider first exists.
const STOP: &str = "the provider process exists";
// Ends a role that the test left behind; far longer than any wait of the test.
const ORPHAN_BACKSTOP: Duration = Duration::from_secs(600);

fn test_name() -> &'static str {
    // libtest omits the crate name from the fully qualified filter.
    CHILD_TEST.split_once("::").unwrap().1
}

fn wait_for_file(path: &Path, bound: Duration) -> bool {
    let deadline = Instant::now() + bound;
    while !path.exists() {
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    true
}

// The processes whose parent is `parent`, but the host of its console.
fn children_of(parent: u32) -> Vec<u32> {
    let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
    assert!(!snapshot.is_null(), "{}", std::io::Error::last_os_error());
    let snapshot = unsafe { OwnedHandle::from_raw_handle(snapshot) };
    let mut entry = PROCESSENTRY32W {
        dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
        ..Default::default()
    };
    let mut children = Vec::new();
    let mut found = unsafe { Process32FirstW(snapshot.as_raw_handle(), &mut entry) } != 0;
    while found {
        let name = String::from_utf16_lossy(&entry.szExeFile);
        let name = name.trim_end_matches('\0');
        if entry.th32ParentProcessID == parent && !name.eq_ignore_ascii_case("conhost.exe") {
            children.push(entry.th32ProcessID);
        }
        found = unsafe { Process32NextW(snapshot.as_raw_handle(), &mut entry) } != 0;
    }
    children
}

#[test]
fn order_child() {
    let (Ok(role), Some(shared)) = (std::env::var(ROLE), std::env::var_os(SHARED)) else {
        return;
    };
    let shared = PathBuf::from(shared);
    match role.as_str() {
        "wrapper" => {
            let stop = shared.clone();
            let result = with_step_at(
                STOP,
                move || {
                    let started = children_of(std::process::id())
                        .iter()
                        .map(u32::to_string)
                        .collect::<Vec<_>>()
                        .join(" ");
                    fs::write(stop.join("started.tmp"), started).unwrap();
                    fs::rename(stop.join("started.tmp"), stop.join("started")).unwrap();
                    // The test ends this process here.
                    wait_for_file(&stop.join("release"), ORPHAN_BACKSTOP);
                    std::process::exit(3);
                },
                || super::run(SESSION),
            );
            panic!("the wrapper did not reach its provider: {result:?}");
        }
        "provider" => {
            wait_for_file(&shared.join("release"), ORPHAN_BACKSTOP);
        }
        _ => panic!("unknown test role {role}"),
    }
}

// A process the test started in a console of its own, without a window, as a terminal gives
// the wrapper one. Ended when dropped.
struct ConsoleProcess(OwnedHandle);

impl ConsoleProcess {
    fn start(program: &Path, arguments: &str, environment: &[(OsString, OsString)]) -> Self {
        let mut command_line = format!("\"{}\" {arguments}", program.display())
            .encode_utf16()
            .chain([0])
            .collect::<Vec<_>>();
        let mut block = Vec::new();
        for (name, value) in environment {
            block.extend(name.encode_wide());
            block.push(u16::from(b'='));
            block.extend(value.encode_wide());
            block.push(0);
        }
        block.push(0);
        let startup = STARTUPINFOW {
            cb: std::mem::size_of::<STARTUPINFOW>() as u32,
            ..Default::default()
        };
        let mut process = PROCESS_INFORMATION::default();
        let created = unsafe {
            CreateProcessW(
                std::ptr::null(),
                command_line.as_mut_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                0,
                CREATE_NO_WINDOW | CREATE_UNICODE_ENVIRONMENT,
                block.as_ptr().cast(),
                std::ptr::null(),
                &startup,
                &mut process,
            )
        };
        assert_ne!(created, 0, "{}", std::io::Error::last_os_error());
        drop(unsafe { OwnedHandle::from_raw_handle(process.hThread) });
        Self(unsafe { OwnedHandle::from_raw_handle(process.hProcess) })
    }
}

impl Drop for ConsoleProcess {
    fn drop(&mut self) {
        unsafe {
            TerminateProcess(self.0.as_raw_handle(), 1);
            WaitForSingleObject(self.0.as_raw_handle(), 5_000);
        }
    }
}

// Opened processes, ended when dropped if still running, and the gate the provider waits on,
// opened when dropped.
struct Started {
    processes: Vec<OwnedHandle>,
    release: PathBuf,
}

impl Drop for Started {
    fn drop(&mut self) {
        let _ = fs::write(&self.release, b"");
        for process in &self.processes {
            unsafe { TerminateProcess(process.as_raw_handle(), 1) };
        }
    }
}

fn exits_within(process: &OwnedHandle, bound: Duration) -> bool {
    unsafe {
        WaitForSingleObject(process.as_raw_handle(), bound.as_millis() as u32) == WAIT_OBJECT_0
    }
}

fn write_json(path: &Path, value: serde_json::Value) {
    fs::write(path, serde_json::to_vec(&value).unwrap()).unwrap();
}

#[test]
fn a_wrapper_ended_at_the_first_point_its_provider_exists_takes_the_provider_with_it() {
    let root = tempfile::tempdir().unwrap();
    let directory = root.path().join(SESSION);
    let shared = root.path().join("shared");
    for path in [
        directory.join("events"),
        directory.join("requests"),
        shared.clone(),
    ] {
        fs::create_dir_all(path).unwrap();
    }
    let binary = std::env::current_exe().unwrap();
    let provider = root.path().join("claude.ps1");
    fs::write(
        &provider,
        format!(
            "if ($args[0] -eq '--version') {{ '2.1.302 (Claude Code)'; exit 0 }}\r\n$env:{ROLE} = 'provider'\r\n& '{}' --exact '{}' --nocapture --test-threads=1\r\nexit $LASTEXITCODE\r\n",
            binary.to_str().unwrap().replace('\'', "''"),
            test_name()
        ),
    )
    .unwrap();
    write_json(
        &directory.join("manifest.json"),
        serde_json::json!({
            "schema": 1, "id": SESSION, "provider": "claude", "provider_path": provider,
            "provider_version": "2.1.302 (Claude Code)",
            "workspace": root.path().canonicalize().unwrap(), "title": "provider order",
            "model": null, "effort": null, "yolo": false, "created_unix_ms": 1
        }),
    );
    write_json(
        &directory.join("status.json"),
        serde_json::json!({"state": "launching", "generation": 1, "updated_unix_ms": 1,
            "exit_code": null, "error": null}),
    );
    write_json(
        &directory.join("launch.json"),
        serde_json::json!({"schema": 1, "claim_token": CLAIM,
            "deadline_unix_ms": u64::MAX as u128, "phase": "pending"}),
    );
    write_json(
        &directory.join(format!("requests/{CLAIM}.json")),
        serde_json::json!({"schema": 1, "request_id": "request-order", "claim_token": CLAIM,
            "event_file": "event-1.json", "created_unix_ms": 1}),
    );
    fs::write(directory.join("turn.claim"), format!("{CLAIM}\n")).unwrap();
    fs::write(directory.join("initial-prompt.txt"), "prompt").unwrap();

    let mut environment = std::env::vars_os()
        .filter(|(name, _)| {
            let name = name.to_string_lossy().to_ascii_uppercase();
            !name.starts_with("AGENT_BRIDGE_") && name != ROLE && name != SHARED
        })
        .collect::<Vec<_>>();
    environment.extend([
        (
            OsString::from(STATE_DIR_ENV),
            root.path().as_os_str().to_owned(),
        ),
        (OsString::from(ROLE), OsString::from("wrapper")),
        (OsString::from(SHARED), shared.as_os_str().to_owned()),
    ]);
    environment.sort_by_key(|(name, _)| name.to_string_lossy().to_ascii_uppercase());
    let mut started = Started {
        processes: Vec::new(),
        release: shared.join("release"),
    };
    let wrapper = ConsoleProcess::start(
        &binary,
        &format!("--exact {} --nocapture --test-threads=1", test_name()),
        &environment,
    );
    assert!(
        wait_for_file(&shared.join("started"), Duration::from_secs(60)),
        "the wrapper did not reach its provider; launch log: {}",
        fs::read_to_string(directory.join("launch.log")).unwrap_or_default()
    );
    for pid in fs::read_to_string(shared.join("started"))
        .unwrap()
        .split_whitespace()
    {
        let pid = pid.parse::<u32>().unwrap();
        let handle = unsafe {
            OpenProcess(
                SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_TERMINATE,
                0,
                pid,
            )
        };
        assert!(!handle.is_null(), "{}", std::io::Error::last_os_error());
        started
            .processes
            .push(unsafe { OwnedHandle::from_raw_handle(handle) });
    }
    assert!(
        !started.processes.is_empty(),
        "the wrapper had started nothing"
    );
    unsafe { TerminateProcess(wrapper.0.as_raw_handle(), 1) };
    assert!(exits_within(&wrapper.0, Duration::from_secs(5)));
    for process in &started.processes {
        assert!(
            exits_within(process, Duration::from_secs(5)),
            "a process the wrapper had started outlived it"
        );
    }
}
