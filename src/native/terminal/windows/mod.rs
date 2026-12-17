pub(in crate::native) mod ownership;

use crate::native::clock::{Clock, SystemClock};
use crate::native::console_control::{self, ResolvedAction, WindowLookup};
use crate::native::session::Store;
use std::{
    ffi::OsStr,
    os::windows::ffi::OsStrExt,
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use windows_sys::Win32::System::Console::{
    AttachConsole, FreeConsole, GetConsoleProcessList, GetConsoleWindow,
    GetNumberOfConsoleInputEvents, INPUT_RECORD, KEY_EVENT, KEY_EVENT_RECORD, KEY_EVENT_RECORD_0,
    SHIFT_PRESSED, WriteConsoleInputW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{PostMessageW, SW_SHOWNOACTIVATE, WM_CLOSE};
use windows_sys::Win32::{
    Foundation::{
        ERROR_INVALID_PARAMETER, GENERIC_READ, GENERIC_WRITE, HANDLE, INVALID_HANDLE_VALUE,
        WAIT_FAILED, WAIT_OBJECT_0, WAIT_TIMEOUT,
    },
    Storage::FileSystem::{
        CreateFileW, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING, SYNCHRONIZE,
    },
    System::Threading::{
        CREATE_NEW_CONSOLE, CREATE_NEW_PROCESS_GROUP, CREATE_SUSPENDED, CREATE_UNICODE_ENVIRONMENT,
        CreateProcessW, DeleteProcThreadAttributeList, EXTENDED_STARTUPINFO_PRESENT,
        InitializeProcThreadAttributeList, LPPROC_THREAD_ATTRIBUTE_LIST, OpenProcess,
        PROC_THREAD_ATTRIBUTE_JOB_LIST, PROCESS_INFORMATION, PROCESS_QUERY_LIMITED_INFORMATION,
        PROCESS_TERMINATE, ResumeThread, STARTF_USESHOWWINDOW, STARTUPINFOEXW, STARTUPINFOW,
        TerminateProcess, UpdateProcThreadAttribute, WaitForSingleObject,
    },
};

use super::windows_dispatch::{BindSurface, Dispatch, UnbindSurface, WindowsTerminalAdapter};
use super::{
    CloseOutcome, ConsoleNewline, GuardedDialogInput, STARTUP_CLEANUP_RESERVE, TerminalKind,
    TerminalSendResult, TerminalSession, WindowsProcessIdentity,
};

mod focus;
pub(in crate::native::terminal) mod launch_host;
mod process;
pub(in crate::native) use process::{QueriedProcess, observe_process_identity};
mod security;
mod tab;
pub(in crate::native) use process::query_process_identity;
use process::{
    REFUSED_TERMINATION_EXIT_WAIT, open_recorded_incarnation, query_process_identity_from_handle,
    terminate_or_see_exit,
};
pub(super) use process::{pin_teardown_process, verify_process_identity};
pub(in crate::native) use security::{private_sddl, process_user_sid, set_private_permissions};
#[cfg(test)]
pub(super) use tab::TestRootHold;
pub(super) use tab::run_host as run_console_host;

/// The managed console: a Windows Terminal tab or a console window of its own, opened here
/// and reached afterwards through the console control helper, with one client for each
/// operation. The lookup hands it only a managed console handle; a kind that Windows does
/// not run is refused there, and the helper still refuses any handle but a managed console.
pub(in crate::native::terminal) struct ManagedConsole;

/// The installed Windows lookup. Its type fixes which adapter serves which kind.
pub(super) static INSTALLED: Dispatch<ManagedConsole, super::herdr::InstalledAdapter> =
    installed_for_launch(None);

pub(super) const fn installed_for_launch(
    endpoint: Option<std::path::PathBuf>,
) -> Dispatch<ManagedConsole, super::herdr::InstalledAdapter> {
    Dispatch::new(
        ManagedConsole,
        super::herdr::Adapter::installed_with_endpoint(endpoint),
    )
}

impl WindowsTerminalAdapter for ManagedConsole {
    fn open_bound_tab(
        &self,
        kind: TerminalKind,
        command: &str,
        directory: &Path,
        deadline: Instant,
        bind: BindSurface<'_>,
        unbind: UnbindSurface<'_>,
    ) -> Result<TerminalSession> {
        open_bound_tab(kind, command, directory, deadline, bind, unbind)
    }

    fn send_file(
        &self,
        session: &TerminalSession,
        prompt_path: &Path,
        deadline: Instant,
        claim: crate::native::delivery::InputClaim<'_>,
    ) -> TerminalSendResult {
        console_control::installed().send_file(session, prompt_path, deadline, claim)
    }

    fn read_screen(&self, session: &TerminalSession, deadline: Instant) -> Result<String> {
        console_control::installed().read_screen(session, deadline)
    }

    fn guarded_dialog_input(
        &self,
        directory: &Path,
        session: &TerminalSession,
        input: &GuardedDialogInput,
        deadline: Instant,
    ) -> Result<bool> {
        console_control::installed().guarded_dialog_input(directory, session, input, deadline)
    }

    // A managed console has no surface proof of its own: the ownership proof verifies the
    // owner's process identity.
    fn verify_surface(&self, session: &TerminalSession, timeout: Option<Duration>) -> Result<()> {
        let _ = (session, timeout);
        Ok(())
    }

    fn close_session_until(
        &self,
        directory: &Path,
        session: &TerminalSession,
        deadline: Instant,
    ) -> Result<CloseOutcome> {
        console_control::installed().close_session_until(directory, session, deadline)
    }

    fn end_recorded_tab_host(&self, directory: &Path, deadline: Instant) -> Result<()> {
        let _budget = crate::native::session::close::budget::Scope::enter(deadline);
        let host = tab::recorded_host(directory)?;
        crate::native::session::close::budget::close_remaining(deadline)?;
        end_tab_host(host.as_ref())
    }

    fn surface_present(
        &self,
        _directory: &Path,
        session: &TerminalSession,
        _timeout: Duration,
    ) -> Result<bool> {
        super::windows_incarnation::console_root_present(session, observe_process_identity)
    }
}

// A window that this launch brought to the front can take the foreground again while it
// starts (measured 2026-10-01, Windows Terminal 1.24: 54 ms after the first time), so the
// launch keeps answering for this long after the surface has started.
const FOREGROUND_SETTLE: Duration = Duration::from_millis(600);
// How often the window lookup looks again while the started root reaches its console and
// the terminal takes the console's window.
const CONSOLE_WINDOW_POLL: Duration = Duration::from_millis(5);
// How long a close waits for a root that has not reached its console, before it takes
// the root for one that was never started.
const CLOSE_ATTACH_WAIT: Duration = Duration::from_secs(1);
// How long a close gives the host of a tab to end on its own after the root has ended,
// and how long it then waits for a host it had to end.
const TAB_HOST_EXIT_WAIT: Duration = Duration::from_secs(1);

// The terminal Windows chooses, Herdr's environment aside (`terminal::select_for` applies it
// the same way on every platform): an explicit kind it runs, or the managed console. It
// reads the request only and opens nothing.
pub(super) fn select(preferred: Option<TerminalKind>) -> Result<TerminalKind> {
    match preferred {
        None | Some(TerminalKind::WindowsConsole) => Ok(TerminalKind::WindowsConsole),
        Some(TerminalKind::Herdr) => Ok(TerminalKind::Herdr),
        Some(kind) => Err(super::OsTerminals::WINDOWS.unavailable(kind)),
    }
}

fn open_bound_tab(
    kind: TerminalKind,
    command: &str,
    directory: &Path,
    deadline: Instant,
    bind: BindSurface<'_>,
    unbind: UnbindSurface<'_>,
) -> Result<TerminalSession> {
    // The Windows lookup gives this adapter only a managed console; it refuses every kind
    // Windows does not run.
    if kind != TerminalKind::WindowsConsole {
        bail!(
            "the Windows console adapter cannot open {}",
            kind.display_name()
        );
    }
    let startup_deadline = deadline
        .checked_sub(STARTUP_CLEANUP_RESERVE)
        .filter(|candidate| *candidate > Instant::now())
        .context("Windows console startup timeout leaves no room for exact process cleanup")?;
    // Both surfaces pass this path as CreateProcessW's application name, which
    // PowerShell uses for PSHOME independently of the command line.
    let powershell = powershell_executable()?;
    let command_line = console_launch_command_line(&powershell, command)?;
    // The window is the user's setting. One that cannot be read is no reason to open the
    // tab in a window they work in, which only an explicit choice does.
    let tab_window = directory
        .parent()
        .context("the session directory has no state root")
        .and_then(super::super::settings::windows_tab_window)
        .unwrap_or_else(|error| {
            crate::native::session::launch::log(
                &Store::open_unchecked(directory),
                &format!("settings could not be read, using the dedicated window: {error:#}"),
            );
            super::super::settings::WindowsTabWindow::default()
        });
    // Watches the foreground from here until the surface has settled, and stops when it
    // is dropped on any earlier return.
    let guard = focus::ForegroundGuard::capture();
    // A tab of Windows Terminal is the preferred surface. A console window of its own
    // is created only when no tab can be had; the request for the tab is withdrawn
    // before that, and a surface is bound only once, so the session never runs in two.
    let surface = match tab::offer(
        &powershell,
        &command_line,
        directory,
        tab_window,
        startup_deadline,
        guard.as_ref(),
    ) {
        Ok(tab) => {
            crate::native::session::launch::log(
                &Store::open_unchecked(directory),
                &format!(
                    "surface=windows-terminal-tab window={}",
                    tab_window.as_str()
                ),
            );
            Surface::Tab(tab)
        }
        Err(reason) => {
            crate::native::session::launch::log(
                &Store::open_unchecked(directory),
                &format!("surface=console-window; no Windows Terminal tab: {reason:#}"),
            );
            // The session has no tab host. What an abandoned one left must be readable
            // or gone before a surface is created: a close would not get past it.
            tab::forget_unreadable_host(directory)?;
            let console = ConsoleWindow::create(Path::new(&powershell), &command_line, deadline)?;
            Surface::Window(console)
        }
    };
    let mut session = TerminalSession::new(kind, surface.pid().to_string())
        .with_windows_identity(Some(surface.identity().clone()));
    let launch = super::bind_surface_before_start(
        &mut session,
        bind,
        || surface.start(startup_deadline),
        || surface.cleanup(bounded_startup_cleanup_deadline(deadline)),
        unbind,
    );
    launch.context("failed to bind the suspended Windows console before startup")?;
    surface.finish();
    if let Some(guard) = guard {
        let owned = surface.host_window();
        // A tab reported its window with its offer. A console window has a window only
        // now that its root runs, and only a process inside the console can read it.
        let mut lookup = owned
            .is_none()
            .then(|| WindowLookup::start(&session, FOREGROUND_SETTLE));
        let summary = guard.settle(
            owned,
            || lookup.as_mut().and_then(WindowLookup::poll),
            FOREGROUND_SETTLE,
        );
        crate::native::session::launch::log(&Store::open_unchecked(directory), &summary);
    }
    Ok(session)
}

// The surface that holds the suspended PowerShell root of a managed console: a tab that
// Windows Terminal created, or a console window that this process created.
enum Surface {
    Tab(tab::TabSurface),
    Window(ConsoleWindow),
}

impl Surface {
    fn pid(&self) -> u32 {
        match self {
            Self::Tab(tab) => tab.pid(),
            Self::Window(window) => window.process.pid,
        }
    }

    fn identity(&self) -> &WindowsProcessIdentity {
        match self {
            Self::Tab(tab) => tab.identity(),
            Self::Window(window) => &window.identity,
        }
    }

    // The terminal window that the surface itself reported as its host. A console window
    // reports none: it has a window only once its root runs.
    fn host_window(&self) -> Option<isize> {
        match self {
            Self::Tab(tab) => tab.host_window(),
            Self::Window(_) => None,
        }
    }

    fn start(&self, startup_deadline: Instant) -> Result<()> {
        match self {
            Self::Tab(tab) => tab.start(startup_deadline),
            Self::Window(window) => {
                if Instant::now() >= startup_deadline {
                    bail!("Windows console startup timed out before process resume");
                }
                window
                    .process
                    .resume()
                    .context("failed to start the attested managed Windows console process")
            }
        }
    }

    fn cleanup(&self, deadline: Instant) -> Result<()> {
        match self {
            Self::Tab(tab) => tab.cleanup(deadline),
            Self::Window(window) => {
                terminate_process_until(window.process.process.as_raw_handle(), deadline)
            }
        }
    }

    fn finish(&self) {
        if let Self::Tab(tab) = self {
            tab.finish();
        }
    }
}

struct ConsoleWindow {
    process: CreatedProcess,
    identity: WindowsProcessIdentity,
}

impl ConsoleWindow {
    fn create(powershell: &Path, command_line: &str, deadline: Instant) -> Result<Self> {
        let process = CreatedProcess::create(
            powershell,
            command_line,
            console_creation_flags(),
            &console_startup_info(),
            Some(&tab::environment_block(None)),
        )
        .context("failed to open a managed Windows console with PowerShell 7 (pwsh.exe)")?;
        match query_process_identity_from_handle(process.process.as_raw_handle()) {
            Ok(identity) => Ok(Self { process, identity }),
            Err(error) => {
                match terminate_process_until(
                    process.process.as_raw_handle(),
                    bounded_startup_cleanup_deadline(deadline),
                ) {
                    Ok(()) => {
                        Err(error).context("failed to attest the managed Windows console process")
                    }
                    Err(cleanup_error) => Err(anyhow::anyhow!(
                        "failed to attest the managed Windows console process: {error:#}; exact process cleanup also failed: {cleanup_error:#}"
                    )),
                }
            }
        }
    }
}

// A process and its main thread as `CreateProcessW` returned them. Both handles are
// closed when the value is dropped; the process itself is not ended.
struct CreatedProcess {
    process: OwnedHandle,
    thread: OwnedHandle,
    pid: u32,
}

impl CreatedProcess {
    fn create(
        application: &Path,
        command_line: &str,
        creation_flags: u32,
        startup: &STARTUPINFOW,
        environment: Option<&[u16]>,
    ) -> std::io::Result<Self> {
        Self::create_with(
            application,
            command_line,
            creation_flags,
            startup,
            environment,
            None,
        )
    }

    // The process is a member of `job` from its creation, so no moment exists at which
    // it runs, or waits suspended, outside the job.
    fn create_in_job(
        application: &Path,
        command_line: &str,
        creation_flags: u32,
        startup: &STARTUPINFOW,
        environment: Option<&[u16]>,
        job: HANDLE,
    ) -> std::io::Result<Self> {
        Self::create_with(
            application,
            command_line,
            creation_flags,
            startup,
            environment,
            Some(job),
        )
    }

    fn create_with(
        application: &Path,
        command_line: &str,
        creation_flags: u32,
        startup: &STARTUPINFOW,
        environment: Option<&[u16]>,
        job: Option<HANDLE>,
    ) -> std::io::Result<Self> {
        let application = application
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect::<Vec<_>>();
        let mut command_line = command_line
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect::<Vec<_>>();
        let (mut creation_flags, environment) = match environment {
            Some(block) => (
                creation_flags | CREATE_UNICODE_ENVIRONMENT,
                block.as_ptr().cast(),
            ),
            None => (creation_flags, std::ptr::null()),
        };
        // The job list is an attribute of the extended startup information. Both it and
        // the handle it points to must outlive the creation call.
        let jobs = job.map(|job| [job]);
        let attributes = jobs.as_ref().map(JobListAttribute::new).transpose()?;
        let mut extended = STARTUPINFOEXW {
            StartupInfo: *startup,
            lpAttributeList: std::ptr::null_mut(),
        };
        if let Some(attributes) = &attributes {
            extended.StartupInfo.cb = std::mem::size_of::<STARTUPINFOEXW>() as u32;
            extended.lpAttributeList = attributes.list;
            creation_flags |= EXTENDED_STARTUPINFO_PRESENT;
        }
        let mut process = PROCESS_INFORMATION::default();
        let created = unsafe {
            CreateProcessW(
                application.as_ptr(),
                command_line.as_mut_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                0,
                creation_flags,
                environment,
                std::ptr::null(),
                &extended.StartupInfo,
                &mut process,
            )
        };
        if created == 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(Self {
            process: unsafe { OwnedHandle::from_raw_handle(process.hProcess) },
            thread: unsafe { OwnedHandle::from_raw_handle(process.hThread) },
            pid: process.dwProcessId,
        })
    }

    fn resume(&self) -> std::io::Result<()> {
        if unsafe { ResumeThread(self.thread.as_raw_handle()) } == u32::MAX {
            return Err(std::io::Error::last_os_error());
        }
        Ok(())
    }
}

// A process attribute list that holds one attribute: the jobs a new process is created
// in. It borrows the job handles, which the attribute points to.
struct JobListAttribute<'jobs> {
    list: LPPROC_THREAD_ATTRIBUTE_LIST,
    // The memory of `list`. Pointer-sized elements keep it aligned as Windows expects.
    _buffer: Vec<usize>,
    _jobs: std::marker::PhantomData<&'jobs [HANDLE; 1]>,
}

impl<'jobs> JobListAttribute<'jobs> {
    fn new(jobs: &'jobs [HANDLE; 1]) -> std::io::Result<Self> {
        let mut size = 0usize;
        // The first call only reports the size, and fails by design.
        unsafe { InitializeProcThreadAttributeList(std::ptr::null_mut(), 1, 0, &mut size) };
        if size == 0 {
            return Err(std::io::Error::last_os_error());
        }
        let mut buffer = vec![0usize; size.div_ceil(std::mem::size_of::<usize>())];
        let list = buffer.as_mut_ptr() as LPPROC_THREAD_ATTRIBUTE_LIST;
        if unsafe { InitializeProcThreadAttributeList(list, 1, 0, &mut size) } == 0 {
            return Err(std::io::Error::last_os_error());
        }
        // Initialised: from here on `drop` deletes the list.
        let attribute = Self {
            list,
            _buffer: buffer,
            _jobs: std::marker::PhantomData,
        };
        if unsafe {
            UpdateProcThreadAttribute(
                attribute.list,
                0,
                PROC_THREAD_ATTRIBUTE_JOB_LIST as usize,
                jobs.as_ptr().cast(),
                std::mem::size_of_val(jobs),
                std::ptr::null_mut(),
                std::ptr::null(),
            )
        } == 0
        {
            return Err(std::io::Error::last_os_error());
        }
        Ok(attribute)
    }
}

impl Drop for JobListAttribute<'_> {
    fn drop(&mut self) {
        unsafe { DeleteProcThreadAttributeList(self.list) };
    }
}

fn console_command_line(command: &str) -> String {
    format!("Remove-Item Env:TERM -ErrorAction SilentlyContinue; {command}")
}

// The whole command line of the console root. The command is passed to PowerShell as one
// quoted `-Command` argument, so neither it nor the executable path may hold a double
// quote: it would end the argument.
pub(in crate::native) fn console_launch_command_line(
    powershell: &str,
    command: &str,
) -> Result<String> {
    let arguments = console_root_arguments(command)?;
    if powershell.contains('"') {
        bail!("PowerShell 7 executable path contains an unsupported double quote");
    }
    Ok(format!("\"{powershell}\" {arguments}"))
}

// The console root's arguments after its executable. A Windows launch host that starts the
// root itself passes exactly these, so that the root is the same on every Windows surface.
pub(in crate::native) fn console_root_arguments(command: &str) -> Result<String> {
    if command.contains('"') {
        bail!("Windows console launch command contains an unsupported double quote");
    }
    Ok(format!(
        "-NoLogo -NoProfile -Command \"{}\"",
        console_command_line(command)
    ))
}

fn console_creation_flags() -> u32 {
    CREATE_NEW_CONSOLE | CREATE_NEW_PROCESS_GROUP | CREATE_SUSPENDED
}

// Show-without-activation works only for a new wt window while another app is in front.
// Use ForegroundGuard for other cases; see AGENTS.md, Current Windows Surface Boundary.
fn console_startup_info() -> STARTUPINFOW {
    STARTUPINFOW {
        cb: std::mem::size_of::<STARTUPINFOW>() as u32,
        dwFlags: STARTF_USESHOWWINDOW,
        wShowWindow: SW_SHOWNOACTIVATE as u16,
        ..Default::default()
    }
}

fn bounded_startup_cleanup_deadline(deadline: Instant) -> Instant {
    Instant::now()
        .checked_add(STARTUP_CLEANUP_RESERVE)
        .map_or(deadline, |candidate| candidate.min(deadline))
}

fn terminate_process_until(handle: HANDLE, deadline: Instant) -> Result<()> {
    match unsafe { WaitForSingleObject(handle, 0) } {
        WAIT_OBJECT_0 => return Ok(()),
        WAIT_FAILED => {
            return Err(std::io::Error::last_os_error())
                .context("failed to inspect the managed Windows console during cleanup");
        }
        _ => {}
    }
    let terminated = unsafe { TerminateProcess(handle, 1) };
    let terminate_error = (terminated == 0).then(std::io::Error::last_os_error);
    let remaining = deadline
        .checked_duration_since(Instant::now())
        .context("managed Windows console cleanup exhausted its deadline")?;
    let timeout_ms = remaining
        .as_millis()
        .saturating_add(1)
        .min(u128::from(u32::MAX - 1)) as u32;
    let wait = unsafe { WaitForSingleObject(handle, timeout_ms) };
    if wait == WAIT_OBJECT_0 {
        return Ok(());
    }
    let wait_error = match wait {
        WAIT_TIMEOUT => anyhow::anyhow!("managed Windows console cleanup timed out"),
        WAIT_FAILED => anyhow::Error::new(std::io::Error::last_os_error())
            .context("failed to wait for managed Windows console cleanup"),
        other => anyhow::anyhow!("unexpected Windows console cleanup wait result {other}"),
    };
    match terminate_error {
        Some(error) => Err(anyhow::anyhow!(
            "failed to terminate the managed Windows console: {error}; termination remained unconfirmed: {wait_error:#}"
        )),
        None => Err(wait_error),
    }
}

fn resolve_executable_from_path(name: &str, path: &OsStr) -> Result<PathBuf> {
    for directory in std::env::split_paths(path) {
        if !directory.is_absolute() {
            continue;
        }
        let candidate = directory.join(name);
        if candidate.is_file() {
            return candidate.canonicalize().with_context(|| {
                format!("failed to canonicalize executable {}", candidate.display())
            });
        }
    }
    bail!("{name} was not found on an absolute PATH entry")
}

pub(in crate::native) fn powershell_executable() -> Result<String> {
    let path = std::env::var_os("PATH").context("PATH is not set")?;
    let executable = resolve_executable_from_path("pwsh.exe", &path)
        .context("PowerShell 7 (pwsh.exe) was not found on an absolute PATH entry")?;
    crate::native::provider_process::windows_command_path(&executable, "PowerShell 7 executable")
}

// A test build can refuse every attach (`tests::attach_refusal`), so that the attach loop runs
// in the test process without detaching it from its console or attaching it to another.
fn attach_console(pid: u32) -> std::io::Result<()> {
    #[cfg(test)]
    if let Some(refusal) = tests::attach_refusal(pid) {
        return Err(refusal);
    }
    if unsafe { AttachConsole(pid) } == 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

fn free_console() {
    #[cfg(test)]
    if tests::attach_refused() {
        return;
    }
    unsafe { FreeConsole() };
}

// The process a control request attaches by: the console root, or, for a close once the root
// has ended, the session's verified live owner, which is attached to the same console.
struct ConsoleAnchor {
    pid: u32,
    process: OwnedHandle,
    owner: bool,
}

pub(in crate::native) fn console_control(
    action: ResolvedAction,
    session: &TerminalSession,
    records: &super::WindowsSessionRecords<'_>,
) -> Result<()> {
    let pid = session
        .id
        .parse::<u32>()
        .context("Windows console session id is not a process id")?;
    let identity = session
        .windows_identity()
        .context("Windows console handle is missing its process identity")?;
    let close_requested = matches!(action, ResolvedAction::Close);
    let started = Instant::now();
    // Read before anything is ended: a close that cannot tell the host of a tab from the
    // session's processes ends nothing and says why.
    let recorded_host = match close_requested {
        true => tab::recorded_host(records.directory)?,
        false => None,
    };
    // Nothing of the session is left. The host of its tab has nothing left to wait for.
    let session_ended = || -> Result<ConsoleAnchor> {
        if close_requested {
            end_tab_host(recorded_host.as_ref())?;
        }
        bail!("{}", console_control::MISSING_PROCESS)
    };
    // The root has ended: it exited, or its PID now names another creation. A close reaches
    // the console through the owner while the owner runs; an owner record that cannot be read,
    // or an owner that may run but cannot be verified, ends nothing and settles nothing.
    let root_ended = || -> Result<ConsoleAnchor> {
        if !close_requested {
            return session_ended();
        }
        match ownership::owner_at_close(records.directory) {
            ownership::OwnerAtClose::Ended => session_ended(),
            ownership::OwnerAtClose::Unread(reason) => bail!(
                "The recorded Windows Console root has ended, and the session's owner record could not be read: {reason}. Nothing was ended; run `tabcli close-session {} --explicit` again.",
                session.managed_session_id.as_deref().unwrap_or_default()
            ),
            ownership::OwnerAtClose::Unverified { pid, reason } => bail!(
                "The recorded Windows Console root has ended, and the recorded owner cannot be verified: {reason}. End the console, then run `tabcli close-session {} --explicit` again once process {pid} has ended.",
                session.managed_session_id.as_deref().unwrap_or_default()
            ),
            ownership::OwnerAtClose::Live { pid, process, .. } => Ok(ConsoleAnchor {
                pid,
                process,
                owner: true,
            }),
        }
    };
    let mut anchor = match open_recorded_incarnation(pid, identity, 0)? {
        Some(process) => ConsoleAnchor {
            pid,
            process,
            owner: false,
        },
        None => root_ended()?,
    };
    let window_deadline = match action {
        ResolvedAction::Window { timeout } => Some(
            Instant::now()
                .checked_add(timeout)
                .context("Windows console window timeout is too large")?,
        ),
        _ => None,
    };
    // Two actions come when the root may not have reached its console: the lookup of the
    // window right after the root was started, and the close of a surface whose root was
    // never started. They wait for the root; every other action finds it attached.
    let attach_deadline =
        window_deadline.or_else(|| close_requested.then(|| Instant::now() + CLOSE_ATTACH_WAIT));
    // This runs only in the short-lived helper process so detaching its inherited
    // console cannot disturb the user's invoking PowerShell or cmd session.
    free_console();
    while let Err(error) = attach_console(anchor.pid) {
        if unsafe { WaitForSingleObject(anchor.process.as_raw_handle(), 0) } == WAIT_OBJECT_0 {
            // The process ended while the close was coming: the root, after which the close
            // goes on as above, or the owner after it.
            anchor = match anchor.owner {
                false => root_ended()?,
                true => session_ended()?,
            };
            continue;
        }
        if attach_deadline.is_none_or(|deadline| Instant::now() >= deadline) {
            if anchor.owner {
                bail!(
                    "failed to attach to the console of the managed session's owner {}: {error}",
                    anchor.pid
                );
            }
            if close_requested && records.root_never_ran {
                // The root has reached no console, and the wrapper it would start never
                // recorded itself: it is as it was created, suspended, with nothing
                // started. Ending it, and the host that never started it, is ending
                // everything.
                terminate_by_identity(pid, identity, Instant::now() + CLOSE_ATTACH_WAIT)
                    .context("failed to end the managed console root that was never started")?;
                return end_tab_host(recorded_host.as_ref());
            }
            bail!("failed to attach to the managed console process: {error}");
        }
        std::thread::sleep(CONSOLE_WINDOW_POLL);
    }

    let mut console_processes = Vec::new();
    let mut tab_host = None;
    let result = match action {
        ResolvedAction::Screen => {
            let screen = attached_screen()?;
            print!("{}", console_control::screen_output(&screen)?);
            Ok(())
        }
        ResolvedAction::Dialog {
            input: path,
            timeout,
        } => {
            let deadline = started
                .checked_add(timeout)
                .context("Windows console dialog timeout is too large")?;
            let payload = crate::native::session::RecordReader::at(&path).raw_bytes()?;
            dispatch_attached_dialog(
                records.directory,
                &payload,
                deadline,
                || {
                    open_console_input(GENERIC_WRITE)
                        .context("failed to open managed Windows console input")
                },
                attached_screen,
                |handle, chunk| write_console_chunk(handle.as_raw_handle(), chunk),
                &mut std::io::stdout().lock(),
                &mut SystemClock,
            )
        }
        ResolvedAction::Send(send) => dispatch_attached_send(
            records.directory,
            send,
            || {
                open_console_input(GENERIC_READ | GENERIC_WRITE)
                    .context("failed to open managed Windows console input")
            },
            |handle, chunk| write_console_chunk(handle.as_raw_handle(), chunk),
            |handle| console_pending_count(handle.as_raw_handle()),
            &mut std::io::stdout().lock(),
            &mut SystemClock,
        ),
        ResolvedAction::Window { .. } => loop {
            if let Some(window) = focus::attached_console_host_window() {
                print!("{}", console_control::window_output(window));
                break Ok(());
            }
            if window_deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                break Err(anyhow::anyhow!(
                    "the managed console has no window that hosts it"
                ));
            }
            std::thread::sleep(CONSOLE_WINDOW_POLL);
        },
        ResolvedAction::Close => {
            console_processes = attached_console_processes()?;
            tab_host = tab_host_among(&console_processes, recorded_host.as_ref())?;
            let window = unsafe { GetConsoleWindow() };
            if !window.is_null() {
                // Closing the surface is best-effort. Conhost can invalidate the HWND
                // before the console root exits, so the identity-bound process fallback
                // below remains authoritative.
                unsafe { PostMessageW(window, console_close_message(), 0, 0) };
            }
            Ok(())
        }
    };
    free_console();
    result?;
    if close_requested {
        std::thread::sleep(std::time::Duration::from_millis(250));
        end_console_processes(
            &anchor,
            pid,
            &console_processes,
            || match ownership::owner_at_close(records.directory) {
                ownership::OwnerAtClose::Live { pid, .. } => Some(pid),
                _ => None,
            },
            tab_host,
        )?;
        end_tab_host(recorded_host.as_ref())
    } else {
        Ok(())
    }
}

// Ends every listed process that still runs, through the handle opened by its listed PID,
// whether or not the process the close attached by still runs, then waits for that process to
// exit. The recorded root ranks only while the close attaches by it: once the root has ended,
// a listed process with its PID is another process. While the close attaches by the live root,
// the owner lookup only orders the termination requests: an owner record that cannot be read,
// or an owner that cannot be verified, only loses its place in that order. The refusals of an
// unread record or an unverified owner belong to the close whose root has ended.
fn end_console_processes(
    anchor: &ConsoleAnchor,
    recorded_root: u32,
    processes: &[ConsoleProcess],
    live_owner: impl FnOnce() -> Option<u32>,
    tab_host: Option<u32>,
) -> Result<()> {
    let (root, owner) = match anchor.owner {
        true => (None, Some(anchor.pid)),
        false => (Some(recorded_root), live_owner()),
    };
    terminate_console_processes(processes, root, owner, tab_host)?;
    wait_for_console_process_exit(&anchor.process)
}

// The host of a tab waits for the root and ends on its own, without a failure code, once
// the root has ended. One that does not is stalled, and its tab would stay open after
// the session is closed: it is ended here, without a failure code, so that Windows
// Terminal closes the tab. A host that has ended, or another process behind its pid, is
// left alone; a host that cannot be inspected is an error. An inspection error prevents this
// function from ending the host.
fn end_tab_host(recorded: Option<&(u32, WindowsProcessIdentity)>) -> Result<()> {
    let Some((pid, identity)) = recorded else {
        return Ok(());
    };
    // Verify the host before asking for termination access.
    let watched = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION | SYNCHRONIZE, 0, *pid) };
    if watched.is_null() {
        let error = std::io::Error::last_os_error();
        // Win32 reports ERROR_INVALID_PARAMETER for a PID that no process has.
        if error.raw_os_error() == Some(ERROR_INVALID_PARAMETER as i32) {
            return Ok(());
        }
        return Err(error).with_context(|| {
            format!("the Windows Terminal tab host {pid} could not be inspected")
        });
    }
    let watched = unsafe { OwnedHandle::from_raw_handle(watched) };
    let ended = |wait: Duration| {
        let waited =
            unsafe { WaitForSingleObject(watched.as_raw_handle(), wait.as_millis() as u32) };
        waited == WAIT_OBJECT_0
    };
    // Only a process that is positively the recorded host is ever ended here.
    let is_host = || is_recorded_host(&watched, *pid, identity);
    let host_wait = || -> Result<Duration> {
        use crate::native::session::close::budget;
        Ok(budget::deadline()
            .map(budget::close_remaining)
            .transpose()?
            .unwrap_or(TAB_HOST_EXIT_WAIT)
            .min(TAB_HOST_EXIT_WAIT))
    };
    if ended(Duration::ZERO) || !is_host()? || ended(host_wait()?) {
        return Ok(());
    }
    // The pid cannot be given to another process while `watched` is open, so this is
    // the same process.
    // allow-end-by-pid: `watched` holds this PID and `is_host` matched its recorded identity.
    let handle = unsafe { OpenProcess(PROCESS_TERMINATE | SYNCHRONIZE, 0, *pid) };
    if handle.is_null() {
        return Err(std::io::Error::last_os_error()).with_context(|| {
            format!("failed to open the stalled Windows Terminal tab host {pid}")
        });
    }
    let handle = unsafe { OwnedHandle::from_raw_handle(handle) };
    crate::native::session::close::budget::check()?;
    terminate_or_see_exit(
        handle.as_raw_handle(),
        0,
        host_wait()?.min(REFUSED_TERMINATION_EXIT_WAIT),
    )
    .with_context(|| format!("failed to end the stalled Windows Terminal tab host {pid}"))?;
    if !ended(host_wait()?) {
        bail!("the stalled Windows Terminal tab host {pid} did not end");
    }
    Ok(())
}

#[derive(Debug, Eq, PartialEq)]
enum DialogDecision {
    Changed,
    Send,
}

fn dialog_decision(expected: &str, actual: &str) -> DialogDecision {
    if expected == actual {
        DialogDecision::Send
    } else {
        DialogDecision::Changed
    }
}

fn attached_screen() -> Result<String> {
    use windows_sys::Win32::{
        Foundation::GENERIC_READ,
        System::Console::{
            CONSOLE_SCREEN_BUFFER_INFO, COORD, GetConsoleScreenBufferInfo,
            ReadConsoleOutputCharacterW,
        },
    };
    let name: Vec<u16> = "CONOUT$".encode_utf16().chain(Some(0)).collect();
    let raw = unsafe {
        CreateFileW(
            name.as_ptr(),
            GENERIC_READ,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            std::ptr::null(),
            OPEN_EXISTING,
            0,
            std::ptr::null_mut(),
        )
    };
    if raw == INVALID_HANDLE_VALUE {
        return Err(std::io::Error::last_os_error().into());
    }
    let handle = unsafe { OwnedHandle::from_raw_handle(raw) };
    let mut info: CONSOLE_SCREEN_BUFFER_INFO = unsafe { std::mem::zeroed() };
    if unsafe { GetConsoleScreenBufferInfo(handle.as_raw_handle(), &mut info) } == 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    let width = i32::from(info.srWindow.Right) - i32::from(info.srWindow.Left) + 1;
    let height = i32::from(info.srWindow.Bottom) - i32::from(info.srWindow.Top) + 1;
    if width <= 0 || height <= 0 || width * height > 131072 {
        bail!("invalid managed console screen dimensions");
    }
    let mut text = String::new();
    for y in info.srWindow.Top..=info.srWindow.Bottom {
        let mut line = vec![0u16; width as usize];
        let mut read = 0;
        if unsafe {
            ReadConsoleOutputCharacterW(
                handle.as_raw_handle(),
                line.as_mut_ptr(),
                width as u32,
                COORD {
                    X: info.srWindow.Left,
                    Y: y,
                },
                &mut read,
            )
        } == 0
        {
            return Err(std::io::Error::last_os_error())
                .context("could not read the managed console screen");
        }
        text.push_str(&screen_row(&line, read)?);
        text.push('\n');
    }
    Ok(text)
}

// The console returns a full-width character once although it fills two cells, so a row
// with Korean text or an emoji holds fewer characters than cells. Only a count beyond the
// row is a failed read.
fn screen_row(cells: &[u16], read: u32) -> Result<String> {
    let characters = cells
        .get(..read as usize)
        .context("the managed console returned more characters than the screen row holds")?;
    Ok(String::from_utf16(characters)?)
}

fn read_send_payload(
    path: &Path,
    submit_count: usize,
    timeout: Duration,
) -> Result<(String, Instant)> {
    if !super::windows_budget::windows_console_submit_delays_fit(submit_count, timeout) {
        bail!("{}", console_control::SUBMIT_DELAYS_EXHAUSTED);
    }
    let deadline = Instant::now()
        .checked_add(timeout)
        .context("Windows console input timeout is too large")?;
    let input = crate::native::session::RecordReader::at(path)
        .raw_text()
        .with_context(|| format!("failed to read prompt payload {}", path.display()))?;
    Ok((input, deadline))
}

// Screen capture, attachment and drain waits are outside this section. Each write
// shares the lifecycle lock with claim retirement and closed-state publication.
fn dispatch_with_claim<T>(
    directory: &Path,
    expected: Option<&str>,
    expires: Option<u128>,
    within_budget: impl FnOnce() -> bool,
    write: impl FnOnce() -> Result<T>,
) -> Result<Option<T>> {
    let Some(expected) = expected else {
        return write().map(Some);
    };
    let store = Store::open_unchecked(directory);
    use crate::native::session::turn::ClaimCurrency;
    let verdict = ClaimCurrency::input(expected, expires)
        .run(&store, || Ok(within_budget().then(write).transpose()))
        .context("could not verify claim currency before input")?;
    match verdict {
        Ok(result) => result,
        Err(_) => Ok(None),
    }
}

fn guarded_text_write_with(
    attempted: &mut bool,
    guard: impl FnOnce(&mut dyn FnMut() -> Result<u32>) -> Result<Option<u32>>,
    mut write: impl FnMut() -> Result<u32>,
) -> Result<u32> {
    let previously_attempted = *attempted;
    let result = guard(&mut || {
        *attempted = true;
        write()
    });
    match result {
        Ok(Some(count)) => Ok(count),
        Ok(None) if !previously_attempted => bail!("{}", console_control::STALE_BEFORE_INPUT),
        Ok(None) => bail!("{}", console_control::STALE_AFTER_INPUT),
        Err(error) if !*attempted => {
            bail!("{}\n{error:#}", console_control::CLAIM_GUARD_BEFORE_INPUT)
        }
        Err(error) => Err(error),
    }
}

fn guarded_key_with(
    input: &super::GuardedDialogInput,
    actual: &str,
    write: impl FnOnce(super::DialogKey) -> Result<bool>,
) -> Result<console_control::DialogReply> {
    use console_control::DialogReply;
    match dialog_decision(&input.screen, actual) {
        DialogDecision::Changed => Ok(DialogReply::Changed),
        DialogDecision::Send => Ok(if write(input.key)? {
            DialogReply::Sent
        } else {
            DialogReply::Stale
        }),
    }
}

pub(in crate::native) enum AttachedInput {
    Dialog {
        deadline: Instant,
    },
    Text {
        newline: ConsoleNewline,
        deadline: Instant,
    },
    ClaimedSend {
        newline: ConsoleNewline,
        deadline: Instant,
        submit_count: usize,
    },
}

// Shared post-attachment dispatch. Tests replace only screen and console operations.
#[allow(clippy::too_many_arguments)]
pub(in crate::native) fn dispatch_attached_input<C: Clock>(
    directory: &Path,
    payload: &[u8],
    action: AttachedInput,
    screen: impl FnOnce() -> Result<String>,
    mut write: impl FnMut(&[INPUT_RECORD]) -> Result<u32>,
    pending: impl FnMut() -> Result<u32>,
    output: &mut impl std::io::Write,
    clock: &mut C,
) -> Result<()> {
    let (newline, deadline, default_count) = match action {
        AttachedInput::Dialog { deadline } => {
            let input = console_control::decode_dialog_payload(payload)?;
            let outcome = guarded_key_with(&input, &screen()?, |key| {
                dispatch_with_claim(
                    directory,
                    input.expected_claim.as_deref(),
                    input.expires_unix_ms,
                    || clock.now() < deadline,
                    || {
                        let records = build_dialog_records(key);
                        check_written_count(write(&records)?, records.len())
                    },
                )
                .map(|v| v.is_some())
            })?;
            return console_control::write_dialog_reply(output, outcome);
        }
        AttachedInput::Text { newline, deadline } => (newline, deadline, None),
        AttachedInput::ClaimedSend {
            newline,
            deadline,
            submit_count,
        } => (newline, deadline, Some(submit_count)),
    };
    let input = console_control::decode_text_payload(payload)?;
    if default_count.is_some()
        && (input.expected_claim.as_deref().is_none_or(str::is_empty)
            || input.expires_unix_ms.is_none())
    {
        bail!("claimed Windows console send requires a Claim and expiry");
    }

    let mut attempted = false;
    let guarded_write = |chunk: &[INPUT_RECORD], clock: &mut C| {
        guarded_text_write_with(
            &mut attempted,
            |write| {
                dispatch_with_claim(
                    directory,
                    input.expected_claim.as_deref(),
                    input.expires_unix_ms,
                    || clock.now() < deadline,
                    write,
                )
            },
            || write(chunk),
        )
    };
    if let Some(count) = default_count {
        write_console_input_with(
            &input.text,
            count,
            newline,
            deadline,
            guarded_write,
            pending,
            clock,
        )
    } else {
        write_text_only_with(
            &input.text,
            newline,
            deadline,
            guarded_write,
            pending,
            output,
            clock,
        )
    }
}

fn open_console_input(access: u32) -> Result<OwnedHandle> {
    let name: Vec<u16> = "CONIN$".encode_utf16().chain(Some(0)).collect();
    let raw = unsafe {
        CreateFileW(
            name.as_ptr(),
            access,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            std::ptr::null(),
            OPEN_EXISTING,
            0,
            std::ptr::null_mut(),
        )
    };
    if raw == INVALID_HANDLE_VALUE {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok(unsafe { OwnedHandle::from_raw_handle(raw) })
}

fn build_dialog_records(key: super::DialogKey) -> Vec<INPUT_RECORD> {
    let mut records = Vec::new();
    if key == super::DialogKey::DownEnter {
        for key_down in [1, 0] {
            records.push(INPUT_RECORD {
                EventType: KEY_EVENT as u16,
                Event: windows_sys::Win32::System::Console::INPUT_RECORD_0 {
                    KeyEvent: KEY_EVENT_RECORD {
                        bKeyDown: key_down,
                        wRepeatCount: 1,
                        wVirtualKeyCode: 0x28,
                        wVirtualScanCode: 0x50,
                        uChar: KEY_EVENT_RECORD_0 { UnicodeChar: 0 },
                        dwControlKeyState: 0,
                    },
                },
            });
        }
    }
    records.extend(build_console_input_records("", 1, ConsoleNewline::LineFeed));
    records
}

struct ConsoleProcess {
    pid: u32,
    handle: OwnedHandle,
}

fn attached_console_processes() -> Result<Vec<ConsoleProcess>> {
    attached_console_processes_from(console_process_list)
}

// The PIDs of the processes attached to the console this process is attached to, itself
// included.
fn console_process_list() -> Result<Vec<u32>> {
    let mut processes = vec![0u32; 64];
    loop {
        let count =
            unsafe { GetConsoleProcessList(processes.as_mut_ptr(), processes.len() as u32) };
        if count == 0 {
            return Err(std::io::Error::last_os_error())
                .context("failed to enumerate managed Windows console processes");
        }
        if count as usize <= processes.len() {
            processes.truncate(count as usize);
            return Ok(processes);
        }
        processes.resize(count as usize, 0);
    }
}

// The console's processes, each held by a handle opened by a PID that `list` gives. A listed
// process can exit before it is opened, and Windows can give its PID to a process outside this
// console, which the handle then names (#508). So the console is listed again while every handle
// is held. A held handle keeps its PID from being given to another process, so a handle is kept
// when its PID was in the first listing and the process it holds is in the console at the second.
// Every other handle is closed here and its process is not ended. The two listings show no more:
// a process that left the console and attached again between them is kept, and so is one that
// took a listed PID before the open and attached by the second listing. A test gives the listings
// (`tests::a_listed_pid_that_names_a_process_outside_the_console_is_closed_without_being_ended`).
fn attached_console_processes_from(
    mut list: impl FnMut() -> Result<Vec<u32>>,
) -> Result<Vec<ConsoleProcess>> {
    let current_pid = std::process::id();
    let mut held = list()?
        .into_iter()
        .filter(|pid| *pid != current_pid)
        .filter_map(|pid| {
            let handle = unsafe {
                // allow-end-by-pid: the console is listed again while these handles are held, and only PIDs listed both times are kept.
                OpenProcess(
                    PROCESS_TERMINATE | PROCESS_QUERY_LIMITED_INFORMATION | SYNCHRONIZE,
                    0,
                    pid,
                )
            };
            if handle.is_null() {
                if agent_bridge::process_is_alive(pid) {
                    return Some(Err(std::io::Error::last_os_error()).with_context(|| {
                        format!("failed to retain managed console process {pid}")
                    }));
                }
                return None;
            }
            Some(Ok(ConsoleProcess {
                pid,
                handle: unsafe { OwnedHandle::from_raw_handle(handle) },
            }))
        })
        .collect::<Result<Vec<_>>>()?;
    let listed_again = list()?;
    held.retain(|process| listed_again.contains(&process.pid));
    Ok(held)
}

// The host of a Windows Terminal tab creates the console root in the tab's console and
// sits in that console until the root has attached to it. A close that comes in that
// time finds it among the console's processes. It is the tab's own process: Windows
// Terminal keeps the tab open when it ends with a failure code.
//
// The host records its own pid and identity in the session directory. A process of the
// console is the host when its PID and held incarnation match the record. A running process
// with the host's PID whose identity cannot be read may be the host, and is an error.
fn tab_host_among(
    processes: &[ConsoleProcess],
    recorded: Option<&(u32, WindowsProcessIdentity)>,
) -> Result<Option<u32>> {
    let Some((pid, identity)) = recorded else {
        return Ok(None);
    };
    let Some(process) = processes.iter().find(|process| process.pid == *pid) else {
        return Ok(None);
    };
    Ok(is_recorded_host(&process.handle, *pid, identity)?.then_some(process.pid))
}

// Whether the process held by `handle` is the recorded tab host. A process that has ended is
// not; one that runs and cannot be inspected is an error.
fn is_recorded_host(
    handle: &OwnedHandle,
    pid: u32,
    identity: &WindowsProcessIdentity,
) -> Result<bool> {
    match query_process_identity_from_handle(handle.as_raw_handle()) {
        Ok(live) => Ok(super::WindowsIncarnation::compare_observed(identity, &live)
            == super::WindowsIdentityMatch::Same),
        Err(_) if unsafe { WaitForSingleObject(handle.as_raw_handle(), 0) } == WAIT_OBJECT_0 => {
            Ok(false)
        }
        Err(error) => Err(error.context(format!(
            "the Windows Terminal tab host {pid} could not be inspected"
        ))),
    }
}

// Ends the process with this pid if it is still the process of this identity. A process
// that has ended, or another process behind the pid, is left alone.
fn terminate_by_identity(
    pid: u32,
    identity: &WindowsProcessIdentity,
    deadline: Instant,
) -> Result<()> {
    let Some(handle) = open_recorded_incarnation(pid, identity, PROCESS_TERMINATE)? else {
        return Ok(());
    };
    terminate_process_until(handle.as_raw_handle(), deadline)
}

// Termination is requested for the processes of the session first, then for the owner, then
// for the root that started the owner, and for the tab host last and without a failure code,
// so that the tab closes. Windows ends each process after its request returns, so they can
// exit in another order; the window close message posted before can end any of them first;
// and a process that is ending when its turn comes is let exit.
fn terminate_console_processes(
    processes: &[ConsoleProcess],
    root_pid: Option<u32>,
    owner_pid: Option<u32>,
    tab_host: Option<u32>,
) -> Result<()> {
    let rank = |process: &ConsoleProcess| {
        if Some(process.pid) == tab_host {
            3
        } else if Some(process.pid) == root_pid {
            2
        } else if Some(process.pid) == owner_pid {
            1
        } else {
            0
        }
    };
    let mut ordered = processes.iter().collect::<Vec<_>>();
    ordered.sort_by_key(|process| rank(process));
    for process in ordered {
        let handle = process.handle.as_raw_handle();
        if unsafe { WaitForSingleObject(handle, 0) }
            == windows_sys::Win32::Foundation::WAIT_OBJECT_0
        {
            continue;
        }
        let exit_code = if Some(process.pid) == tab_host { 0 } else { 1 };
        terminate_or_see_exit(handle, exit_code, REFUSED_TERMINATION_EXIT_WAIT)
            .with_context(|| format!("failed to terminate console process {}", process.pid))?;
        #[cfg(test)]
        tests::after_console_termination(process.pid, exit_code)?;
    }
    Ok(())
}

fn console_close_message() -> u32 {
    WM_CLOSE
}

// Waits up to five seconds for the process the close attached by to exit, on the handle the
// close holds: Windows gives its PID to no other process while that handle is open, so the
// wait reads no identity, which Windows can refuse for a process that is ending (#497).
fn wait_for_console_process_exit(process: &OwnedHandle) -> Result<()> {
    #[cfg(test)]
    tests::before_console_exit_wait();
    let millis = 5_000;
    // A test that expects the timeout records the bound and waits for none of it.
    #[cfg(test)]
    let millis = tests::console_exit_wait(process, millis);
    match unsafe { WaitForSingleObject(process.as_raw_handle(), millis) } {
        WAIT_OBJECT_0 => Ok(()),
        WAIT_TIMEOUT => bail!("managed Windows console did not close within 5 seconds"),
        WAIT_FAILED => Err(std::io::Error::last_os_error())
            .context("could not wait for managed Windows console exit"),
        other => bail!("unexpected Windows console exit wait result {other}"),
    }
}

// Opens the console input before the dispatch, as `dispatch_attached_send` does: an open that
// outlasts the expiry is then seen by the claim and expiry check under the lock, right before
// the key is written.
#[allow(clippy::too_many_arguments)]
pub(in crate::native) fn dispatch_attached_dialog<H>(
    directory: &Path,
    payload: &[u8],
    deadline: Instant,
    open: impl FnOnce() -> Result<H>,
    screen: impl FnOnce() -> Result<String>,
    mut write: impl FnMut(&H, &[INPUT_RECORD]) -> Result<u32>,
    output: &mut impl std::io::Write,
    clock: &mut impl Clock,
) -> Result<()> {
    let handle = open()?;
    dispatch_attached_input(
        directory,
        payload,
        AttachedInput::Dialog { deadline },
        screen,
        |chunk| write(&handle, chunk),
        || unreachable!("dialog has no drain"),
        output,
        clock,
    )
}

pub(in crate::native) fn dispatch_attached_send<H>(
    directory: &Path,
    send: console_control::ResolvedSend,
    open: impl FnOnce() -> Result<H>,
    mut write: impl FnMut(&H, &[INPUT_RECORD]) -> Result<u32>,
    mut pending: impl FnMut(&H) -> Result<u32>,
    output: &mut impl std::io::Write,
    clock: &mut impl Clock,
) -> Result<()> {
    let (input, deadline) = read_send_payload(&send.input, send.submit_count, send.timeout)?;
    let handle = open()?;
    let claimed = send.claimed();
    let submit_count = send.submit_count;
    let newline = send.newline;
    let mut write = |chunk: &[INPUT_RECORD]| write(&handle, chunk);
    let pending = || pending(&handle);
    if submit_count == 0 || claimed {
        let action = if claimed {
            AttachedInput::ClaimedSend {
                newline,
                deadline,
                submit_count,
            }
        } else {
            AttachedInput::Text { newline, deadline }
        };
        return dispatch_attached_input(
            directory,
            input.as_bytes(),
            action,
            || unreachable!("text sends do not read the screen"),
            write,
            pending,
            output,
            clock,
        );
    }
    if clock.now() >= deadline {
        bail!("Windows console input timed out before delivery");
    }
    write_console_input_with(
        &input,
        submit_count,
        newline,
        deadline,
        |chunk, _| write(chunk),
        pending,
        clock,
    )
}

fn write_console_input_with<C: Clock>(
    input: &str,
    submit_count: usize,
    newline: ConsoleNewline,
    deadline: Instant,
    mut write: impl FnMut(&[INPUT_RECORD], &mut C) -> Result<u32>,
    mut pending: impl FnMut() -> Result<u32>,
    clock: &mut C,
) -> Result<()> {
    let first_submit = super::windows_budget::windows_console_immediate_submit_count(submit_count);
    write_input_records(
        &build_console_input_records(input, first_submit, newline),
        |chunk| write(chunk, clock),
    )?;
    for _ in first_submit..submit_count {
        // Codex detects the fast synthetic text batch as a paste. Keep both
        // its confirmation Return and later submission Return out of that
        // batch so processing speed cannot decide which action they perform.
        let delay = super::windows_budget::windows_console_extra_submit_delay();
        // Temporary measure for issue #124
        wait_for_console_input_drain_with(
            &mut pending,
            deadline - delay,
            Duration::from_millis(50),
            clock,
        )?;
        let remaining = deadline.saturating_duration_since(clock.now());
        if delay >= remaining {
            bail!("Windows console input timed out before the next submission Return");
        }
        clock.sleep(delay);
        write_input_records(
            &build_console_input_records("", 1, ConsoleNewline::LineFeed),
            |chunk| write(chunk, clock),
        )?;
    }
    Ok(())
}

fn console_pending_count(handle: windows_sys::Win32::Foundation::HANDLE) -> Result<u32> {
    let mut pending = 0;
    if unsafe { GetNumberOfConsoleInputEvents(handle, &mut pending) } == 0 {
        return Err(std::io::Error::last_os_error())
            .context("failed to read managed Windows console input event count");
    }
    Ok(pending)
}

fn write_text_only_with<C: Clock>(
    input: &str,
    newline: ConsoleNewline,
    deadline: Instant,
    mut write: impl FnMut(&[INPUT_RECORD], &mut C) -> Result<u32>,
    pending: impl FnMut() -> Result<u32>,
    output: &mut impl std::io::Write,
    clock: &mut C,
) -> Result<()> {
    let records = build_console_input_records(input, 0, newline);
    for chunk in records.chunks(1024) {
        if clock.now() >= deadline {
            bail!("Windows console input timed out during text delivery");
        }
        check_written_count(write(chunk, clock)?, chunk.len())?;
    }
    wait_for_console_input_drain_with(pending, deadline, Duration::from_millis(50), clock)?;
    if clock.now() >= deadline {
        bail!("Windows console input drain exceeded the deadline");
    }
    console_control::write_text_count(output, input.chars().count())?;
    Ok(())
}

fn wait_for_console_input_drain_with(
    mut pending: impl FnMut() -> Result<u32>,
    deadline: Instant,
    poll: Duration,
    clock: &mut impl Clock,
) -> Result<()> {
    while clock.now() < deadline {
        if pending()? == 0 {
            return Ok(());
        }
        let remaining = deadline.saturating_duration_since(clock.now());
        clock.sleep(poll.min(remaining));
    }
    bail!("Windows console input was not consumed before the submission Return")
}

fn write_input_records(
    records: &[INPUT_RECORD],
    mut write: impl FnMut(&[INPUT_RECORD]) -> Result<u32>,
) -> Result<()> {
    for chunk in records.chunks(1024) {
        check_written_count(write(chunk)?, chunk.len())?;
    }
    Ok(())
}

fn check_written_count(written: u32, expected: usize) -> Result<()> {
    if written as usize != expected {
        bail!("managed Windows console accepted only {written} of {expected} input events");
    }
    Ok(())
}

fn write_console_chunk(
    handle: windows_sys::Win32::Foundation::HANDLE,
    chunk: &[INPUT_RECORD],
) -> Result<u32> {
    let mut written = 0;
    if unsafe { WriteConsoleInputW(handle, chunk.as_ptr(), chunk.len() as u32, &mut written) } == 0
    {
        return Err(std::io::Error::last_os_error())
            .context("failed to write managed Windows console input");
    }
    Ok(written)
}

fn build_console_input_records(
    input: &str,
    submit_count: usize,
    newline: ConsoleNewline,
) -> Vec<INPUT_RECORD> {
    let mut records = Vec::new();
    for character in input.encode_utf16() {
        let soft_return = character == u16::from(b'\n') && newline == ConsoleNewline::ShiftReturn;
        // A UTF-16 surrogate unit gets a key-down event only. Codex reads the console through
        // crossterm (openai-oss-forks/crossterm ed1cdab, src/event/sys/windows/parse.rs), which
        // buffers a surrogate unit regardless of bKeyDown and combines it with the next surrogate
        // event: the high surrogate's release discarded the pair, and a release pair after the
        // completed character would repeat it, because a combined pair is always a press (#147).
        // Remove when the provider accepts text through an input API instead of key events.
        let key_states: &[i32] = if (0xD800..=0xDFFF).contains(&character) {
            &[1]
        } else {
            &[1, 0]
        };
        for &key_down in key_states {
            records.push(INPUT_RECORD {
                EventType: KEY_EVENT as u16,
                Event: windows_sys::Win32::System::Console::INPUT_RECORD_0 {
                    KeyEvent: KEY_EVENT_RECORD {
                        bKeyDown: key_down,
                        wRepeatCount: 1,
                        wVirtualKeyCode: if soft_return { 0x0d } else { 0 },
                        wVirtualScanCode: if soft_return { 0x1c } else { 0 },
                        uChar: KEY_EVENT_RECORD_0 {
                            UnicodeChar: if soft_return {
                                u16::from(b'\r')
                            } else {
                                character
                            },
                        },
                        dwControlKeyState: if soft_return { SHIFT_PRESSED } else { 0 },
                    },
                },
            });
        }
    }
    for _ in 0..submit_count {
        for key_down in [1, 0] {
            records.push(INPUT_RECORD {
                EventType: KEY_EVENT as u16,
                Event: windows_sys::Win32::System::Console::INPUT_RECORD_0 {
                    KeyEvent: KEY_EVENT_RECORD {
                        bKeyDown: key_down,
                        wRepeatCount: 1,
                        wVirtualKeyCode: 0x0d,
                        wVirtualScanCode: 0x1c,
                        uChar: KEY_EVENT_RECORD_0 {
                            UnicodeChar: u16::from(b'\r'),
                        },
                        dwControlKeyState: 0,
                    },
                },
            });
        }
    }
    records
}

#[cfg(test)]
mod tests;
