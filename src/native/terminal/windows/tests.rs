use super::security::private_sddl;
use super::{
    build_console_input_records, console_command_line, console_creation_flags,
    open_recorded_incarnation, query_process_identity, query_process_identity_from_handle,
    resolve_executable_from_path, verify_process_identity,
};
use crate::native::clock::FakeClock;
use crate::native::console_control;
use crate::native::held_child::HeldChild;
use crate::native::session::primitives::write_json_atomic;
use crate::native::session::test_support::{
    SESSION_OWNER_FILE, TERMINAL_CLOSING_FILE, TERMINAL_HANDLE_FILE,
};
#[cfg(windows)]
use crate::native::terminal::ownership::current_native_session_owner;
#[cfg(windows)]
use crate::native::terminal::ownership::verified_windows_native_owner;
use crate::native::terminal::windows_console_handle_path;
use crate::native::{provider_process, terminal};
use std::fs;
use std::os::windows::{
    io::{AsRawHandle, FromRawHandle, OwnedHandle},
    process::CommandExt,
};
use std::path::Path;
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::{TRUE, WAIT_OBJECT_0};
use windows_sys::Win32::Globalization::{CSTR_LESS_THAN, CompareStringOrdinal};
use windows_sys::Win32::Storage::FileSystem::SYNCHRONIZE;
use windows_sys::Win32::System::Console::INPUT_RECORD;
use windows_sys::Win32::System::Threading::{
    CREATE_SUSPENDED, OpenProcess, PROCESS_TERMINATE, WaitForSingleObject,
};
use windows_sys::Win32::UI::WindowsAndMessaging::WM_CLOSE;

#[test]
fn dialog_decision_sends_only_when_screen_text_matches() {
    let screen = "Trust this folder?\n> Yes  No\n";
    assert_eq!(
        super::dialog_decision(screen, screen),
        super::DialogDecision::Send
    );
}

#[test]
fn dialog_decision_rejects_a_single_changed_cell() {
    let screen = "Trust this folder?\n> Yes  No\n";
    for (index, byte) in screen.bytes().enumerate() {
        if byte == b'\n' {
            continue;
        }
        let mut changed = screen.as_bytes().to_vec();
        changed[index] = b'X';
        assert_eq!(
            super::dialog_decision(screen, std::str::from_utf8(&changed).unwrap()),
            super::DialogDecision::Changed,
            "cell {index}"
        );
    }
}

#[test]
fn managed_console_removes_inherited_term_before_starting_the_bridge() {
    let command = console_command_line("Write-Output 'bridge'");

    assert!(command.contains("Remove-Item Env:TERM"));
    assert!(command.ends_with("Write-Output 'bridge'"));
}

#[test]
fn powershell_resolution_uses_only_absolute_path_entries() {
    let directory = tempfile::tempdir().unwrap();
    let relative = directory.path().join("relative");
    let trusted = directory.path().join("trusted");
    fs::create_dir_all(&relative).unwrap();
    fs::create_dir_all(&trusted).unwrap();
    fs::write(relative.join("pwsh.exe"), b"planted").unwrap();
    fs::write(trusted.join("pwsh.exe"), b"trusted").unwrap();

    let path = std::env::join_paths([std::path::Path::new("relative"), trusted.as_path()]).unwrap();
    assert_eq!(
        resolve_executable_from_path("pwsh.exe", &path).unwrap(),
        trusted.join("pwsh.exe").canonicalize().unwrap()
    );
}

#[test]
fn console_launch_is_suspended_until_process_identity_is_recorded() {
    assert_ne!(console_creation_flags() & CREATE_SUSPENDED, 0);
}

#[test]
fn a_managed_surface_is_shown_without_being_activated() {
    use windows_sys::Win32::System::Threading::{STARTF_USESHOWWINDOW, STARTUPINFOW};
    use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNOACTIVATE;

    let startup = super::console_startup_info();
    assert_eq!(startup.cb as usize, std::mem::size_of::<STARTUPINFOW>());
    assert_eq!(startup.dwFlags, STARTF_USESHOWWINDOW);
    assert_eq!(i32::from(startup.wShowWindow), SW_SHOWNOACTIVATE);
}

#[test]
fn a_screen_row_holds_fewer_characters_than_cells_when_some_are_full_width() {
    // "한글" fills four of six cells; the console returns it as two characters, followed
    // by the two blank cells, and leaves the rest of the buffer untouched.
    let mut cells = "한글  ".encode_utf16().collect::<Vec<_>>();
    cells.resize(6, 0);

    assert_eq!(super::screen_row(&cells, 4).unwrap(), "한글  ");
    assert_eq!(super::screen_row(&cells, 0).unwrap(), "");
    assert!(super::screen_row(&cells, 7).is_err());
}

#[test]
fn startup_cleanup_rejects_unconfirmed_process_termination() {
    let handle = unsafe { OpenProcess(SYNCHRONIZE, 0, std::process::id()) };
    assert!(!handle.is_null());
    let handle = unsafe { OwnedHandle::from_raw_handle(handle) };

    let error = super::terminate_process_until(
        handle.as_raw_handle(),
        Instant::now() + Duration::from_millis(50),
    )
    .unwrap_err();

    assert!(error.to_string().contains("managed Windows console"));
    assert!(agent_bridge::process_is_alive(std::process::id()));
}

#[test]
fn startup_cleanup_waits_for_the_suspended_process_to_exit() {
    let mut child = HeldChild::spawn(
        std::process::Command::new(std::env::var_os("ComSpec").unwrap())
            .args(["/d", "/c", "ping -n 30 127.0.0.1 >nul"])
            .creation_flags(CREATE_SUSPENDED),
    );

    super::terminate_process_until(
        child.as_raw_handle(),
        Instant::now() + Duration::from_secs(2),
    )
    .unwrap();

    assert!(child.try_wait().unwrap().is_some());
}

// The exit code of a test child that the code under test should have ended. It waits on the
// creation handle for at most ten seconds, so a child left running fails the test, and is ended
// when it is dropped, instead of stalling the serial suite.
fn exit_code(child: &mut HeldChild, role: &str) -> Option<i32> {
    let waited = unsafe { WaitForSingleObject(child.as_raw_handle(), 10_000) };
    assert_eq!(
        waited,
        WAIT_OBJECT_0,
        "the {role} {} did not exit",
        child.id()
    );
    child.try_wait().unwrap().unwrap().code()
}

// A suspended process, ended when it is dropped, with the handle that a close retains for every
// console process.
fn console_process() -> (HeldChild, super::ConsoleProcess) {
    let child = HeldChild::spawn(
        std::process::Command::new(std::env::var_os("ComSpec").unwrap())
            .args(["/d", "/c", "ping -n 30 127.0.0.1 >nul"])
            .creation_flags(CREATE_SUSPENDED),
    );
    let process = listed(&child);
    (child, process)
}

#[test]
fn a_close_ends_the_tab_host_last_and_without_a_failure_code() {
    let (mut other, other_process) = console_process();
    let (mut root, root_process) = console_process();
    let (mut host, host_process) = console_process();
    let (root_pid, host_pid) = (root.id(), host.id());
    // In the order a console lists them: the host of a tab comes first.
    let processes = [host_process, root_process, other_process];

    super::terminate_console_processes(&processes, Some(root_pid), None, Some(host_pid)).unwrap();

    // Windows Terminal closes a tab whose own process ended without a failure code.
    assert_eq!(exit_code(&mut host, "host"), Some(0));
    assert_eq!(exit_code(&mut root, "root"), Some(1));
    assert_eq!(exit_code(&mut other, "other"), Some(1));

    // A console window has no host: every process ends with the failure code.
    let (mut root, root_process) = console_process();
    let (mut other, other_process) = console_process();
    let root_pid = root.id();
    super::terminate_console_processes(&[root_process, other_process], Some(root_pid), None, None)
        .unwrap();
    assert_eq!(exit_code(&mut root, "root"), Some(1));
    assert_eq!(exit_code(&mut other, "other"), Some(1));
}

fn change_ascii_path_case(path: &mut str) {
    if path.bytes().any(|byte| byte.is_ascii_lowercase()) {
        path.make_ascii_uppercase();
    } else {
        path.make_ascii_lowercase();
    }
}

#[test]
fn the_tab_host_is_the_console_process_that_recorded_itself() {
    let (mut host, host_process) = console_process();
    let (mut root, root_process) = console_process();
    let recorded = (host.id(), query_process_identity(host.id()).unwrap());
    let in_tab = [root_process, host_process];

    assert_eq!(
        super::tab_host_among(&in_tab, Some(&recorded)).unwrap(),
        Some(host.id())
    );
    let mut different_case = recorded.clone();
    change_ascii_path_case(&mut different_case.1.executable_path);
    assert_ne!(different_case, recorded);
    assert_eq!(
        super::tab_host_among(&in_tab, Some(&different_case)).unwrap(),
        Some(host.id())
    );
    // A console window has no host, and neither has a session whose host did not
    // record itself.
    assert_eq!(super::tab_host_among(&in_tab, None).unwrap(), None);
    // The host has left the console, as it does once the root has attached.
    assert_eq!(
        super::tab_host_among(&in_tab[..1], Some(&recorded)).unwrap(),
        None
    );
    // Another process has the pid that the host once had.
    let mut reused = recorded.clone();
    reused.1.creation_time = reused.1.creation_time.wrapping_add(1);
    assert_eq!(super::tab_host_among(&in_tab, Some(&reused)).unwrap(), None);
    // A running host whose identity cannot be read may be the host: the close goes no further.
    let refused = IdentityReadsRefused::new(|| {});
    assert!(super::tab_host_among(&in_tab, Some(&recorded)).is_err());
    drop(refused);

    for process in [&mut host, &mut root] {
        process.kill().unwrap();
        process.wait().unwrap();
    }
    // A host that has ended is not ended again, whatever its identity read says.
    let _refused = IdentityReadsRefused::new(|| {});
    assert_eq!(
        super::tab_host_among(&in_tab, Some(&recorded)).unwrap(),
        None
    );
}

#[test]
fn console_close_uses_the_window_close_message_instead_of_ctrl_break() {
    assert_eq!(super::console_close_message(), WM_CLOSE);
    assert_ne!(
        super::console_close_message(),
        windows_sys::Win32::System::Console::CTRL_BREAK_EVENT
    );
}

#[test]
fn process_identity_rejects_reused_pid_creation_time() {
    let pid = std::process::id();
    let identity = query_process_identity(pid).unwrap();
    verify_process_identity(pid, &identity).unwrap();
    let reused = super::WindowsProcessIdentity {
        creation_time: identity.creation_time.wrapping_add(1),
        ..identity
    };
    assert!(verify_process_identity(pid, &reused).is_err());
}

#[test]
fn verified_control_handle_retains_the_exact_process_object_after_exit() {
    let mut child = std::process::Command::new(super::powershell_executable().unwrap())
        .args([
            "-NoLogo",
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            "Start-Sleep -Seconds 30",
        ])
        .spawn()
        .unwrap();
    let identity = query_process_identity(child.id()).unwrap();
    let retained = open_recorded_incarnation(child.id(), &identity, 0)
        .unwrap()
        .unwrap();
    assert_eq!(
        query_process_identity_from_handle(retained.as_raw_handle()).unwrap(),
        identity
    );

    child.kill().unwrap();
    child.wait().unwrap();

    assert_eq!(
        unsafe { WaitForSingleObject(retained.as_raw_handle(), 0) },
        WAIT_OBJECT_0
    );
}

#[test]
fn invalid_console_pid_is_an_error_for_retain_and_terminate() {
    let identity = query_process_identity(std::process::id()).unwrap();
    for error in [
        open_recorded_incarnation(0, &identity, 0).unwrap_err(),
        super::terminate_by_identity(0, &identity, Instant::now()).unwrap_err(),
    ] {
        assert_eq!(
            error.root_cause().to_string(),
            "invalid Windows console pid"
        );
    }
}

#[test]
fn conflicting_console_image_fails_retain_and_terminate() {
    let (mut root, _pinned) = console_process();
    let mut identity = query_process_identity(root.id()).unwrap();
    identity.executable_path.push_str(".different");
    for error in [
        open_recorded_incarnation(root.id(), &identity, 0).unwrap_err(),
        super::terminate_by_identity(root.id(), &identity, Instant::now()).unwrap_err(),
    ] {
        assert_eq!(
            error.root_cause().to_string(),
            "Windows console process executable identity changed"
        );
    }
    assert!(root.try_wait().unwrap().is_none());
}

#[test]
fn missing_console_process_converges_to_the_standard_missing_result() {
    let mut child = std::process::Command::new("cmd")
        .args(["/C", "exit", "0"])
        .spawn()
        .unwrap();
    let pid = child.id();
    child.wait().unwrap();
    let identity = super::WindowsProcessIdentity {
        creation_time: 0,
        executable_path: String::new(),
    };
    assert!(
        open_recorded_incarnation(pid, &identity, 0)
            .unwrap()
            .is_none()
    );
    super::terminate_by_identity(pid, &identity, Instant::now()).unwrap();
}

thread_local! {
    static REFUSE_IDENTITY_READS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static REFUSED_READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static ENDING: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
}

// Runs the armed trigger once, at whichever the exit wait reaches first: a refused image-path
// query or the start of the blocking wait.
fn trigger_ending() {
    if let Some(trigger) = ENDING.with(|slot| slot.borrow_mut().take()) {
        trigger();
    }
}

// Asked by every image-path query: whether it is refused with access denied on this thread.
// Each refusal is counted.
pub(super) fn identity_reads_refused() -> bool {
    let refused = REFUSE_IDENTITY_READS.with(std::cell::Cell::get);
    if refused {
        REFUSED_READS.with(|count| count.set(count.get() + 1));
        trigger_ending();
    }
    refused
}

// Raised by the close's exit wait just before it starts.
pub(super) fn before_console_exit_wait() {
    trigger_ending();
}

// While it is held, every image-path query of this thread is refused with access denied, as
// Windows refuses one of a process that is ending, and counted, and `then` runs once, from
// inside the exit wait (see `trigger_ending`).
pub(super) struct IdentityReadsRefused;

impl IdentityReadsRefused {
    pub(super) fn new(then: impl FnOnce() + 'static) -> Self {
        REFUSE_IDENTITY_READS.with(|refused| refused.set(true));
        REFUSED_READS.with(|count| count.set(0));
        ENDING.with(|slot| *slot.borrow_mut() = Some(Box::new(then)));
        Self
    }

    // The image-path queries refused since it was taken.
    fn refused_reads(&self) -> usize {
        REFUSED_READS.with(std::cell::Cell::get)
    }
}

impl Drop for IdentityReadsRefused {
    fn drop(&mut self) {
        REFUSE_IDENTITY_READS.with(|refused| refused.set(false));
        ENDING.with(|slot| *slot.borrow_mut() = None);
    }
}

// The exit wait of this revision for a process held open, with its PID and recorded identity.
fn wait_for_exit_of(
    _pid: u32,
    _identity: &super::WindowsProcessIdentity,
    held: &OwnedHandle,
) -> anyhow::Result<()> {
    super::wait_for_console_process_exit(held)
}

// Windows can refuse the identity read of a process that is ending (access denied for its image
// path, seen on the Windows CI runner, #497). The close's exit wait reads no identity: it waits
// on the handle the close holds. The child still runs when the wait is entered and is ended from
// inside it, at the first refused image-path query or at the start of the blocking wait,
// whichever comes first; the wait must then succeed without having queried an image path.
#[test]
fn the_exit_wait_reads_no_identity_of_the_process_it_waits_for() {
    let (mut exiting, _pin) = console_process();
    let pid = exiting.id();
    let identity = query_process_identity(pid).unwrap();
    let held = listed(&exiting).handle;
    let ending = exiting.handle(PROCESS_TERMINATE | SYNCHRONIZE);
    let refused = IdentityReadsRefused::new(move || end_now(&ending));
    assert!(
        exiting.try_wait().unwrap().is_none(),
        "the child ended before the wait"
    );
    wait_for_exit_of(pid, &identity, &held).unwrap();
    assert_eq!(refused.refused_reads(), 0, "the wait read an identity");
    assert_eq!(exit_code(&mut exiting, "exiting"), Some(7));
}

thread_local! {
    static EXIT_WAITS: std::cell::RefCell<Option<Vec<(usize, u32)>>> = const { std::cell::RefCell::new(None) };
}

// Asked by the close's exit wait for its bound. While a test records them, each handle and
// bound is recorded and the wait polls instead.
pub(super) fn console_exit_wait(process: &OwnedHandle, millis: u32) -> u32 {
    EXIT_WAITS.with(|slot| match slot.borrow_mut().as_mut() {
        Some(waits) => {
            waits.push((process.as_raw_handle() as usize, millis));
            0
        }
        None => millis,
    })
}

// A held process that does not exit within five seconds times out, with nothing about an
// identity read in the failure. The wait asks Windows for five seconds on the held handle; the
// test records that request and polls the process instead of spending the five seconds.
#[test]
fn the_exit_wait_times_out_on_a_held_process_that_does_not_exit() {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            EXIT_WAITS.with(|slot| *slot.borrow_mut() = None);
        }
    }
    let (mut running, _pin) = console_process();
    let held = listed(&running).handle;
    let _refused = IdentityReadsRefused::new(|| {});
    let _reset = Reset;
    EXIT_WAITS.with(|slot| *slot.borrow_mut() = Some(Vec::new()));
    let error = super::wait_for_console_process_exit(&held).unwrap_err();
    assert_eq!(
        format!("{error:#}"),
        "managed Windows console did not close within 5 seconds"
    );
    EXIT_WAITS.with(|slot| {
        assert_eq!(
            slot.borrow().as_deref(),
            Some(&[(held.as_raw_handle() as usize, 5_000)][..])
        )
    });
    assert!(running.try_wait().unwrap().is_none());
}

// A PID that names a process created at another time is a reused PID: the recorded
// incarnation has ended, as the console root presence probe says.
#[test]
fn a_reused_pid_is_an_ended_incarnation() {
    let pid = std::process::id();
    let mut identity = query_process_identity(pid).unwrap();
    assert!(
        open_recorded_incarnation(pid, &identity, 0)
            .unwrap()
            .is_some()
    );
    identity.creation_time += 1;
    assert!(
        open_recorded_incarnation(pid, &identity, 0)
            .unwrap()
            .is_none()
    );
}

#[test]
fn submission_return_waits_until_the_console_input_buffer_is_drained() {
    let start = Instant::now();
    let mut clock = FakeClock::new(start);
    let mut pending = [3, 2, 0].into_iter();
    let mut calls = 0;
    super::wait_for_console_input_drain_with(
        || {
            calls += 1;
            Ok(pending.next().unwrap())
        },
        start + Duration::from_secs(1),
        Duration::from_millis(50),
        &mut clock,
    )
    .unwrap();
    assert_eq!(calls, 3);
    assert_eq!(pending.next(), None);
    assert_eq!(clock.slept, Duration::from_millis(100));
}

#[test]
fn submission_return_drain_times_out_at_the_deadline_as_uncertain() {
    let start = Instant::now();
    let deadline = start + Duration::from_millis(100);
    let mut clock = FakeClock::new(start);
    let mut calls = 0;
    let error = super::wait_for_console_input_drain_with(
        || {
            calls += 1;
            Ok(3)
        },
        deadline,
        Duration::from_millis(60),
        &mut clock,
    )
    .unwrap_err();
    assert_eq!(calls, 2);
    assert_eq!(clock.slept, Duration::from_millis(100));
    assert_eq!(
        error.to_string(),
        "Windows console input was not consumed before the submission Return"
    );
    assert!(!console_control::helper_proves_no_input(&error.to_string()));
}

#[test]
fn submission_return_drain_checks_the_deadline_before_reading_pending_count() {
    let deadline = Instant::now() + Duration::from_secs(1);
    for (now, expected_calls) in [
        (deadline - Duration::from_nanos(1), 1),
        (deadline, 0),
        (deadline + Duration::from_nanos(1), 0),
    ] {
        let mut clock = FakeClock::new(now);
        let mut calls = 0;
        let result = super::wait_for_console_input_drain_with(
            || {
                calls += 1;
                Ok(0)
            },
            deadline,
            Duration::from_millis(50),
            &mut clock,
        );
        assert_eq!(calls, expected_calls);
        assert_eq!(result.is_ok(), expected_calls == 1);
        assert_eq!(clock.slept, Duration::ZERO);
    }
}

#[test]
fn submission_return_drain_accepts_zero_pending_without_a_post_read_deadline_check() {
    let start = Instant::now();
    let deadline = start + Duration::from_secs(1);
    for read_finished in [deadline, deadline + Duration::from_nanos(1)] {
        let mut clock = FakeClock::new(start);
        let now = clock.shared();
        super::wait_for_console_input_drain_with(
            || {
                now.set(read_finished);
                Ok(0)
            },
            deadline,
            Duration::from_millis(50),
            &mut clock,
        )
        .unwrap();
        assert_eq!(clock.slept, Duration::ZERO);
    }
}

#[test]
fn submission_return_drain_pending_error_exits_without_sleep_or_retry() {
    let start = Instant::now();
    let mut clock = FakeClock::new(start);
    let mut calls = 0;
    let error = super::wait_for_console_input_drain_with(
        || {
            calls += 1;
            anyhow::bail!("count unavailable");
        },
        start + Duration::from_secs(1),
        Duration::from_millis(50),
        &mut clock,
    )
    .unwrap_err();
    assert_eq!(calls, 1);
    assert_eq!(clock.slept, Duration::ZERO);
    assert_eq!(error.to_string(), "count unavailable");
}

#[test]
fn codex_paste_confirmation_and_submission_are_delayed_from_the_text_batch() {
    let immediate = super::super::windows_budget::windows_console_immediate_submit_count(2);
    let initial_records =
        build_console_input_records("prompt", immediate, super::ConsoleNewline::ShiftReturn);
    assert_eq!(return_key_down_count(&initial_records), 0);

    let delayed_batches = (immediate..2)
        .map(|_| build_console_input_records("", 1, super::ConsoleNewline::ShiftReturn))
        .collect::<Vec<_>>();
    assert_eq!(delayed_batches.len(), 2);
    assert!(
        delayed_batches
            .iter()
            .all(|records| return_key_down_count(records) == 1)
    );

    let records = &delayed_batches[0];
    let down = unsafe { records[records.len() - 2].Event.KeyEvent };
    let up = unsafe { records[records.len() - 1].Event.KeyEvent };
    assert_eq!(down.bKeyDown, 1);
    assert_eq!(up.bKeyDown, 0);
    assert_eq!(down.wVirtualKeyCode, 0x0d);
    assert_eq!(down.wVirtualScanCode, 0x1c);
    assert_eq!(unsafe { down.uChar.UnicodeChar }, u16::from(b'\r'));
}

#[test]
fn single_submit_provider_gets_one_return_key() {
    let records = build_console_input_records("prompt", 1, super::ConsoleNewline::LineFeed);
    assert_eq!(
        records
            .iter()
            .filter(|record| unsafe {
                record.Event.KeyEvent.bKeyDown == 1 && record.Event.KeyEvent.wVirtualKeyCode == 0x0d
            })
            .count(),
        1
    );
}

fn return_key_down_count(records: &[INPUT_RECORD]) -> usize {
    records
        .iter()
        .filter(|record| unsafe {
            record.Event.KeyEvent.bKeyDown == 1 && record.Event.KeyEvent.wVirtualKeyCode == 0x0d
        })
        .count()
}

#[test]
fn private_acl_is_one_protected_current_user_entry() {
    assert_eq!(
        private_sddl("S-1-5-21-1", true),
        "D:P(A;OICI;FA;;;S-1-5-21-1)"
    );
    assert_eq!(private_sddl("S-1-5-21-1", false), "D:P(A;;FA;;;S-1-5-21-1)");
}

// Windows keeps `AB_REVIEW_SS` and `AB_REVIEW_ß` apart, and a key built with Rust's
// `to_uppercase` merged them (#148). ASCII case variants stay one variable, the hidden
// `=C:` name stays, and the block is in the order of the system's own comparison.
#[test]
fn environment_block_compares_names_as_windows_does() {
    let variables = [
        ("path", "C:\\lower"),
        ("AB_REVIEW_ß", "sharp-s"),
        ("=C:", "C:\\"),
        ("AB_REVIEW_SS", "double-s"),
        ("ab_review_case", "lower-case"),
        ("PATH", "C:\\upper"),
    ]
    .map(|(name, value)| {
        (
            std::ffi::OsString::from(name),
            std::ffi::OsString::from(value),
        )
    });
    let block = super::tab::environment_block_from(variables, None);

    let entries = block
        .strip_suffix(&[0, 0])
        .expect("the block ends with two NULs")
        .split(|unit| *unit == 0)
        .map(|entry| {
            // A hidden name begins with `=`, so the separator is the first `=` after it.
            let separator = 1 + entry[1..]
                .iter()
                .position(|unit| *unit == u16::from(b'='))
                .expect("every entry has a value");
            (
                String::from_utf16(&entry[..separator]).unwrap(),
                String::from_utf16(&entry[separator + 1..]).unwrap(),
            )
        })
        .collect::<Vec<_>>();
    let names = entries
        .iter()
        .map(|(name, _)| name.as_str())
        .collect::<Vec<_>>();
    assert_eq!(names.len(), 5, "{entries:?}");
    assert_eq!(
        names[..4],
        ["=C:", "ab_review_case", "AB_REVIEW_SS", "AB_REVIEW_ß"]
    );
    // The later of two names that Windows treats as one is kept, with its own spelling.
    assert_eq!(
        entries[4],
        ("PATH".to_owned(), "C:\\upper".to_owned()),
        "{entries:?}"
    );
    let value = |name: &str| {
        entries
            .iter()
            .find(|(entry, _)| entry == name)
            .map(|(_, value)| value.as_str())
    };
    assert_eq!(value("AB_REVIEW_SS"), Some("double-s"));
    assert_eq!(value("AB_REVIEW_ß"), Some("sharp-s"));
    assert_eq!(value("=C:"), Some("C:\\"));
    for pair in names.windows(2) {
        let [first, second] =
            [pair[0], pair[1]].map(|name| name.encode_utf16().collect::<Vec<_>>());
        let order = unsafe {
            CompareStringOrdinal(
                first.as_ptr(),
                first.len() as i32,
                second.as_ptr(),
                second.len() as i32,
                TRUE,
            )
        };
        assert_eq!(order, CSTR_LESS_THAN, "{pair:?}");
    }
}

type TerminationLog = (usize, Vec<(u32, u32)>);
thread_local! {
    static TERMINATIONS: std::cell::RefCell<Option<TerminationLog>> = const { std::cell::RefCell::new(None) };
}

pub(super) fn after_console_termination(pid: u32, code: u32) -> anyhow::Result<()> {
    TERMINATIONS.with(|slot| {
        if let Some((limit, seen)) = slot.borrow_mut().as_mut() {
            seen.push((pid, code));
            if seen.len() == *limit {
                anyhow::bail!("helper interrupted after process termination");
            }
        }
        Ok(())
    })
}

type AttachRefusal = Box<dyn FnMut(u32) -> std::io::Error>;
thread_local! {
    static ATTACH_REFUSAL: std::cell::RefCell<Option<AttachRefusal>> = const { std::cell::RefCell::new(None) };
}

// While it is held, every console attach of this thread is refused with what `refuse` returns
// for the pid, and the console of the test process is never freed.
struct AttachRefused;

impl Drop for AttachRefused {
    fn drop(&mut self) {
        ATTACH_REFUSAL.with(|slot| *slot.borrow_mut() = None);
    }
}

fn refuse_every_attach(refuse: impl FnMut(u32) -> std::io::Error + 'static) -> AttachRefused {
    ATTACH_REFUSAL.with(|slot| *slot.borrow_mut() = Some(Box::new(refuse)));
    AttachRefused
}

pub(super) fn attach_refusal(pid: u32) -> Option<std::io::Error> {
    ATTACH_REFUSAL.with(|slot| slot.borrow_mut().as_mut().map(|refuse| refuse(pid)))
}

pub(super) fn attach_refused() -> bool {
    ATTACH_REFUSAL.with(|slot| slot.borrow().is_some())
}

fn no_console() -> std::io::Error {
    std::io::Error::from_raw_os_error(windows_sys::Win32::Foundation::ERROR_INVALID_HANDLE as i32)
}

// A live owner recorded for the session directory `session-a`, and a live tab host.
fn bound_owner_and_host(directory: &Path) -> (HeldChild, HeldChild) {
    use crate::native::{session::Store, terminal::ownership::NativeSessionOwner};
    let (owner, _) = console_process();
    let (host, _) = console_process();
    crate::native::session::RecordStore::at(&directory.join("console-host-process.json"))
        .write_json(&serde_json::json!({ "schema": 1, "pid": host.id(), "identity": query_process_identity(host.id()).unwrap() })).unwrap();
    Store::open_unchecked(directory)
        .write_owner(&NativeSessionOwner {
            pid: owner.id(),
            managed_session_id: Some("session-a".into()),
            windows_process_identity: Some(query_process_identity(owner.id()).unwrap()),
            ..Default::default()
        })
        .unwrap();
    (owner, host)
}

// The console handle of session `session-a`, with this process as its root.
fn bound_root(root: u32) -> super::TerminalSession {
    super::TerminalSession::new(super::TerminalKind::WindowsConsole, root.to_string())
        .with_binding(Some("session-a".into()))
        .with_windows_identity(Some(query_process_identity(root).unwrap()))
}

// The root ends while the close attaches to its console: the close goes on through the
// session's live owner, attached to the same console. An owner whose console cannot be
// reached either stops the close there: nothing is ended, the tab host included, and the
// refusal names the owner.
#[test]
fn a_root_that_ends_while_the_close_attaches_hands_the_close_to_its_owner() {
    let directory = tempfile::tempdir().unwrap();
    let directory = directory.path().join("session-a");
    fs::create_dir(&directory).unwrap();
    let (mut owner, mut host) = bound_owner_and_host(&directory);
    let (root, _root_process) = console_process();
    let (root_pid, owner_pid) = (root.id(), owner.id());
    let session = bound_root(root_pid);
    let attempts = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    let mut root = Some(root);
    let _refused = refuse_every_attach({
        let attempts = attempts.clone();
        move |pid| {
            attempts.borrow_mut().push(pid);
            if let Some(mut root) = root.take() {
                root.kill().unwrap();
                root.wait().unwrap();
            }
            no_console()
        }
    });

    let error = super::console_control(
        super::ResolvedAction::Close,
        &session,
        &super::super::WindowsSessionRecords {
            directory: &directory,
            root_never_ran: false,
        },
    )
    .unwrap_err();

    assert_eq!(
        error.to_string(),
        format!(
            "failed to attach to the console of the managed session's owner {owner_pid}: {}",
            no_console()
        )
    );
    let attempts = attempts.borrow();
    assert_eq!(attempts.first(), Some(&root_pid), "{attempts:?}");
    assert!(attempts.len() > 1, "{attempts:?}");
    assert!(
        attempts[1..].iter().all(|pid| *pid == owner_pid),
        "{attempts:?}"
    );
    assert!(owner.try_wait().unwrap().is_none(), "the owner was ended");
    assert!(host.try_wait().unwrap().is_none(), "the tab host was ended");
}

// The owner ends while the close attaches through it, after the root: nothing of the session
// is left, so the recorded tab host is ended and the helper reports the session gone.
#[test]
fn an_owner_that_ends_while_the_close_attaches_leaves_the_session_ended() {
    let directory = tempfile::tempdir().unwrap();
    let directory = directory.path().join("session-a");
    fs::create_dir(&directory).unwrap();
    let (owner, mut host) = bound_owner_and_host(&directory);
    // Held, so that its PID names no other process after it has ended.
    let (mut root, _root_process) = console_process();
    let session = bound_root(root.id());
    root.kill().unwrap();
    root.wait().unwrap();
    let owner_pid = owner.id();
    let attempts = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    let mut owner = Some(owner);
    let _refused = refuse_every_attach({
        let attempts = attempts.clone();
        move |pid| {
            attempts.borrow_mut().push(pid);
            if let Some(mut owner) = owner.take() {
                owner.kill().unwrap();
                owner.wait().unwrap();
            }
            no_console()
        }
    });

    let error = super::console_control(
        super::ResolvedAction::Close,
        &session,
        &super::super::WindowsSessionRecords {
            directory: &directory,
            root_never_ran: false,
        },
    )
    .unwrap_err();

    assert!(
        console_control::helper_reports_missing(&error.to_string()),
        "{error:#}"
    );
    assert_eq!(*attempts.borrow(), [owner_pid]);
    assert_eq!(exit_code(&mut host, "host"), Some(0));
}

// A handle without the right to end the process: Windows refuses every termination through it,
// as it refuses one of a process that is already ending.
fn refused_termination_handle(pid: u32) -> OwnedHandle {
    use windows_sys::Win32::System::Threading::PROCESS_QUERY_LIMITED_INFORMATION;
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION | SYNCHRONIZE, 0, pid) };
    assert!(!handle.is_null());
    unsafe { OwnedHandle::from_raw_handle(handle) }
}

// Ends the process with exit code 7 through `process`, a handle of the test's own taken from
// the one it got when it created the process, and returns once the process has exited.
fn end_now(process: &OwnedHandle) {
    use windows_sys::Win32::System::Threading::TerminateProcess;
    assert_ne!(unsafe { TerminateProcess(process.as_raw_handle(), 7) }, 0);
    assert_eq!(
        unsafe { WaitForSingleObject(process.as_raw_handle(), 10_000) },
        WAIT_OBJECT_0
    );
}

type RefusedWaitHook = Box<dyn FnMut(u32)>;
thread_local! {
    static REFUSED_WAIT: std::cell::RefCell<Option<RefusedWaitHook>> = const { std::cell::RefCell::new(None) };
}

// Raised by the wait that follows a refused termination, with its bound in milliseconds,
// before the wait starts.
pub(super) fn refused_termination_wait(millis: u32) {
    REFUSED_WAIT.with(|slot| {
        if let Some(hook) = slot.borrow_mut().as_mut() {
            hook(millis);
        }
    });
}

// Records the bound of every wait after a refused termination on this thread while it is
// held, and runs `then` before each wait starts.
struct RefusedWaits(std::rc::Rc<std::cell::RefCell<Vec<u32>>>);

impl RefusedWaits {
    fn new(mut then: impl FnMut() + 'static) -> Self {
        let bounds = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let seen = bounds.clone();
        REFUSED_WAIT.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(move |millis| {
                seen.borrow_mut().push(millis);
                then();
            }))
        });
        Self(bounds)
    }

    fn bounds(&self) -> Vec<u32> {
        self.0.borrow().clone()
    }
}

impl Drop for RefusedWaits {
    fn drop(&mut self) {
        REFUSED_WAIT.with(|slot| *slot.borrow_mut() = None);
    }
}

// The bound the wait after a refused termination must have: one second, written here and not
// read from the production constant, so that a changed constant fails these tests.
const REQUIRED_REFUSED_WAIT_MS: u32 = 1_000;

thread_local! {
    static REFUSE_TERMINATIONS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

// Asked by `terminate_or_see_exit` before it requests a termination: whether Windows' refusal
// stands in for the request on this thread.
pub(super) fn termination_refused() -> bool {
    REFUSE_TERMINATIONS.with(std::cell::Cell::get)
}

// While it is held, every termination requested on this thread is refused as Windows refuses
// one of a process that is already ending, for a caller that opens its own handle.
struct TerminationsRefused;

impl TerminationsRefused {
    fn new() -> Self {
        REFUSE_TERMINATIONS.with(|refused| refused.set(true));
        Self
    }
}

impl Drop for TerminationsRefused {
    fn drop(&mut self) {
        REFUSE_TERMINATIONS.with(|refused| refused.set(false));
    }
}

// Windows refuses `TerminateProcess` on a member of a job whose last handle has closed until
// the member has exited (#461). After a refusal the close waits for the exit for one second,
// and a process that exits is no failure; one that keeps running fails the close. The process
// is ended only once that wait is about to start, so only the wait can see it exit.
#[test]
fn a_refused_termination_of_a_process_that_then_exits_is_no_failure() {
    let (mut exiting, _pin) = console_process();
    let process = super::ConsoleProcess {
        pid: exiting.id(),
        handle: refused_termination_handle(exiting.id()),
    };
    let ending = exiting.handle(PROCESS_TERMINATE | SYNCHRONIZE);
    let waits = RefusedWaits::new(move || end_now(&ending));
    super::terminate_console_processes(&[process], None, None, None).unwrap();
    assert_eq!(waits.bounds(), [REQUIRED_REFUSED_WAIT_MS]);
    assert_eq!(exit_code(&mut exiting, "exiting"), Some(7));
    drop(waits);

    let (mut running, _pin) = console_process();
    let process = super::ConsoleProcess {
        pid: running.id(),
        handle: refused_termination_handle(running.id()),
    };
    let waits = RefusedWaits::new(|| {});
    let error = super::terminate_console_processes(&[process], None, None, None).unwrap_err();
    assert_eq!(waits.bounds(), [REQUIRED_REFUSED_WAIT_MS]);
    assert_eq!(
        error.to_string(),
        format!("failed to terminate console process {}", running.id())
    );
    assert_eq!(
        error
            .downcast_ref::<std::io::Error>()
            .and_then(std::io::Error::raw_os_error),
        Some(windows_sys::Win32::Foundation::ERROR_ACCESS_DENIED as i32)
    );
    assert!(running.try_wait().unwrap().is_none());
}

// The Herdr teardown's stop of a pinned process holds the same rule: after a refused
// termination it waits one second, the close deadline being later, and a process that exits
// then has stopped on its own.
#[test]
fn a_pinned_process_that_exits_after_a_refused_termination_stopped_on_its_own() {
    use crate::native::terminal::close_authority::windows_herdr::PinnedProcess;
    let (mut exiting, _pin) = console_process();
    let pinned = refused_termination_handle(exiting.id());
    let ending = exiting.handle(PROCESS_TERMINATE | SYNCHRONIZE);
    let waits = RefusedWaits::new(move || end_now(&ending));
    assert!(
        !pinned
            .stop(Instant::now() + Duration::from_secs(30))
            .unwrap()
    );
    assert_eq!(waits.bounds(), [REQUIRED_REFUSED_WAIT_MS]);
    assert_eq!(exit_code(&mut exiting, "exiting"), Some(7));
}

// The close ends a stalled tab host with the same rule: after a refused termination it waits
// one second, without a close deadline, and a host that exits then is no failure.
#[test]
fn a_stalled_tab_host_that_exits_after_a_refused_termination_is_no_failure() {
    let (mut host, _pin) = console_process();
    let mut recorded = (host.id(), query_process_identity(host.id()).unwrap());
    let original = recorded.clone();
    change_ascii_path_case(&mut recorded.1.executable_path);
    assert_ne!(recorded, original);
    let ending = host.handle(PROCESS_TERMINATE | SYNCHRONIZE);
    let _refused = TerminationsRefused::new();
    let waits = RefusedWaits::new(move || end_now(&ending));
    let mut reused = recorded.clone();
    reused.1.creation_time += 1;
    super::end_tab_host(Some(&reused)).unwrap();
    let mut conflicting = recorded.clone();
    conflicting.1.executable_path.push_str(".different");
    super::end_tab_host(Some(&conflicting)).unwrap();
    assert!(waits.bounds().is_empty());
    super::end_tab_host(Some(&recorded)).unwrap();
    assert_eq!(waits.bounds(), [REQUIRED_REFUSED_WAIT_MS]);
    assert_eq!(exit_code(&mut host, "host"), Some(7));
}

// A console process as the close holds it: a handle with the access the close opens each PID the
// console listed with, taken here from the one the test got when it created the process.
fn listed(child: &HeldChild) -> super::ConsoleProcess {
    use windows_sys::Win32::System::Threading::PROCESS_QUERY_LIMITED_INFORMATION;
    super::ConsoleProcess {
        pid: child.id(),
        handle: child.handle(PROCESS_TERMINATE | PROCESS_QUERY_LIMITED_INFORMATION | SYNCHRONIZE),
    }
}

// The process the close attached by, as the close holds it.
fn anchor(child: &HeldChild, owner: bool) -> super::ConsoleAnchor {
    super::ConsoleAnchor {
        pid: child.id(),
        process: listed(child).handle,
        owner,
    }
}

// The process the close attached by can end before the close ends the console's processes:
// the window close message reaches it first. The other processes the console listed are
// ended all the same.
#[test]
fn the_close_ends_every_listed_process_after_the_one_it_attached_by_has_ended() {
    for owner in [false, true] {
        let (mut attached_by, _pin) = console_process();
        let (mut provider, _pin) = console_process();
        let anchor = anchor(&attached_by, owner);
        let processes = [listed(&attached_by), listed(&provider)];
        attached_by.kill().unwrap();
        attached_by.wait().unwrap();

        super::end_console_processes(&anchor, attached_by.id(), &processes, || None, None).unwrap();

        let ended = unsafe { WaitForSingleObject(provider.as_raw_handle(), 10_000) };
        assert_eq!(
            ended, WAIT_OBJECT_0,
            "owner {owner}: the provider still runs"
        );
        assert_eq!(
            exit_code(&mut provider, "provider"),
            Some(1),
            "owner {owner}"
        );
    }
}

// Once the root has ended and the close attaches by the owner, a listed process that holds
// the root's recorded PID is another process: it is asked to end before the owner, as every
// other process of the session is.
#[test]
fn a_listed_process_with_an_ended_roots_pid_is_not_ranked_as_the_root() {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            TERMINATIONS.with(|slot| *slot.borrow_mut() = None);
        }
    }
    let _reset = Reset;
    let (mut owner, _pin) = console_process();
    let (mut holder, _pin) = console_process();
    let anchor = anchor(&owner, true);
    let processes = [listed(&owner), listed(&holder)];
    TERMINATIONS.with(|slot| *slot.borrow_mut() = Some((usize::MAX, Vec::new())));

    super::end_console_processes(&anchor, holder.id(), &processes, || None, None).unwrap();

    TERMINATIONS.with(|slot| {
        assert_eq!(
            slot.borrow().as_ref().unwrap().1,
            [(holder.id(), 1), (owner.id(), 1)]
        )
    });
    assert_eq!(exit_code(&mut holder, "holder"), Some(1));
    assert_eq!(exit_code(&mut owner, "owner"), Some(1));
}

// A recorded root identity without its creation time proves nothing about the process that
// has its PID. The close refuses there: it reaches no console, through the root or the owner,
// and ends nothing.
#[test]
fn an_incomplete_root_identity_of_a_live_pid_ends_nothing() {
    let directory = tempfile::tempdir().unwrap();
    let directory = directory.path().join("session-a");
    fs::create_dir(&directory).unwrap();
    let (mut owner, mut host) = bound_owner_and_host(&directory);
    let (mut root, _root_process) = console_process();
    let mut identity = query_process_identity(root.id()).unwrap();
    identity.creation_time = 0;
    let session =
        super::TerminalSession::new(super::TerminalKind::WindowsConsole, root.id().to_string())
            .with_binding(Some("session-a".into()))
            .with_windows_identity(Some(identity));
    let attempts = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    let _refused = refuse_every_attach({
        let attempts = attempts.clone();
        move |pid| {
            attempts.borrow_mut().push(pid);
            no_console()
        }
    });

    let error = super::console_control(
        super::ResolvedAction::Close,
        &session,
        &super::super::WindowsSessionRecords {
            directory: &directory,
            root_never_ran: false,
        },
    )
    .unwrap_err();

    assert_eq!(
        error.to_string(),
        format!(
            "the recorded process identity of PID {} is incomplete",
            root.id()
        )
    );
    assert!(attempts.borrow().is_empty(), "{:?}", attempts.borrow());
    for (process, name) in [
        (&mut root, "root"),
        (&mut owner, "owner"),
        (&mut host, "tab host"),
    ] {
        assert!(
            process.try_wait().unwrap().is_none(),
            "the {name} was ended"
        );
    }
}

// A root that has ended leaves the console to the session's owner, and an owner record that
// cannot be read or decoded may name a live owner: the close stops there, ends nothing, the
// tab host included, and does not report the session gone.
#[test]
fn an_unreadable_owner_record_with_an_ended_root_ends_nothing() {
    use crate::native::session::owner::damaged_tests::{Damaged, owner_path, write_damaged_owner};
    use crate::native::terminal::ownership::NativeSessionOwner;
    for damage in ["directory", "malformed"] {
        let directory = tempfile::tempdir().unwrap();
        let directory = directory.path().join("session-a");
        fs::create_dir(&directory).unwrap();
        let (_owner, mut host) = bound_owner_and_host(&directory);
        fs::remove_file(owner_path(&directory)).unwrap();
        match damage {
            "directory" => write_damaged_owner(
                &directory,
                &NativeSessionOwner::default(),
                Damaged::Directory,
            ),
            _ => fs::write(owner_path(&directory), b"{").unwrap(),
        }
        let (mut root, _root_process) = console_process();
        let session = bound_root(root.id());
        root.kill().unwrap();
        root.wait().unwrap();
        let _refused = refuse_every_attach(|_| panic!("the close attached to a console"));

        let error = super::console_control(
            super::ResolvedAction::Close,
            &session,
            &super::super::WindowsSessionRecords {
                directory: &directory,
                root_never_ran: false,
            },
        )
        .unwrap_err();

        let message = error.to_string();
        assert!(
            message.starts_with(
                "The recorded Windows Console root has ended, and the session's owner record could not be read: "
            ) && message.ends_with(
                ". Nothing was ended; run `tabcli close-session session-a --explicit` again."
            ),
            "{damage}: {message}"
        );
        assert!(
            !console_control::helper_reports_missing(&message),
            "{damage}"
        );
        assert!(
            host.try_wait().unwrap().is_none(),
            "{damage}: the tab host was ended"
        );
    }
}

#[test]
fn close_deadline_partial_helper_keeps_descendants_before_root_and_host_last_zero() {
    for root_already_gone in [false, true] {
        let (mut other, other_process) = console_process();
        let (mut root, root_process) = console_process();
        let (mut host, host_process) = console_process();
        let (mut remaining, remaining_process) = console_process();
        let (root_pid, host_pid) = (root.id(), host.id());
        let expected = vec![
            (other.id(), 1),
            (remaining.id(), 1),
            (root_pid, 1),
            (host_pid, 0),
        ];
        let processes = [host_process, root_process, other_process, remaining_process];
        struct Reset;
        impl Drop for Reset {
            fn drop(&mut self) {
                TERMINATIONS.with(|slot| *slot.borrow_mut() = None);
            }
        }
        let _reset = Reset;
        let limit = if root_already_gone { 3 } else { 1 };
        TERMINATIONS.with(|slot| *slot.borrow_mut() = Some((limit, Vec::new())));
        let failure =
            super::terminate_console_processes(&processes, Some(root_pid), None, Some(host_pid))
                .unwrap_err();
        assert!(failure.to_string().contains("helper interrupted"));
        exit_code(&mut other, "other");
        if root_already_gone {
            exit_code(&mut remaining, "remaining");
            exit_code(&mut root, "root");
        } else {
            assert!(root.try_wait().unwrap().is_none());
        }
        assert!(host.try_wait().unwrap().is_none());
        // Settle terminated handles before retry, exactly the partial state a new
        // helper observes. The production sort and termination loop run both times.
        super::terminate_console_processes(&processes, Some(root_pid), None, Some(host_pid))
            .unwrap();
        assert_eq!(exit_code(&mut other, "other"), Some(1));
        assert_eq!(exit_code(&mut remaining, "remaining"), Some(1));
        assert_eq!(exit_code(&mut root, "root"), Some(1));
        assert_eq!(exit_code(&mut host, "host"), Some(0));
        TERMINATIONS.with(|slot| assert_eq!(slot.borrow().as_ref().unwrap().1, expected));
    }
}

// The owner ends after the provider it started, whatever the order the console lists them
// in, and before the root that started it; a root that has ended leaves the owner before
// the tab host.
#[test]
fn a_close_ends_the_owner_after_the_provider_and_before_the_root() {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            TERMINATIONS.with(|slot| *slot.borrow_mut() = None);
        }
    }
    let _reset = Reset;
    for root_gone in [false, true] {
        let (mut provider, provider_process) = console_process();
        let (mut owner, owner_process) = console_process();
        let (mut root, root_process) = console_process();
        let (mut host, host_process) = console_process();
        let (root_pid, owner_pid, host_pid) = (root.id(), owner.id(), host.id());
        let mut processes = vec![host_process, owner_process, provider_process];
        let mut expected = vec![
            (provider.id(), 1),
            (owner_pid, 1),
            (root_pid, 1),
            (host_pid, 0),
        ];
        if root_gone {
            root.kill().unwrap();
            root.wait().unwrap();
            expected.retain(|(pid, _)| *pid != root_pid);
        } else {
            processes.insert(1, root_process);
        }
        TERMINATIONS.with(|slot| *slot.borrow_mut() = Some((usize::MAX, Vec::new())));

        super::terminate_console_processes(
            &processes,
            Some(root_pid),
            Some(owner_pid),
            Some(host_pid),
        )
        .unwrap();

        TERMINATIONS.with(|slot| assert_eq!(slot.borrow().as_ref().unwrap().1, expected));
        assert_eq!(exit_code(&mut provider, "provider"), Some(1));
        assert_eq!(exit_code(&mut owner, "owner"), Some(1));
        assert_eq!(exit_code(&mut host, "host"), Some(0));
    }
}

#[test]
fn close_deadline_new_helper_observes_gone_root_and_ends_recorded_live_host() {
    let directory = tempfile::tempdir().unwrap();
    let (mut root, root_process) = console_process();
    let (mut host, _host_process) = console_process();
    let identity = query_process_identity(root.id()).unwrap();
    crate::native::session::RecordStore::at(&directory.path().join("console-host-process.json"))
        .write_json(&serde_json::json!({ "schema": 1, "pid": host.id(), "identity": query_process_identity(host.id()).unwrap() })).unwrap();
    let session =
        super::TerminalSession::new(super::TerminalKind::WindowsConsole, root.id().to_string())
            .with_windows_identity(Some(identity));
    super::terminate_console_processes(&[root_process], Some(root.id()), None, Some(host.id()))
        .unwrap();
    exit_code(&mut root, "root");
    assert!(host.try_wait().unwrap().is_none());
    // This returns before FreeConsole/AttachConsole: it cannot touch the test runner's console.
    let error = super::console_control(
        super::ResolvedAction::Close,
        &session,
        &super::super::WindowsSessionRecords {
            directory: directory.path(),
            root_never_ran: false,
        },
    )
    .unwrap_err();
    assert!(
        console_control::helper_reports_missing(&error.to_string()),
        "{error:#}"
    );
    assert_eq!(exit_code(&mut host, "host"), Some(0));
}

// A root that has ended leaves the console to the session's owner. An owner that may still
// run but cannot be verified stops the close: nothing is ended, the host of the tab included,
// and the helper does not report the session gone.
#[test]
fn a_gone_root_with_an_unverified_live_owner_ends_nothing() {
    use crate::native::{session::Store, terminal::ownership::NativeSessionOwner};
    let root_directory = tempfile::tempdir().unwrap();
    let directory = root_directory.path().join("session-a");
    fs::create_dir(&directory).unwrap();
    let (mut root, _root_process) = console_process();
    let (mut host, _host_process) = console_process();
    crate::native::session::RecordStore::at(&directory.join("console-host-process.json"))
        .write_json(&serde_json::json!({ "schema": 1, "pid": host.id(), "identity": query_process_identity(host.id()).unwrap() })).unwrap();
    let session =
        super::TerminalSession::new(super::TerminalKind::WindowsConsole, root.id().to_string())
            .with_binding(Some("session-a".into()))
            .with_windows_identity(Some(query_process_identity(root.id()).unwrap()));
    root.kill().unwrap();
    root.wait().unwrap();
    // The current process stands in for a live owner recorded with just a PID.
    let pid = std::process::id();
    Store::open_unchecked(&directory)
        .write_owner(&NativeSessionOwner {
            pid,
            managed_session_id: Some("session-a".into()),
            ..Default::default()
        })
        .unwrap();
    // This returns before FreeConsole/AttachConsole: it cannot touch the test runner's console.
    let error = super::console_control(
        super::ResolvedAction::Close,
        &session,
        &super::super::WindowsSessionRecords {
            directory: &directory,
            root_never_ran: false,
        },
    )
    .unwrap_err();
    assert_eq!(
        error.to_string(),
        format!(
            "The recorded Windows Console root has ended, and the recorded owner cannot be verified: The recorded owner PID {pid} is live, but its process identity was not recorded. End the console, then run `tabcli close-session session-a --explicit` again once process {pid} has ended."
        )
    );
    assert!(!console_control::helper_reports_missing(&error.to_string()));
    assert!(host.try_wait().unwrap().is_none(), "the tab host was ended");
}

#[test]
fn absent_console_close_settles_only_after_cleaning_the_bound_tab_host() {
    use crate::native::{
        close::close_session_surface,
        session::{
            CoreRecord, SessionState, Store, test_support::lifecycle::write_owned_terminal_state,
        },
        terminal::{close_authority::CloseCause, ownership::NativeSessionOwner},
    };
    for in_tab in [false, true] {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("session-retained");
        std::fs::create_dir(&path).unwrap();
        let (mut root, _pinned) = console_process();
        write_owned_terminal_state(&path, "working", root.id());
        let store = Store::open_unchecked(&path);
        let bytes = store.record(CoreRecord::Terminal).bytes().unwrap();
        std::fs::remove_file(store.record(CoreRecord::Owner).path()).unwrap();
        let close = || {
            close_session_surface(
                &path,
                "session-retained",
                None,
                CloseCause::Explicit,
                crate::native::session::close::budget::close_deadline(),
            )
        };
        let refused = close().unwrap_err();
        assert_eq!(
            refused.root_cause().to_string(),
            "The recorded Windows Console surface is still present. End it, then run `tabcli close-session session-retained --explicit` again."
        );
        assert_eq!(store.record(CoreRecord::Terminal).bytes().unwrap(), bytes);
        root.kill().unwrap();
        root.wait().unwrap();
        let mut host = None;
        if in_tab {
            let record_path = path.join("console-host-process.json");
            let record = crate::native::session::RecordStore::at(&record_path);
            record.write_private(b"{").unwrap();
            assert!(close().is_err());
            assert_eq!(store.record(CoreRecord::Terminal).bytes().unwrap(), bytes);
            let (child, _pin) = console_process();
            let identity = query_process_identity(child.id()).unwrap();
            record
                .write_json(
                    &serde_json::json!({ "schema": 1, "pid": child.id(), "identity": identity }),
                )
                .unwrap();
            host = Some(child);
        }
        // The current test process stands in for an owner recorded with just a PID.
        let pid = std::process::id();
        store
            .write_owner(&NativeSessionOwner {
                managed_session_id: Some("session-retained".into()),
                pid,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(
            close().unwrap_err().root_cause().to_string(),
            format!(
                "The recorded owner PID {pid} is live, but its process identity was not recorded"
            )
        );
        if let Some(child) = &mut host {
            assert!(child.try_wait().unwrap().is_none());
        }
        assert_eq!(store.record(CoreRecord::Terminal).bytes().unwrap(), bytes);
        std::fs::remove_file(store.record(CoreRecord::Owner).path()).unwrap();
        close().unwrap();
        if let Some(child) = &mut host {
            assert_eq!(child.try_wait().unwrap().and_then(|s| s.code()), Some(0));
        }
        assert_eq!(store.status().unwrap().state, SessionState::Closed);
        close().unwrap();
    }
}

// Restores the DACL that `deny_process_synchronize` returned, through the creation handle.
fn restore_process_security(child: &std::process::Child, original: &[u8]) {
    use windows_sys::Win32::Security::{DACL_SECURITY_INFORMATION, SetKernelObjectSecurity};
    assert_ne!(
        unsafe {
            SetKernelObjectSecurity(
                child.as_raw_handle(),
                DACL_SECURITY_INFORMATION,
                original.as_ptr().cast_mut().cast(),
            )
        },
        0,
        "{}",
        std::io::Error::last_os_error()
    );
}

// A recorded tab host that a close cannot inspect may still be stalled in its tab: the close
// ends nothing, settles nothing and keeps the handle, and a close that can inspect it ends it.
#[test]
fn an_uninspectable_tab_host_keeps_the_absent_console_bound() {
    use crate::native::{
        close::close_session_surface,
        session::{
            CoreRecord, SessionState, Store,
            test_support::lifecycle::{
                DisabledDebugPrivilege, deny_process_synchronize, write_owned_terminal_state,
            },
        },
        terminal::close_authority::CloseCause,
    };
    const CHILD: &str = "TABCLI_UNINSPECTABLE_TAB_HOST_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let running = std::thread::current();
        let name = running.name().expect("libtest names the running test");
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", name, "--nocapture", "--test-threads=1"])
            .env(CHILD, "1")
            .output()
            .unwrap();
        print!("{}", String::from_utf8_lossy(&output.stdout));
        crate::native::tests::assert_child_ran_this_test(&output);
        return;
    }
    let _privilege = DisabledDebugPrivilege::in_isolated_process(CHILD);
    for refusal in ["open", "identity read"] {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("session-retained");
        std::fs::create_dir(&path).unwrap();
        let (mut root, _root_pin) = console_process();
        write_owned_terminal_state(&path, "working", root.id());
        let store = Store::open_unchecked(&path);
        std::fs::remove_file(store.record(CoreRecord::Owner).path()).unwrap();
        root.kill().unwrap();
        root.wait().unwrap();
        let (mut host, _host_pin) = console_process();
        crate::native::session::RecordStore::at(&path.join("console-host-process.json"))
            .write_json(&serde_json::json!({
                "schema": 1, "pid": host.id(), "identity": query_process_identity(host.id()).unwrap()
            }))
            .unwrap();
        let bytes = store.record(CoreRecord::Terminal).bytes().unwrap();
        let close = || {
            close_session_surface(
                &path,
                "session-retained",
                None,
                CloseCause::Explicit,
                crate::native::session::close::budget::close_deadline(),
            )
        };
        let refused = if refusal == "open" {
            let original = deny_process_synchronize(&host);
            let refused = close();
            restore_process_security(&host, &original);
            refused
        } else {
            let _refused = IdentityReadsRefused::new(|| {});
            close()
        };
        let error = refused.expect_err(refusal);
        assert!(
            format!("{error:#}").contains("tab host"),
            "{refusal}: {error:#}"
        );
        assert!(host.try_wait().unwrap().is_none(), "{refusal}: host ended");
        assert_eq!(store.record(CoreRecord::Terminal).bytes().unwrap(), bytes);
        assert_ne!(store.status().unwrap().state, SessionState::Closed);

        close().unwrap();
        assert_eq!(host.try_wait().unwrap().and_then(|s| s.code()), Some(0));
        assert_eq!(store.status().unwrap().state, SessionState::Closed);
    }
}

#[test]
fn installed_console_owner_classifies_live_reused_ended_and_uninspectable_processes() {
    use crate::native::{
        process_identity::{Attested, Gone, ProcessObservation},
        session::test_support::lifecycle::{DisabledDebugPrivilege, deny_process_synchronize},
        terminal::{
            close_authority::{CloseObservation, Production},
            ownership::NativeSessionOwner,
        },
    };
    const CHILD: &str = "TABCLI_CONSOLE_OWNER_CLASSIFIER_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let running = std::thread::current();
        let name = running.name().expect("libtest names the running test");
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", name, "--nocapture", "--test-threads=1"])
            .env(CHILD, "1")
            .output()
            .unwrap();
        print!("{}", String::from_utf8_lossy(&output.stdout));
        crate::native::tests::assert_child_ran_this_test(&output);
        return;
    }
    let _privilege = DisabledDebugPrivilege::in_isolated_process(CHILD);
    let directory = tempfile::tempdir().unwrap();
    let session = super::TerminalSession::new(super::TerminalKind::WindowsConsole, "42".into());
    let observation = Production::new(
        directory.path(),
        "session-test",
        &session,
        crate::native::session::close::budget::close_deadline(),
    );
    let pid = std::process::id();
    let identity = query_process_identity(pid).unwrap();
    let owner = |pid, identity| NativeSessionOwner {
        managed_session_id: Some("session-test".into()),
        pid,
        windows_process_identity: identity,
        ..Default::default()
    };
    let classify = |identity| observation.console_owner(&owner(pid, Some(identity)));
    assert_eq!(
        classify(identity.clone()),
        ProcessObservation::Live(Attested::Incarnation)
    );
    let mut changed = identity.clone();
    changed.creation_time += 1;
    assert_eq!(
        classify(changed),
        ProcessObservation::Gone(Gone::Reused(format!("owner PID {pid} was reused")))
    );
    let mut changed = identity.clone();
    changed.executable_path.push_str(".different");
    assert_eq!(
        classify(changed),
        ProcessObservation::Unknown(
            "The recorded Windows owner executable identity changed".into()
        )
    );
    let mut incomplete = identity;
    incomplete.executable_path.clear();
    assert_eq!(
        classify(incomplete),
        ProcessObservation::Unknown(
            "The recorded Windows owner has an incomplete process identity".into()
        )
    );

    let (mut child, _pin) = console_process();
    let recorded = owner(
        child.id(),
        Some(query_process_identity(child.id()).unwrap()),
    );
    child.kill().unwrap();
    child.wait().unwrap();
    assert_eq!(
        observation.console_owner(&recorded),
        ProcessObservation::Gone(Gone::Exited)
    );

    let (restricted, _pin) = console_process();
    let pid = restricted.id();
    let identity = query_process_identity(pid).unwrap();
    let _original = deny_process_synchronize(&restricted);
    assert_eq!(
        observation.console_owner(&owner(pid, Some(identity))),
        ProcessObservation::Live(Attested::Incarnation)
    );
    // The Child handle was opened before the restriction and still reaps the private child.
    let error = super::process::observe_process_identity(pid).unwrap_err();
    assert_eq!(
        error
            .downcast_ref::<std::io::Error>()
            .unwrap()
            .raw_os_error(),
        Some(windows_sys::Win32::Foundation::ERROR_ACCESS_DENIED as i32)
    );
    assert_eq!(
        observation.console_owner(&owner(pid, None)),
        ProcessObservation::Unknown(format!("{error:#}"))
    );
}

#[test]
fn explicit_close_of_a_retained_console_preserves_the_gone_owner_diagnosis() {
    use crate::native::{
        close::close_session_surface,
        session::{
            CoreRecord, SessionState, Store, close, owner::attest_owner,
            test_support::lifecycle::write_owned_terminal_state,
        },
        terminal::{
            close_authority::CloseCause,
            ownership::{NativeSessionOwner, close_owned_surface},
        },
    };
    let id = "session-retained";
    for (reused, bound) in [(true, true), (false, true), (false, false)] {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join(id);
        std::fs::create_dir(&path).unwrap();
        let (mut root, _pin) = console_process();
        write_owned_terminal_state(&path, "working", root.id());
        let store = Store::open_unchecked(&path);
        root.kill().unwrap();
        root.wait().unwrap();
        let (mut host, _pin) = console_process();
        crate::native::session::RecordStore::at(&path.join("console-host-process.json"))
            .write_json(&serde_json::json!({"schema":1,"pid":host.id(),"identity":query_process_identity(host.id()).unwrap()})).unwrap();
        let pid = std::process::id();
        let identity = query_process_identity(pid).unwrap();
        let mut wrong_path = identity.clone();
        wrong_path.executable_path.push_str(".different");
        let mut owner = NativeSessionOwner {
            pid,
            managed_session_id: Some(id.into()),
            windows_process_identity: Some(wrong_path),
            ..Default::default()
        };
        store.write_owner(&owner).unwrap();
        let deadline = close::budget::close_deadline;
        let before = store.record(CoreRecord::Terminal).bytes().unwrap();
        let refused =
            close_session_surface(&path, id, None, CloseCause::Explicit, deadline()).unwrap_err();
        assert_eq!(
            refused.root_cause().to_string(),
            "The recorded Windows owner executable identity changed"
        );
        assert_eq!(store.record(CoreRecord::Terminal).bytes().unwrap(), before);
        assert!(host.try_wait().unwrap().is_none());

        if reused {
            let mut old = identity;
            old.creation_time += 1;
            owner.windows_process_identity = Some(old);
        } else {
            owner.pid = root.id();
            owner.windows_process_identity = store.terminal().unwrap().windows_identity().cloned();
        }
        owner.managed_session_id = bound.then(|| id.to_owned());
        store.write_owner(&owner).unwrap();
        let reason = if reused || !bound {
            let reason = "existing session diagnosis".to_owned();
            let mut status = store.status().unwrap();
            status.error = Some(reason.clone());
            store.write_status(&status).unwrap();
            reason
        } else {
            format!("native session process {} is no longer running", owner.pid)
        };
        let mut calls = 0;
        let budget = deadline();
        let result = close::close_for_cause(
            &store,
            None,
            CloseCause::Explicit,
            budget,
            attest_owner,
            |handle| {
                calls += 1;
                assert!(
                    host.try_wait().unwrap().is_none(),
                    "pre-close Repair ended the host"
                );
                close_owned_surface(&path, id, handle, CloseCause::Explicit, budget)
            },
        )
        .unwrap();
        assert_eq!(calls, 1, "pre-close Repair must retain the active console");
        assert_eq!(result, super::CloseOutcome::Missing);
        assert_eq!(host.try_wait().unwrap().and_then(|s| s.code()), Some(0));
        assert_eq!(store.status().unwrap().state, SessionState::Closed);
        assert_eq!(
            store.closed_if_present().unwrap().unwrap().error,
            Some(reason.clone())
        );
        close_session_surface(&path, id, None, CloseCause::Explicit, deadline()).unwrap();
        assert_eq!(
            store.closed_if_present().unwrap().unwrap().error,
            Some(reason)
        );
    }
}

// An owner record with another platform's fields grants no live-owner authority, yet an explicit
// close of a bound console still proves the owner gone from Windows itself and settles once the
// root is proved absent (#491). Attestation stays Unknown, so prune keeps the session.
#[test]
fn explicit_close_settles_a_conflicting_owner_record_once_owner_and_root_are_gone() {
    use crate::native::{
        close::close_session_surface,
        process_identity::ProcessObservation,
        session::{
            CoreRecord, Reader, SessionState, Store, owner::attest_owner,
            test_support::lifecycle::write_owned_terminal_state,
        },
        terminal::{close_authority::CloseCause, ownership::NativeSessionOwner},
    };
    let id = "session-conflict";
    // Exited with its identity, exited with only its PID, and a reused PID.
    for (identity_recorded, reused) in [(true, false), (false, false), (true, true)] {
        let case = format!("identity {identity_recorded}, reused {reused}");
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join(id);
        std::fs::create_dir(&path).unwrap();
        let (mut root, _root_pin) = console_process();
        write_owned_terminal_state(&path, "working", root.id());
        let store = Store::open_unchecked(&path);
        let (mut host, _host_pin) = console_process();
        crate::native::session::RecordStore::at(&path.join("console-host-process.json"))
            .write_json(&serde_json::json!({
                "schema": 1, "pid": host.id(), "identity": query_process_identity(host.id()).unwrap()
            }))
            .unwrap();
        let (mut owner_child, _owner_pin) = console_process();
        let mut identity = query_process_identity(owner_child.id()).unwrap();
        if reused {
            identity.creation_time += 1;
        }
        let owner = NativeSessionOwner {
            pid: owner_child.id(),
            managed_session_id: Some(id.into()),
            terminal_tty: Some("/dev/pts/7".into()),
            windows_process_identity: identity_recorded.then_some(identity),
            ..Default::default()
        };
        store.write_owner(&owner).unwrap();
        assert!(
            matches!(attest_owner(&owner).process, ProcessObservation::Unknown(_)),
            "{case}"
        );
        let bytes = store.record(CoreRecord::Terminal).bytes().unwrap();
        let close = || {
            close_session_surface(
                &path,
                id,
                None,
                CloseCause::Explicit,
                crate::native::session::close::budget::close_deadline(),
            )
        };
        let unchanged = |step: &str, host: &mut HeldChild| {
            assert_eq!(
                store.record(CoreRecord::Terminal).bytes().unwrap(),
                bytes,
                "{case}: {step}"
            );
            assert!(host.try_wait().unwrap().is_none(), "{case}: {step}");
            assert_ne!(
                store.status().unwrap().state,
                SessionState::Closed,
                "{case}: {step}"
            );
        };
        if !reused {
            // An owner that may still run is never closed over, whatever identity it has.
            let error = close().unwrap_err();
            unchanged(&format!("live owner: {error:#}"), &mut host);
            owner_child.kill().unwrap();
            owner_child.wait().unwrap();
        }
        // The owner is gone and the root still runs.
        let error = close().unwrap_err();
        assert!(
            format!("{error:#}").contains("surface is still present"),
            "{case}: {error:#}"
        );
        unchanged("live root", &mut host);
        root.kill().unwrap();
        root.wait().unwrap();

        close().unwrap();
        assert_eq!(
            host.try_wait().unwrap().and_then(|status| status.code()),
            Some(0),
            "{case}"
        );
        assert!(
            !store.record(CoreRecord::Terminal).present().unwrap(),
            "{case}"
        );
        assert_eq!(
            store.status().unwrap().state,
            SessionState::Closed,
            "{case}"
        );
        let reason = store.closed_if_present().unwrap().unwrap().error.unwrap();
        for fragment in [
            "owner record contains fields for another platform".to_owned(),
            crate::native::session::close::gone_owner_reason(owner.pid),
        ] {
            assert!(reason.contains(&fragment), "{case}: {reason}");
        }
        let closed = store.record(CoreRecord::Closed).bytes().unwrap();
        close().unwrap();
        assert_eq!(
            store.record(CoreRecord::Closed).bytes().unwrap(),
            closed,
            "{case}"
        );
        assert!(
            Reader::open_unchecked(&path)
                .native_owner_blocks_prune()
                .unwrap(),
            "{case}"
        );
    }
}

#[test]
fn console_newline_modes_preserve_text_and_plain_submission_records() {
    use super::ConsoleNewline;
    use windows_sys::Win32::System::Console::{KEY_EVENT, SHIFT_PRESSED};
    // Include adjacent/edge LF, tabs in the unchanged mode, and a surrogate pair.
    for (mode, input, submits) in [
        (ConsoleNewline::ShiftReturn, "a\nb", 2),
        (ConsoleNewline::ShiftReturn, "\n가😀\n\n", 0),
        (ConsoleNewline::LineFeed, "a\n\tb😀", 1),
    ] {
        let records = build_console_input_records(input, submits, mode);
        // One key-down and one key-up per BMP unit and per submission Return; a surrogate unit
        // is key-down only (#147).
        let mut expected = Vec::new();
        for unit in input.encode_utf16() {
            let soft = unit == u16::from(b'\n') && mode == ConsoleNewline::ShiftReturn;
            expected.push((unit, 1, soft, false));
            if !(0xD800..=0xDFFF).contains(&unit) {
                expected.push((unit, 0, soft, false));
            }
        }
        for _ in 0..submits {
            expected.push((u16::from(b'\r'), 1, false, true));
            expected.push((u16::from(b'\r'), 0, false, true));
        }
        assert_eq!(records.len(), expected.len());
        for (record, (unit, down, soft, submit)) in records.iter().zip(expected) {
            assert_eq!(record.EventType, KEY_EVENT as u16);
            let key = unsafe { record.Event.KeyEvent };
            assert_eq!(key.bKeyDown, down);
            assert_eq!(key.wRepeatCount, 1);
            assert_eq!(key.wVirtualKeyCode, if submit || soft { 0x0d } else { 0 });
            assert_eq!(key.wVirtualScanCode, if submit || soft { 0x1c } else { 0 });
            assert_eq!(
                unsafe { key.uChar.UnicodeChar },
                if soft { u16::from(b'\r') } else { unit }
            );
            assert_eq!(key.dwControlKeyState, if soft { SHIFT_PRESSED } else { 0 });
        }
    }
}

#[test]
fn console_surrogate_pair_is_two_consecutive_key_down_events_without_releases() {
    // Codex reads the console through crossterm (openai-oss-forks/crossterm ed1cdab,
    // src/event/sys/windows/parse.rs): a surrogate unit is buffered regardless of bKeyDown and
    // combined with the next surrogate event, so the high surrogate's release discarded the
    // pair; a completed pair is always reported as a press, so a release pair would repeat the
    // character (#147).
    let records = build_console_input_records("a😀b", 0, super::ConsoleNewline::ShiftReturn);
    let keys = records
        .iter()
        .map(|record| {
            let key = unsafe { record.Event.KeyEvent };
            (unsafe { key.uChar.UnicodeChar }, key.bKeyDown)
        })
        .collect::<Vec<_>>();
    assert_eq!(
        keys,
        [
            (u16::from(b'a'), 1),
            (u16::from(b'a'), 0),
            (0xD83D, 1),
            (0xDE00, 1),
            (u16::from(b'b'), 1),
            (u16::from(b'b'), 0),
        ]
    );
}

#[cfg(windows)]
#[test]
fn windows_console_launch_uses_non_verbatim_powershell_paths() {
    // The normalized value must reach both the tab request and console-window
    // constructor, not just argv[0]: CreateProcessW has a separate application name.
    let source = include_str!("mod.rs").replace("\r\n", "\n");
    assert!(source.contains("let powershell = powershell_executable()?;"));
    assert!(source.contains("tab::offer(\n        &powershell,\n        &command_line,"));
    assert!(
        source.contains("ConsoleWindow::create(Path::new(&powershell), &command_line, deadline)")
    );
    for (path, expected) in [
        (
            r"\\?\C:\Program Files (x86)\PowerShell\7\pwsh.exe",
            r"C:\Program Files (x86)\PowerShell\7\pwsh.exe",
        ),
        (
            r"\\?\UNC\server\share\PowerShell\7\pwsh.exe",
            r"\\server\share\PowerShell\7\pwsh.exe",
        ),
    ] {
        let application =
            provider_process::windows_command_path(Path::new(path), "PowerShell 7 executable")
                .unwrap();
        assert_eq!(application, expected);
        let command_line =
            terminal::windows_console_launch_command_line(&application, "exit 0").unwrap();
        assert!(command_line.starts_with(&format!("\"{expected}\" ")));
        assert!(!command_line.contains(r"\\?\"));
    }
}

#[cfg(windows)]
#[test]
fn windows_terminal_input_requires_the_live_native_session_owner() {
    let directory = tempfile::tempdir().unwrap();
    let owner = current_native_session_owner("session-owner123").unwrap();
    write_json_atomic(&directory.path().join(SESSION_OWNER_FILE), &owner).unwrap();

    verified_windows_native_owner(directory.path(), "session-owner123").unwrap();
    assert!(
        verified_windows_native_owner(directory.path(), "session-other123")
            .unwrap_err()
            .to_string()
            .contains("not bound")
    );
}

#[cfg(windows)]
#[test]
fn windows_close_control_uses_the_claimed_terminal_handle() {
    let directory = tempfile::tempdir().unwrap();
    fs::write(directory.path().join(TERMINAL_HANDLE_FILE), b"active").unwrap();
    assert_eq!(
        windows_console_handle_path(directory.path(), true).unwrap(),
        directory.path().join(TERMINAL_HANDLE_FILE)
    );
    fs::write(directory.path().join(TERMINAL_CLOSING_FILE), b"closing").unwrap();
    assert_eq!(
        windows_console_handle_path(directory.path(), true).unwrap(),
        directory.path().join(TERMINAL_CLOSING_FILE)
    );
}

#[test]
fn text_only_writes_scalars_and_soft_returns_then_reports_after_drain() {
    use std::cell::Cell;
    use windows_sys::Win32::System::Console::SHIFT_PRESSED;
    for input in ["ascii", "한글", "😀", "a\n한😀\n", ""] {
        let start = Instant::now();
        let mut clock = FakeClock::new(start);
        let polls = Cell::new(0);
        struct AfterDrain<'a> {
            polls: &'a Cell<usize>,
            bytes: Vec<u8>,
        }
        impl std::io::Write for AfterDrain<'_> {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                assert_eq!(self.polls.get(), 3, "no output before the third poll");
                self.bytes.extend_from_slice(bytes);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let mut output = AfterDrain {
            polls: &polls,
            bytes: Vec::new(),
        };
        let mut records = Vec::new();
        super::write_text_only_with(
            input,
            super::ConsoleNewline::ShiftReturn,
            start + Duration::from_secs(5),
            |chunk, _| {
                records.extend_from_slice(chunk);
                Ok(chunk.len() as u32)
            },
            || {
                let n = polls.get();
                polls.set(n + 1);
                Ok([3, 1, 0][n])
            },
            &mut output,
            &mut clock,
        )
        .unwrap();
        assert_eq!(polls.get(), 3);
        assert_eq!(clock.slept, Duration::from_millis(100));
        assert_eq!(
            console_control::parse_text_only_output(&output.bytes).unwrap(),
            input.chars().count()
        );
        assert_eq!(output.bytes.iter().filter(|&&b| b == b'\n').count(), 1);
        let keys = records
            .iter()
            .map(|r| unsafe { r.Event.KeyEvent })
            .collect::<Vec<_>>();
        assert!(
            !keys
                .iter()
                .any(|k| k.wVirtualKeyCode == 0x0d && k.dwControlKeyState == 0)
        );
        assert_eq!(
            keys.iter()
                .filter(|k| k.wVirtualKeyCode == 0x0d && k.dwControlKeyState == SHIFT_PRESSED)
                .count(),
            input.matches('\n').count() * 2
        );
        for key in keys {
            if (0xD800..=0xDFFF).contains(&unsafe { key.uChar.UnicodeChar }) {
                assert_eq!(key.bKeyDown, 1);
            }
        }
    }
}

#[test]
fn text_only_timeout_partial_write_and_pending_failure_emit_no_count() {
    use std::cell::Cell;
    let start = Instant::now();
    // Stop within a normal key pair or the surrogate pair at the end of a
    // 1024-record chunk; neither partial write can yield a scalar count.
    let input = format!("{}😀tail", "a".repeat(511));
    for mode in 0..7 {
        let mut output = Vec::new();
        let mut clock = FakeClock::new(start);
        let now = clock.shared();
        let calls = Cell::new(0);
        let result = super::write_text_only_with(
            &input,
            super::ConsoleNewline::ShiftReturn,
            start + Duration::from_secs(1),
            |chunk, _| {
                calls.set(calls.get() + 1);
                assert!(chunk.len() <= 1024);
                if mode == 5 {
                    anyhow::bail!("write failed");
                }
                if mode == 0 {
                    return Ok(1);
                }
                if mode == 1 {
                    return Ok(1023);
                }
                if mode == 4 {
                    now.set(start + Duration::from_secs(2));
                }
                Ok(chunk.len() as u32)
            },
            || {
                if mode == 3 {
                    anyhow::bail!("count unavailable");
                }
                now.set(start + Duration::from_secs(2));
                Ok(if mode == 6 { 0 } else { 1 })
            },
            &mut output,
            &mut clock,
        );
        assert!(result.is_err(), "mode {mode}");
        assert!(output.is_empty());
        if mode == 4 {
            assert_eq!(calls.get(), 1);
        }
    }
}

#[test]
fn text_only_checks_the_deadline_before_write_and_after_drain() {
    let start = Instant::now();
    let deadline = start + Duration::from_secs(1);
    for during_drain in [false, true] {
        for observed in [
            deadline - Duration::from_nanos(1),
            deadline,
            deadline + Duration::from_nanos(1),
        ] {
            let mut clock = FakeClock::new(if during_drain { start } else { observed });
            let now = clock.shared();
            let mut writes = 0;
            let mut polls = 0;
            let mut output = Vec::new();
            let result = super::write_text_only_with(
                "😀",
                super::ConsoleNewline::ShiftReturn,
                deadline,
                |chunk, _| {
                    writes += 1;
                    Ok(chunk.len() as u32)
                },
                || {
                    polls += 1;
                    if during_drain {
                        now.set(observed);
                    }
                    Ok(0)
                },
                &mut output,
                &mut clock,
            );
            assert_eq!(writes, usize::from(during_drain || observed < deadline));
            assert_eq!(polls, writes);
            assert_eq!(clock.slept, Duration::ZERO);
            if observed < deadline {
                result.unwrap();
                assert_eq!(console_control::parse_text_only_output(&output).unwrap(), 1);
            } else {
                assert!(output.is_empty());
                assert_eq!(
                    result.unwrap_err().to_string(),
                    if during_drain {
                        "Windows console input drain exceeded the deadline"
                    } else {
                        "Windows console input timed out during text delivery"
                    }
                );
            }
        }
    }
}

#[test]
fn guarded_submission_writes_one_return_only_for_unchanged_screen() {
    let input = terminal::GuardedDialogInput {
        expected_claim: None,
        expires_unix_ms: None,
        screen: "composer text".into(),
        key: terminal::DialogKey::Enter,
    };
    for (screen, expected, count) in [
        ("composer text", console_control::DialogReply::Sent, 2),
        ("changed text", console_control::DialogReply::Changed, 0),
    ] {
        let mut records = Vec::new();
        let result = super::guarded_key_with(&input, screen, |key| {
            records = super::build_dialog_records(key);
            Ok(true)
        })
        .unwrap();
        assert_eq!(result, expected);
        assert_eq!(records.len(), count);
        for (index, record) in records.iter().enumerate() {
            let key = unsafe { record.Event.KeyEvent };
            assert_eq!(key.wVirtualKeyCode, 0x0d);
            assert_eq!(key.dwControlKeyState, 0);
            assert_eq!(key.bKeyDown, if index == 0 { 1 } else { 0 });
        }
    }
}

#[test]
fn text_only_multichunk_unicode_count_and_second_chunk_failure() {
    let start = Instant::now();
    // Every scalar has two records. The emoji occupies records 1022/1023,
    // immediately before the next chunk; full chunks cannot bisect this pair.
    let input = format!(
        "{}😀한글e\u{301}👩\u{200d}💻{}",
        "a".repeat(511),
        "끝".repeat(600)
    );
    for fail in [false, true] {
        let mut output = Vec::new();
        let mut records = Vec::new();
        let mut calls = 0;
        let mut drained = false;
        let result = super::write_text_only_with(
            &input,
            super::ConsoleNewline::ShiftReturn,
            start + Duration::from_secs(5),
            |chunk, _| {
                calls += 1;
                if fail && calls == 2 {
                    anyhow::bail!("second chunk failed");
                }
                records.extend_from_slice(chunk);
                Ok(chunk.len() as u32)
            },
            || {
                drained = true;
                Ok(0)
            },
            &mut output,
            &mut FakeClock::new(start),
        );
        if fail {
            assert!(result.is_err());
            assert_eq!(calls, 2);
            assert_eq!(records.len(), 1024);
            assert!(!drained);
            assert!(output.is_empty());
        } else {
            result.unwrap();
            assert!(calls >= 3);
            assert!(drained);
            assert_eq!(
                console_control::parse_text_only_output(&output).unwrap(),
                input.chars().count()
            );
            let units: Vec<u16> = records
                .iter()
                .filter_map(|r| {
                    let key = unsafe { r.Event.KeyEvent };
                    (key.bKeyDown != 0).then_some(unsafe { key.uChar.UnicodeChar })
                })
                .collect();
            assert_eq!(String::from_utf16(&units).unwrap(), input);
        }
        for index in [1022, 1023] {
            let key = unsafe { records[index].Event.KeyEvent };
            assert_eq!(key.bKeyDown, 1);
            let unit = unsafe { key.uChar.UnicodeChar };
            assert!((0xD800..=0xDFFF).contains(&unit));
        }
    }
}

#[test]
fn guarded_down_enter_sequence_and_writer_error() {
    let input = terminal::GuardedDialogInput {
        expected_claim: None,
        expires_unix_ms: None,
        screen: "dialog".into(),
        key: terminal::DialogKey::DownEnter,
    };
    let result = super::guarded_key_with(&input, "dialog", |key| {
        let records = super::build_dialog_records(key);
        assert_eq!(records.len(), 4);
        for (record, (code, down)) in
            records
                .iter()
                .zip([(0x28, 1), (0x28, 0), (0x0d, 1), (0x0d, 0)])
        {
            let key = unsafe { record.Event.KeyEvent };
            assert_eq!(key.wVirtualKeyCode, code);
            assert_eq!(key.bKeyDown, down);
            assert_eq!(key.dwControlKeyState, 0);
        }
        Ok(true)
    })
    .unwrap();
    assert_eq!(result, console_control::DialogReply::Sent);
    let error = super::guarded_key_with(&input, "dialog", |_| {
        anyhow::bail!("writer failed after key down")
    })
    .unwrap_err();
    assert!(error.to_string().contains("writer failed"));
}

#[test]
fn stale_guard_after_first_chunk_is_never_not_sent() {
    // An omitted guard never reads session records (the directory does not exist).
    let absent = tempfile::tempdir().unwrap();
    assert_eq!(
        super::dispatch_with_claim(
            &absent.path().join("missing"),
            None,
            Some(0),
            || true,
            || Ok(7)
        )
        .unwrap(),
        Some(7)
    );
    let mut attempted = false;
    let mut calls = 0;
    let mut output = Vec::new();
    let error = super::write_text_only_with(
        &"x".repeat(1200),
        super::ConsoleNewline::ShiftReturn,
        Instant::now() + Duration::from_secs(5),
        |chunk, _| {
            calls += 1;
            super::guarded_text_write_with(
                &mut attempted,
                |write| {
                    if calls == 1 {
                        write().map(Some)
                    } else {
                        Ok(None)
                    }
                },
                || Ok(chunk.len() as u32),
            )
        },
        || Ok(0),
        &mut output,
        &mut FakeClock::new(Instant::now()),
    )
    .unwrap_err();
    assert_eq!(calls, 2);
    assert!(output.is_empty());
    assert!(!console_control::helper_proves_no_input(&error.to_string()));
    assert!(error.to_string().contains("after input dispatch"));
}

#[test]
fn attached_dispatch_holds_claim_until_write_returns() {
    use crate::native::session::{SessionState, Store, turn, update_status};
    use std::sync::mpsc;
    for dialog in [false, true] {
        let root = tempfile::tempdir().unwrap();
        fs::create_dir(root.path().join("events")).unwrap();
        update_status(root.path(), SessionState::Working, None, None).unwrap();
        let claim = turn::claim(&Store::open_unchecked(root.path()), &[]).unwrap();
        let payload = if dialog {
            serde_json::to_vec(&terminal::GuardedDialogInput {
                screen: "draft".into(),
                key: terminal::DialogKey::Enter,
                expected_claim: Some(claim.token().into()),
                expires_unix_ms: None,
            })
            .unwrap()
        } else {
            serde_json::to_vec(&console_control::GuardedTextInput {
                text: "body".into(),
                expected_claim: Some(claim.token().into()),
                expires_unix_ms: None,
            })
            .unwrap()
        };
        let now = Instant::now();
        let action = || {
            if dialog {
                super::AttachedInput::Dialog {
                    deadline: now + Duration::from_secs(1),
                }
            } else {
                super::AttachedInput::Text {
                    newline: super::ConsoleNewline::ShiftReturn,
                    deadline: now + Duration::from_secs(1),
                }
            }
        };
        let (start_tx, start_rx) = mpsc::channel();
        let (blocked_tx, blocked_rx) = mpsc::channel();
        let (done_tx, done_rx) = mpsc::channel();
        let directory = root.path().to_owned();
        let contender = std::thread::spawn(move || {
            start_rx.recv().unwrap();
            let store = Store::open_unchecked(&directory);
            assert!(store.try_lock().unwrap().is_none());
            blocked_tx.send(()).unwrap();
            let _lock = store.lock().unwrap();
            fs::remove_file(directory.join("turn.claim")).unwrap();
            done_tx.send(()).unwrap();
        });
        let mut writes = 0;
        let mut output = Vec::new();
        super::dispatch_attached_input(
            root.path(),
            &payload,
            action(),
            || Ok("draft".into()),
            |chunk| {
                writes += 1;
                start_tx.send(()).unwrap();
                blocked_rx.recv().unwrap();
                assert!(matches!(done_rx.try_recv(), Err(mpsc::TryRecvError::Empty)));
                Ok(chunk.len() as u32)
            },
            || Ok(0),
            &mut output,
            &mut FakeClock::new(now),
        )
        .unwrap();
        contender.join().unwrap();
        done_rx.recv().unwrap();
        assert_eq!(writes, 1);
        // Retirement won before the next dispatch: the shared wiring must refuse it.
        output.clear();
        let result = super::dispatch_attached_input(
            root.path(),
            &payload,
            action(),
            || Ok("draft".into()),
            |_| panic!("retired claim reached writer"),
            || Ok(0),
            &mut output,
            &mut FakeClock::new(now),
        );
        if dialog {
            result.unwrap();
            assert_eq!(output, b"stale\n");
        } else {
            assert!(
                result
                    .unwrap_err()
                    .to_string()
                    .contains("stale before any input")
            );
        }
        claim.retain();
    }
}

#[test]
fn unsupported_terminal_gates_keep_their_text_and_carry_the_unsupported_hint() {
    use crate::native::failure_kind::{FailureKind, classify};
    assert_eq!(
        super::select(None).unwrap(),
        terminal::TerminalKind::WindowsConsole
    );
    let refused = super::select(Some(terminal::TerminalKind::Iterm2)).unwrap_err();
    assert_eq!(
        format!("{refused:#}"),
        "iTerm2 is not available on Windows; use windows-console or herdr"
    );
    assert_eq!(classify(&refused), Some(FailureKind::Unsupported));
    // The installed lookup refuses another kind's open with the same text, before any
    // process, binding or unbinding.
    let refused = terminal::open_bound_tab(
        terminal::TerminalKind::Iterm2,
        None,
        "command",
        Path::new("unused"),
        Instant::now() + Duration::from_secs(30),
        |_| unreachable!("a refused kind is never bound"),
        || unreachable!("a refused kind is never unbound"),
    )
    .unwrap_err();
    assert_eq!(
        format!("{refused:#}"),
        "iTerm2 is not available on Windows; use windows-console or herdr"
    );
    assert_eq!(classify(&refused), Some(FailureKind::Unsupported));
}

// Doctor identifies a bound WezTerm handle as a copy before probing. The row is unverified
// with the Windows lookup's refusal. The direct presence call below exercises that lookup,
// as do ownership, send, screen, close and open. Guarded input has its own declared refusal.
#[test]
fn another_kinds_handle_is_refused_by_the_installed_lookup() {
    use crate::native::doctor;
    use crate::native::failure_kind::{FailureKind, classify};
    use crate::native::query::observation::{SessionEvidence, judgment::SurfacePresence};
    use crate::native::session::{Reader, Store};
    let refusal = "WezTerm is not available on Windows; use windows-console or herdr";
    let root = tempfile::tempdir().unwrap();
    let directory = root.path().join("session-foreign");
    fs::create_dir(&directory).unwrap();
    let handle = terminal::TerminalSession::new(terminal::TerminalKind::WezTerm, "0".into())
        .with_binding(Some("session-foreign".into()));
    Store::open_unchecked(&directory)
        .write_terminal(&handle)
        .unwrap();
    let reader = Reader::open_unchecked(&directory);
    let evidence = SessionEvidence::read(&reader, Ok(false));
    let presence =
        evidence.judge_surface_presence(&reader, Instant::now() + Duration::from_secs(2));
    assert_eq!(*presence, SurfacePresence::Unverified(refusal.into()));
    assert_eq!(
        doctor::surface_presence_check(presence).reason_code,
        "terminal_surface_unverified"
    );

    let deadline = Instant::now() + Duration::from_secs(5);
    let prompt = directory.join("prompt.txt");
    fs::write(&prompt, "hello").unwrap();
    let failure = terminal::send_file(
        &handle,
        &prompt,
        deadline,
        crate::native::delivery::InputClaim {
            directory: root.path(),
            token: "fixture",
        },
    )
    .unwrap_err();
    assert!(!failure.delivery_may_have_occurred());
    let errors = [
        terminal::ownership::verified_terminal_surface_owner(
            &directory,
            "session-foreign",
            &handle,
            Some(Duration::from_secs(5)),
        )
        .unwrap_err(),
        failure.into_error(),
        terminal::read_screen(&handle, deadline).unwrap_err(),
        terminal::close_session_until(&directory, &handle, deadline).unwrap_err(),
        terminal::surface_present(&directory, &handle, Duration::from_secs(5)).unwrap_err(),
        terminal::open_bound_tab(
            terminal::TerminalKind::WezTerm,
            None,
            "command",
            Path::new("unused"),
            Instant::now(),
            |_| unreachable!("a refused open is never bound"),
            || unreachable!("a refused open is never unbound"),
        )
        .unwrap_err(),
    ];
    for error in errors {
        assert_eq!(format!("{error:#}"), refusal);
        assert_eq!(classify(&error), Some(FailureKind::Unsupported));
    }
    let input = terminal::GuardedDialogInput {
        expected_claim: None,
        expires_unix_ms: None,
        screen: String::new(),
        key: terminal::DialogKey::Enter,
    };
    assert_eq!(
        terminal::guarded_dialog_input(&directory, &handle, &input, deadline)
            .unwrap_err()
            .to_string(),
        terminal::TerminalKind::WezTerm
            .registration()
            .guarded_input_refusal
            .unwrap()
    );
}

#[test]
fn claim_dispatch_refuses_replaced_claim_and_keeps_not_ended_policy() {
    use crate::native::session::{CoreRecord, SessionState, Store, update_status};
    let directory = tempfile::tempdir().unwrap();
    let store = Store::open_unchecked(directory.path());
    store
        .record(CoreRecord::TurnClaim)
        .write_private(b"successor")
        .unwrap();
    assert_eq!(
        super::dispatch_with_claim(
            directory.path(),
            Some("expected"),
            None,
            || true,
            || panic!("replaced claim wrote")
        )
        .unwrap(),
        None::<()>
    );
    update_status(directory.path(), SessionState::Launching, None, None).unwrap();
    // Launching is allowed while no Close is committed.
    assert_eq!(
        super::dispatch_with_claim(
            directory.path(),
            Some("successor"),
            None,
            || true,
            || {
                assert!(store.try_lock()?.is_none());
                Ok(7)
            }
        )
        .unwrap(),
        Some(7)
    );
    assert_eq!(
        super::dispatch_with_claim(
            directory.path(),
            Some("successor"),
            Some(0),
            || true,
            || panic!("expired claim wrote")
        )
        .unwrap(),
        None::<()>
    );
    update_status(directory.path(), SessionState::Failed, None, None).unwrap();
    assert_eq!(
        super::dispatch_with_claim(
            directory.path(),
            Some("successor"),
            None,
            || true,
            || panic!("ended session wrote")
        )
        .unwrap(),
        None::<()>
    );
    let status = store.record(CoreRecord::Status);
    status.remove().unwrap();
    status.write_private(b"{").unwrap();
    let error = super::dispatch_with_claim(
        directory.path(),
        Some("successor"),
        None,
        || true,
        || -> anyhow::Result<()> { panic!("unreadable status reached writer") },
    )
    .unwrap_err();
    assert_eq!(
        error.to_string(),
        "could not verify claim currency before input"
    );
    assert!(error.chain().nth(1).is_some());
}

// Windows's own choice is the managed console, or an explicit kind it runs; inside a Herdr
// terminal that console is the fallback of the automatic Herdr choice, which
// `terminal::select_for` makes the same way on every platform (its portable test is in
// `terminal::tests`).
#[test]
fn windows_chooses_the_managed_console_or_an_explicit_kind_it_runs() {
    use terminal::TerminalKind::{Herdr, WindowsConsole};
    for (preferred, expected) in [
        (None, WindowsConsole),
        (Some(WindowsConsole), WindowsConsole),
        (Some(Herdr), Herdr),
    ] {
        assert_eq!(super::select(preferred).unwrap(), expected, "{preferred:?}");
    }
}

// The handles this test process has open. The harness runs one test at a time, so only the
// test's own calls change it.
fn open_handles() -> u32 {
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetProcessHandleCount};
    let mut count = 0;
    let counted = unsafe { GetProcessHandleCount(GetCurrentProcess(), &mut count) };
    assert_ne!(counted, 0, "{}", std::io::Error::last_os_error());
    count
}

// A PID that the console listed can name another process by the time the close opens it: the
// listed process has exited and Windows has given its PID to a process outside the console
// (#508). That reuse cannot be forced, so here the console's first listing names a live process
// of this test that no later listing names. The close keeps a handle only when the process it
// holds is listed again while every listed process is held, and closes its handle to the other
// without ending it.
#[test]
fn a_listed_pid_that_names_a_process_outside_the_console_is_closed_without_being_ended() {
    use windows_sys::Win32::Foundation::{CompareObjectHandles, WAIT_TIMEOUT};
    // `HeldChild` ends it through its creation handle; if the test runner is stopped before
    // `HeldChild` drops, `ping` exits on its own within half a minute.
    let running = || {
        HeldChild::spawn(
            std::process::Command::new("ping")
                .args(["-n", "30", "127.0.0.1"])
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null()),
        )
    };
    let (mut member, foreign) = (running(), running());
    // The close is attached to the console too, and the console lists it.
    let current = std::process::id();
    let listings = std::cell::Cell::new(0);
    let before = open_handles();
    let processes = super::attached_console_processes_from(|| {
        listings.set(listings.get() + 1);
        Ok(match listings.get() {
            1 => vec![current, member.id(), foreign.id()],
            _ => {
                assert_eq!(
                    open_handles(),
                    before + 2,
                    "the console was listed again while not both listed processes were held"
                );
                vec![current, member.id()]
            }
        })
    })
    .unwrap();

    let held = processes
        .iter()
        .map(|process| process.pid)
        .collect::<Vec<_>>();
    assert_eq!(held, [member.id()], "the processes the close holds");
    assert_eq!(listings.get(), 2);
    let names_member = unsafe {
        CompareObjectHandles(processes[0].handle.as_raw_handle(), member.as_raw_handle())
    };
    assert_ne!(names_member, 0, "the kept handle names another process");
    assert_eq!(
        open_handles(),
        before + 1,
        "the close still holds the process outside the console"
    );
    drop(processes);
    assert_eq!(open_handles(), before);
    assert_eq!(
        unsafe { WaitForSingleObject(foreign.as_raw_handle(), 1_000) },
        WAIT_TIMEOUT,
        "the process outside the console was ended"
    );
    assert!(
        member.try_wait().unwrap().is_none(),
        "the console process was ended before the close"
    );
}

#[test]
fn input_claim_windows_default_refuses_before_and_between_writes() {
    use crate::native::session::{CoreRecord, SessionState, Store, update_status};
    for (case, prompt, submit_count, expected_writes) in [
        ("tombstone", "short".into(), 1, 0),
        ("chunk", "x".repeat(1200), 1, 1),
        ("return", "short".into(), 2, 2),
    ] {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::open_unchecked(directory.path());
        update_status(directory.path(), SessionState::Working, None, None).unwrap();
        let claim = store.record(CoreRecord::TurnClaim);
        claim.write_private(b"original").unwrap();
        if case == "tombstone" {
            let mut status = store.status().unwrap();
            status.state = SessionState::Closed;
            store.write_closed(&status).unwrap();
        }
        let replace = || {
            claim.remove().unwrap();
            claim.write_private(b"successor").unwrap();
        };
        let now = Instant::now();
        let writes = std::cell::Cell::new(0);
        let payload = serde_json::to_vec(&console_control::GuardedTextInput {
            text: prompt,
            expected_claim: Some("original".into()),
            expires_unix_ms: Some(u128::MAX),
        })
        .unwrap();
        let path = directory.path().join("pending-prompt-fixture.txt");
        fs::write(&path, payload).unwrap();
        let outcome = super::dispatch_attached_send(
            directory.path(),
            console_control::ResolvedSend::claimed_fixture(
                path,
                submit_count,
                Duration::from_secs(30),
            ),
            || Ok(()),
            |(), chunk| {
                writes.set(writes.get() + 1);
                if case == "chunk" && writes.get() == 1 {
                    replace();
                }
                Ok(chunk.len() as u32)
            },
            |()| {
                if case == "return" && writes.get() == 2 {
                    replace();
                }
                Ok(0)
            },
            &mut Vec::new(),
            &mut FakeClock::new(now),
        );
        assert_eq!(
            writes.get(),
            expected_writes,
            "{case}: unexpected input writes"
        );
        let error = outcome.unwrap_err().to_string();
        assert_eq!(
            console_control::helper_proves_no_input(&error),
            case == "tombstone"
        );
        assert_eq!(
            claim
                .path()
                .exists()
                .then(|| fs::read(claim.path()).unwrap()),
            Some(if case == "tombstone" {
                b"original".to_vec()
            } else {
                b"successor".to_vec()
            }),
        );
    }
}

#[test]
fn input_claim_windows_guarded_input_withholds_keys_and_text_after_close() {
    use crate::native::session::{CoreRecord, SessionState, Store, update_status};
    let directory = tempfile::tempdir().unwrap();
    let store = Store::open_unchecked(directory.path());
    update_status(directory.path(), SessionState::Working, None, None).unwrap();
    store
        .record(CoreRecord::TurnClaim)
        .write_private(b"original")
        .unwrap();
    let mut closed = store.status().unwrap();
    closed.state = SessionState::Closed;
    store.write_closed(&closed).unwrap();
    let now = Instant::now();
    let deadline = now + Duration::from_secs(5);
    for (action, payload) in [
        (
            super::AttachedInput::Dialog { deadline },
            serde_json::to_vec(&terminal::GuardedDialogInput {
                screen: "draft".into(),
                key: terminal::DialogKey::Enter,
                expected_claim: Some("original".into()),
                expires_unix_ms: Some(u128::MAX),
            })
            .unwrap(),
        ),
        (
            super::AttachedInput::Text {
                newline: super::ConsoleNewline::LineFeed,
                deadline,
            },
            serde_json::to_vec(&console_control::GuardedTextInput {
                text: "prompt".into(),
                expected_claim: Some("original".into()),
                expires_unix_ms: Some(u128::MAX),
            })
            .unwrap(),
        ),
    ] {
        let dialog = matches!(action, super::AttachedInput::Dialog { .. });
        let mut output = Vec::new();
        let result = super::dispatch_attached_input(
            directory.path(),
            &payload,
            action,
            || Ok("draft".into()),
            |_| panic!("a committed Close reached the writer"),
            || panic!("no input to drain"),
            &mut output,
            &mut FakeClock::new(now),
        );
        if dialog {
            result.unwrap();
            assert_eq!(output, b"stale\n");
        } else {
            assert!(console_control::helper_proves_no_input(
                &result.unwrap_err().to_string()
            ));
        }
    }
}

#[test]
fn input_claim_windows_claimed_payload_and_final_expiry_gate() {
    use crate::native::session::{CoreRecord, SessionState, Store, update_status};
    let directory = tempfile::tempdir().unwrap();
    let store = Store::open_unchecked(directory.path());
    update_status(directory.path(), SessionState::Working, None, None).unwrap();
    store
        .record(CoreRecord::TurnClaim)
        .write_private(b"original")
        .unwrap();
    let now = Instant::now();
    for (claim, expires, deadline, stale) in [
        (None, Some(u128::MAX), now + Duration::from_secs(5), false),
        (
            Some(""),
            Some(u128::MAX),
            now + Duration::from_secs(5),
            false,
        ),
        (Some("original"), None, now + Duration::from_secs(5), false),
        (
            Some("original"),
            Some(0),
            now + Duration::from_secs(5),
            true,
        ),
        (Some("original"), Some(u128::MAX), now, true),
    ] {
        let payload = serde_json::to_vec(&console_control::GuardedTextInput {
            text: "prompt".into(),
            expected_claim: claim.map(str::to_owned),
            expires_unix_ms: expires,
        })
        .unwrap();
        let error = super::dispatch_attached_input(
            directory.path(),
            &payload,
            super::AttachedInput::ClaimedSend {
                newline: super::ConsoleNewline::LineFeed,
                deadline,
                submit_count: 1,
            },
            || panic!("default send reads no screen"),
            |_| panic!("invalid or expired input reached the writer"),
            || panic!("no input to drain"),
            &mut Vec::new(),
            &mut FakeClock::new(now),
        )
        .unwrap_err()
        .to_string();
        if stale {
            assert!(console_control::helper_proves_no_input(&error), "{error}");
        } else {
            assert_eq!(
                error,
                "claimed Windows console send requires a Claim and expiry"
            );
        }
    }
}

#[test]
fn round_one_windows_dialog_checks_monotonic_deadline_under_the_lock() {
    use crate::native::session::{CoreRecord, SessionState, Store, update_status};
    let directory = tempfile::tempdir().unwrap();
    let store = Store::open_unchecked(directory.path());
    update_status(directory.path(), SessionState::Working, None, None).unwrap();
    store
        .record(CoreRecord::TurnClaim)
        .write_private(b"original")
        .unwrap();
    let input = terminal::GuardedDialogInput {
        screen: "draft".into(),
        key: terminal::DialogKey::Enter,
        expected_claim: Some("original".into()),
        expires_unix_ms: Some(u128::MAX),
    };
    let now = Instant::now();
    let mut output = Vec::new();
    super::dispatch_attached_input(
        directory.path(),
        &serde_json::to_vec(&input).unwrap(),
        super::AttachedInput::Dialog { deadline: now },
        || Ok("draft".into()),
        |_| panic!("expired dialog reached writer"),
        || unreachable!("dialog does not drain"),
        &mut output,
        &mut FakeClock::new(now),
    )
    .unwrap();
    assert_eq!(output, b"stale\n");
}

#[test]
fn round_two_windows_dialog_checks_payload_expiry_under_the_lock() {
    use crate::native::session::{CoreRecord, SessionState, Store, update_status};
    let directory = tempfile::tempdir().unwrap();
    let store = Store::open_unchecked(directory.path());
    update_status(directory.path(), SessionState::Working, None, None).unwrap();
    store
        .record(CoreRecord::TurnClaim)
        .write_private(b"original")
        .unwrap();
    let now = Instant::now();
    let payload = serde_json::to_vec(&crate::native::terminal::GuardedDialogInput {
        expected_claim: Some("original".into()),
        expires_unix_ms: Some(0),
        screen: "trust this directory?".into(),
        key: crate::native::terminal::DialogKey::Enter,
    })
    .unwrap();
    let mut output = Vec::new();
    super::dispatch_attached_input(
        directory.path(),
        &payload,
        super::AttachedInput::Dialog {
            deadline: now + Duration::from_secs(5),
        },
        || Ok("trust this directory?".into()),
        |_| panic!("expired dialog payload reached the writer"),
        || panic!("dialog does not drain console input"),
        &mut output,
        &mut FakeClock::new(now),
    )
    .unwrap();
    assert_eq!(output, b"stale\n");
}

#[test]
fn a_console_open_that_outlasts_the_dialog_deadline_writes_no_key() {
    use crate::native::session::{CoreRecord, SessionState, Store, update_status};
    for (opening, reply) in [(4, "sent\n"), (5, "stale\n")] {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open_unchecked(dir.path());
        update_status(dir.path(), SessionState::Working, None, None).unwrap();
        store
            .record(CoreRecord::TurnClaim)
            .write_private(b"original")
            .unwrap();
        let payload = serde_json::to_vec(&terminal::GuardedDialogInput {
            screen: "draft".into(),
            key: terminal::DialogKey::Enter,
            expected_claim: Some("original".into()),
            expires_unix_ms: Some(u128::MAX),
        })
        .unwrap();
        let start = Instant::now();
        let mut clock = FakeClock::new(start);
        let now = clock.shared();
        let mut written = 0;
        let mut output = Vec::new();
        super::dispatch_attached_dialog(
            dir.path(),
            &payload,
            start + Duration::from_secs(5),
            || {
                now.set(start + Duration::from_secs(opening));
                Ok(())
            },
            || Ok("draft".into()),
            |(), chunk| {
                written += chunk.len();
                Ok(chunk.len() as u32)
            },
            &mut output,
            &mut clock,
        )
        .unwrap();
        assert_eq!(String::from_utf8(output).unwrap(), reply);
        assert_eq!(written > 0, reply == "sent\n");
    }
}

#[test]
fn round_three_windows_send_preserves_the_helper_budget_through_console_open() {
    use crate::native::session::{CoreRecord, SessionState, Store, update_status};
    for count in [0, 1] {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open_unchecked(dir.path());
        store
            .record(CoreRecord::TurnClaim)
            .write_private(b"original")
            .unwrap();
        update_status(dir.path(), SessionState::Working, None, None).unwrap();
        let payload = console_control::GuardedTextInput {
            text: "prompt".into(),
            expected_claim: Some("original".into()),
            expires_unix_ms: Some(u128::MAX),
        };
        let path = dir.path().join("pending-prompt-budget.txt");
        fs::write(&path, serde_json::to_vec(&payload).unwrap()).unwrap();
        let mut clock = FakeClock::new(Instant::now());
        let now = clock.shared();
        let budget = Duration::from_secs(5);
        let error = super::dispatch_attached_send(
            dir.path(),
            console_control::ResolvedSend::claimed_fixture(path, count, budget),
            || {
                now.set(Instant::now() + budget);
                Ok(())
            },
            |(), _| panic!("expired helper timeout reached the writer"),
            |()| panic!("expired helper timeout reached the drain"),
            &mut Vec::new(),
            &mut clock,
        )
        .unwrap_err();
        assert!(
            console_control::helper_proves_no_input(&error.to_string()),
            "{error:#}"
        );
    }
}
