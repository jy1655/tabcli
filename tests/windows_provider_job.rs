//! The Windows wrapper holds its session in a job (#461). These tests run the real
//! `native-session` in a pseudoconsole with a fake Claude whose shim runs this test binary as
//! the provider. The provider leaves a program running in the background. Both run while a
//! hold file of the test exists; the test removes it only after its checks, or when it unwinds,
//! so that only the job can end them first.
#![cfg(windows)]
mod support;

use serde_json::json;
use std::{
    ffi::OsString,
    fs,
    os::windows::{
        ffi::OsStrExt,
        io::{AsRawHandle, FromRawHandle, OwnedHandle, RawHandle},
    },
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::OnceLock,
    time::{Duration, Instant},
};
use windows_sys::Win32::{
    Foundation::{TRUE, WAIT_OBJECT_0},
    Storage::FileSystem::{ReadFile, SYNCHRONIZE},
    System::{
        Console::{
            COORD, CTRL_CLOSE_EVENT, ClosePseudoConsole, CreatePseudoConsole, HPCON,
            SetConsoleCtrlHandler,
        },
        Pipes::CreatePipe,
        Threading::{
            CREATE_UNICODE_ENVIRONMENT, CreateProcessW, DeleteProcThreadAttributeList,
            EXTENDED_STARTUPINFO_PRESENT, GetExitCodeProcess, InitializeProcThreadAttributeList,
            LPPROC_THREAD_ATTRIBUTE_LIST, OpenProcess, PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE,
            PROCESS_INFORMATION, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_TERMINATE,
            STARTF_USESTDHANDLES, STARTUPINFOEXW, TerminateProcess, UpdateProcThreadAttribute,
            WaitForSingleObject,
        },
    },
};

const ROLE: &str = "TABCLI_TEST_PROVIDER_JOB_ROLE";
const DIRECTORY: &str = "TABCLI_TEST_PROVIDER_JOB_DIR";
const SESSION: &str = "session-providerjob";
const CLAIM: &str = "123-456-0";
// How long the provider's own close handling takes.
const CLOSE_HANDLING: Duration = Duration::from_secs(1);
// Ends a role that the test left behind; far longer than any wait of the test.
const ORPHAN_BACKSTOP: Duration = Duration::from_secs(600);
// Created before the launch; the provider, and the program it leaves running, run while theirs
// exists. Removing it, or the directory that holds it, lets them go.
const PROVIDER_HOLD: &str = "provider-hold";
const BACKGROUND_HOLD: &str = "background-hold";

fn this_test_binary(role: &str) -> Command {
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .args(["--exact", "job_child", "--nocapture", "--test-threads=1"])
        .env(ROLE, role);
    command
}

fn wait_while_held(path: &Path) {
    let deadline = Instant::now() + ORPHAN_BACKSTOP;
    while path.exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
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

fn write_pid(directory: &Path, name: &str, pid: u32) {
    let temporary = directory.join(format!("{name}.tmp"));
    fs::write(&temporary, pid.to_string()).unwrap();
    fs::rename(temporary, directory.join(name)).unwrap();
}

static CLOSE_MARKER: OnceLock<PathBuf> = OnceLock::new();

unsafe extern "system" fn provider_close(event: u32) -> windows_sys::core::BOOL {
    if event != CTRL_CLOSE_EVENT {
        return 0;
    }
    std::thread::sleep(CLOSE_HANDLING);
    if let Some(marker) = CLOSE_MARKER.get() {
        let _ = fs::write(marker, b"closed");
    }
    TRUE
}

// The roles that the fake provider's shim and the provider itself start.
#[test]
fn job_child() {
    let (Ok(role), Some(directory)) = (std::env::var(ROLE), std::env::var_os(DIRECTORY)) else {
        return;
    };
    let directory = PathBuf::from(directory);
    match role.as_str() {
        "provider" => {
            // Left running when the provider exits, as a provider can leave a program.
            #[allow(clippy::zombie_processes)]
            let background = this_test_binary("background")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap();
            write_pid(&directory, "background-pid", background.id());
            CLOSE_MARKER.set(directory.join("closed")).unwrap();
            assert_ne!(
                unsafe { SetConsoleCtrlHandler(Some(provider_close), TRUE) },
                0
            );
            write_pid(&directory, "provider-pid", std::process::id());
            wait_while_held(&directory.join(PROVIDER_HOLD));
        }
        // Left running by the provider; ends only once the test releases it.
        "background" => {
            wait_while_held(&directory.join(BACKGROUND_HOLD));
        }
        _ => panic!("unknown test role {role}"),
    }
}

// A session directory in its launch state, ready for its wrapper, with a fake Claude.
struct Session {
    root: tempfile::TempDir,
    directory: PathBuf,
    shared: PathBuf,
}

impl Session {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let directory = root.path().join(SESSION);
        let shared = root.path().join("shared");
        for path in [
            directory.clone(),
            directory.join("events"),
            directory.join("requests"),
            shared.clone(),
        ] {
            fs::create_dir_all(path).unwrap();
        }
        for hold in [PROVIDER_HOLD, BACKGROUND_HOLD] {
            fs::write(shared.join(hold), b"").unwrap();
        }
        let workspace = root.path().canonicalize().unwrap();
        let provider = root.path().join("claude.ps1");
        let binary = std::env::current_exe().unwrap();
        fs::write(
            &provider,
            format!(
                "if ($args[0] -eq '--version') {{ '2.1.302 (Claude Code)'; exit 0 }}\r\n& '{}' --exact job_child --nocapture --test-threads=1\r\nexit $LASTEXITCODE\r\n",
                binary.to_str().unwrap().replace('\'', "''")
            ),
        )
        .unwrap();
        let session = Self {
            root,
            directory,
            shared,
        };
        support::write(
            &session.directory.join("manifest.json"),
            &support::manifest(
                SESSION,
                "claude",
                &provider,
                "2.1.302 (Claude Code)",
                &workspace,
                "provider job",
            ),
        );
        support::write(
            &session.directory.join("status.json"),
            &support::status("launching", 1, None),
        );
        support::write(
            &session.directory.join("launch.json"),
            &json!({"schema":1, "claim_token":CLAIM,
                "deadline_unix_ms":u64::MAX as u128, "phase":"pending"}),
        );
        support::write(
            &session.directory.join(format!("requests/{CLAIM}.json")),
            &support::receipt("request-job", CLAIM, "event-1.json"),
        );
        fs::write(session.directory.join("turn.claim"), format!("{CLAIM}\n")).unwrap();
        fs::write(session.directory.join("initial-prompt.txt"), "prompt").unwrap();
        session
    }

    fn pid(&self, name: &str) -> u32 {
        let path = self.shared.join(name);
        assert!(
            wait_for_file(&path, Duration::from_secs(60)),
            "{name} was not reported; launch log: {}",
            fs::read_to_string(self.directory.join("launch.log")).unwrap_or_default()
        );
        fs::read_to_string(path).unwrap().trim().parse().unwrap()
    }

    fn release(&self, hold: &str) {
        let _ = fs::remove_file(self.shared.join(hold));
    }
}

// The roles end when the test unwinds too.
impl Drop for Session {
    fn drop(&mut self) {
        for hold in [PROVIDER_HOLD, BACKGROUND_HOLD] {
            self.release(hold);
        }
    }
}

// Closed when dropped, from the moment it exists.
struct Console(HPCON);

impl Drop for Console {
    fn drop(&mut self) {
        let console = self.0;
        // ClosePseudoConsole waits for the console to end on some Windows releases.
        std::thread::spawn(move || unsafe { ClosePseudoConsole(console) });
    }
}

struct AttributeList(Vec<u8>);

impl AttributeList {
    fn list(&mut self) -> LPPROC_THREAD_ATTRIBUTE_LIST {
        self.0.as_mut_ptr().cast()
    }
}

impl Drop for AttributeList {
    fn drop(&mut self) {
        unsafe { DeleteProcThreadAttributeList(self.list()) };
    }
}

// A pseudoconsole and the process started in it. Its output is drained so that it never
// blocks. Dropping it closes the console and waits a bounded time for the process to end.
struct PseudoConsole {
    console: Option<Console>,
    process: OwnedHandle,
    _input: OwnedHandle,
}

impl PseudoConsole {
    fn start(program: &Path, arguments: &str, environment: &[(OsString, OsString)]) -> Self {
        let pipe = || {
            let (mut read, mut write) = (std::ptr::null_mut(), std::ptr::null_mut());
            assert_ne!(
                unsafe { CreatePipe(&mut read, &mut write, std::ptr::null(), 0) },
                0
            );
            unsafe {
                (
                    OwnedHandle::from_raw_handle(read),
                    OwnedHandle::from_raw_handle(write),
                )
            }
        };
        let (input_read, input_write) = pipe();
        let (output_read, output_write) = pipe();
        let mut handle: HPCON = 0;
        assert_eq!(
            unsafe {
                CreatePseudoConsole(
                    COORD { X: 120, Y: 30 },
                    input_read.as_raw_handle(),
                    output_write.as_raw_handle(),
                    0,
                    &mut handle,
                )
            },
            0
        );
        let console = Console(handle);
        drop((input_read, output_write));
        std::thread::spawn(move || {
            let mut buffer = [0u8; 4096];
            let mut read = 0;
            while unsafe {
                ReadFile(
                    output_read.as_raw_handle(),
                    buffer.as_mut_ptr(),
                    buffer.len() as u32,
                    &mut read,
                    std::ptr::null_mut(),
                )
            } != 0
                && read != 0
            {}
        });
        let mut size = 0;
        unsafe { InitializeProcThreadAttributeList(std::ptr::null_mut(), 1, 0, &mut size) };
        let mut attributes = vec![0u8; size];
        assert_ne!(
            unsafe {
                InitializeProcThreadAttributeList(attributes.as_mut_ptr().cast(), 1, 0, &mut size)
            },
            0
        );
        let mut attributes = AttributeList(attributes);
        assert_ne!(
            unsafe {
                UpdateProcThreadAttribute(
                    attributes.list(),
                    0,
                    PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE as usize,
                    console.0 as *const core::ffi::c_void,
                    std::mem::size_of::<HPCON>(),
                    std::ptr::null_mut(),
                    std::ptr::null(),
                )
            },
            0
        );
        let mut startup = STARTUPINFOEXW::default();
        startup.StartupInfo.cb = std::mem::size_of::<STARTUPINFOEXW>() as u32;
        // No standard handles of the test: the process uses the pseudoconsole's.
        startup.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
        startup.lpAttributeList = attributes.list();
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
        let mut process = PROCESS_INFORMATION::default();
        let created = unsafe {
            CreateProcessW(
                std::ptr::null(),
                command_line.as_mut_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                0,
                EXTENDED_STARTUPINFO_PRESENT | CREATE_UNICODE_ENVIRONMENT,
                block.as_ptr().cast(),
                std::ptr::null(),
                &startup.StartupInfo,
                &mut process,
            )
        };
        assert_ne!(created, 0, "{}", std::io::Error::last_os_error());
        drop(unsafe { OwnedHandle::from_raw_handle(process.hThread) });
        Self {
            console: Some(console),
            process: unsafe { OwnedHandle::from_raw_handle(process.hProcess) },
            _input: input_write,
        }
    }

    fn close(&mut self) {
        self.console.take();
    }
}

impl Drop for PseudoConsole {
    fn drop(&mut self) {
        self.close();
        if !exits_within(self.process.as_raw_handle(), Duration::from_secs(10)) {
            unsafe { TerminateProcess(self.process.as_raw_handle(), 1) };
            exits_within(self.process.as_raw_handle(), Duration::from_secs(5));
        }
    }
}

fn exits_within(process: RawHandle, bound: Duration) -> bool {
    unsafe { WaitForSingleObject(process, bound.as_millis() as u32) == WAIT_OBJECT_0 }
}

fn exit_code(process: &OwnedHandle) -> u32 {
    let mut code = 0;
    assert_ne!(
        unsafe { GetExitCodeProcess(process.as_raw_handle(), &mut code) },
        0
    );
    code
}

fn open(pid: u32) -> OwnedHandle {
    let handle = unsafe {
        OpenProcess(
            SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_TERMINATE,
            0,
            pid,
        )
    };
    assert!(!handle.is_null(), "{}", std::io::Error::last_os_error());
    unsafe { OwnedHandle::from_raw_handle(handle) }
}

// The wrapper of the session, started in its own pseudoconsole, with the provider up.
fn launch(session: &Session) -> (PseudoConsole, OwnedHandle, OwnedHandle) {
    let mut environment = std::env::vars_os()
        .filter(|(name, _)| {
            let name = name.to_string_lossy().to_ascii_uppercase();
            !name.starts_with("AGENT_BRIDGE_") && name != ROLE && name != DIRECTORY
        })
        .collect::<Vec<_>>();
    environment.extend([
        (
            OsString::from("AGENT_BRIDGE_NATIVE_STATE_DIR"),
            session.root.path().as_os_str().to_owned(),
        ),
        (OsString::from(ROLE), OsString::from("provider")),
        (
            OsString::from(DIRECTORY),
            session.shared.as_os_str().to_owned(),
        ),
    ]);
    environment.sort_by_key(|(name, _)| name.to_string_lossy().to_ascii_uppercase());
    let console = PseudoConsole::start(
        Path::new(env!("CARGO_BIN_EXE_tabcli")),
        &format!("native-session {SESSION}"),
        &environment,
    );
    let provider = open(session.pid("provider-pid"));
    let background = open(session.pid("background-pid"));
    (console, provider, background)
}

#[test]
fn what_the_provider_left_running_ends_when_its_wrapper_has_ended() {
    let session = Session::new();
    let (_console, provider, background) = launch(&session);
    assert!(!exits_within(background.as_raw_handle(), Duration::ZERO));
    session.release(PROVIDER_HOLD);
    assert!(exits_within(
        provider.as_raw_handle(),
        Duration::from_secs(30)
    ));
    let wrapper = &_console.process;
    assert!(
        exits_within(wrapper.as_raw_handle(), Duration::from_secs(30)),
        "the wrapper did not end after its provider"
    );
    assert_eq!(
        exit_code(wrapper),
        0,
        "launch log: {}",
        fs::read_to_string(session.directory.join("launch.log")).unwrap_or_default()
    );
    // Still not released: only the job can have ended it.
    let ended = exits_within(background.as_raw_handle(), Duration::from_secs(5));
    session.release(BACKGROUND_HOLD);
    if !ended {
        unsafe { TerminateProcess(background.as_raw_handle(), 1) };
    }
    assert!(
        ended,
        "the program the provider left running outlived its wrapper"
    );
}

// The provider, attached to the pseudoconsole, finishes a one-second close handler before
// the wrapper ends with its job.
#[test]
fn a_closed_console_lets_the_provider_finish_its_close_handling() {
    let session = Session::new();
    let (mut console, provider, _background) = launch(&session);
    console.close();
    assert!(
        exits_within(console.process.as_raw_handle(), Duration::from_secs(30)),
        "the wrapper did not end with its console"
    );
    assert!(exits_within(
        provider.as_raw_handle(),
        Duration::from_secs(5)
    ));
    assert!(
        session.shared.join("closed").exists(),
        "the provider was ended before it finished its close handling"
    );
}
