//! Hosts a managed console in a tab of the `agent-bridge` window of Windows Terminal.
//!
//! `wt.exe` creates the process of a new tab itself, so the launcher cannot create the
//! console root suspended and attest it, as it does for a console window of its own. The
//! tab therefore runs this binary as `native-console-host`. The host creates the same
//! PowerShell root, suspended, in the tab's console, offers its attested identity through
//! the private session directory, and starts it only after the launcher has durably bound
//! the surface. The session then has the same root, command line and environment as in a
//! console window, and every later control path is unchanged.
//!
//! The tab goes to a window named `agent-bridge`, which Windows Terminal creates when it
//! does not exist. By default it never goes to a window the user works in: Windows
//! Terminal selects a new tab, cannot create one unselected, and offers no way to select
//! the earlier tab again, so a tab there takes the keyboard inside that window for good.
//! `settings windows-tab-window current` is the user's choice of exactly that.
//!
//! Two records, each with one writer, and one decision carry the handshake:
//!
//! - `console-host.json`, written by the launcher: the root to create and the attempt it
//!   belongs to. Rewritten with `accepted` once the surface is bound. Removing it cancels
//!   the attempt.
//! - `console-host-offer.json`, written by the host: the suspended root and the terminal
//!   window that hosts the tab; `started` once the host has resumed the root and returned
//!   from its bounded attempt to leave the console; or the reason it refused.
//! - `console-host-decision`, created exactly once, by the host to start the root or by
//!   the launcher to give the tab up after it accepted the offer. Whoever creates it has
//!   decided; the other side finds it there.
//!
//! What can be left behind is settled by who is still there to end it:
//!
//! - From its creation until after it was started, the root is in a job that ends it when
//!   the host ends, so a host that dies leaves no process. A host that is alive ends the
//!   root itself when the request is cancelled or runs out of time.
//! - The launcher ends the offered root by its identity when it gives the tab up and the
//!   host has not decided to start the root: the decision keeps the host from starting it
//!   afterwards. When the host has decided, the root starts the session's wrapper and
//!   provider, and the launcher ends nothing: a host that has decided but not confirmed
//!   the start in time leaves a surface that counts as started, and the launch goes on
//!   to wait for the provider like every launch. A launch that fails there is fenced, so
//!   a wrapper that starts later starts no provider, and the surface stays bound to the
//!   session, where `close-session` finds the console by its root.
//! - A console window is created only after the request has been withdrawn. A host that
//!   arrives later, or notices later, never starts its root: until it has noticed, an
//!   empty tab can exist beside the console window, but the session is bound to, and
//!   started in, only one of them.
//!
//! Replace this with the creation and attestation of the root in the launcher when
//! Windows Terminal can adopt a process that its caller created.
use crate::native::session::{Reader, RecordReader, RecordStore, Store};
use std::{
    cell::Cell,
    cmp::Ordering,
    collections::BTreeMap,
    ffi::{OsStr, OsString},
    os::windows::{
        ffi::OsStrExt,
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
    },
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use windows_sys::Win32::{
    Foundation::{TRUE, WAIT_OBJECT_0},
    Globalization::{CSTR_EQUAL, CSTR_GREATER_THAN, CSTR_LESS_THAN, CompareStringOrdinal},
    System::{
        Console::{FlushConsoleInputBuffer, FreeConsole, GetConsoleProcessList},
        JobObjects::{
            CreateJobObjectW, JOB_OBJECT_LIMIT_BREAKAWAY_OK, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
            JOB_OBJECT_LIMIT_SILENT_BREAKAWAY_OK, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
            JobObjectExtendedLimitInformation, SetInformationJobObject,
        },
        Threading::{
            CREATE_NEW_PROCESS_GROUP, CREATE_SUSPENDED, INFINITE, STARTUPINFOW, WaitForSingleObject,
        },
    },
    UI::WindowsAndMessaging::GetShellWindow,
};

use super::super::super::settings::WindowsTabWindow;
use super::{
    CreatedProcess, WindowsProcessIdentity, console_startup_info,
    focus::{ForegroundGuard, attached_console_host_window},
    query_process_identity, query_process_identity_from_handle, terminate_by_identity,
    terminate_process_until,
};
use crate::native::terminal::TerminalKind;

const HOST_COMMAND: &str = TerminalKind::WindowsConsole.registration().host_command;

const WINDOW_NAME: &str = "agent-bridge";
const REQUEST_FILE: &str = "console-host.json";
const OFFER_FILE: &str = "console-host-offer.json";
const DECISION_FILE: &str = "console-host-decision";
// Written by the host about itself, and kept for as long as the session directory: a
// close reads it to know the host among the processes of the console.
const HOST_PROCESS_FILE: &str = "console-host-process.json";
// Set only for `wt.exe`. Windows Terminal passes the environment of that invocation to
// the tab, so a host that finds its attempt here runs in the launcher's environment.
const ATTEMPT_ENV: &str = "AGENT_BRIDGE_CONSOLE_HOST_ATTEMPT";
const POLL_INTERVAL: Duration = Duration::from_millis(10);
// How long a tab may take to offer its root before a console window is created instead.
const OFFER_TIMEOUT: Duration = Duration::from_secs(8);
// How long the launcher waits for start confirmation after binding.
const START_TIMEOUT: Duration = Duration::from_secs(5);
// How long the host waits for the started root to attach to the tab's console. Shorter
// than `START_TIMEOUT`, because the host confirms the start only afterwards.
const ATTACH_TIMEOUT: Duration = Duration::from_secs(3);
// How long the host waits for Windows Terminal to take the console's hidden window.
const WINDOW_TIMEOUT: Duration = Duration::from_millis(300);
// How long a close keeps trying to read the record of the tab host.
const HOST_RECORD_READ_WAIT: Duration = Duration::from_millis(500);

#[derive(Clone, Debug, Deserialize, Serialize)]
struct HostRequest {
    schema: u32,
    attempt: String,
    executable: String,
    command_line: String,
    deadline_unix_ms: u128,
    accepted: bool,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
struct HostOffer {
    schema: u32,
    attempt: String,
    #[serde(default)]
    pid: u32,
    #[serde(default)]
    identity: Option<WindowsProcessIdentity>,
    // The terminal window that hosts the tab, or 0 when the console reports none.
    #[serde(default)]
    window: u64,
    // Set after the host has resumed the root and returned from its bounded attempt to
    // leave the console.
    #[serde(default)]
    started: bool,
    #[serde(default)]
    error: Option<String>,
}

#[derive(Debug, Deserialize, Serialize)]
struct HostProcess {
    schema: u32,
    pid: u32,
    identity: WindowsProcessIdentity,
}

/// The tab host that recorded itself in this session directory. `None` when the session
/// never had one. A record that is there and cannot be read is an error: a close that
/// went on without it could end the host with a failure code and leave its tab open.
pub(super) fn recorded_host(directory: &Path) -> Result<Option<(u32, WindowsProcessIdentity)>> {
    let path = Reader::open_unchecked(directory)
        .private(HOST_PROCESS_FILE)
        .path()
        .to_owned();
    // The record is written once, by a rename, before the root exists. Only another
    // handle on the file can keep it from being read, and not for long.
    let deadline = Instant::now() + HOST_RECORD_READ_WAIT;
    let deadline = crate::native::session::close::budget::deadline()
        .map_or(deadline, |close| close.min(deadline));
    loop {
        let read = read_record::<HostProcess>(&path).and_then(|record| match record {
            Some(host) if host.schema != 1 => {
                bail!("unsupported tab host record schema {}", host.schema)
            }
            host => Ok(host.map(|host| (host.pid, host.identity))),
        });
        match read {
            Ok(host) => return Ok(host),
            Err(error) if Instant::now() >= deadline => {
                return Err(error).with_context(|| {
                    format!(
                        "the record of the Windows Terminal tab host cannot be read ({}); nothing was ended. Close the tab by hand if it is still open, remove that file, and close the session again",
                        path.display()
                    )
                });
            }
            Err(_) => std::thread::sleep(
                POLL_INTERVAL.min(deadline.saturating_duration_since(Instant::now())),
            ),
        }
    }
}

/// Called when the launch gives the tab up for a console window. A record that an
/// abandoned host left is kept when it can be read: a close then ends that host too if
/// it is still there. One that cannot be read is removed, and when it cannot be removed
/// either the launch stops here, before a surface exists that no close could end.
pub(super) fn forget_unreadable_host(directory: &Path) -> Result<()> {
    let path = Reader::open_unchecked(directory)
        .private(HOST_PROCESS_FILE)
        .path()
        .to_owned();
    if read_record::<HostProcess>(&path).is_ok_and(|host| host.is_none_or(|host| host.schema == 1))
    {
        return Ok(());
    }
    RecordStore::at(&path).remove().with_context(|| {
        format!(
            "the unreadable record of an abandoned Windows Terminal tab host could not be removed ({})",
            path.display()
        )
    })
}

// Required before a root is offered: without it a close cannot tell the host from the
// session's processes.
fn record_host(directory: &Path) -> Result<()> {
    let pid = std::process::id();
    write_record(
        Reader::open_unchecked(directory)
            .private(HOST_PROCESS_FILE)
            .path(),
        &HostProcess {
            schema: 1,
            pid,
            identity: query_process_identity(pid)?,
        },
    )
    .context("the tab host could not record itself")
}

pub(super) struct TabSurface {
    directory: PathBuf,
    request: HostRequest,
    pid: u32,
    identity: WindowsProcessIdentity,
    window: Option<isize>,
    // Whether the offer was accepted, after which the host may start the root.
    accepted: Cell<bool>,
    // Whether this launch took the decision on the root, once it has tried to.
    gave_up: Cell<Option<bool>>,
}

impl TabSurface {
    pub(super) fn pid(&self) -> u32 {
        self.pid
    }

    pub(super) fn identity(&self) -> &WindowsProcessIdentity {
        &self.identity
    }

    pub(super) fn host_window(&self) -> Option<isize> {
        self.window
    }

    // Tells the host that the surface is bound and waits until it has started the root.
    //
    // A host that does not confirm the start in time has either not decided to start the
    // root, and then this launch decides that it never will, or it has decided, and the
    // root runs or is about to. In the second case the surface counts as started: from
    // there the launch is judged like every launch, by the provider start that the
    // wrapper records, and a launch that fails there keeps its surface bound.
    pub(super) fn start(&self, startup_deadline: Instant) -> Result<()> {
        if Instant::now() >= startup_deadline {
            bail!("Windows Terminal tab startup timed out before the managed console started");
        }
        let mut request = self.request.clone();
        request.accepted = true;
        // Set first: a write that fails may still have reached the host.
        self.accepted.set(true);
        write_record(
            Reader::open_unchecked(&self.directory)
                .private(REQUEST_FILE)
                .path(),
            &request,
        )?;
        let deadline = startup_deadline.min(Instant::now() + START_TIMEOUT);
        loop {
            if let Some(offer) = read_offer(&self.directory, &self.request.attempt)? {
                if let Some(error) = offer.error {
                    bail!(
                        "the Windows Terminal tab host could not start the managed console: {error}"
                    );
                }
                if offer.started {
                    return Ok(());
                }
            }
            if Instant::now() >= deadline {
                if self.gives_up_first() {
                    bail!(
                        "the Windows Terminal tab host did not start the managed console in time"
                    );
                }
                return Ok(());
            }
            std::thread::sleep(POLL_INTERVAL);
        }
    }

    // Takes the decision on the root for this launch, once. `false` when the host took
    // it first, or when it cannot be recorded here and the host may still take it.
    fn gives_up_first(&self) -> bool {
        if let Some(decided) = self.gave_up.get() {
            return decided;
        }
        let decided = decide(&self.directory).unwrap_or(false);
        self.gave_up.set(Some(decided));
        decided
    }

    // Gives the tab up. Whether the root is started is decided once, by whoever creates
    // the decision file first. When this launch decides, the host can no longer start
    // the root, which is still suspended, and ending it is all there is to do.
    //
    // When the host has decided, the root runs or is about to, and it starts the
    // session's wrapper and provider. Nothing is ended then: a console that was started
    // is ended as a whole by `close-session`, which finds it by its root, and the launch
    // that is being failed keeps the wrapper from starting a provider. The exception is
    // a host that says it could not start the root: it has ended the root itself.
    pub(super) fn cleanup(&self, deadline: Instant) -> Result<()> {
        // The host stops at its next read, unless it has already seen the acceptance.
        let _ = RecordStore::at(
            Reader::open_unchecked(&self.directory)
                .private(REQUEST_FILE)
                .path(),
        )
        .remove();
        // A host that never saw an acceptance never decides.
        if self.accepted.get() && !self.gives_up_first() {
            let refused = read_offer(&self.directory, &self.request.attempt)
                .ok()
                .flatten()
                .is_some_and(|offer| offer.error.is_some());
            if !refused {
                bail!(
                    "the tab host started the managed console; it stays bound to the session, which close-session ends"
                );
            }
        }
        terminate_by_identity(self.pid, &self.identity, deadline)?;
        let _ = RecordStore::at(
            Reader::open_unchecked(&self.directory)
                .private(OFFER_FILE)
                .path(),
        )
        .remove();
        Ok(())
    }

    // The handshake is over once the root runs; the host reads none of its files again.
    pub(super) fn finish(&self) {
        cancel(&self.directory);
    }
}

/// Asks Windows Terminal for a tab and waits for its host to offer the suspended root.
/// Every error is a reason why no tab can be had; the request is withdrawn in that case
/// and the caller creates a console window instead.
pub(super) fn offer(
    powershell: &str,
    command_line: &str,
    directory: &Path,
    window: WindowsTabWindow,
    startup_deadline: Instant,
    guard: Option<&ForegroundGuard>,
) -> Result<TabSurface> {
    let path = std::env::var_os("PATH").context("PATH is not set")?;
    let terminal = locate_windows_terminal(&path)
        .context("Windows Terminal (wt.exe) was not found on an absolute PATH entry")?;
    if unsafe { GetShellWindow() }.is_null() {
        bail!("this desktop has no shell window");
    }
    let bridge = std::env::current_exe().context("failed to locate the current executable")?;
    let terminal_command = terminal_command_line(&terminal, &bridge, directory, window)?;
    let budget = startup_deadline.saturating_duration_since(Instant::now());
    let offer_deadline = Instant::now() + OFFER_TIMEOUT.min(budget / 2);
    let request = HostRequest {
        schema: 1,
        attempt: new_attempt(),
        executable: powershell.to_owned(),
        command_line: command_line.to_owned(),
        deadline_unix_ms: crate::native::session::primitives::unix_ms() + budget.as_millis(),
        accepted: false,
    };
    cancel(directory);
    write_record(
        Reader::open_unchecked(directory)
            .private(REQUEST_FILE)
            .path(),
        &request,
    )?;
    let offered = (|| {
        let environment = environment_block(Some(&request.attempt));
        CreatedProcess::create(
            &terminal,
            &terminal_command,
            0,
            &console_startup_info(),
            Some(&environment),
        )
        .context("failed to start Windows Terminal (wt.exe)")?;
        loop {
            if let Some(offer) = read_offer(directory, &request.attempt)? {
                let window = isize::try_from(offer.window)
                    .ok()
                    .filter(|window| *window != 0);
                // The host window is known now, so the keyboard is given back before the
                // surface is bound and the host discards what was typed in between. A
                // tab that refuses has brought its window to the front all the same.
                if let (Some(guard), Some(window)) = (guard, window) {
                    guard.host_is(window);
                }
                if let Some(error) = offer.error {
                    bail!("the tab host refused: {error}");
                }
                let identity = offer
                    .identity
                    .context("the tab host offered no process identity")?;
                verify_offered_root(offer.pid, &identity)?;
                return Ok((offer.pid, identity, window));
            }
            if Instant::now() >= offer_deadline {
                bail!("no tab host offered a managed console root in time");
            }
            std::thread::sleep(POLL_INTERVAL);
        }
    })();
    match offered {
        Ok((pid, identity, window)) => Ok(TabSurface {
            directory: directory.to_owned(),
            request,
            pid,
            identity,
            window,
            accepted: Cell::new(false),
            gave_up: Cell::new(None),
        }),
        Err(error) => {
            // The offer was never accepted, so no host starts a root for it: one that
            // arrives or notices later finds no request and ends the root it made, and
            // the job that holds the root ends it if that host is gone.
            cancel(directory);
            Err(error)
        }
    }
}

/// The tab's root process. Never fails the tab: a refusal is written to the offer so that
/// the launcher creates a console window at once, and the tab closes.
pub(in crate::native::terminal) fn run_host(directory: &Path) -> Result<()> {
    host(
        directory,
        std::env::var(ATTEMPT_ENV).ok().as_deref(),
        &TabConsole,
    );
    Ok(())
}

// What the host does to the console of its tab, apart from creating the root in it.
trait HostConsole {
    // The terminal window that hosts the tab, or 0 when the console reports none.
    fn window(&self) -> u64;
    fn discard_pending_input(&self) -> Result<()>;
    fn leave_once_attached(&self, root: &CreatedProcess);
}

struct TabConsole;

impl HostConsole for TabConsole {
    // The console of a tab has a hidden window of its own, owned by the terminal window
    // that hosts the tab. Windows Terminal takes it when it creates the tab; the host
    // waits a moment in case it runs before that.
    fn window(&self) -> u64 {
        let deadline = Instant::now() + WINDOW_TIMEOUT;
        loop {
            if let Some(window) = attached_console_host_window() {
                return window as usize as u64;
            }
            if Instant::now() >= deadline {
                return 0;
            }
            std::thread::sleep(POLL_INTERVAL);
        }
    }

    fn discard_pending_input(&self) -> Result<()> {
        discard_console_input(
            || {
                std::fs::OpenOptions::new()
                    .read(true)
                    .write(true)
                    .open("CONIN$")
            },
            |input| unsafe { FlushConsoleInputBuffer(input.as_raw_handle()) },
        )
    }

    // The session's console processes are ended with a failure code when it is closed,
    // and Windows Terminal keeps a tab whose root failed. The host therefore leaves the
    // console once the root has attached to it: it is then not one of the session's
    // console processes, ends on its own when the root does, and the tab closes. It stays
    // attached when the root never attaches, because leaving an empty console would close
    // the tab under the root, and when the root exits or the detach fails: the attempt is
    // bounded and reports nothing, and a close ends a host it finds still attached.
    fn leave_once_attached(&self, root: &CreatedProcess) {
        let deadline = Instant::now() + ATTACH_TIMEOUT;
        loop {
            if unsafe { WaitForSingleObject(root.process.as_raw_handle(), 0) } == WAIT_OBJECT_0 {
                return;
            }
            if console_process_ids().contains(&root.pid) {
                unsafe { FreeConsole() };
                return;
            }
            if Instant::now() >= deadline {
                return;
            }
            std::thread::sleep(POLL_INTERVAL);
        }
    }
}

// Opens the console input and discards what it holds; either failure is an error. Tests pass
// their own open and flush.
fn discard_console_input(
    open: impl FnOnce() -> std::io::Result<std::fs::File>,
    flush: impl FnOnce(&std::fs::File) -> i32,
) -> Result<()> {
    let input = open().context("failed to open the tab's console input")?;
    if flush(&input) == 0 {
        return Err(std::io::Error::last_os_error())
            .context("failed to discard the input typed into the tab");
    }
    Ok(())
}

fn host(directory: &Path, inherited_attempt: Option<&str>, console: &dyn HostConsole) {
    // No request: the attempt was cancelled before the tab existed.
    let Ok(Some(request)) = read_request(directory) else {
        return;
    };
    let mut offer = HostOffer {
        schema: 1,
        attempt: request.attempt.clone(),
        ..HostOffer::default()
    };
    match host_root(directory, &request, inherited_attempt, &mut offer, console) {
        // The hold is kept until the root has ended: one that could not be released
        // would end the root as soon as it is dropped.
        Ok(Some((root, _hold))) => {
            // The root runs, and nothing from here on may end it. The confirmation
            // follows the host's attempt to leave the console, so that a close that comes
            // after it usually does not find the host among the console's processes.
            console.leave_once_attached(&root);
            offer.started = true;
            let _ = write_record(
                Reader::open_unchecked(directory).private(OFFER_FILE).path(),
                &offer,
            );
            unsafe { WaitForSingleObject(root.process.as_raw_handle(), INFINITE) };
        }
        // Cancelled: the launcher has moved on and expects no offer.
        Ok(None) => {
            let _ = RecordStore::at(Reader::open_unchecked(directory).private(OFFER_FILE).path())
                .remove();
        }
        // No error comes after the root was started.
        Err(error) => {
            offer.error = Some(format!("{error:#}"));
            let _ = write_record(
                Reader::open_unchecked(directory).private(OFFER_FILE).path(),
                &offer,
            );
        }
    }
}

// The launcher and the host decide once, together, whether the root is started: the side
// that creates this file has decided, and the other side finds it there. The host creates
// it to start the root, the launcher to give the tab up, so the root is never started
// after the launcher has given it up, and never ended alone after the host has started
// it. Returns whether the caller decided.
fn decide(directory: &Path) -> Result<bool> {
    match Store::open_unchecked(directory)
        .private(DECISION_FILE)
        .create_new()
    {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => Ok(false),
        Err(error) => Err(error).context("failed to record the decision on the tab's root"),
    }
}

// A job that ends the root when the host ends, so that a host that dies before the root
// runs leaves no process behind. The job exists before the root, and the root is created
// inside it, so there is no moment at which the root is outside it. It is released only
// after the root was started: a host that dies in between takes the root with it.
struct RootHold {
    job: OwnedHandle,
}

impl RootHold {
    fn new() -> Result<Self> {
        let job = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
        if job.is_null() {
            return Err(std::io::Error::last_os_error())
                .context("failed to create the job that holds the suspended root");
        }
        let hold = Self {
            job: unsafe { OwnedHandle::from_raw_handle(job) },
        };
        hold.limit(JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE)?;
        Ok(hold)
    }

    // The root stays a member of the job, which no longer ends it, and what the root
    // starts from now on is not made a member.
    fn release(&self) -> Result<()> {
        self.limit(JOB_OBJECT_LIMIT_BREAKAWAY_OK | JOB_OBJECT_LIMIT_SILENT_BREAKAWAY_OK)
    }

    fn limit(&self, flags: u32) -> Result<()> {
        let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        limits.BasicLimitInformation.LimitFlags = flags;
        if unsafe {
            SetInformationJobObject(
                self.job.as_raw_handle(),
                JobObjectExtendedLimitInformation,
                std::ptr::addr_of!(limits).cast(),
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            )
        } == 0
        {
            return Err(std::io::Error::last_os_error())
                .context("failed to configure the job that holds the suspended root");
        }
        Ok(())
    }
}

// For tests of what runs below a tab's root: the job the host creates its root in, holding a
// process that has not started anything yet. The caller keeps it for as long as the root runs.
#[cfg(test)]
pub(in crate::native::terminal) struct TestRootHold(RootHold);

#[cfg(test)]
impl TestRootHold {
    pub(in crate::native::terminal) fn hold(root: &std::process::Child) -> Result<Self> {
        use windows_sys::Win32::System::JobObjects::AssignProcessToJobObject;
        let hold = RootHold::new()?;
        if unsafe { AssignProcessToJobObject(hold.job.as_raw_handle(), root.as_raw_handle()) } == 0
        {
            return Err(std::io::Error::last_os_error())
                .context("failed to put the root in the job that holds it");
        }
        Ok(Self(hold))
    }

    // What the host does once its root runs.
    pub(in crate::native::terminal) fn release(&self) -> Result<()> {
        self.0.release()
    }

    pub(in crate::native::terminal) fn holds(&self, process: &impl AsRawHandle) -> bool {
        use windows_sys::Win32::System::JobObjects::IsProcessInJob;
        let mut member = 0;
        assert_ne!(
            unsafe {
                IsProcessInJob(
                    process.as_raw_handle(),
                    self.0.job.as_raw_handle(),
                    &mut member,
                )
            },
            0,
            "{}",
            std::io::Error::last_os_error()
        );
        member != 0
    }
}

// Creates the root suspended, offers it, and starts it once the launcher has accepted the
// offer. `None` when the attempt was cancelled or ran out of time. The root is ended
// before it ran in that case and in every error.
fn host_root(
    directory: &Path,
    request: &HostRequest,
    inherited_attempt: Option<&str>,
    offer: &mut HostOffer,
    console: &dyn HostConsole,
) -> Result<Option<(CreatedProcess, RootHold)>> {
    if inherited_attempt != Some(request.attempt.as_str()) {
        bail!("the tab did not inherit the environment of the launch that asked for it");
    }
    let expired = || crate::native::session::primitives::unix_ms() >= request.deadline_unix_ms;
    if expired() {
        return Ok(None);
    }
    let startup = STARTUPINFOW {
        cb: std::mem::size_of::<STARTUPINFOW>() as u32,
        ..Default::default()
    };
    record_host(directory)?;
    let hold = RootHold::new()?;
    let root = CreatedProcess::create_in_job(
        Path::new(&request.executable),
        &request.command_line,
        CREATE_NEW_PROCESS_GROUP | CREATE_SUSPENDED,
        &startup,
        Some(&environment_block(None)),
        hold.job.as_raw_handle(),
    )
    .context("failed to create the managed PowerShell root in the tab")?;
    let started = (|| -> Result<bool> {
        // First, so that a refusal names the window too: the tab brought it to the front
        // whether or not the session ends up in it.
        offer.window = console.window();
        offer.pid = root.pid;
        offer.identity = Some(query_process_identity_from_handle(
            root.process.as_raw_handle(),
        )?);
        write_record(
            Reader::open_unchecked(directory).private(OFFER_FILE).path(),
            offer,
        )?;
        loop {
            match read_request(directory)? {
                Some(current) if current.attempt == request.attempt => {
                    if current.accepted {
                        break;
                    }
                }
                _ => return Ok(false),
            }
            if expired() {
                return Ok(false);
            }
            std::thread::sleep(POLL_INTERVAL);
        }
        // The launcher may have given the tab up since it accepted the offer.
        if !decide(directory)? {
            return Ok(false);
        }
        // A new tab has the keyboard until the launcher has given it back, and a key
        // typed in that time was meant for another window. It must not reach the session:
        // an Enter would answer the first dialog the provider shows.
        console.discard_pending_input()?;
        root.resume()
            .context("failed to start the managed PowerShell root")?;
        Ok(true)
    })();
    if matches!(started, Ok(true)) {
        // A hold that cannot be released stays in force: the root then ends with the
        // host, which lives as long as the root does.
        let _ = hold.release();
        return Ok(Some((root, hold)));
    }
    // Not started: ending the root is ending everything.
    let ended = terminate_process_until(
        root.process.as_raw_handle(),
        Instant::now() + Duration::from_secs(2),
    );
    match (started, ended) {
        (Err(error), _) => Err(error),
        (_, Err(error)) => {
            Err(error.context("the cancelled managed PowerShell root is still running"))
        }
        _ => Ok(None),
    }
}

fn console_process_ids() -> Vec<u32> {
    let mut processes = vec![0u32; 64];
    loop {
        let count = unsafe { GetConsoleProcessList(processes.as_mut_ptr(), processes.len() as u32) }
            as usize;
        if count <= processes.len() {
            processes.truncate(count);
            return processes;
        }
        processes.resize(count, 0);
    }
}

// `wt.exe` is an execution alias when Windows Terminal is installed as a package: a
// reparse point that only `CreateProcessW` resolves, so it is located without following it.
fn locate_windows_terminal(path: &OsStr) -> Option<PathBuf> {
    std::env::split_paths(path)
        .filter(|directory| directory.is_absolute())
        .map(|directory| directory.join("wt.exe"))
        .find(|candidate| {
            std::fs::symlink_metadata(candidate).is_ok_and(|metadata| !metadata.is_dir())
        })
}

// Windows Terminal reads `;` as the end of a command and expands `%NAME%` in the command
// line it runs, and it quotes an argument with a space without escaping anything in it.
// A value it could change is refused, and the launch uses a console window instead.
fn tab_argument(value: &Path, field: &str) -> Result<String> {
    let text = value
        .to_str()
        .with_context(|| format!("{field} is not UTF-8"))?;
    if let Some(character) = text
        .chars()
        .find(|character| matches!(character, ';' | '%' | '"') || character.is_control())
    {
        bail!("{field} contains {character:?}, which Windows Terminal does not pass on unchanged");
    }
    if text.is_empty() || text.starts_with('-') || text.ends_with('\\') {
        bail!("{field} cannot be passed to Windows Terminal unchanged");
    }
    Ok(format!("\"{text}\""))
}

fn terminal_command_line(
    terminal: &Path,
    bridge: &Path,
    directory: &Path,
    window: WindowsTabWindow,
) -> Result<String> {
    // `0` is Windows Terminal's name for its most recently used window. Either target
    // makes Windows Terminal create the window when there is none.
    let target = match window {
        WindowsTabWindow::Dedicated => WINDOW_NAME,
        WindowsTabWindow::Current => "0",
    };
    Ok(format!(
        "{} -w {target} new-tab {} {HOST_COMMAND} {}",
        tab_argument(terminal, "the Windows Terminal path")?,
        tab_argument(bridge, "the TAB executable path")?,
        tab_argument(directory, "the session directory")?,
    ))
}

// The environment of this process, as a block for `CreateProcessW`, with the attempt
// marker set to `attempt` or absent. Names are compared as Windows compares them
// (`EnvironmentName`): by UTF-16 unit, ignoring case through the system's ordinal,
// locale-independent mapping. Names equal by that rule are one variable, and the later
// one wins; the block is sorted by that rule, as the system expects of a block. The
// hidden `=C:` names are kept.
pub(super) fn environment_block(attempt: Option<&str>) -> Vec<u16> {
    environment_block_from(std::env::vars_os(), attempt)
}

// The name of an environment variable as Windows identifies it. Windows compares names by
// UTF-16 unit after its own uppercase mapping of single units, which `CompareStringOrdinal`
// applies when it ignores case; the standard library's own `EnvKey` compares names this
// way. Rust's `to_uppercase` is another rule: it maps `ß` to `SS` and merged
// `AB_REVIEW_SS` and `AB_REVIEW_ß`, which Windows keeps apart (#148).
#[derive(Debug)]
struct EnvironmentName(Vec<u16>);

impl EnvironmentName {
    fn new(name: &OsStr) -> Self {
        Self(name.encode_wide().collect())
    }
}

impl Ord for EnvironmentName {
    fn cmp(&self, other: &Self) -> Ordering {
        // A negative length would be read as a NUL-terminated string. The name of a
        // variable is far shorter than `i32::MAX` units.
        let length = |name: &Self| {
            i32::try_from(name.0.len()).expect("an environment name is shorter than i32::MAX")
        };
        let result = unsafe {
            CompareStringOrdinal(
                self.0.as_ptr(),
                length(self),
                other.0.as_ptr(),
                length(other),
                TRUE,
            )
        };
        match result {
            CSTR_LESS_THAN => Ordering::Less,
            CSTR_EQUAL => Ordering::Equal,
            CSTR_GREATER_THAN => Ordering::Greater,
            // It fails only for invalid parameters, as `EnvKey` also relies on.
            _ => panic!(
                "comparing environment names failed: {}",
                std::io::Error::last_os_error()
            ),
        }
    }
}

impl PartialOrd for EnvironmentName {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl PartialEq for EnvironmentName {
    fn eq(&self, other: &Self) -> bool {
        // The mapping replaces single units, so equal names have the same length.
        self.0.len() == other.0.len() && self.cmp(other) == Ordering::Equal
    }
}

impl Eq for EnvironmentName {}

pub(super) fn environment_block_from(
    variables: impl IntoIterator<Item = (OsString, OsString)>,
    attempt: Option<&str>,
) -> Vec<u16> {
    let mut variables = variables
        .into_iter()
        .filter(|(name, _)| {
            !name.eq_ignore_ascii_case(ATTEMPT_ENV)
                && !crate::native::process_env::non_provider_removals()
                    .any(|removal| name.eq_ignore_ascii_case(removal))
        })
        .map(|(name, value)| (EnvironmentName::new(&name), (name, value)))
        .collect::<BTreeMap<_, _>>();
    if let Some(attempt) = attempt {
        variables.insert(
            EnvironmentName::new(OsStr::new(ATTEMPT_ENV)),
            (OsString::from(ATTEMPT_ENV), OsString::from(attempt)),
        );
    }
    let mut block = Vec::new();
    for (name, value) in variables.into_values() {
        block.extend(name.encode_wide());
        block.push(u16::from(b'='));
        block.extend(value.encode_wide());
        block.push(0);
    }
    if block.is_empty() {
        block.push(0);
    }
    block.push(0);
    block
}

fn new_attempt() -> String {
    format!(
        "{}-{}",
        std::process::id(),
        crate::native::session::primitives::unix_ms()
    )
}

// The session directory is private, and neither record has to survive a crash: the
// handshake is over within seconds. The rename keeps a reader from seeing half a record.
fn write_record<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    let parent = path.parent().context("handshake record has no parent")?;
    let mut temporary = tempfile::Builder::new()
        .prefix(".console-host-")
        .suffix(".tmp")
        .tempfile_in(parent)?;
    std::io::Write::write_all(&mut temporary, &serde_json::to_vec(value)?)?;
    // The other side polls this record, and Windows refuses to replace a file that is open.
    RecordStore::at(path)
        .persist(temporary)
        .with_context(|| format!("failed to write {}", path.display()))?;
    Ok(())
}

fn read_record<T: for<'de> Deserialize<'de>>(path: &Path) -> Result<Option<T>> {
    let Some(text) = RecordReader::at(path).text()? else {
        return Ok(None);
    };
    serde_json::from_str(&text)
        .map(Some)
        .with_context(|| format!("invalid JSON in {}", path.display()))
}

fn read_request(directory: &Path) -> Result<Option<HostRequest>> {
    Ok(read_record::<HostRequest>(
        Reader::open_unchecked(directory)
            .private(REQUEST_FILE)
            .path(),
    )?
    .filter(|request| request.schema == 1 && !request.attempt.is_empty()))
}

fn verify_offered_root(pid: u32, recorded: &WindowsProcessIdentity) -> Result<()> {
    let live = super::query_process_identity(pid)
        .context("the offered managed console root could not be inspected")?;
    super::process::check_identity_values(recorded, &live)
        .map_err(|reason| anyhow::anyhow!("the offered managed console root is gone: {reason}"))
}

// An offer of another attempt is a leftover and is not this launch's.
fn read_offer(directory: &Path, attempt: &str) -> Result<Option<HostOffer>> {
    Ok(
        read_record::<HostOffer>(Reader::open_unchecked(directory).private(OFFER_FILE).path())?
            .filter(|offer| offer.schema == 1 && offer.attempt == attempt),
    )
}

fn cancel(directory: &Path) {
    for file in [REQUEST_FILE, OFFER_FILE, DECISION_FILE] {
        let _ = RecordStore::at(&directory.join(file)).remove();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use windows_sys::Win32::System::JobObjects::IsProcessInJob;

    fn request(directory: &Path, attempt: &str, marker: &Path) -> HostRequest {
        let shell = std::env::var_os("ComSpec").unwrap();
        let request = HostRequest {
            schema: 1,
            attempt: attempt.to_owned(),
            executable: shell.to_str().unwrap().to_owned(),
            command_line: format!(
                "\"{}\" /d /c echo started> \"{}\"",
                shell.to_str().unwrap(),
                marker.display()
            ),
            deadline_unix_ms: crate::native::session::primitives::unix_ms() + 20_000,
            accepted: false,
        };
        write_record(&directory.join(REQUEST_FILE), &request).unwrap();
        request
    }

    fn wait_for<T>(mut probe: impl FnMut() -> Option<T>) -> T {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(value) = probe() {
                return value;
            }
            assert!(Instant::now() < deadline, "timed out");
            std::thread::sleep(POLL_INTERVAL);
        }
    }

    // Records what the host asks of its console, together with what the root and the
    // offer said at that moment.
    struct RecordingConsole {
        directory: PathBuf,
        attempt: String,
        marker: PathBuf,
        calls: std::sync::Mutex<Vec<String>>,
        // 0: the discard succeeds; 1: opening the input fails; 2: the flush fails.
        discard_failure: std::sync::atomic::AtomicU8,
    }

    impl RecordingConsole {
        fn new(directory: &Path, attempt: &str, marker: &Path) -> std::sync::Arc<Self> {
            std::sync::Arc::new(Self {
                directory: directory.to_owned(),
                attempt: attempt.to_owned(),
                marker: marker.to_owned(),
                calls: std::sync::Mutex::new(Vec::new()),
                discard_failure: std::sync::atomic::AtomicU8::new(0),
            })
        }

        fn calls(&self) -> Vec<String> {
            self.calls.lock().unwrap().clone()
        }

        fn offer(&self) -> HostOffer {
            read_offer(&self.directory, &self.attempt)
                .unwrap()
                .expect("the host has offered its root")
        }
    }

    impl HostConsole for RecordingConsole {
        fn window(&self) -> u64 {
            self.calls.lock().unwrap().push("window".to_owned());
            0x1234
        }

        fn discard_pending_input(&self) -> Result<()> {
            self.calls.lock().unwrap().push(format!(
                "discard input; root ran: {}, start decided: {}",
                self.marker.exists(),
                self.directory.join(DECISION_FILE).exists()
            ));
            let failure = self
                .discard_failure
                .load(std::sync::atomic::Ordering::SeqCst);
            discard_console_input(
                || match failure {
                    1 => Err(std::io::Error::from_raw_os_error(
                        windows_sys::Win32::Foundation::ERROR_ACCESS_DENIED as i32,
                    )),
                    _ => fs::File::open(std::env::current_exe().unwrap()),
                },
                |_| i32::from(failure != 2),
            )
        }

        fn leave_once_attached(&self, _root: &CreatedProcess) {
            self.calls.lock().unwrap().push(format!(
                "leave the console; start confirmed: {}",
                self.offer().started
            ));
        }
    }

    #[test]
    fn the_root_is_offered_suspended_and_started_only_after_the_surface_is_bound() {
        let directory = tempfile::tempdir().unwrap();
        let marker = directory.path().join("started.txt");
        let mut accepted = request(directory.path(), "attempt-1", &marker);
        let console = RecordingConsole::new(directory.path(), "attempt-1", &marker);
        let path = directory.path().to_owned();
        let worker_console = console.clone();
        let worker =
            std::thread::spawn(move || host(&path, Some("attempt-1"), worker_console.as_ref()));

        let offer = wait_for(|| read_offer(directory.path(), "attempt-1").unwrap());
        let identity = offer.identity.clone().unwrap();
        super::super::verify_process_identity(offer.pid, &identity).unwrap();
        assert_eq!(offer.window, 0x1234);
        assert!(!offer.started);
        // Suspended: the root has not run its command, and nothing is decided.
        std::thread::sleep(Duration::from_millis(300));
        assert!(!marker.exists());
        assert!(!directory.path().join(DECISION_FILE).exists());
        assert_eq!(console.calls(), ["window"]);
        assert!(
            read_offer(directory.path(), "another-attempt")
                .unwrap()
                .is_none()
        );

        accepted.accepted = true;
        write_record(&directory.path().join(REQUEST_FILE), &accepted).unwrap();
        wait_for(|| {
            read_offer(directory.path(), "attempt-1")
                .unwrap()
                .filter(|offer| offer.started)
        });
        worker.join().unwrap();
        assert_eq!(fs::read_to_string(&marker).unwrap().trim(), "started");
        // The host decides before the root runs and discards what was typed into the new
        // tab; it attempts to leave the console before it confirms the start.
        assert_eq!(
            console.calls(),
            [
                "window",
                "discard input; root ran: false, start decided: true",
                "leave the console; start confirmed: false"
            ]
        );
        // The launcher that gives up now finds the decision taken.
        assert!(!decide(directory.path()).unwrap());
        // The host recorded itself for a close that finds it still in the console. In
        // this test it runs on a thread of the test process.
        let (host_pid, host_identity) = recorded_host(directory.path()).unwrap().unwrap();
        assert_eq!(host_pid, std::process::id());
        assert_eq!(host_identity, query_process_identity(host_pid).unwrap());
    }

    // What was typed into the new tab must not reach the session. A host that cannot open the
    // console input or discard what it holds does not start the root, ends it, and says so,
    // as when the root cannot be started.
    #[test]
    fn a_host_that_cannot_discard_typed_input_does_not_start_the_root() {
        for (failure, error) in [
            (1, "failed to open the tab's console input"),
            (2, "failed to discard the input typed into the tab"),
        ] {
            let directory = tempfile::tempdir().unwrap();
            let marker = directory.path().join("started.txt");
            let mut accepted = request(directory.path(), "attempt-13", &marker);
            accepted.accepted = true;
            write_record(&directory.path().join(REQUEST_FILE), &accepted).unwrap();
            let console = RecordingConsole::new(directory.path(), "attempt-13", &marker);
            console
                .discard_failure
                .store(failure, std::sync::atomic::Ordering::SeqCst);

            host(directory.path(), Some("attempt-13"), console.as_ref());

            let offer = console.offer();
            assert!(!offer.started, "{error}: the start was confirmed");
            assert!(
                offer
                    .error
                    .as_deref()
                    .is_some_and(|offered| offered.contains(error)),
                "{error}: {:?}",
                offer.error
            );
            assert!(!marker.exists(), "{error}: the root ran");
            assert_eq!(
                console.calls(),
                [
                    "window",
                    "discard input; root ran: false, start decided: true"
                ]
            );
            assert!(
                super::super::verify_process_identity(offer.pid, offer.identity.as_ref().unwrap())
                    .is_err(),
                "{error}: the root survived"
            );
        }
    }

    // A close knows the host only by its record. A host that cannot write it offers no
    // root, and the launch opens a console window instead.
    #[test]
    fn a_host_that_cannot_record_itself_offers_no_root() {
        let directory = tempfile::tempdir().unwrap();
        let marker = directory.path().join("started.txt");
        request(directory.path(), "attempt-12", &marker);
        // A directory where the record belongs keeps it from being written.
        fs::create_dir(directory.path().join(HOST_PROCESS_FILE)).unwrap();
        let console = RecordingConsole::new(directory.path(), "attempt-12", &marker);

        host(directory.path(), Some("attempt-12"), console.as_ref());

        let offer = console.offer();
        assert_eq!(offer.pid, 0);
        assert!(
            offer
                .error
                .unwrap()
                .contains("the tab host could not record itself")
        );
        assert!(console.calls().is_empty());
        assert!(!marker.exists());
    }

    // The launch that falls back to a console window leaves no record behind that a
    // close could not read.
    #[test]
    fn a_fallback_keeps_a_readable_host_record_and_removes_or_refuses_an_unreadable_one() {
        let directory = tempfile::tempdir().unwrap();
        let record = directory.path().join(HOST_PROCESS_FILE);
        // Nothing there: nothing to do.
        forget_unreadable_host(directory.path()).unwrap();

        // A host that recorded itself before the tab was given up: kept.
        record_host(directory.path()).unwrap();
        forget_unreadable_host(directory.path()).unwrap();
        assert!(recorded_host(directory.path()).unwrap().is_some());

        // A record that cannot be read is removed.
        fs::write(&record, b"{").unwrap();
        forget_unreadable_host(directory.path()).unwrap();
        assert!(!record.exists());
        assert!(recorded_host(directory.path()).unwrap().is_none());

        // What cannot be removed either stops the launch.
        fs::create_dir(&record).unwrap();
        let error = forget_unreadable_host(directory.path()).unwrap_err();
        assert!(format!("{error:#}").contains("could not be removed"));
    }

    #[test]
    fn a_host_record_that_cannot_be_read_is_an_error_and_a_missing_one_is_no_host() {
        let directory = tempfile::tempdir().unwrap();
        assert!(recorded_host(directory.path()).unwrap().is_none());

        for unreadable in [
            &b"{"[..],
            br#"{"schema":2,"pid":1,"identity":{"creation_time":1,"executable_path":"x"}}"#,
        ] {
            fs::write(directory.path().join(HOST_PROCESS_FILE), unreadable).unwrap();
            let error = recorded_host(directory.path()).unwrap_err();
            assert!(
                format!("{error:#}")
                    .contains("the record of the Windows Terminal tab host cannot be read")
            );
        }
    }

    // The launcher accepted the offer and gave the tab up before the host came to
    // start the root. The host finds the decision and starts nothing.
    #[test]
    fn a_host_that_finds_the_tab_given_up_does_not_start_the_root() {
        let directory = tempfile::tempdir().unwrap();
        let marker = directory.path().join("started.txt");
        let mut accepted = request(directory.path(), "attempt-11", &marker);
        accepted.accepted = true;
        write_record(&directory.path().join(REQUEST_FILE), &accepted).unwrap();
        assert!(decide(directory.path()).unwrap());
        let console = RecordingConsole::new(directory.path(), "attempt-11", &marker);

        host(directory.path(), Some("attempt-11"), console.as_ref());

        assert!(!marker.exists());
        assert!(!directory.path().join(OFFER_FILE).exists());
        assert_eq!(console.calls(), ["window"]);
    }

    #[test]
    fn a_root_that_cannot_be_created_is_refused_without_any_process() {
        let directory = tempfile::tempdir().unwrap();
        let marker = directory.path().join("started.txt");
        let mut missing = request(directory.path(), "attempt-0", &marker);
        missing.executable = directory
            .path()
            .join("missing.exe")
            .to_str()
            .unwrap()
            .to_owned();
        write_record(&directory.path().join(REQUEST_FILE), &missing).unwrap();
        let console = RecordingConsole::new(directory.path(), "attempt-0", &marker);

        host(directory.path(), Some("attempt-0"), console.as_ref());

        let offer = console.offer();
        assert_eq!(offer.pid, 0);
        assert!(!offer.started);
        assert!(
            offer
                .error
                .unwrap()
                .contains("failed to create the managed PowerShell root")
        );
        assert!(console.calls().is_empty());
        assert!(!directory.path().join(DECISION_FILE).exists());
    }

    fn startup() -> STARTUPINFOW {
        STARTUPINFOW {
            cb: std::mem::size_of::<STARTUPINFOW>() as u32,
            ..Default::default()
        }
    }

    // A root the test holds by the handles its creation returned. It is ended through them
    // when it is dropped, also when a test fails before its own cleanup.
    struct HeldRoot(CreatedProcess);

    impl HeldRoot {
        fn end(&self) {
            terminate_process_until(self.0.process.as_raw_handle(), deadline()).unwrap();
        }
    }

    impl std::ops::Deref for HeldRoot {
        type Target = CreatedProcess;
        fn deref(&self) -> &CreatedProcess {
            &self.0
        }
    }

    impl Drop for HeldRoot {
        fn drop(&mut self) {
            let _ = terminate_process_until(self.0.process.as_raw_handle(), deadline());
        }
    }

    // Held from its creation, so that nothing that fails afterwards leaves it behind.
    fn created_root() -> HeldRoot {
        HeldRoot(
            CreatedProcess::create(
                Path::new(&std::env::var_os("ComSpec").unwrap()),
                "cmd.exe /d /c exit 0",
                CREATE_SUSPENDED,
                &startup(),
                None,
            )
            .unwrap(),
        )
    }

    fn root_identity(root: &HeldRoot) -> WindowsProcessIdentity {
        query_process_identity_from_handle(root.process.as_raw_handle()).unwrap()
    }

    fn suspended_root() -> (HeldRoot, WindowsProcessIdentity) {
        let root = created_root();
        let identity = root_identity(&root);
        (root, identity)
    }

    // A suspended root as the host creates it: inside the job that holds it.
    fn held_root() -> (RootHold, CreatedProcess) {
        let hold = RootHold::new().unwrap();
        let root = CreatedProcess::create_in_job(
            Path::new(&std::env::var_os("ComSpec").unwrap()),
            "cmd.exe /d /c exit 0",
            CREATE_SUSPENDED,
            &startup(),
            None,
            hold.job.as_raw_handle(),
        )
        .unwrap();
        (hold, root)
    }

    fn ended(root: &CreatedProcess) -> bool {
        unsafe { WaitForSingleObject(root.process.as_raw_handle(), 2_000) == WAIT_OBJECT_0 }
    }

    // A host that dies holds nothing any more: the job is the only thing that ends a
    // root nobody has been told about yet. The root is in it from its creation.
    #[test]
    fn a_host_that_ends_before_the_root_runs_takes_the_root_with_it() {
        let (hold, root) = held_root();
        let mut member = 0;
        assert_ne!(
            unsafe {
                IsProcessInJob(
                    root.process.as_raw_handle(),
                    hold.job.as_raw_handle(),
                    &mut member,
                )
            },
            0
        );
        assert_ne!(member, 0, "the root is created inside the job");
        assert!(agent_bridge::process_is_alive(root.pid));
        drop(hold);
        assert!(ended(&root), "the held root ends with its holder");

        // Released, the root no longer ends with the host.
        let (hold, root) = held_root();
        let root = HeldRoot(root);
        hold.release().unwrap();
        drop(hold);
        assert!(
            unsafe { WaitForSingleObject(root.process.as_raw_handle(), 300) } != WAIT_OBJECT_0,
            "a released root outlives the hold"
        );
        root.end();
    }

    // The surface of an offered root, and the root as the test holds it.
    fn surface(directory: &Path, attempt: &str) -> (TabSurface, HeldRoot) {
        let (root, identity) = suspended_root();
        write_record(
            &directory.join(REQUEST_FILE),
            &HostRequest {
                schema: 1,
                attempt: attempt.to_owned(),
                executable: String::new(),
                command_line: String::new(),
                deadline_unix_ms: u128::MAX,
                accepted: false,
            },
        )
        .unwrap();
        write_record(
            &directory.join(OFFER_FILE),
            &HostOffer {
                schema: 1,
                attempt: attempt.to_owned(),
                pid: root.pid,
                ..HostOffer::default()
            },
        )
        .unwrap();
        let tab = TabSurface {
            directory: directory.to_owned(),
            request: read_request(directory).unwrap().unwrap(),
            pid: root.pid,
            identity,
            window: None,
            accepted: Cell::new(false),
            gave_up: Cell::new(None),
        };
        (tab, root)
    }

    // A duplicate of a root's creation handle, which ends the root when it is dropped, whatever
    // the guard under test did.
    struct Duplicate(OwnedHandle);

    impl Duplicate {
        fn of(root: &HeldRoot) -> Self {
            use windows_sys::Win32::{
                Foundation::DuplicateHandle,
                Storage::FileSystem::SYNCHRONIZE,
                System::Threading::{GetCurrentProcess, PROCESS_TERMINATE},
            };
            let mut handle = std::ptr::null_mut();
            assert_ne!(
                unsafe {
                    DuplicateHandle(
                        GetCurrentProcess(),
                        root.process.as_raw_handle(),
                        GetCurrentProcess(),
                        &mut handle,
                        PROCESS_TERMINATE | SYNCHRONIZE,
                        0,
                        0,
                    )
                },
                0,
                "{}",
                std::io::Error::last_os_error()
            );
            Self(unsafe { OwnedHandle::from_raw_handle(handle) })
        }

        fn exited(&self) -> bool {
            unsafe { WaitForSingleObject(self.0.as_raw_handle(), 2_000) == WAIT_OBJECT_0 }
        }
    }

    impl Drop for Duplicate {
        fn drop(&mut self) {
            let _ = terminate_process_until(self.0.as_raw_handle(), deadline());
        }
    }

    // A test that fails after the root was created, at its identity read or at a later
    // assertion, leaves no suspended root behind.
    #[test]
    fn a_failed_surface_test_ends_its_root() {
        let directory = tempfile::tempdir().unwrap();
        for read_refused in [true, false] {
            let mut duplicate = None;
            let failed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                if read_refused {
                    let root = created_root();
                    duplicate = Some(Duplicate::of(&root));
                    let _refused = super::super::tests::IdentityReadsRefused::new(|| {});
                    root_identity(&root);
                } else {
                    let (_tab, root) = surface(directory.path(), "attempt-14");
                    duplicate = Some(Duplicate::of(&root));
                    panic!("a failing assertion");
                }
            }));
            assert!(failed.is_err());
            assert!(
                duplicate.unwrap().exited(),
                "read refused {read_refused}: the suspended root survived the failed test"
            );
        }
    }

    fn deadline() -> Instant {
        Instant::now() + Duration::from_secs(2)
    }

    // A startup deadline that a host which does nothing runs into at once.
    fn short_deadline() -> Instant {
        Instant::now() + Duration::from_millis(120)
    }

    fn files(directory: &Path) -> Vec<String> {
        let mut names = fs::read_dir(directory)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        names.sort();
        names
    }

    // A host that never saw an acceptance cannot decide to start the root, so nothing is
    // decided here either.
    #[test]
    fn giving_up_an_offer_that_was_not_accepted_ends_the_suspended_root_only() {
        let directory = tempfile::tempdir().unwrap();
        let (tab, _root) = surface(directory.path(), "attempt-6");

        tab.cleanup(deadline()).unwrap();

        assert!(!agent_bridge::process_is_alive(tab.pid));
        assert!(files(directory.path()).is_empty());
    }

    // The host does not confirm the start and has not decided to start the root. The
    // launch decides that it never will, so the root is still suspended and ending it
    // is complete. The decision stays for a host that looks later.
    #[test]
    fn a_host_that_does_not_start_the_root_in_time_never_starts_it() {
        let directory = tempfile::tempdir().unwrap();
        let (tab, _root) = surface(directory.path(), "attempt-7");

        let error = tab.start(short_deadline()).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("did not start the managed console in time")
        );
        assert!(
            read_request(directory.path()).unwrap().unwrap().accepted,
            "the host was told that the surface is bound"
        );
        assert!(!decide(directory.path()).unwrap());

        tab.cleanup(deadline()).unwrap();
        assert!(!agent_bridge::process_is_alive(tab.pid));
        assert_eq!(files(directory.path()), [DECISION_FILE]);
    }

    // The host decided to start the root and has not confirmed it yet: the root runs or
    // is about to. The surface counts as started, and the launch goes on to wait for the
    // provider like every launch. Nothing is ended.
    #[test]
    fn a_host_that_decided_but_has_not_confirmed_leaves_the_surface_started() {
        let directory = tempfile::tempdir().unwrap();
        let (tab, root) = surface(directory.path(), "attempt-8");
        assert!(decide(directory.path()).unwrap());

        tab.start(short_deadline()).unwrap();

        assert!(agent_bridge::process_is_alive(tab.pid));
        root.end();
    }

    // The root is the process by which a later close finds the console. Ended alone, it
    // would leave the wrapper and the provider it started where nothing finds them.
    #[test]
    fn giving_up_after_the_host_decided_ends_nothing_and_keeps_the_binding() {
        let directory = tempfile::tempdir().unwrap();
        let (tab, root) = surface(directory.path(), "attempt-9");
        tab.accepted.set(true);
        assert!(decide(directory.path()).unwrap());

        let error = tab.cleanup(deadline()).unwrap_err();

        let message = format!("{error:#}");
        assert!(message.contains("stays bound to the session"));
        assert!(message.contains("close-session"));
        assert!(agent_bridge::process_is_alive(tab.pid));
        // The request is withdrawn all the same.
        assert!(!directory.path().join(REQUEST_FILE).exists());
        root.end();
    }

    // A host that decided and then could not start the root has ended it and says so.
    #[test]
    fn a_host_that_reports_a_failed_start_leaves_nothing_to_keep() {
        let directory = tempfile::tempdir().unwrap();
        let (tab, _root) = surface(directory.path(), "attempt-10");
        assert!(decide(directory.path()).unwrap());
        let mut offer = read_offer(directory.path(), "attempt-10").unwrap().unwrap();
        offer.error = Some("failed to start the managed PowerShell root".to_owned());
        write_record(&directory.path().join(OFFER_FILE), &offer).unwrap();

        let error = tab.start(deadline()).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("could not start the managed console")
        );

        tab.cleanup(deadline()).unwrap();
        assert!(!agent_bridge::process_is_alive(tab.pid));
        assert_eq!(files(directory.path()), [DECISION_FILE]);
    }

    #[test]
    fn the_decision_on_the_root_is_taken_once() {
        let directory = tempfile::tempdir().unwrap();
        assert!(decide(directory.path()).unwrap());
        assert!(!decide(directory.path()).unwrap());
        assert!(!decide(directory.path()).unwrap());
        // A directory that is gone decides nothing; the caller treats that as unknown.
        assert!(decide(&directory.path().join("missing")).is_err());
    }

    #[test]
    fn a_cancelled_attempt_ends_the_suspended_root_and_leaves_no_offer() {
        let directory = tempfile::tempdir().unwrap();
        let marker = directory.path().join("started.txt");
        request(directory.path(), "attempt-2", &marker);
        let console = RecordingConsole::new(directory.path(), "attempt-2", &marker);
        let path = directory.path().to_owned();
        let worker_console = console.clone();
        let worker =
            std::thread::spawn(move || host(&path, Some("attempt-2"), worker_console.as_ref()));

        let offer = wait_for(|| read_offer(directory.path(), "attempt-2").unwrap());
        fs::remove_file(directory.path().join(REQUEST_FILE)).unwrap();
        worker.join().unwrap();

        assert!(!agent_bridge::process_is_alive(offer.pid));
        assert!(!marker.exists());
        assert!(!directory.path().join(OFFER_FILE).exists());
        assert_eq!(console.calls(), ["window"]);
    }

    #[test]
    fn a_tab_without_the_launchers_environment_is_refused_before_any_root_exists() {
        let directory = tempfile::tempdir().unwrap();
        let marker = directory.path().join("started.txt");
        request(directory.path(), "attempt-3", &marker);
        let console = RecordingConsole::new(directory.path(), "attempt-3", &marker);

        for inherited in [None, Some("another-attempt")] {
            host(directory.path(), inherited, console.as_ref());
            let offer = read_offer(directory.path(), "attempt-3").unwrap().unwrap();
            assert_eq!(offer.pid, 0);
            assert!(offer.identity.is_none());
            assert!(offer.error.unwrap().contains("did not inherit"));
        }
        assert!(!marker.exists());
        assert!(console.calls().is_empty());
    }

    #[test]
    fn a_host_without_a_request_does_nothing() {
        let directory = tempfile::tempdir().unwrap();
        let console = RecordingConsole::new(
            directory.path(),
            "attempt-4",
            &directory.path().join("started.txt"),
        );
        host(directory.path(), Some("attempt-4"), console.as_ref());
        assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 0);
        assert!(console.calls().is_empty());
    }

    #[test]
    fn an_expired_attempt_creates_no_root() {
        let directory = tempfile::tempdir().unwrap();
        let marker = directory.path().join("started.txt");
        let mut expired = request(directory.path(), "attempt-5", &marker);
        expired.deadline_unix_ms = 1;
        write_record(&directory.path().join(REQUEST_FILE), &expired).unwrap();
        let console = RecordingConsole::new(directory.path(), "attempt-5", &marker);

        host(directory.path(), Some("attempt-5"), console.as_ref());
        assert!(!directory.path().join(OFFER_FILE).exists());
        assert!(!marker.exists());
        assert!(console.calls().is_empty());
    }

    #[test]
    fn an_offer_with_an_incomplete_identity_is_refused_for_a_live_root() {
        let directory = tempfile::tempdir().unwrap();
        let (_hold, root) = held_root();
        let mut identity =
            query_process_identity_from_handle(root.process.as_raw_handle()).unwrap();
        identity.creation_time = 0;
        write_record(
            &directory.path().join(OFFER_FILE),
            &HostOffer {
                schema: 1,
                attempt: "attempt-incomplete".into(),
                pid: root.pid,
                identity: Some(identity),
                window: 0x1234,
                started: false,
                error: None,
            },
        )
        .unwrap();
        let offer = read_offer(directory.path(), "attempt-incomplete")
            .unwrap()
            .unwrap();
        assert_eq!(
            verify_offered_root(offer.pid, &offer.identity.unwrap())
                .unwrap_err()
                .to_string(),
            "the offered managed console root is gone: incomplete recorded Windows process identity",
        );
        assert!(agent_bridge::process_is_alive(root.pid));
    }

    #[test]
    fn a_live_root_with_an_incomplete_identity_is_not_terminated() {
        let (_hold, root) = held_root();
        let mut identity =
            query_process_identity_from_handle(root.process.as_raw_handle()).unwrap();
        identity.creation_time = 0;
        let error =
            terminate_by_identity(root.pid, &identity, Instant::now() + Duration::from_secs(2))
                .unwrap_err();
        assert_eq!(
            error.to_string(),
            format!(
                "the recorded process identity of PID {} is incomplete",
                root.pid
            )
        );
        assert!(agent_bridge::process_is_alive(root.pid));
    }

    #[test]
    fn the_offered_root_is_ended_by_its_identity_and_a_reused_pid_is_left_alone() {
        let (root, identity) = suspended_root();
        let other = WindowsProcessIdentity {
            creation_time: identity.creation_time.wrapping_add(1),
            executable_path: identity.executable_path.clone(),
        };
        let deadline = Instant::now() + Duration::from_secs(2);

        terminate_by_identity(root.pid, &other, deadline).unwrap();
        assert!(agent_bridge::process_is_alive(root.pid));
        terminate_by_identity(root.pid, &identity, deadline).unwrap();
        assert!(!agent_bridge::process_is_alive(root.pid));
        terminate_by_identity(root.pid, &identity, deadline).unwrap();
    }

    #[test]
    fn the_tab_goes_to_the_agent_bridge_window_and_runs_only_the_host() {
        let command_line = |window| {
            terminal_command_line(
                Path::new(r"C:\Users\me\AppData\Local\Microsoft\WindowsApps\wt.exe"),
                Path::new(r"C:\Program Files\Agent Bridge\agent-bridge.exe"),
                Path::new(r"C:\Users\me\.agent-bridge\native-sessions\session-AbC123"),
                window,
            )
            .unwrap()
        };
        let command = command_line(WindowsTabWindow::default());
        assert_eq!(
            command,
            concat!(
                r#""C:\Users\me\AppData\Local\Microsoft\WindowsApps\wt.exe" -w agent-bridge new-tab "#,
                r#""C:\Program Files\Agent Bridge\agent-bridge.exe" native-console-host "#,
                r#""C:\Users\me\.agent-bridge\native-sessions\session-AbC123""#
            )
        );
        let invocation = command.split_once(" new-tab ").unwrap().1;
        let invocation = invocation
            .strip_prefix(r#""C:\Program Files\Agent Bridge\agent-bridge.exe" "#)
            .unwrap();
        let (name, quoted_directory) = invocation.split_once(' ').unwrap();
        assert_eq!(name, HOST_COMMAND);
        let directory = quoted_directory
            .strip_prefix('"')
            .unwrap()
            .strip_suffix('"')
            .unwrap();
        assert!(
            matches!(crate::native::parse_args([name, directory]).unwrap(), crate::native::NativeCommand::Host(crate::native::terminal::host::HostCommand::Console { directory: actual }) if actual == Path::new(directory))
        );
        // Unless the user chose it, never the window they work in, and never a new window
        // on purpose.
        for target in ["-w 0", "-w last", "-w new", "-w -1"] {
            assert!(!command.contains(target));
        }

        // The user's choice of the most recently used window changes the target only.
        assert_eq!(
            command_line(WindowsTabWindow::Current),
            command.replace("-w agent-bridge ", "-w 0 ")
        );
    }

    #[test]
    fn a_path_that_windows_terminal_would_change_is_refused() {
        let terminal = Path::new(r"C:\wt.exe");
        let bridge = Path::new(r"C:\agent-bridge.exe");
        let command_line = |bridge: &Path, directory: &Path| {
            terminal_command_line(terminal, bridge, directory, WindowsTabWindow::default())
        };
        for directory in [
            r"C:\state;x\session-1",
            r"C:\state\%TEMP%\session-1",
            r#"C:\state\"quoted"\session-1"#,
            r"C:\state\session-1\",
            "C:\\state\tx\\session-1",
            "-state",
            "",
        ] {
            assert!(
                command_line(bridge, Path::new(directory)).is_err(),
                "{directory:?}"
            );
        }
        assert!(command_line(Path::new(r"C:\a;b\bridge.exe"), bridge).is_err());
        assert!(
            command_line(
                bridge,
                Path::new(r"C:\Users\한글 사용자\state's & (x)\session-1")
            )
            .is_ok()
        );
    }

    #[test]
    fn windows_terminal_is_located_only_on_absolute_path_entries() {
        let directory = tempfile::tempdir().unwrap();
        let relative = directory.path().join("relative");
        let trusted = directory.path().join("trusted");
        let folder = directory.path().join("folder");
        fs::create_dir_all(&relative).unwrap();
        fs::create_dir_all(&trusted).unwrap();
        fs::create_dir_all(folder.join("wt.exe")).unwrap();
        fs::write(relative.join("wt.exe"), b"planted").unwrap();
        fs::write(trusted.join("wt.exe"), b"trusted").unwrap();

        let path = std::env::join_paths([Path::new("relative"), &folder, &trusted]).unwrap();
        assert_eq!(locate_windows_terminal(&path), Some(trusted.join("wt.exe")));
        let missing = std::env::join_paths([Path::new("relative"), &folder]).unwrap();
        assert_eq!(locate_windows_terminal(&missing), None);
    }

    fn names(block: &[u16]) -> Vec<String> {
        block
            .split(|unit| *unit == 0)
            .filter(|entry| !entry.is_empty())
            .map(String::from_utf16_lossy)
            .collect()
    }

    #[test]
    fn environment_block_removes_caller_context_and_preserves_other_values() {
        let mut variables: Vec<_> = crate::native::process_env::non_provider_removals()
            .flat_map(|name| [name.to_owned(), name.to_ascii_lowercase()])
            .map(|name| (OsString::from(name), OsString::from("caller-sentinel")))
            .collect();
        // The Codex caller markers in fixed spellings of every case, not read from the
        // adapters: a Codex tool shell's identity and shutdown context (#111).
        for name in [
            "CODEX_SESSION_ID",
            "codex_session_id",
            "Codex_Session_Id",
            "CODEX_THREAD_ID",
            "codex_thread_id",
            "Codex_Thread_Id",
            "CODEX_TOOL_CALL_ID",
            "codex_tool_call_id",
            "Codex_Tool_Call_Id",
            "CODEX_DAEMON_SHUTDOWN_FILE",
            "codex_daemon_shutdown_file",
            "Codex_Daemon_Shutdown_File",
            "CODEX_DAEMON_SHUTDOWN_SOCKET",
            "codex_daemon_shutdown_socket",
            "Codex_Daemon_Shutdown_Socket",
        ] {
            variables.push((name.into(), "codex-caller-sentinel".into()));
        }
        for (name, value) in [
            ("Agent_Bridge_Console_Host_Attempt", "old-attempt"),
            ("PATH", "C:\\tools"),
            ("CODEX_HOME", "C:\\codex"),
            ("CODEX_SQLITE_HOME", "C:\\codex-sqlite"),
            ("CODEX_CA_CERTIFICATE", "C:\\ca.pem"),
            ("CODEX_CI", "1"),
            ("CODEX_VERSION", "0.166.0"),
            ("CLAUDE_CODE_EFFORT_LEVEL", "high"),
            ("CLAUDE_PLUGIN_DATA", "plugin-data"),
            ("AGENT_BRIDGE_BATCH_ARG_0", "argument"),
        ] {
            variables.push((name.into(), value.into()));
        }
        let expected = vec![
            "AGENT_BRIDGE_BATCH_ARG_0=argument",
            "CLAUDE_CODE_EFFORT_LEVEL=high",
            "CLAUDE_PLUGIN_DATA=plugin-data",
            "CODEX_CA_CERTIFICATE=C:\\ca.pem",
            "CODEX_CI=1",
            "CODEX_HOME=C:\\codex",
            "CODEX_SQLITE_HOME=C:\\codex-sqlite",
            "CODEX_VERSION=0.166.0",
            "PATH=C:\\tools",
        ];
        assert_eq!(
            names(&environment_block_from(variables.clone(), None)),
            expected
        );
        let marked = names(&environment_block_from(variables, Some("new-attempt")));
        let mut expected_marked = expected;
        expected_marked.insert(1, "AGENT_BRIDGE_CONSOLE_HOST_ATTEMPT=new-attempt");
        assert_eq!(marked, expected_marked);
    }

    #[test]
    fn empty_environment_blocks_are_double_nul_terminated() {
        assert_eq!(environment_block_from([], None), [0, 0]);
        let removed = crate::native::process_env::non_provider_removals()
            .chain([ATTEMPT_ENV])
            .map(|name| (name.into(), "caller-sentinel".into()));
        assert_eq!(environment_block_from(removed, None), [0, 0]);
    }

    #[test]
    fn the_attempt_marker_reaches_only_windows_terminal() {
        let marked = names(&environment_block(Some("attempt-6")));
        assert!(marked.contains(&format!("{ATTEMPT_ENV}=attempt-6")));
        let plain = names(&environment_block(None));
        assert!(!plain.iter().any(|entry| entry.starts_with(ATTEMPT_ENV)));
        // Everything else is passed on unchanged.
        assert_eq!(marked.len(), plain.len() + 1);
        assert!(
            plain
                .iter()
                .any(|entry| entry.to_uppercase().starts_with("PATH="))
        );
        assert!(environment_block(None).ends_with(&[0, 0]));
    }
}
