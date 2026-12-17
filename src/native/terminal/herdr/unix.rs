//! The macOS and Linux transport of the Herdr adapter: the core's protected Unix socket,
//! located as `hc` locates it (herdr-core 0.1.21 `paths.rs`), and this machine's processes.
use super::{Core, Framed, Stream, core_session, not_running};
use crate::native::clock::{Clock, SystemClock};
use crate::native::private_to_user::owned_and_not_writable_by_others;
use crate::native::terminal::TerminalKind;
use crate::native::terminal::bound_host::HostAccount;
use crate::native::terminal::record::HerdrHostBirth;
use anyhow::{Context, Result, bail};
use std::{
    ffi::{OsStr, OsString},
    fs,
    io::Read,
    os::unix::{
        fs::{FileTypeExt, MetadataExt},
        io::AsRawFd,
        net::UnixStream,
    },
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

// sockaddr_un.sun_path reserves one byte for the trailing NUL.
#[cfg(target_os = "macos")]
const MAX_SOCKET_PATH: usize = 103;
#[cfg(target_os = "linux")]
const MAX_SOCKET_PATH: usize = 107;

impl super::Installed {
    pub(super) fn discover_endpoint(deadline: Instant) -> Result<PathBuf> {
        select_socket(
            &EndpointInputs::from_env(),
            &|path| super::read_config_socket(path, deadline),
            system_runtime_directory,
        )
    }
}

impl Core for super::Installed {
    fn endpoint(&self, deadline: Instant) -> Result<PathBuf> {
        let socket = self
            .endpoint
            .clone()
            .map_or_else(|| Self::discover_endpoint(deadline), Ok)?;
        validate_socket(&socket)?;
        Ok(socket)
    }

    fn connect(&self, socket: &Path, deadline: Instant) -> Result<Box<dyn super::Connection + '_>> {
        Ok(Box::new(open(socket, deadline)?))
    }

    fn executable(&self) -> Result<PathBuf> {
        std::env::current_exe().context("failed to resolve TAB executable")
    }

    fn caller_terminal(&self) -> Option<String> {
        super::caller_terminal_from_env()
    }

    fn current_pid(&self) -> u32 {
        std::process::id()
    }

    // A process that is not running has no parent to show; orphans are adopted by init, so a
    // live process always names one.
    fn parent_pid(&self, pid: u32) -> Result<super::Parent> {
        #[cfg(target_os = "macos")]
        let parent = crate::native::terminal::macos::process::macos_process_info(pid)?
            .map(|info| info.parent_pid);
        #[cfg(target_os = "linux")]
        let parent = crate::native::terminal::linux::process::parent_pid(pid)?;
        Ok(match parent {
            Some(0) => super::Parent::Root,
            Some(parent) => super::Parent::Process(parent),
            None => super::Parent::Unknown(format!("process {pid} is absent or invisible to TAB")),
        })
    }

    fn process_start(&self, pid: u32) -> Result<Option<HerdrHostBirth>> {
        #[cfg(target_os = "macos")]
        return Ok(
            crate::native::terminal::macos::process::macos_process_start(pid)?.map(
                |(host_start_seconds, host_start_microseconds)| HerdrHostBirth::Macos {
                    host_start_seconds,
                    host_start_microseconds,
                },
            ),
        );
        #[cfg(target_os = "linux")]
        return Ok(crate::native::terminal::linux::process::process_birth(pid)?
            .map(|linux_birth| HerdrHostBirth::Linux { linux_birth }));
    }

    fn launch_nonce(&self) -> Result<String> {
        let mut bytes = [0_u8; 16];
        fs::File::open("/dev/urandom")?.read_exact(&mut bytes)?;
        Ok(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
    }

    fn admit_launch_directory(
        &self,
        directory: &Path,
        account: Option<&HostAccount>,
    ) -> Result<()> {
        crate::native::terminal::bound_host::refuse_before_core_launch(
            directory,
            TerminalKind::Herdr,
            account,
        )
    }
}

/// The environment that decides where `hc` looks for its core.
#[derive(Clone, Debug, Default)]
pub(super) struct EndpointInputs {
    pub(super) hc_socket: Option<OsString>,
    pub(super) hc_session: Option<String>,
    pub(super) home: Option<OsString>,
    pub(super) xdg_state_home: Option<OsString>,
    pub(super) xdg_config_home: Option<OsString>,
    pub(super) xdg_runtime_dir: Option<OsString>,
    /// A fixture for the system runtime directory.
    #[cfg(test)]
    pub(super) run_user: Option<PathBuf>,
}

impl EndpointInputs {
    fn from_env() -> Self {
        Self {
            hc_socket: std::env::var_os("HC_SOCKET"),
            hc_session: std::env::var("HC_SESSION").ok(),
            home: std::env::var_os("HOME"),
            xdg_state_home: std::env::var_os("XDG_STATE_HOME"),
            xdg_config_home: std::env::var_os("XDG_CONFIG_HOME"),
            xdg_runtime_dir: std::env::var_os("XDG_RUNTIME_DIR"),
            #[cfg(test)]
            run_user: None,
        }
    }
}

fn nonempty(value: &Option<OsString>) -> Option<&OsStr> {
    value.as_deref().filter(|value| !value.is_empty())
}

#[cfg(test)]
pub(super) fn resolve_socket(
    inputs: &EndpointInputs,
    config_socket: &dyn Fn(&Path) -> Result<Option<String>>,
) -> Result<PathBuf> {
    let socket = select_socket(inputs, config_socket, || inputs.run_user.clone())?;
    validate_socket(&socket)?;
    Ok(socket)
}

fn validate_socket(socket: &Path) -> Result<()> {
    if !socket.is_absolute() {
        bail!(
            "the Herdr Core socket {} is not an absolute path",
            socket.display()
        );
    }
    if socket.as_os_str().len() > MAX_SOCKET_PATH {
        bail!(
            "the Herdr Core socket {} is longer than this system allows",
            socket.display()
        );
    }
    Ok(())
}

fn system_runtime_directory() -> Option<PathBuf> {
    let directory = PathBuf::from(format!("/run/user/{}", unsafe { libc::getuid() }));
    // As in hc, an entry that cannot be confirmed as a directory leaves the state fallback.
    directory.is_dir().then_some(directory)
}

/// Select the same endpoint as hc, resolving only the sources needed by the chosen path.
fn select_socket(
    inputs: &EndpointInputs,
    config_socket: &dyn Fn(&Path) -> Result<Option<String>>,
    system_runtime: impl FnOnce() -> Option<PathBuf>,
) -> Result<PathBuf> {
    use crate::native::session_start::launch_path_text;

    if let Some(socket) = nonempty(&inputs.hc_socket) {
        let socket = PathBuf::from(socket);
        launch_path_text(&socket, "HC_SOCKET")?;
        core_session(inputs.hc_session.as_deref())?;
        return Ok(socket);
    }
    let session = core_session(inputs.hc_session.as_deref())?;
    let home = || {
        nonempty(&inputs.home)
            .map(PathBuf::from)
            .context("HOME is not set, so the Herdr Core socket cannot be located")
    };
    let config = match nonempty(&inputs.xdg_config_home) {
        Some(config) => PathBuf::from(config),
        None => home()?.join(".config"),
    }
    .join("herdr-core")
    .join("config.toml");
    if let Some(socket) = config_socket(&config)? {
        return Ok(PathBuf::from(socket));
    }
    let (base, source) = if let Some(run) = nonempty(&inputs.xdg_runtime_dir) {
        (PathBuf::from(run).join("herdr-core"), "XDG_RUNTIME_DIR")
    } else if let Some(run) = system_runtime() {
        (run.join("herdr-core"), "Herdr Core runtime directory")
    } else {
        let (state, source) = match nonempty(&inputs.xdg_state_home) {
            Some(state) => (PathBuf::from(state), "XDG_STATE_HOME"),
            None => (home()?.join(".local/state"), "HOME"),
        };
        (state.join("herdr-core").join(session), source)
    };
    let socket = base.join(format!("{session}.sock"));
    launch_path_text(&socket, source)?;
    Ok(socket)
}

#[cfg(target_os = "macos")]
fn peer_uid(stream: &UnixStream) -> std::io::Result<libc::uid_t> {
    let (mut uid, mut gid) = (0, 0);
    if unsafe { libc::getpeereid(stream.as_raw_fd(), &mut uid, &mut gid) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(uid)
}

#[cfg(target_os = "linux")]
fn peer_uid(stream: &UnixStream) -> std::io::Result<libc::uid_t> {
    let mut cred = std::mem::MaybeUninit::<libc::ucred>::uninit();
    let mut size = size_of::<libc::ucred>() as libc::socklen_t;
    if unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            cred.as_mut_ptr().cast(),
            &mut size,
        )
    } != 0
    {
        return Err(std::io::Error::last_os_error());
    }
    if size as usize != size_of::<libc::ucred>() {
        return Err(std::io::Error::other(
            "incomplete Unix socket peer credentials",
        ));
    }
    Ok(unsafe { cred.assume_init() }.uid)
}

/// The connection of the installed adapter: the protected socket of a core that runs as
/// this user, with every read and write bounded by the deadline.
pub(super) fn open(socket: &Path, deadline: Instant) -> Result<Framed<UnixStream>> {
    let uid = unsafe { libc::geteuid() };
    let metadata = match fs::symlink_metadata(socket) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err(not_running(socket));
        }
        Err(error) => {
            return Err(error)
                .with_context(|| format!("cannot inspect Herdr socket {}", socket.display()));
        }
    };
    let directory = socket
        .parent()
        .context("Herdr socket has no parent directory")?;
    let directory = fs::symlink_metadata(directory)
        .with_context(|| format!("cannot inspect {}", directory.display()))?;
    if !metadata.file_type().is_socket()
        || metadata.uid() != uid
        || !directory.is_dir()
        || !owned_and_not_writable_by_others(&directory, uid)
    {
        bail!(
            "{} is not a protected Herdr Core socket of this user",
            socket.display()
        );
    }
    let stream = match connect_before(socket, deadline) {
        Ok(stream) => stream,
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
            ) =>
        {
            return Err(not_running(socket));
        }
        Err(error) if error.kind() == std::io::ErrorKind::TimedOut => {
            bail!("Herdr connection timed out")
        }
        Err(error) => {
            return Err(error).with_context(|| format!("cannot connect to {}", socket.display()));
        }
    };
    if peer_uid(&stream).context("cannot identify the Herdr Core socket's user")? != uid {
        bail!("the process at {} is not this user's", socket.display());
    }
    if Instant::now() >= deadline {
        bail!("Herdr connection timed out");
    }
    Ok(Framed::new(stream))
}

/// A connection to `socket` that ends by `deadline`. `UnixStream::connect` can wait without a
/// bound (Linux makes a blocking connect wait for room in a full listen queue), so the socket
/// connects without blocking and waits for room, or for completion, only until the deadline.
fn connect_before(socket: &Path, deadline: Instant) -> std::io::Result<UnixStream> {
    use std::os::unix::{ffi::OsStrExt, io::FromRawFd};
    let bytes = socket.as_os_str().as_bytes();
    let mut address: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    if bytes.is_empty() || bytes.len() >= address.sun_path.len() || bytes.contains(&0) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "the Herdr socket path cannot be connected to",
        ));
    }
    address.sun_family = libc::AF_UNIX as libc::sa_family_t;
    for (slot, byte) in address.sun_path.iter_mut().zip(bytes) {
        *slot = *byte as libc::c_char;
    }
    let length = std::mem::offset_of!(libc::sockaddr_un, sun_path) + bytes.len() + 1;
    #[cfg(target_os = "macos")]
    {
        address.sun_len = length as u8;
    }
    #[cfg(target_os = "linux")]
    let kind = libc::SOCK_STREAM | libc::SOCK_CLOEXEC;
    // Darwin has no SOCK_CLOEXEC and sets the descriptor flag with fcntl.
    #[cfg(target_os = "macos")]
    let kind = libc::SOCK_STREAM;
    let fd = unsafe { libc::socket(libc::AF_UNIX, kind, 0) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // The stream owns the descriptor from here, and closes it on every return.
    let stream = unsafe { UnixStream::from_raw_fd(fd) };
    #[cfg(target_os = "macos")]
    if unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    stream.set_nonblocking(true)?;
    loop {
        super::remaining(deadline)?;
        let connected =
            unsafe { libc::connect(fd, (&raw const address).cast(), length as libc::socklen_t) };
        if connected == 0 {
            break;
        }
        let error = std::io::Error::last_os_error();
        match error.raw_os_error() {
            Some(libc::EISCONN) => break,
            // A full listen queue: wait for room until the deadline.
            Some(libc::EAGAIN) => {
                std::thread::sleep(super::remaining(deadline)?.min(CONNECT_RETRY));
            }
            Some(libc::EINPROGRESS | libc::EINTR | libc::EALREADY) => {
                while !wait_fd(fd, libc::POLLOUT, super::remaining(deadline)?)? {}
                let mut failure: libc::c_int = 0;
                let mut size = size_of::<libc::c_int>() as libc::socklen_t;
                if unsafe {
                    libc::getsockopt(
                        fd,
                        libc::SOL_SOCKET,
                        libc::SO_ERROR,
                        (&raw mut failure).cast(),
                        &mut size,
                    )
                } != 0
                {
                    return Err(std::io::Error::last_os_error());
                }
                if failure != 0 {
                    return Err(std::io::Error::from_raw_os_error(failure));
                }
                break;
            }
            _ => return Err(error),
        }
    }
    stream.set_nonblocking(false)?;
    Ok(stream)
}

/// How long a connection waits before it tries a full listen queue again.
const CONNECT_RETRY: std::time::Duration = std::time::Duration::from_millis(10);

/// The read of `Stream::read_before`. It waits with poll(2), not a receive timeout: macOS
/// refuses SO_RCVTIMEO with EINVAL once the core has closed its end, and a reply the core
/// sent before it closed is still in the socket to be read. Readiness does not promise
/// ordinary bytes (Linux reports a queue that holds only an urgent byte as readable), so the
/// receive itself never blocks: with nothing to read it waits again, against the deadline.
fn receive_before(
    stream: &UnixStream,
    buffer: &mut [u8],
    deadline: Instant,
) -> std::io::Result<usize> {
    wait_and_receive(
        &mut SystemClock,
        buffer,
        deadline,
        |timeout| wait_readable(stream, timeout),
        |buffer| receive_now(stream, buffer),
    )
}

/// Waits for readability using the time left before `deadline`, then receives without
/// blocking. After a timeout or interruption, the loop rechecks the original deadline
/// and returns `TimedOut` once no time is left. Tests can script the clock, wait and receive.
pub(super) fn wait_and_receive(
    clock: &mut dyn Clock,
    buffer: &mut [u8],
    deadline: Instant,
    mut wait: impl FnMut(Duration) -> std::io::Result<bool>,
    mut receive: impl FnMut(&mut [u8]) -> std::io::Result<usize>,
) -> std::io::Result<usize> {
    loop {
        if !wait(time_left(clock, deadline)?)? {
            continue;
        }
        let error = match receive(buffer) {
            Ok(count) => return Ok(count),
            Err(error) => error,
        };
        match error.kind() {
            // Readable with nothing to receive: wait again at once, so that a reply the core
            // sends before the deadline is read. This cannot spin. On Linux the ordinary
            // receive drops a lone urgent byte from the queue (`manage_oob` in af_unix.c),
            // so the next poll waits; where Unix sockets keep no out-of-band data (macOS,
            // Linux before 5.15 or without CONFIG_AF_UNIX_OOB), readable means bytes or the
            // end of the stream, which the receive returns.
            std::io::ErrorKind::Interrupted | std::io::ErrorKind::WouldBlock => {}
            _ => return Err(error),
        }
    }
}

/// The time left before `deadline` on `clock`, or `TimedOut` once none is left.
fn time_left(clock: &mut dyn Clock, deadline: Instant) -> std::io::Result<Duration> {
    deadline
        .checked_duration_since(clock.now())
        .filter(|left| !left.is_zero())
        .ok_or_else(|| std::io::Error::from(std::io::ErrorKind::TimedOut))
}

/// One receive of what `stream` holds, without blocking: the number of bytes received, or
/// `Ok(0)` once the peer has closed its end and every byte it sent has been received. An open
/// stream that holds nothing to receive gives `WouldBlock`.
fn receive_now(stream: &UnixStream, buffer: &mut [u8]) -> std::io::Result<usize> {
    let received = unsafe {
        libc::recv(
            stream.as_raw_fd(),
            buffer.as_mut_ptr().cast(),
            buffer.len(),
            libc::MSG_DONTWAIT,
        )
    };
    usize::try_from(received).map_err(|_| std::io::Error::last_os_error())
}

/// The write of `Stream::write_before`. Like the read, it waits with poll(2), not a send
/// timeout: macOS refuses SO_SNDTIMEO with EINVAL once the core has closed its end. The socket
/// is made non-blocking so that a large send cannot block after poll reports room for only
/// part of it.
fn send_before(stream: &UnixStream, bytes: &[u8], deadline: Instant) -> std::io::Result<usize> {
    stream.set_nonblocking(true)?;
    wait_and_send(
        &mut SystemClock,
        deadline,
        |timeout| wait_fd(stream.as_raw_fd(), libc::POLLOUT, timeout),
        || send_now(stream, bytes),
    )
}

/// Waits for room using the time left before `deadline`, then sends without blocking. Room
/// reported once the deadline has passed (poll rounds its wait up to whole milliseconds, and a
/// wakeup can be late) sends nothing: the write returns `TimedOut`. Tests can script the
/// clock, wait and send.
pub(super) fn wait_and_send(
    clock: &mut dyn Clock,
    deadline: Instant,
    mut wait: impl FnMut(Duration) -> std::io::Result<bool>,
    mut send: impl FnMut() -> std::io::Result<usize>,
) -> std::io::Result<usize> {
    loop {
        if !wait(time_left(clock, deadline)?)? {
            continue;
        }
        time_left(clock, deadline)?;
        match send() {
            Ok(count) => return Ok(count),
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::Interrupted | std::io::ErrorKind::WouldBlock
                ) => {}
            Err(error) => return Err(error),
        }
    }
}

/// One send of `bytes` without blocking on a non-blocking `stream`: the number of bytes sent,
/// or `Ok(0)` once the core has closed its end, the peer that stopped reading.
fn send_now(stream: &UnixStream, bytes: &[u8]) -> std::io::Result<usize> {
    // On macOS this send passes zero flags and relies on the Rust runtime ignoring SIGPIPE.
    #[cfg(target_os = "linux")]
    let flags = libc::MSG_NOSIGNAL;
    #[cfg(target_os = "macos")]
    let flags = 0;
    let sent = unsafe {
        libc::send(
            stream.as_raw_fd(),
            bytes.as_ptr().cast(),
            bytes.len(),
            flags,
        )
    };
    if let Ok(count) = usize::try_from(sent) {
        return Ok(count);
    }
    let error = std::io::Error::last_os_error();
    match error.raw_os_error() {
        Some(libc::EPIPE | libc::ECONNRESET) => Ok(0),
        _ => Err(error),
    }
}

fn wait_readable(stream: &UnixStream, timeout: Duration) -> std::io::Result<bool> {
    wait_fd(stream.as_raw_fd(), libc::POLLIN, timeout)
}

/// Positive timeouts round up to whole milliseconds; only zero polls immediately.
/// Returns false on timeout or interruption so the caller can recheck its deadline.
pub(super) fn wait_fd(
    fd: std::os::fd::RawFd,
    events: libc::c_short,
    timeout: Duration,
) -> std::io::Result<bool> {
    let timeout = timeout.as_nanos().div_ceil(1_000_000);
    let mut poll = libc::pollfd {
        fd,
        events,
        revents: 0,
    };
    match unsafe { libc::poll(&mut poll, 1, i32::try_from(timeout).unwrap_or(i32::MAX)) } {
        0 => Ok(false),
        ready if ready > 0 => Ok(true),
        _ => {
            let error = std::io::Error::last_os_error();
            if error.kind() == std::io::ErrorKind::Interrupted {
                Ok(false)
            } else {
                Err(error)
            }
        }
    }
}

impl Stream for UnixStream {
    fn write_before(&mut self, bytes: &[u8], deadline: Instant) -> std::io::Result<usize> {
        send_before(self, bytes, deadline)
    }

    fn read_before(&mut self, buffer: &mut [u8], deadline: Instant) -> std::io::Result<usize> {
        receive_before(self, buffer, deadline)
    }

    /// The peer's effective uid, which `open` already required to be this process's.
    fn peer_account(&self) -> Result<HostAccount> {
        Ok(HostAccount::of_uid(
            peer_uid(self).context("cannot identify the Herdr Core socket's user")?,
        ))
    }
}
