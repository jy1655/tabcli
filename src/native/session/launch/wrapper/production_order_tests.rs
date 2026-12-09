//! The real wrapper (`run`), in a console of its own, is ended at the first point at which its
//! provider exists, while it still holds the provider's `Child`. The provider it spawned must
//! end with it. The provider is a `.ps1` shim that runs this test binary and waits while the
//! test holds it, so that only the wrapper's job can end it before the test lets it go.
use crate::native::session::primitives::{STATE_DIR_ENV, with_step_at};
use std::{
    ffi::OsString,
    fs,
    os::windows::{
        ffi::OsStrExt,
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
    },
    path::{Path, PathBuf},
    sync::atomic::{AtomicU32, Ordering},
    time::{Duration, Instant},
};
use windows_sys::Win32::{
    Foundation::{WAIT_OBJECT_0, WAIT_TIMEOUT},
    Storage::FileSystem::SYNCHRONIZE,
    System::Threading::{
        CREATE_NO_WINDOW, CREATE_UNICODE_ENVIRONMENT, CreateProcessW, OpenProcess,
        PROCESS_INFORMATION, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_TERMINATE, STARTUPINFOW,
        TerminateProcess, WaitForSingleObject,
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
// Created before the launch; the roles run while it exists. Removing it, or the directory that
// holds it, lets them go.
const HOLD: &str = "hold";

// The provider the wrapper spawned, published by its spawn callback while it holds the `Child`.
static PROVIDER: AtomicU32 = AtomicU32::new(0);

pub(super) fn provider_spawned(child: &std::process::Child) {
    PROVIDER.store(child.id(), Ordering::SeqCst);
}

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

fn wait_while_held(shared: &Path) {
    let deadline = Instant::now() + ORPHAN_BACKSTOP;
    while shared.join(HOLD).exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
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
                    let provider = PROVIDER.load(Ordering::SeqCst).to_string();
                    fs::write(stop.join("started.tmp"), provider).unwrap();
                    fs::rename(stop.join("started.tmp"), stop.join("started")).unwrap();
                    // The test ends this process here.
                    wait_while_held(&stop);
                    std::process::exit(3);
                },
                || super::run(SESSION),
            );
            panic!("the wrapper did not reach its provider: {result:?}");
        }
        "provider" => wait_while_held(&shared),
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

// The hold the roles run under, removed when dropped, and the provider, ended when dropped if
// it still runs.
struct Held {
    hold: PathBuf,
    provider: Option<OwnedHandle>,
}

impl Drop for Held {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.hold);
        if let Some(provider) = &self.provider {
            unsafe { TerminateProcess(provider.as_raw_handle(), 1) };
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
    fs::write(shared.join(HOLD), b"").unwrap();
    let mut held = Held {
        hold: shared.join(HOLD),
        provider: None,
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
    // The wrapper still holds the provider's `Child`, so no other process can have its PID.
    let pid = fs::read_to_string(shared.join("started"))
        .unwrap()
        .trim()
        .parse::<u32>()
        .unwrap();
    assert_ne!(pid, 0, "the wrapper published no provider");
    let handle = unsafe {
        OpenProcess(
            SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_TERMINATE,
            0,
            pid,
        )
    };
    assert!(!handle.is_null(), "{}", std::io::Error::last_os_error());
    let provider = held
        .provider
        .insert(unsafe { OwnedHandle::from_raw_handle(handle) });
    assert_eq!(
        unsafe { WaitForSingleObject(provider.as_raw_handle(), 0) },
        WAIT_TIMEOUT,
        "the provider was not running when the wrapper stopped"
    );
    unsafe { TerminateProcess(wrapper.0.as_raw_handle(), 1) };
    assert!(exits_within(&wrapper.0, Duration::from_secs(5)));
    assert!(
        exits_within(provider, Duration::from_secs(5)),
        "the provider the wrapper had started outlived it"
    );
}
