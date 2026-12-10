//! Observation of a session's recorded owner process. Read-only: no record changes.
//!
//! One observation of the Owner record (`native-session.json`) serves every reader: `read`
//! yields its bytes under the one read policy, `judge` decodes them and judges their binding
//! to the Session, and `attest_owner` attests the recorded process on request. Each reader
//! maps the answer to its own vocabulary, messages and authority.
use super::{CoreRecord, Reader};
use crate::native::process_identity::{Attested, Gone, ProcessObservation, classify};
#[cfg(any(target_os = "macos", target_os = "linux"))]
use crate::native::terminal::ownership::NativeProcessIdentity;
use crate::native::terminal::ownership::{NativeSessionOwner, OwnerBinding};
use agent_bridge::process_is_alive;
use anyhow::{Context, Result};
use serde::Serialize;
use std::path::{Path, PathBuf};

/// The largest Owner record any reader accepts. The writers' largest is about 1.8 KiB on
/// macOS (a 1,023-byte TTY path) and about 98.5 KiB on Windows (an executable path of
/// 32,767 three-byte characters).
pub(super) const LIMIT: u64 = 128 * 1024;

/// The Owner record as one read observed it, judged against the Session it was read for.
#[derive(Debug)]
#[allow(clippy::large_enum_variant)] // Keep the decoded observation by value; births add fixed-size evidence.
pub(in crate::native) enum OwnerRecord {
    Absent,
    /// The read policy refused the record (a link at its final component, not a regular
    /// file, over `LIMIT`, not UTF-8) or its I/O failed.
    Unreadable(anyhow::Error),
    /// The bytes are not an Owner record.
    Malformed {
        path: PathBuf,
        error: serde_json::Error,
    },
    Recorded(RecordedOwner),
}

#[derive(Debug)]
pub(in crate::native) struct RecordedOwner {
    pub(in crate::native) owner: NativeSessionOwner,
    /// The binding to the Session the record was read for. Native lifecycle readers attest the
    /// recorded process whatever it is; only a Bound record grants control authority.
    pub(in crate::native) binding: OwnerBinding,
}

/// The read step: the Owner record's bytes under its read policy, `None` when it is absent.
#[cfg(any(windows, test))]
fn read(reader: &Reader) -> Result<Option<Vec<u8>>> {
    Ok(read_policy(reader.record(CoreRecord::Owner).path())?.ok())
}

fn read_policy(path: &Path) -> Result<std::result::Result<Vec<u8>, std::io::Error>> {
    super::reads::read_bounded_regular_bytes(path, LIMIT)
}

/// The judge step over the read step's answer for `session`. A reader that holds its own
/// bytes (Origin's budgeted read) judges them with `decode`.
fn judge(bytes: Result<Option<Vec<u8>>>, path: &Path, session: &str) -> OwnerRecord {
    match bytes {
        Ok(None) => OwnerRecord::Absent,
        Err(error) => OwnerRecord::Unreadable(error),
        Ok(Some(bytes)) => match decode(&bytes, session) {
            Ok(recorded) => OwnerRecord::Recorded(recorded),
            Err(error) => OwnerRecord::Malformed {
                path: path.to_owned(),
                error,
            },
        },
    }
}

/// Decodes Owner record bytes and judges their binding to `session`.
pub(super) fn decode(bytes: &[u8], session: &str) -> serde_json::Result<RecordedOwner> {
    let owner = super::record::owner(bytes)?;
    let binding = owner.binding(session);
    Ok(RecordedOwner { owner, binding })
}

/// One observation of the Owner record of the Session whose directory `reader` opens.
pub(in crate::native) fn observe(reader: &Reader) -> OwnerRecord {
    reading(reader).record
}

/// One read of the Owner record, kept whole: its judgment and, for a missing record, the
/// platform's report of the absence, which `recorded` reports.
#[cfg_attr(
    not(any(target_os = "macos", target_os = "linux", windows)),
    allow(dead_code)
)]
#[derive(Debug)]
pub(in crate::native) struct Reading {
    pub(in crate::native) record: OwnerRecord,
    found: Found,
    path: PathBuf,
    absence: Option<std::io::Error>,
}

/// What one read of the Owner record found, to tell whether two reads found the same record:
/// none, these exact bytes, or a record the read policy refused.
#[cfg_attr(
    not(any(target_os = "macos", target_os = "linux", windows)),
    allow(dead_code)
)]
#[derive(Clone, Debug, Eq, PartialEq)]
pub(in crate::native) enum Found {
    Absent,
    Bytes(Vec<u8>),
    Unreadable,
}

/// Why a read found no recorded owner.
#[cfg_attr(
    not(any(target_os = "macos", target_os = "linux", windows)),
    allow(dead_code)
)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(in crate::native) enum Unrecorded {
    Absent,
    Unreadable,
    Malformed,
}

/// The Owner record of the Session whose directory `reader` opens, read once under its read
/// policy.
pub(in crate::native) fn reading(reader: &Reader) -> Reading {
    let path = reader.record(CoreRecord::Owner).path().to_owned();
    let (bytes, found, absence) = match read_policy(&path) {
        Ok(Ok(bytes)) => (Ok(Some(bytes.clone())), Found::Bytes(bytes), None),
        Ok(Err(absence)) => (Ok(None), Found::Absent, Some(absence)),
        Err(error) => (Err(error), Found::Unreadable, None),
    };
    Reading {
        record: judge(bytes, &path, session_of(reader)),
        found,
        path,
        absence,
    }
}

#[cfg_attr(
    not(any(target_os = "macos", target_os = "linux", windows)),
    allow(dead_code)
)]
impl Reading {
    pub(in crate::native) fn found(&self) -> &Found {
        &self.found
    }

    /// The recorded owner, or why the read found none with the error that reports it: a
    /// missing record is `failed to read {path}` with the platform's report of the absence, an
    /// unreadable one its read's own error, a malformed one `invalid JSON in {path}`.
    pub(in crate::native) fn recorded(
        self,
    ) -> std::result::Result<RecordedOwner, (Unrecorded, anyhow::Error)> {
        let Self {
            record,
            path,
            absence,
            ..
        } = self;
        match record {
            OwnerRecord::Recorded(recorded) => Ok(recorded),
            OwnerRecord::Absent => Err((
                Unrecorded::Absent,
                anyhow::Error::new(absence.unwrap_or_else(|| std::io::ErrorKind::NotFound.into()))
                    .context(format!("failed to read {}", path.display())),
            )),
            OwnerRecord::Unreadable(error) => Err((Unrecorded::Unreadable, error)),
            OwnerRecord::Malformed { path, error } => Err((
                Unrecorded::Malformed,
                anyhow::Error::new(error).context(format!("invalid JSON in {}", path.display())),
            )),
        }
    }
}

/// Whether the read found no Owner record. Only a missing record is absent: a linked,
/// dangling, non-regular or otherwise unreadable one is present.
#[cfg(any(windows, test))]
pub(in crate::native) fn absent(reader: &Reader) -> bool {
    matches!(read(reader), Ok(None))
}

pub(in crate::native) fn session_of(reader: &Reader) -> &str {
    reader
        .directory()
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default()
}

/// The required Owner record: a missing one is `failed to read {path}` with the platform's
/// report of the absence, a malformed one `invalid JSON in {path}`. Read by the macOS and
/// Windows close actions; on Linux only by tests.
#[cfg(any(target_os = "macos", windows, all(test, target_os = "linux")))]
pub(super) fn required(reader: &Reader) -> Result<RecordedOwner> {
    reading(reader).recorded().map_err(|(_, error)| error)
}

impl OwnerRecord {
    /// The recorded owner, `None` when absent. An unreadable record is the read's own error
    /// and a malformed one `invalid JSON in {path}`: the readers' shared messages.
    pub(in crate::native) fn decoded(self) -> Result<Option<RecordedOwner>> {
        match self {
            Self::Absent => Ok(None),
            Self::Unreadable(error) => Err(error),
            Self::Malformed { path, error } => Err(anyhow::Error::new(error))
                .with_context(|| format!("invalid JSON in {}", path.display())),
            Self::Recorded(recorded) => Ok(Some(recorded)),
        }
    }

    /// The record could not be read or decoded.
    pub(in crate::native) fn unreadable(&self) -> bool {
        matches!(self, Self::Unreadable(_) | Self::Malformed { .. })
    }
}

#[derive(Clone, Default, Serialize)]
pub(in crate::native) struct OwnerObservation {
    pub(in crate::native) process_alive: Option<bool>,
    pub(in crate::native) identity_matches: Option<bool>,
    pub(in crate::native) error: Option<String>,
}

// Reopen fixtures inspect this diagnostic projection. Launch repair uses the
// typed attestation below rather than these lossy diagnostic booleans.
#[cfg(test)]
pub(in crate::native) fn observe_owner(reader: &Reader) -> OwnerObservation {
    match attest_recorded_owner(reader) {
        Ok(Some(owner)) => OwnerObservation::from(&owner),
        Ok(None) => OwnerObservation::default(),
        Err(error) => OwnerObservation {
            error: Some(format!("{error:#}")),
            ..OwnerObservation::default()
        },
    }
}

/// Preserve process evidence for lifecycle callers; the diagnostic bools are lossy.
/// Native launch repair attests the recorded process whatever Session the record names.
#[cfg(test)]
pub(super) fn attest_recorded_owner(reader: &Reader) -> Result<Option<OwnerAttestation>> {
    Ok(observe(reader)
        .decoded()?
        .map(|recorded| attest_owner(&recorded.owner)))
}

#[derive(Clone, Debug)]
pub(in crate::native) struct OwnerAttestation {
    pub process: ProcessObservation,
    pub control: ControlAttestation,
    pub pid_alive: Option<bool>,
}

/// Control is compared only for an incarnation that both reads observed. A control read that
/// does not show the attested incarnation (no process at the PID, or another birth) is judged
/// by `process_identity::classify` and reported as `process` (`Gone(Exited)` or
/// `Gone(Reused)`), with `NotRecorded` here and the first read's `pid_alive`.
#[derive(Clone, Debug)]
pub(in crate::native) enum ControlAttestation {
    NotRecorded,
    #[cfg(any(target_os = "macos", target_os = "linux", windows, test))]
    Verified,
    #[cfg(any(target_os = "macos", target_os = "linux", test))]
    Changed(String),
    #[cfg(any(target_os = "macos", target_os = "linux", test))]
    Unknown(String),
}

pub(in crate::native) struct OwnerObservers<'a> {
    pub pid_alive: &'a dyn Fn(u32) -> bool,
    #[cfg(target_os = "macos")]
    pub birth: &'a dyn Fn(u32) -> Result<Option<(u64, u64)>>,
    #[cfg(target_os = "linux")]
    pub birth: &'a dyn Fn(u32) -> Result<Option<ProcessBirth>>,
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    pub control: &'a dyn Fn(u32) -> Result<Option<NativeProcessIdentity>>,
    #[cfg(windows)]
    pub identity:
        &'a dyn Fn(u32) -> Result<Option<crate::native::terminal::WindowsProcessIdentity>>,
}

/// Whether the decoded record carries another platform's identity fields, nested ones included.
/// Attestation and close authority use the same rule. Three types are
/// destructured below without `..`: `NativeSessionOwner`, `TerminalShellIdentity` and
/// `MacTerminalAppIdentity`, so a field added to any of them must be placed here before the
/// crate builds again. `LinuxBirth` and `WindowsProcessIdentity` are checked by presence only
/// (each belongs to one platform whatever it holds); a field added to either needs no change
/// here, and the compiler does not ask for one.
pub(in crate::native) fn record_conflicts(owner: &NativeSessionOwner) -> bool {
    use crate::native::terminal::ownership::{MacTerminalAppIdentity, TerminalShellIdentity};
    let NativeSessionOwner {
        // Every platform's.
        pid: _,
        managed_session_id: _,
        linux_birth,
        terminal_tty,
        terminal_tty_device,
        process_start_seconds,
        process_start_microseconds,
        process_group,
        terminal_process_group,
        terminal_shell,
        terminal_app,
        windows_process_identity,
    } = owner;
    // The shell's birth is macOS's start time or Linux's birth, never both (its decoder refuses
    // a mixed one).
    let shell_linux = terminal_shell.as_ref().map(|shell| {
        let TerminalShellIdentity {
            pid: _,
            process_group: _,
            terminal_tty_device: _,
            process_start_seconds: _,
            process_start_microseconds: _,
            linux_birth,
        } = shell;
        linux_birth.is_some()
    });
    // Terminal.app's incarnation is macOS's alone.
    let app = terminal_app.as_ref().is_some_and(|app| {
        let MacTerminalAppIdentity {
            pid: _,
            start_seconds: _,
            start_microseconds: _,
        } = app;
        true
    });
    let macos = process_start_seconds.is_some()
        || process_start_microseconds.is_some()
        || app
        || shell_linux == Some(false);
    let linux = linux_birth.is_some() || shell_linux == Some(true);
    // The controlling TTY and the process groups are macOS's and Linux's.
    let posix = terminal_tty.is_some()
        || terminal_tty_device.is_some()
        || process_group.is_some()
        || terminal_process_group.is_some()
        || terminal_shell.is_some();
    let windows = windows_process_identity.is_some();
    match std::env::consts::OS {
        "macos" => linux || windows,
        "linux" => macos || windows,
        // Windows has no controlling TTY or foreground process group.
        "windows" => macos || linux || posix,
        // Other targets have no native owner identity observer.
        _ => macos || linux || posix || windows,
    }
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
pub(in crate::native) use crate::native::terminal::ownership::ProcessBirth;
#[cfg(target_os = "linux")]
fn process_birth(pid: u32) -> Result<Option<ProcessBirth>> {
    crate::native::terminal::linux::process::process_birth(pid)
        .map(|birth| birth.map(ProcessBirth::Linux))
}
#[cfg(any(target_os = "macos", target_os = "linux"))]
fn process_control(pid: u32) -> Result<Option<NativeProcessIdentity>> {
    #[cfg(target_os = "macos")]
    return crate::native::terminal::macos::process::live_native_process_identity_if_present(pid);
    #[cfg(target_os = "linux")]
    return crate::native::terminal::linux::process::live_native_process_identity_if_present(pid);
}

/// Reads only the supplied owner and OS evidence. Never acquires a session lock or reads records.
pub(in crate::native) fn attest_owner(owner: &NativeSessionOwner) -> OwnerAttestation {
    attest_owner_with(
        owner,
        OwnerObservers {
            pid_alive: &process_is_alive,
            #[cfg(target_os = "linux")]
            birth: &process_birth,
            #[cfg(target_os = "macos")]
            birth: &crate::native::terminal::macos::process::macos_process_start,
            #[cfg(any(target_os = "macos", target_os = "linux"))]
            control: &process_control,
            #[cfg(windows)]
            identity: &crate::native::terminal::observe_windows_process_identity,
        },
    )
}

pub(in crate::native) fn attest_owner_with(
    owner: &NativeSessionOwner,
    observers: OwnerObservers<'_>,
) -> OwnerAttestation {
    if record_conflicts(owner) {
        return OwnerAttestation {
            process: ProcessObservation::Unknown(
                "owner record contains fields for another platform".into(),
            ),
            control: ControlAttestation::NotRecorded,
            pid_alive: None,
        };
    }
    // One actual PID observation, including for projection of failed identity inspection.
    let pid_alive = (observers.pid_alive)(owner.pid);
    #[cfg(target_os = "linux")]
    let recorded_birth = owner.linux_birth.map(ProcessBirth::Linux);
    #[cfg(target_os = "macos")]
    let recorded_birth = owner
        .process_start_seconds
        .zip(owner.process_start_microseconds)
        .map(|(s, us)| ProcessBirth::Macos(s, us));
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    let process = classify(
        owner.pid,
        recorded_birth.as_ref(),
        || pid_alive,
        || {
            #[cfg(target_os = "macos")]
            return (observers.birth)(owner.pid)
                .map(|b| b.map(|(s, us)| ProcessBirth::Macos(s, us)));
            #[cfg(target_os = "linux")]
            return (observers.birth)(owner.pid);
        },
    );
    #[cfg(windows)]
    let process = {
        use crate::native::terminal::WindowsIncarnation;
        classify(
            owner.pid,
            owner
                .windows_process_identity
                .as_ref()
                .map(|i| WindowsIncarnation(i.clone()))
                .as_ref(),
            || pid_alive,
            || (observers.identity)(owner.pid).map(|i| i.map(WindowsIncarnation)),
        )
    };
    #[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
    let process = classify::<()>(owner.pid, None, || pid_alive, || unreachable!());
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    let control = if matches!(process, ProcessObservation::Live(Attested::Incarnation))
        && owner.attestation_compares_control()
    {
        match (observers.control)(owner.pid) {
            // The later snapshot must describe the PID just attested.
            Ok(Some(live)) if live.pid != owner.pid => {
                return OwnerAttestation {
                    process: ProcessObservation::Unknown(format!(
                        "control snapshot returned process {} instead of {}",
                        live.pid, owner.pid
                    )),
                    control: ControlAttestation::NotRecorded,
                    pid_alive: Some(pid_alive),
                };
            }
            Ok(Some(live)) if Some(live.birth) == recorded_birth => {
                let changed = [
                    (
                        owner
                            .terminal_tty_device
                            .is_some_and(|v| v != live.terminal_tty_device),
                        "TTY",
                    ),
                    (
                        owner.process_group.is_some_and(|v| v != live.process_group),
                        "process group",
                    ),
                    (
                        owner
                            .terminal_process_group
                            .is_some_and(|v| v != live.terminal_process_group),
                        "terminal process group",
                    ),
                ]
                .into_iter()
                .filter_map(|(changed, name)| changed.then_some(name))
                .collect::<Vec<_>>();
                if changed.is_empty() {
                    ControlAttestation::Verified
                } else {
                    ControlAttestation::Changed(format!("owner {} changed", changed.join(", ")))
                }
            }
            // A later read that does not show the attested incarnation (no process at the PID,
            // or another birth) is positive evidence of its exit or of its PID's reuse.
            Ok(later) => {
                return OwnerAttestation {
                    process: classify(
                        owner.pid,
                        recorded_birth.as_ref(),
                        || pid_alive,
                        || Ok(later.map(|live| live.birth)),
                    ),
                    control: ControlAttestation::NotRecorded,
                    pid_alive: Some(pid_alive),
                };
            }
            Err(e) => ControlAttestation::Unknown(format!(
                "failed to verify the birth identity of live native-session process {}: {e:#}",
                owner.pid
            )),
        }
    } else {
        ControlAttestation::NotRecorded
    };
    #[cfg(windows)]
    let control = if matches!(process, ProcessObservation::Live(Attested::Incarnation)) {
        ControlAttestation::Verified
    } else {
        ControlAttestation::NotRecorded
    };
    #[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
    let control = ControlAttestation::NotRecorded;
    OwnerAttestation {
        process,
        control,
        pid_alive: Some(pid_alive),
    }
}

impl OwnerObservation {
    /// The liveness facts of an attestation without its control identity: what a record
    /// that grants no control authority reports. A reused PID is the recorded incarnation's
    /// death, projected as the PID's process alive with a mismatched identity.
    pub(in crate::native) fn liveness(a: &OwnerAttestation) -> Self {
        let (process_alive, identity_matches, error) = match &a.process {
            ProcessObservation::Live(_) => (Some(true), None, None),
            ProcessObservation::Gone(Gone::Exited) => (Some(false), None, None),
            ProcessObservation::Gone(Gone::Reused(_)) => (Some(true), Some(false), None),
            ProcessObservation::Unknown(reason) => (a.pid_alive, None, Some(reason.clone())),
        };
        Self {
            process_alive,
            identity_matches,
            error,
        }
    }
}

impl From<&OwnerAttestation> for OwnerObservation {
    fn from(a: &OwnerAttestation) -> Self {
        let (process_alive, identity_matches, error) = match &a.process {
            ProcessObservation::Live(Attested::Incarnation) => match &a.control {
                #[cfg(any(target_os = "macos", target_os = "linux", windows, test))]
                ControlAttestation::Verified => (Some(true), Some(true), None),
                #[cfg(any(target_os = "macos", target_os = "linux", test))]
                ControlAttestation::Changed(reason) => {
                    // The reason belongs to control evidence, not an inspection error.
                    let _ = reason;
                    (Some(true), Some(false), None)
                }
                #[cfg(any(target_os = "macos", target_os = "linux", test))]
                ControlAttestation::Unknown(reason) => (a.pid_alive, None, Some(reason.clone())),
                ControlAttestation::NotRecorded => (Some(true), None, None),
            },
            ProcessObservation::Live(Attested::PidOnly) => (Some(true), None, None),
            ProcessObservation::Gone(Gone::Exited) => (Some(false), None, None),
            ProcessObservation::Gone(Gone::Reused(_)) => (Some(true), Some(false), None),
            ProcessObservation::Unknown(reason) => (a.pid_alive, None, Some(reason.clone())),
        };
        Self {
            process_alive,
            identity_matches,
            error,
        }
    }
}

#[cfg(test)]
pub(in crate::native) mod damaged_tests;
#[cfg(test)]
pub(in crate::native) mod tests;
