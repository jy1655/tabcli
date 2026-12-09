//! A wrapper, its provider and the provider's child, each a run of this test binary, and in
//! one arrangement a root above the wrapper. The wrapper enters the job that a session's
//! wrapper enters (`enter_provider_job`) before it starts its provider. The generations
//! inherit the test's anonymous pipes. Each reports its own PID before starting its child and
//! stays live until the parent releases stdin, including on unwind. The first generation
//! waits for one byte on stdin first, so that the test can place it in a job before it starts
//! anything.
use super::*;
use crate::native::provider_process::enter_provider_job;
use crate::native::session::owner::attest_owner;
use crate::native::terminal::{self, close_authority, windows_dispatch};
use close_authority::windows_herdr::{PinnedProcess, ProcessPin};
use std::{
    collections::HashMap,
    io::{BufRead, BufReader, Read, Write},
    os::windows::{
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
        process::CommandExt,
    },
    process::{Command, Stdio},
    time::{Duration, Instant},
};
use windows_sys::Win32::{
    Foundation::ERROR_ACCESS_DENIED,
    System::{
        JobObjects::{
            AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_BREAKAWAY_OK,
            JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
            JobObjectExtendedLimitInformation, SetInformationJobObject,
        },
        Threading::CREATE_BREAKAWAY_FROM_JOB,
    },
};

const ROLE: &str = "TABCLI_TEST_HERDR_TREE_ROLE";
const GATE: &str = "TABCLI_TEST_HERDR_TREE_GATE";
const CHILD_TEST: &str = concat!(module_path!(), "::tree_child");
// Reported by the provider: the OS error of its request to start a child outside its job.
const BREAKAWAY: &str = "breakaway";

fn child(role: &str) -> Command {
    // libtest omits the crate name from the fully qualified filter.
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .args([
            "--exact",
            CHILD_TEST.split_once("::").unwrap().1,
            "--nocapture",
            "--test-threads=1",
        ])
        .env(ROLE, role)
        .env_remove(GATE);
    command
}

fn report(role: &str, value: impl std::fmt::Display) {
    println!("\nTABCLI_T421 {role} {value}");
    std::io::stdout().flush().unwrap();
}

#[test]
fn tree_child() {
    let Ok(role) = std::env::var(ROLE) else {
        return;
    };
    if std::env::var_os(GATE).is_some() {
        std::io::stdin().read_exact(&mut [0]).unwrap();
    }
    report(&role, std::process::id());
    let mut descendant = match role.as_str() {
        "root" => Some(child("wrapper").spawn().unwrap()),
        "wrapper" => {
            enter_provider_job().unwrap();
            Some(child("provider").spawn().unwrap())
        }
        // Ends as soon as the test has seen its provider, without waiting for anything.
        "brief wrapper" => {
            enter_provider_job().unwrap();
            let provider = child("idle")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .spawn()
                .unwrap();
            report("idle", provider.id());
            let _ = std::io::stdin().read(&mut [0]);
            std::process::exit(0);
        }
        "idle" => {
            std::thread::sleep(Duration::from_secs(60));
            None
        }
        "provider" => {
            let refused = child("escapee")
                .creation_flags(CREATE_BREAKAWAY_FROM_JOB)
                .spawn()
                .map_or_else(|error| error.raw_os_error().unwrap_or(-1), |_| 0);
            report(BREAKAWAY, refused);
            Some(child("grandchild").spawn().unwrap())
        }
        "grandchild" | "escapee" => None,
        _ => panic!("unknown test role {role}"),
    };
    let _ = std::io::stdin().read(&mut [0]);
    if let Some(child) = descendant.as_mut() {
        child.wait().unwrap();
    }
}

// Where the first generation runs.
#[derive(Clone, Copy)]
enum Above {
    // The test itself.
    Nothing,
    // A job with the limits of a Herdr terminal's job (measured on Windows 11 26200,
    // 2026-12-09): the scripted core creates none.
    HerdrJob,
    // A root in the job of a Windows Terminal tab host: the wrapper runs below it.
    TabRoot,
}

fn herdr_terminal_job(process: &std::process::Child) -> OwnedHandle {
    let job = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
    assert!(!job.is_null(), "{}", std::io::Error::last_os_error());
    let job = unsafe { OwnedHandle::from_raw_handle(job) };
    let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    limits.BasicLimitInformation.LimitFlags =
        JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE | JOB_OBJECT_LIMIT_BREAKAWAY_OK;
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
    assert_ne!(
        unsafe { AssignProcessToJobObject(job.as_raw_handle(), process.as_raw_handle()) },
        0,
        "{}",
        std::io::Error::last_os_error()
    );
    job
}

fn exits_within(process: &OwnedHandle, bound: Duration) -> bool {
    let deadline = Instant::now() + bound;
    while !process.exited().unwrap() {
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    true
}

fn live(pid: u32) -> OwnedHandle {
    let ProcessPin::Live(process) = terminal::windows::pin_teardown_process(
        pid,
        &terminal::windows_process_identity(pid).unwrap(),
    )
    .unwrap() else {
        panic!("the fixture process {pid} must be live");
    };
    process
}

// The owner teardown ends the recorded provider and then the wrapper. The wrapper's end
// closes its job, which ends the provider's child; the child could not leave it. Without a
// provider record the teardown ends only the wrapper, and the job ends the provider too.
fn absent_herdr_teardown_ends_the_providers_child(above: Above, record_provider: bool) {
    let first_role = match above {
        Above::TabRoot => "root",
        Above::Nothing | Above::HerdrJob => "wrapper",
    };
    let mut first = child(first_role)
        .env(GATE, "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let _herdr_job = matches!(above, Above::HerdrJob).then(|| herdr_terminal_job(&first));
    let _tab_hold = matches!(above, Above::TabRoot)
        .then(|| terminal::windows::hold_as_started_root(&first).unwrap());
    first.stdin.as_mut().unwrap().write_all(b"g").unwrap();
    let stdout = first.stdout.take().unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines() {
            let line = line.unwrap();
            if let Some(fields) = line.strip_prefix("TABCLI_T421 ") {
                let (role, value) = fields.split_once(' ').unwrap();
                if tx
                    .send((role.to_owned(), value.parse::<i64>().unwrap()))
                    .is_err()
                {
                    break;
                }
            }
        }
    });
    let mut tree = HashMap::new();
    let expected = [first_role, "wrapper", "provider", "grandchild", BREAKAWAY];
    while !expected.iter().all(|role| tree.contains_key(*role)) {
        let (role, value) = rx.recv_timeout(Duration::from_secs(120)).unwrap();
        tree.insert(role, value);
    }
    // The provider's request to start a program outside its job was refused. Windows refuses
    // it only for the job a process is in itself, so below the Herdr terminal's job, which
    // allows it, the refusal is the session job's alone.
    assert_eq!(tree[BREAKAWAY], i64::from(ERROR_ACCESS_DENIED));
    let pid = |role: &str| u32::try_from(tree[role]).unwrap();
    let wrapper_pid = pid("wrapper");
    let provider_pid = pid("provider");
    assert_eq!(first.id(), pid(first_role));
    let provider_identity = terminal::windows_process_identity(provider_pid).unwrap();
    let mut stale = provider_identity.clone();
    stale.creation_time ^= 1;
    assert!(matches!(
        terminal::windows::pin_teardown_process(provider_pid, &stale).unwrap(),
        ProcessPin::Reused
    ));
    stale = provider_identity.clone();
    stale.executable_path.push_str(".other");
    assert_eq!(
        terminal::windows::pin_teardown_process(provider_pid, &stale)
            .unwrap_err()
            .to_string(),
        format!(
            "recorded Windows process {provider_pid} has a different executable at the same creation time"
        )
    );
    let provider = live(provider_pid);
    let wrapper = live(wrapper_pid);
    let grandchild = live(pid("grandchild"));
    let owner = NativeSessionOwner {
        pid: wrapper_pid,
        windows_process_identity: Some(terminal::windows_process_identity(wrapper_pid).unwrap()),
        ..complete_owner()
    };
    let fixture = Fixture::new("ready", &owner);
    fixture.remove();
    if record_provider {
        fixture
            .store()
            .write_provider_process(&session::schema::ProviderProcessRecord {
                schema: 1,
                managed_session_id: SESSION.into(),
                pid: provider_pid,
                windows_process_identity: Some(provider_identity),
                spawned_unix_ms: 1,
            })
            .unwrap();
    }
    let dispatch = windows_dispatch::Dispatch::new(
        Adapter::with_core(fixture.console.clone()),
        Adapter::with_core(fixture.core.clone()),
    );
    let deadline = session::close::budget::close_deadline();
    session::close::close_with_attestation(
        &fixture.store(),
        None,
        deadline,
        attest_owner,
        |surface| {
            let observation = close_authority::test_support::TestObservation::on_records(
                &fixture.directory,
                SESSION,
                surface,
                deadline,
            )
            .with_proof(|| windows_dispatch::verify_surface(&dispatch, surface, None))
            .with_presence(|| {
                windows_dispatch::surface_present(
                    &dispatch,
                    &fixture.directory,
                    surface,
                    Duration::from_secs(60),
                )
            });
            close_authority::close_windows_owned_surface_with(
                || close_authority::decide(&observation, SESSION, surface, deadline),
                &dispatch,
                &fixture.directory,
                surface,
                deadline,
            )
        },
    )
    .unwrap();
    fixture.assert_closed("live owner, absent terminal");
    let provider_outcome = if record_provider {
        format!("recorded provider PID {provider_pid} was already ended by TAB")
    } else {
        "TAB ended no provider process directly: the provider process record is missing".to_owned()
    };
    assert_eq!(
        fixture.store().closed_if_present().unwrap().unwrap().error,
        Some(format!(
            "Herdr terminal absent; {provider_outcome}; recorded wrapper PID {wrapper_pid} was ended by TAB"
        ))
    );
    assert!(wrapper.exited().unwrap());
    assert!(
        exits_within(&provider, Duration::from_secs(5)),
        "the provider outlived the wrapper"
    );
    assert!(
        exits_within(&grandchild, Duration::from_secs(5)),
        "the provider's child outlived the wrapper"
    );
    drop(first.stdin.take());
    first.wait().unwrap();
    assert_eq!(fixture.mutations(), (0, 0));
}

#[test]
fn absent_herdr_stops_the_recorded_provider_and_wrapper_and_their_job_ends_the_rest() {
    absent_herdr_teardown_ends_the_providers_child(Above::Nothing, true);
}

#[test]
fn absent_herdr_without_a_provider_record_ends_the_wrapper_and_its_job_ends_the_provider() {
    absent_herdr_teardown_ends_the_providers_child(Above::Nothing, false);
}

#[test]
fn the_session_job_nests_in_the_job_of_a_herdr_terminal() {
    absent_herdr_teardown_ends_the_providers_child(Above::HerdrJob, true);
}

#[test]
fn the_session_job_nests_below_the_root_of_a_tab_host() {
    absent_herdr_teardown_ends_the_providers_child(Above::TabRoot, true);
}

// The provider is created inside the job, so a wrapper that ends right after creating it,
// before it waits, records or does anything else, still ends it.
#[test]
fn a_wrapper_that_ends_right_after_starting_its_provider_ends_it() {
    let mut wrapper = child("brief wrapper")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let pid = BufReader::new(wrapper.stdout.take().unwrap())
        .lines()
        .map(Result::unwrap)
        .find_map(|line| {
            line.strip_prefix("TABCLI_T421 idle ")
                .map(|pid| pid.parse::<u32>().unwrap())
        })
        .expect("the wrapper reported no provider");
    let provider = live(pid);
    wrapper.stdin.as_mut().unwrap().write_all(b"x").unwrap();
    wrapper.wait().unwrap();
    let ended = exits_within(&provider, Duration::from_secs(5));
    if !ended {
        let _ = provider.stop(Instant::now() + Duration::from_secs(5));
    }
    assert!(ended, "the provider outlived its wrapper");
}
