//! A wrapper, its provider and the provider's child, each a run of this test binary, and in
//! one arrangement a root above the wrapper. The wrapper enters the job that a session's
//! wrapper enters (`enter_provider_job`) before it starts its provider. The generations
//! inherit the test's anonymous pipes. Each reports its own PID, and the value of its own
//! handle to each child it starts, and stays live until the parent releases stdin, including
//! on unwind. The test takes every generation through its creator's handle, down from its own
//! `Child`, before it reads an identity, so that the teardown can end no process the test does
//! not hold. The first generation waits for one byte on stdin first, so that the test can place
//! it in a job before it starts anything.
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
    Foundation::{DUPLICATE_SAME_ACCESS, DuplicateHandle, ERROR_ACCESS_DENIED, HANDLE},
    System::{
        JobObjects::{
            AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_BREAKAWAY_OK,
            JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
            JobObjectExtendedLimitInformation, SetInformationJobObject,
        },
        Threading::{CREATE_BREAKAWAY_FROM_JOB, GetCurrentProcess, GetProcessId},
    },
};

const ROLE: &str = "TABCLI_TEST_HERDR_TREE_ROLE";
const GATE: &str = "TABCLI_TEST_HERDR_TREE_GATE";
const CHILD_TEST: &str = concat!(module_path!(), "::tree_child");
// Reported by the provider: the OS error of its request to start a child outside its job.
const BREAKAWAY: &str = "breakaway";
// Reported by a process in a job nested in the session's that allows breakaway: the PID of the
// child it asked to start outside its job, or the negated OS error.
const NESTED: &str = "nested";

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

// The value of this process's own handle to a child it started, valid only in this process.
fn report_handle(role: &str, child: &std::process::Child) {
    report(&format!("{role} handle"), child.as_raw_handle() as usize);
}

// Reported by a generation that failed, for example to start its child, so that the test fails
// at once with its error instead of waiting for reports that will not come.
const FAILED: &str = "TABCLI_T421_FAILED";

#[test]
fn tree_child() {
    let Ok(role) = std::env::var(ROLE) else {
        return;
    };
    let failing = role.clone();
    std::panic::set_hook(Box::new(move |failure| {
        // One line: the test reads reports line by line.
        let failure = failure.to_string().replace(['\r', '\n'], " ");
        println!("\n{FAILED} {failing}: {failure}");
        let _ = std::io::stdout().flush();
    }));
    if std::env::var_os(GATE).is_some() {
        std::io::stdin().read_exact(&mut [0]).unwrap();
    }
    report(&role, std::process::id());
    let mut _nested_job = None;
    let mut descendants = match role.as_str() {
        "root" => {
            let wrapper = child("wrapper").spawn().unwrap();
            report_handle("wrapper", &wrapper);
            vec![wrapper]
        }
        "wrapper" => {
            enter_provider_job().unwrap();
            let provider = child("provider").spawn().unwrap();
            report_handle("provider", &provider);
            vec![provider]
        }
        "provider" => {
            let refused = child("escapee")
                .creation_flags(CREATE_BREAKAWAY_FROM_JOB)
                .spawn()
                .map_or_else(|error| error.raw_os_error().unwrap_or(-1), |_| 0);
            report(BREAKAWAY, refused);
            let grandchild = child("grandchild").spawn().unwrap();
            report_handle("grandchild", &grandchild);
            let nester = child("nester").spawn().unwrap();
            report_handle("nester", &nester);
            vec![grandchild, nester]
        }
        "nester" => {
            let job = job_with_limits(JOB_OBJECT_LIMIT_BREAKAWAY_OK);
            enter(&job, unsafe { GetCurrentProcess() });
            _nested_job = Some(job);
            match child("nested escapee")
                .creation_flags(CREATE_BREAKAWAY_FROM_JOB)
                .spawn()
            {
                Ok(escaped) => {
                    report_handle("nested escapee", &escaped);
                    report(NESTED, escaped.id());
                    vec![escaped]
                }
                Err(error) => {
                    report(NESTED, -error.raw_os_error().unwrap_or(1));
                    Vec::new()
                }
            }
        }
        "grandchild" | "escapee" | "nested escapee" => Vec::new(),
        _ => panic!("unknown test role {role}"),
    };
    let _ = std::io::stdin().read(&mut [0]);
    for child in &mut descendants {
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
    // A root in the job of a Windows Terminal tab host, released as the host releases it once
    // the root runs, before the root starts the wrapper.
    TabRoot,
    // The same root, still held when it starts the wrapper: the wrapper is in the host's job.
    TabRootHeld,
}

fn job_with_limits(flags: u32) -> OwnedHandle {
    let job = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
    assert!(!job.is_null(), "{}", std::io::Error::last_os_error());
    let job = unsafe { OwnedHandle::from_raw_handle(job) };
    let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    limits.BasicLimitInformation.LimitFlags = flags;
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

fn enter(job: &OwnedHandle, process: windows_sys::Win32::Foundation::HANDLE) {
    assert_ne!(
        unsafe { AssignProcessToJobObject(job.as_raw_handle(), process) },
        0,
        "{}",
        std::io::Error::last_os_error()
    );
}

fn herdr_terminal_job(process: &std::process::Child) -> OwnedHandle {
    let job = job_with_limits(JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE | JOB_OBJECT_LIMIT_BREAKAWAY_OK);
    enter(&job, process.as_raw_handle());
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

// A process that `creator` started and still holds, taken through the test's handle to the
// creator: `value` is the creator's own handle to it. While the test keeps the result, no
// other process can have its PID.
fn take(creator: &impl AsRawHandle, value: i64, pid: u32) -> OwnedHandle {
    let mut handle: HANDLE = std::ptr::null_mut();
    assert_ne!(
        unsafe {
            DuplicateHandle(
                creator.as_raw_handle(),
                usize::try_from(value).unwrap() as HANDLE,
                GetCurrentProcess(),
                &mut handle,
                0,
                0,
                DUPLICATE_SAME_ACCESS,
            )
        },
        0,
        "{}",
        std::io::Error::last_os_error()
    );
    let process = unsafe { OwnedHandle::from_raw_handle(handle) };
    assert_eq!(unsafe { GetProcessId(process.as_raw_handle()) }, pid);
    assert!(
        !process.exited().unwrap(),
        "the fixture process {pid} must be live"
    );
    process
}

// The owner teardown ends the recorded provider and then the wrapper. The wrapper's end
// closes its job, which ends the provider's child; the child could not leave it. Without a
// provider record the teardown ends only the wrapper, and the job ends the provider too.
fn absent_herdr_teardown_ends_the_providers_child(above: Above, record_provider: bool) {
    let first_role = match above {
        Above::TabRoot | Above::TabRootHeld => "root",
        Above::Nothing | Above::HerdrJob => "wrapper",
    };
    let mut first = child(first_role)
        .env(GATE, "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let _herdr_job = matches!(above, Above::HerdrJob).then(|| herdr_terminal_job(&first));
    let tab_hold = matches!(above, Above::TabRoot | Above::TabRootHeld)
        .then(|| terminal::windows::TestRootHold::hold(&first).unwrap());
    if matches!(above, Above::TabRoot) {
        tab_hold.as_ref().unwrap().release().unwrap();
    }
    first.stdin.as_mut().unwrap().write_all(b"g").unwrap();
    let stdout = first.stdout.take().unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    // Read to the end, so that no generation fails to write its last output. A line that is no
    // report is skipped; a report that never arrives fails the wait below.
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if let Some(failure) = line.strip_prefix(FAILED) {
                let _ = tx.send(Err(failure.trim().to_owned()));
                continue;
            }
            // A role's name can contain a space; its value cannot.
            let report = line
                .strip_prefix("TABCLI_T421 ")
                .and_then(|fields| fields.rsplit_once(' '))
                .and_then(|(role, value)| Some((role.to_owned(), value.parse::<i64>().ok()?)));
            if let Some(report) = report {
                let _ = tx.send(Ok(report));
            }
        }
    });
    let mut tree = HashMap::new();
    let mut expected = vec![
        first_role,
        "wrapper",
        "provider",
        "grandchild",
        BREAKAWAY,
        NESTED,
        "provider handle",
        "grandchild handle",
        "nester handle",
        "nested escapee handle",
        "nester",
    ];
    if first_role == "root" {
        expected.push("wrapper handle");
    }
    while !expected.iter().all(|role| tree.contains_key(*role)) {
        match rx.recv_timeout(Duration::from_secs(120)).unwrap() {
            Err(failure) => panic!("a fixture process failed: {failure}"),
            Ok((role, value)) if role == NESTED && value < 0 => panic!(
                "the nested breakaway request failed: {}",
                std::io::Error::from_raw_os_error(i32::try_from(-value).unwrap())
            ),
            Ok((role, value)) => {
                tree.insert(role, value);
            }
        }
    }
    // The provider's request to start a program outside its job was refused. Windows refuses
    // it only for the job a process is in itself, so below the Herdr terminal's job, which
    // allows it, the refusal is the session job's alone.
    assert_eq!(tree[BREAKAWAY], i64::from(ERROR_ACCESS_DENIED));
    let pid = |role: &str| u32::try_from(tree[role]).unwrap();
    let wrapper_pid = pid("wrapper");
    let provider_pid = pid("provider");
    assert_eq!(first.id(), pid(first_role));
    // Every generation, taken through its creator before any identity is read, and kept until
    // the test ends. The test created the first one itself.
    let wrapper = if first_role == "root" {
        take(&first, tree["wrapper handle"], wrapper_pid)
    } else {
        take(
            &unsafe { std::os::windows::io::BorrowedHandle::borrow_raw(GetCurrentProcess()) },
            first.as_raw_handle() as i64,
            wrapper_pid,
        )
    };
    let provider = take(&wrapper, tree["provider handle"], provider_pid);
    let grandchild = take(&provider, tree["grandchild handle"], pid("grandchild"));
    // A process in a nested job that allows breakaway could start a child outside that job,
    // but not outside the session's.
    let nester = take(&provider, tree["nester handle"], tree["nester"] as u32);
    let nested_escapee = take(&nester, tree["nested escapee handle"], pid(NESTED));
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
    if let Some(hold) = &tab_hold {
        assert_eq!(hold.holds(&wrapper), matches!(above, Above::TabRootHeld));
        if matches!(above, Above::TabRootHeld) {
            hold.release().unwrap();
        }
    }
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
    assert!(
        exits_within(&nested_escapee, Duration::from_secs(5)),
        "the child started outside a nested job outlived the wrapper"
    );
    // The root was created by the test, outside the session's job, and is not in it.
    if first_role == "root" {
        assert!(
            first.try_wait().unwrap().is_none(),
            "the root ended with the session's job"
        );
    }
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

#[test]
fn the_session_job_nests_in_the_job_of_a_tab_host_that_still_holds_its_root() {
    absent_herdr_teardown_ends_the_providers_child(Above::TabRootHeld, true);
}

// A live owner whose Herdr terminal is absent, closed explicitly through the close transaction
// and the production Windows close: the decision grants the owner teardown, and a writer that
// ignores the lifecycle lock removes the Owner record while the teardown asks the core for the
// terminal, before the teardown reads the record again. The teardown refuses with the missing
// record's read error before it stops anything, and the close keeps the handle. The same
// sequence on 03fcb69 gives the same outcome.
#[test]
fn an_owner_record_removed_before_the_herdr_teardown_reads_it_again_stops_nothing() {
    use crate::native::terminal::close_authority::test_support::{Call, TestObservation};
    let mut wrapper = child("grandchild")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    let pid = wrapper.id();
    let owner = NativeSessionOwner {
        pid,
        windows_process_identity: Some(terminal::windows_process_identity(pid).unwrap()),
        ..complete_owner()
    };
    let fixture = Fixture::new("ready", &owner);
    fixture.remove();
    let path = fixture.store().record(CoreRecord::Owner).path().to_owned();
    let removed = path.clone();
    // The decision asks the core nothing here; the teardown's presence read is its first call.
    fixture
        .core
        .after_call("hello", move |_| fs::remove_file(&removed).unwrap());
    let handle = fixture
        .store()
        .record(CoreRecord::Terminal)
        .bytes()
        .unwrap();
    let dispatch = windows_dispatch::Dispatch::new(
        Adapter::with_core(fixture.console.clone()),
        Adapter::with_core(fixture.core.clone()),
    );
    let deadline = session::close::budget::close_deadline();
    let trace = std::cell::RefCell::new(Vec::<Call>::new());
    let error = session::close::close_for_cause(
        &fixture.store(),
        None,
        CloseCause::Explicit,
        deadline,
        attest_owner,
        |surface, reading| {
            TestObservation::on_close(
                &fixture.directory,
                SESSION,
                surface,
                CloseCause::Explicit,
                deadline,
                reading,
            )
            .with_trace(&trace)
            .with_owner_record(attest_owner)
            .with_proof(|| {
                Err(anyhow!(
                    "the live owner controls no present terminal (scripted)"
                ))
            })
            .with_presence(|| Ok(false))
            .close_windows(&dispatch)
        },
    )
    .unwrap_err();
    assert_eq!(
        error.to_string(),
        format!("failed to read {}", path.display())
    );
    assert_eq!(
        error
            .root_cause()
            .downcast_ref::<std::io::Error>()
            .map(std::io::Error::kind),
        Some(std::io::ErrorKind::NotFound)
    );
    // The decision judged the record the transaction read, which was still in place.
    assert_eq!(
        trace
            .borrow()
            .iter()
            .filter(|call| call.name == "read-owner")
            .count(),
        1
    );
    assert_eq!(fixture.core.methods(), ["connect", "hello", "terminal.get"]);
    let store = fixture.store();
    assert_eq!(store.status().unwrap().state, SessionState::Ready);
    assert_eq!(store.record(CoreRecord::Terminal).bytes().unwrap(), handle);
    assert!(store.closed_if_present().unwrap().is_none());
    assert!(!path.exists());
    assert!(
        wrapper.try_wait().unwrap().is_none(),
        "the teardown ended the recorded wrapper"
    );
    assert_eq!(fixture.mutations(), (0, 0));
    drop(wrapper.stdin.take());
    wrapper.wait().unwrap();
}
