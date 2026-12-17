//! Views of one session's durable records.
use crate::native::terminal;
use crate::native::terminal::ownership::NativeSessionOwner;
use anyhow::{Context, Result, bail};
use schema::{
    ProviderProcessRecord, RecordedReopenRefusal, SessionEvent, SessionManifest, TerminalTombstone,
};
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};
use std::{
    thread,
    time::{Duration, Instant},
};
#[cfg(target_os = "macos")]
mod adapter;
pub(in crate::native) mod cancel;
pub(in crate::native) mod close;
mod core_record;
pub(in crate::native) use core_record::{CoreRecordReader, CoreRecordStore};
pub(in crate::native) mod enumerate;
pub(in crate::native) mod hold;
mod names;
pub(in crate::native) mod origin;
mod published_count;
pub(in crate::native) mod requests;
pub(in crate::native) mod turn;
use turn::{JournaledEventRead, JournaledEventState, PendingTurnCompletion};
pub(in crate::native) mod primitives;
mod reads;
pub(in crate::native) mod record;
pub(in crate::native) mod root_privacy;
pub(in crate::native) mod schema;
pub(in crate::native) mod snapshot;
use names::*;
use primitives::*;
use reads::*;

/// Test-only access, for tests outside `session`, to the record names and the
/// fault-injection primitives. Production visibility of `names`, `primitives` and `reads`
/// is unchanged: a test compiles against the same namespace as production and reaches
/// these names only through this facade.
#[cfg(test)]
pub(in crate::native) mod test_support {
    pub(in crate::native) mod lifecycle;
    #[cfg(target_os = "macos")]
    pub(in crate::native) use super::names::TERMINAL_CLOSE_INTENT_FILE;
    pub(in crate::native) use super::names::{
        CLOSED_STATUS_FILE, EVENTS_DIRECTORY, LAUNCH_FILE, LEGACY_RESUME_PENDING_FILE,
        PROVIDER_PROCESS_FILE, REOPEN_MARKER_FILE, REOPEN_REFUSAL_FILE, REQUESTS_DIRECTORY,
        SESSION_OWNER_FILE, STATE_ROOT_ANCESTRY_SYNC_LIMIT, STATE_ROOT_DURABLE_FILE, STATUS_FILE,
        STATUS_LOCK_FILE, TERMINAL_CLOSING_FILE, TERMINAL_HANDLE_FILE, TERMINAL_TOMBSTONE_FILE,
        TURN_CLAIM_FILE, TURN_CLAIM_LOCK_FILE, TURN_COMPLETION_FILE,
    };
    #[cfg(windows)]
    pub(in crate::native) use super::primitives::close_io_test;
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    pub(in crate::native) use super::primitives::with_sync_delay;
    pub(in crate::native) use super::primitives::{
        SyncRecord, injected_fault, injected_sync_failure, with_fault_budget,
        with_publication_read_log, with_sync_failure, with_sync_log, write_event,
    };

    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    pub(in crate::native) fn copied_owner(
        id: &str,
    ) -> crate::native::terminal::ownership::NativeSessionOwner {
        let mut owner = crate::native::terminal::ownership::NativeSessionOwner {
            pid: std::process::id(),
            managed_session_id: Some(id.into()),
            ..Default::default()
        };
        if cfg!(windows) {
            owner.process_start_seconds = Some(1);
        } else {
            owner.windows_process_identity =
                Some(crate::native::terminal::WindowsProcessIdentity {
                    creation_time: 1,
                    executable_path: "foreign.exe".into(),
                });
        }
        owner
    }

    /// A minimal manifest for a session fixture, named after its directory. Every
    /// session has one; a delivery refusal records an event that names the provider
    /// from it, so a fixture that settles a refusal needs it.
    pub(in crate::native) fn write_test_manifest(directory: &std::path::Path, provider: &str) {
        super::Store::open_unchecked(directory)
            .record(super::CoreRecord::Manifest)
            .write_json(&serde_json::json!({
                "schema": 1, "id": directory.file_name().unwrap().to_str().unwrap(),
                "provider": provider, "provider_path": provider, "provider_version": "0.159.3",
                "workspace": directory, "title": "fixture", "model": null,
                "effort": null, "yolo": false, "created_unix_ms": 1
            }))
            .unwrap();
    }
}

/// A read-only view. Opening a view performs no recovery or record mutation.
#[derive(Clone, Debug)]
pub(in crate::native) struct Reader {
    directory: PathBuf,
}

/// What `Store::try_lock_existing` found.
pub(in crate::native) enum ExistingLock {
    /// The lifecycle lock, held until this is dropped.
    Held(File),
    /// Another holder has it.
    Busy,
    /// No regular file is at the lock's path.
    Unavailable,
}

/// A writable view. Lifecycle convergence remains with the command in step one.
pub(in crate::native) struct Store {
    reader: Reader,
}

impl std::ops::Deref for Store {
    type Target = Reader;
    fn deref(&self) -> &Reader {
        &self.reader
    }
}

/// An adapter owns the name and schema; the store owns its I/O primitives.
pub(in crate::native) struct RecordReader {
    path: PathBuf,
}
pub(in crate::native) struct RecordStore {
    reader: RecordReader,
}
impl std::ops::Deref for RecordStore {
    type Target = RecordReader;
    fn deref(&self) -> &RecordReader {
        &self.reader
    }
}
impl RecordReader {
    // Read by the Windows console's prompt payload, which is not a session record.
    #[cfg(windows)]
    pub(in crate::native) fn raw_text(&self) -> std::io::Result<String> {
        fs::read_to_string(&self.path)
    }

    /// A record whose address has already been resolved by its owner. No I/O or validation.
    pub(in crate::native) fn at(path: &Path) -> Self {
        Self {
            path: path.to_owned(),
        }
    }

    pub(in crate::native) fn timeline(&self, limit: u64) -> Result<Option<Vec<u8>>> {
        read_timeline_record(&self.path, limit)
    }
    pub(in crate::native) fn path(&self) -> &Path {
        &self.path
    }
    pub(in crate::native) fn json<T: for<'de> Deserialize<'de>>(&self) -> Result<T> {
        read_json(&self.path)
    }
    pub(in crate::native) fn text(&self) -> Result<Option<String>> {
        read_regular_text_if_present(&self.path)
    }
    pub(in crate::native) fn bytes(&self) -> Result<Option<Vec<u8>>> {
        read_regular_bytes_if_present(&self.path)
    }
}
impl RecordStore {
    /// Preserve addressed records held by lifecycle guards without reconstructing their names.
    pub(in crate::native) fn at(path: &Path) -> Self {
        Self {
            reader: RecordReader::at(path),
        }
    }

    pub(in crate::native) fn write_json<T: Serialize>(&self, value: &T) -> Result<()> {
        write_json_atomic(&self.path, value)
    }
    pub(in crate::native) fn write_private(&self, bytes: &[u8]) -> Result<()> {
        write_private(&self.path, bytes)
    }
    pub(in crate::native) fn remove(&self) -> Result<()> {
        remove_file_if_present(&self.path)
    }
}

impl Reader {
    pub(in crate::native) fn open_unchecked(directory: impl AsRef<Path>) -> Self {
        Self {
            directory: directory.as_ref().to_owned(),
        }
    }
    pub(in crate::native) fn directory(&self) -> &Path {
        &self.directory
    }
    pub(in crate::native) fn private(&self, name: &str) -> RecordReader {
        RecordReader {
            path: self.directory.join(name),
        }
    }
    pub(in crate::native) fn manifest(&self) -> Result<SessionManifest> {
        read_manifest(&self.directory)
    }
    /// The manifest of the session `id`, read within `limit` bytes. `Ok(None)` is a
    /// directory without a manifest; a larger, non-regular or undecodable one is an error.
    pub(in crate::native) fn manifest_within(
        &self,
        id: &str,
        limit: u64,
    ) -> Result<Option<SessionManifest>> {
        let handle = self.record(CoreRecord::Manifest);
        let Some(bytes) = handle.timeline(limit)? else {
            return Ok(None);
        };
        record::manifest(&bytes, id)
            .map(Some)
            .map_err(|error| error.in_path(handle.path()))
    }
    /// The session's event file names under `listing`; see [`event_names`].
    pub(in crate::native) fn event_names(
        &self,
        listing: EventListing,
    ) -> Result<Option<Vec<String>>> {
        event_names(&self.directory, listing)
    }
    pub(in crate::native) fn closed_if_present(&self) -> Result<Option<SessionStatus>> {
        self.status_record_if_present(CoreRecord::Closed)
    }
    /// `status.json` or `closed.json` when present, decoded strictly.
    fn status_record_if_present(&self, which: CoreRecord) -> Result<Option<SessionStatus>> {
        let handle = self.record(which);
        handle
            .bytes()?
            .map(|bytes| record::status(&bytes).map_err(|error| error.in_path(handle.path())))
            .transpose()
    }
    pub(in crate::native) fn event(&self, name: &str) -> CoreRecordReader {
        self.record(CoreRecord::Events).child(name)
    }
    pub(in crate::native) fn event_strict(
        &self,
        name: &str,
    ) -> std::result::Result<SessionEvent, String> {
        read_event_strictly(&self.directory, name)
    }
    pub(in crate::native) fn status_if_present(&self) -> Result<Option<SessionStatus>> {
        self.status_record_if_present(CoreRecord::Status)
    }
    /// The required initial prompt. A missing record is the platform's report of the absence
    /// alone, for the caller's context.
    pub(in crate::native) fn initial_prompt(&self) -> Result<String> {
        self.record(CoreRecord::InitialPrompt).required_text()
    }
    /// The paths of the session's regular event files; see [`event_paths`].
    pub(in crate::native) fn events(&self) -> Result<Vec<PathBuf>> {
        event_paths(&self.directory)
    }
    /// The required status record: a regular file, decoded strictly. A missing record
    /// is `failed to read {path}` with its I/O cause.
    pub(in crate::native) fn status(&self) -> Result<SessionStatus> {
        let path = self.directory.join(STATUS_FILE);
        record::status(&read_regular_bytes(&path)?).map_err(|error| error.in_path(&path))
    }
    // Read by the POSIX and Windows ownership paths.
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    pub(in crate::native) fn owner(&self) -> Result<NativeSessionOwner> {
        owner::required(self).map(|recorded| recorded.owner)
    }
    pub(in crate::native) fn terminal(&self) -> Result<terminal::TerminalSession> {
        self.record(CoreRecord::Terminal)
            .json_with(record::terminal)
    }
    pub(in crate::native) fn terminal_closed(&self) -> Result<TerminalTombstone> {
        self.record(CoreRecord::TerminalClosed)
            .json_with(record::terminal_tombstone)
    }
    pub(in crate::native) fn provider_process(&self) -> Result<ProviderProcessRecord> {
        self.record(CoreRecord::ProviderProcess)
            .json_with(record::provider_process)
    }
    pub(in crate::native) fn provider_process_if_present(
        &self,
    ) -> Result<Option<ProviderProcessRecord>> {
        self.record(CoreRecord::ProviderProcess)
            .optional_json_with(record::provider_process)
    }
    pub(in crate::native) fn reopen_marker_if_present(
        &self,
    ) -> Result<Option<schema::ReopenMarker>> {
        self.record(CoreRecord::ReopenMarker)
            .optional_json_with(record::reopen_marker)
    }
    pub(in crate::native) fn lock_shared(&self) -> Result<Option<File>> {
        let directory = self.directory();
        // Open an existing lifecycle lock without creating it or changing permissions.
        let lock_path = directory.join(TURN_CLAIM_LOCK_FILE);
        let lock = match File::open(&lock_path) {
            Ok(file) => {
                match file.try_lock_shared() {
                    Ok(()) => (),
                    Err(std::fs::TryLockError::WouldBlock) => {
                        return Err(SnapshotBusy.into());
                    }
                    Err(std::fs::TryLockError::Error(error)) => return Err(error.into()),
                }
                Some(file)
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => return Err(error).context("failed to observe native lifecycle lock"),
        };
        Ok(lock)
    }
    pub(in crate::native) fn lock_shared_with_retry(
        &self,
        retry_window: Duration,
    ) -> Result<Option<File>> {
        let directory = self.directory();
        // Keep the lifecycle reader lock while collecting and checking retained bytes.
        let lock = match File::open(directory.join(TURN_CLAIM_LOCK_FILE)) {
            Ok(file) => {
                let deadline = Instant::now() + retry_window;
                loop {
                    match file.try_lock_shared() {
                        Ok(()) => break,
                        Err(std::fs::TryLockError::WouldBlock) if Instant::now() < deadline => {
                            thread::sleep(Duration::from_millis(25))
                        }
                        Err(std::fs::TryLockError::WouldBlock) => {
                            return Err(SnapshotBusy.into());
                        }
                        Err(std::fs::TryLockError::Error(error)) => return Err(error.into()),
                    }
                }
                Some(file)
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => return Err(error).context("failed to observe native lifecycle lock"),
        };
        Ok(lock)
    }
}

/// Why a new claim cannot be created while one is installed; observers report it as the
/// detail of the same gate.
pub(in crate::native) const TURN_ALREADY_CLAIMED: &str =
    "another tell request already owns this session turn";

impl Store {
    /// Creates the claim file exclusively. The file is the caller's from here on, also when
    /// `write_claim_token` fails.
    pub(in crate::native) fn create_claim_file(&self) -> Result<File> {
        let path = self.directory.join(TURN_CLAIM_FILE);
        fault_point("creating the turn claim")?;
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .with_context(|| TURN_ALREADY_CLAIMED)
    }
    pub(in crate::native) fn write_claim_token(&self, file: &mut File, token: &str) -> Result<()> {
        fault_point("writing the turn claim")?;
        set_private_file_permissions(file)?;
        writeln!(file, "{token}")?;
        file.flush()?;
        sync_file(file, &self.directory.join(TURN_CLAIM_FILE))?;
        sync_parent_directory(&self.directory.join(TURN_CLAIM_FILE))?;
        Ok(())
    }

    pub(in crate::native) fn open_unchecked(directory: impl AsRef<Path>) -> Self {
        Self {
            reader: Reader::open_unchecked(directory),
        }
    }
    pub(in crate::native) fn private(&self, name: &str) -> RecordStore {
        RecordStore {
            reader: self.reader.private(name),
        }
    }
    pub(in crate::native) fn lock_status(&self) -> Result<StatusLock> {
        lock_status(&self.directory)
    }
    pub(in crate::native) fn lock(&self) -> Result<TurnClaimLock> {
        lock_turn_claim(&self.directory.join(TURN_CLAIM_FILE))
    }
    pub(in crate::native) fn try_lock(&self) -> Result<Option<TurnClaimLock>> {
        try_lock(&self.directory)
    }
    /// Acquires the lifecycle lock for the launcher's early decisions and doctor's Reopen
    /// marker observation. Opens the existing lock file for reading and writing without creating,
    /// truncating, or changing its permissions. On Unix the open is nonblocking, so a special
    /// file cannot hold it. The opened handle must refer to a regular file (the open follows a
    /// link at the path), and the helper makes one exclusive lock attempt.
    pub(in crate::native) fn try_lock_existing(&self) -> Result<ExistingLock> {
        let mut options = OpenOptions::new();
        options.read(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.custom_flags(libc::O_NONBLOCK);
        }
        let file = match options.open(self.directory.join(TURN_CLAIM_LOCK_FILE)) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(ExistingLock::Unavailable);
            }
            Err(error) => return Err(error).context("failed to open native lifecycle lock"),
        };
        if !file
            .metadata()
            .context("failed to inspect native lifecycle lock")?
            .is_file()
        {
            return Ok(ExistingLock::Unavailable);
        }
        match file.try_lock() {
            Ok(()) => Ok(ExistingLock::Held(file)),
            Err(std::fs::TryLockError::WouldBlock) => Ok(ExistingLock::Busy),
            Err(std::fs::TryLockError::Error(error)) => Err(error.into()),
        }
    }
    #[cfg(test)]
    pub(in crate::native) fn write_status(&self, value: &SessionStatus) -> Result<()> {
        self.private(STATUS_FILE).write_json(value)
    }
    pub(in crate::native) fn write_owner(&self, value: &NativeSessionOwner) -> Result<()> {
        self.private(SESSION_OWNER_FILE).write_json(value)
    }
    pub(in crate::native) fn write_completion(&self, value: &PendingTurnCompletion) -> Result<()> {
        self.private(TURN_COMPLETION_FILE).write_json(value)
    }
    #[cfg(test)]
    pub(in crate::native) fn write_closed(&self, value: &SessionStatus) -> Result<()> {
        self.private(CLOSED_STATUS_FILE).write_json(value)
    }
    pub(in crate::native) fn write_terminal(
        &self,
        value: &terminal::TerminalSession,
    ) -> Result<()> {
        self.private(TERMINAL_HANDLE_FILE).write_json(value)
    }
    pub(in crate::native) fn write_terminal_closed(&self, value: &serde_json::Value) -> Result<()> {
        self.private(TERMINAL_TOMBSTONE_FILE).write_json(value)
    }
    pub(in crate::native) fn write_reopen_refusal(
        &self,
        value: &RecordedReopenRefusal,
    ) -> Result<()> {
        self.private(REOPEN_REFUSAL_FILE).write_json(value)
    }
    pub(in crate::native) fn write_provider_process(
        &self,
        value: &ProviderProcessRecord,
    ) -> Result<()> {
        self.private(PROVIDER_PROCESS_FILE).write_json(value)
    }
    pub(in crate::native) fn write_manifest(&self, value: &SessionManifest) -> Result<()> {
        self.private(MANIFEST_FILE).write_json(value)
    }
}

#[derive(Debug)]
pub(in crate::native) struct SnapshotBusy;
impl std::fmt::Display for SnapshotBusy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "session records are changing; retry the read-only query")
    }
}
impl std::error::Error for SnapshotBusy {}

#[derive(Clone, Copy)]
pub(in crate::native) enum CoreRecord {
    Hold,
    Cancel,
    TurnClaim,
    Completion,
    Owner,
    Closed,
    Terminal,
    TerminalClosing,
    TerminalClosed,
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    TerminalCloseIntent,
    LegacyResumePending,
    LegacyResumeRunning,
    ReopenMarker,
    ReopenRefusal,
    ProviderProcess,
    Status,
    Manifest,
    InitialPrompt,
    Events,
    Requests,
    Launch,
    LaunchHost,
}
impl CoreRecord {
    pub(in crate::native) fn name(self) -> &'static str {
        match self {
            Self::Hold => HOLD_FILE,
            Self::Cancel => "cancel.json",
            Self::TurnClaim => TURN_CLAIM_FILE,
            Self::Completion => TURN_COMPLETION_FILE,
            Self::Owner => SESSION_OWNER_FILE,
            Self::Closed => CLOSED_STATUS_FILE,
            Self::Terminal => TERMINAL_HANDLE_FILE,
            Self::TerminalClosing => TERMINAL_CLOSING_FILE,
            Self::TerminalClosed => TERMINAL_TOMBSTONE_FILE,
            #[cfg(any(target_os = "macos", target_os = "linux"))]
            Self::TerminalCloseIntent => TERMINAL_CLOSE_INTENT_FILE,
            Self::LegacyResumePending => LEGACY_RESUME_PENDING_FILE,
            Self::LegacyResumeRunning => LEGACY_RESUME_RUNNING_FILE,
            Self::ReopenMarker => REOPEN_MARKER_FILE,
            Self::ReopenRefusal => REOPEN_REFUSAL_FILE,
            Self::ProviderProcess => PROVIDER_PROCESS_FILE,
            Self::Status => STATUS_FILE,
            Self::Manifest => MANIFEST_FILE,
            Self::InitialPrompt => INITIAL_PROMPT_FILE,
            Self::Events => EVENTS_DIRECTORY,
            Self::Requests => REQUESTS_DIRECTORY,
            Self::Launch => LAUNCH_FILE,
            Self::LaunchHost => "launch-host.json",
        }
    }
}

impl Reader {
    /// A core Record of this session, read under the core read policy.
    pub(in crate::native) fn record(&self, record: CoreRecord) -> CoreRecordReader {
        CoreRecordReader::at(&self.directory.join(record.name()))
    }
    pub(in crate::native) fn state_root() -> Result<PathBuf> {
        state_root()
    }
    pub(in crate::native) fn session_directory(id: &str) -> Result<PathBuf> {
        session_directory(id)
    }
    pub(in crate::native) fn session_directory_in(root: &Path, id: &str) -> Result<PathBuf> {
        session_directory_in(root, id)
    }
    pub(in crate::native) fn validate_hook_directory(&self) -> Result<()> {
        validate_hook_directory(&self.directory)
    }
    pub(in crate::native) fn events_directory_state(&self) -> Result<EventsDirectory> {
        events_directory_state(&self.directory)
    }
    pub(in crate::native) fn require_events_directory(&self) -> Result<()> {
        require_events_directory(&self.directory)
    }
    pub(in crate::native) fn journaled_event_state_within(
        &self,
        pending: &PendingTurnCompletion,
        limit: u64,
    ) -> Result<JournaledEventRead> {
        journaled_event_state_within(&self.directory, pending, limit)
    }
    pub(in crate::native) fn valid_event_file_name(name: &str) -> bool {
        valid_event_file_name(name)
    }
    pub(in crate::native) fn home_directories() -> Vec<PathBuf> {
        home_directories()
    }
}
impl Store {
    /// A core Record of this session opened for writing; its reads keep the core read policy.
    pub(in crate::native) fn record(&self, record: CoreRecord) -> CoreRecordStore {
        CoreRecordStore::at(&self.directory.join(record.name()))
    }
    pub(in crate::native) fn create_directory(
        root: &Path,
        durable: &[PathBuf],
    ) -> Result<(PathBuf, String, Option<String>)> {
        create_directory(root, durable)
    }
    pub(in crate::native) fn create_settings_root(
        root: &Path,
        durable: &[PathBuf],
    ) -> Result<Option<String>> {
        create_state_root_with(root, durable, root_privacy::FailurePolicy::Warn)
    }
    pub(in crate::native) fn new_event_file_name() -> Result<String> {
        new_event_file_name()
    }
}
impl RecordReader {
    /// An adapter-private record's optional regular-file read, with its legacy lossy text
    /// policy. Missing files and I/O context remain this reader's policy.
    pub(in crate::native) fn optional_json<T: for<'de> Deserialize<'de>>(
        &self,
    ) -> Result<Option<T>> {
        read_regular_text_if_present(&self.path)?
            .map(|text| {
                serde_json::from_str(&text)
                    .with_context(|| format!("invalid JSON in {}", self.path.display()))
            })
            .transpose()
    }
    pub(in crate::native) fn is_regular_file(&self) -> Result<bool> {
        is_regular_file(&self.path)
    }
}
impl RecordStore {
    pub(in crate::native) fn rename_to(&self, to: &RecordStore) -> Result<()> {
        rename_session_file(&self.path, &to.path)
    }
    pub(in crate::native) fn remove_raw(&self) -> std::io::Result<()> {
        fs::remove_file(&self.path)
    }
    pub(in crate::native) fn remove_directory_all(&self) -> std::io::Result<()> {
        fs::remove_dir_all(&self.path)
    }
    pub(in crate::native) fn set_file_private(file: &File) -> Result<()> {
        set_private_file_permissions(file)
    }
    pub(in crate::native) fn set_directory_private(&self) -> Result<()> {
        set_private_directory_permissions(&self.path)
    }
    #[cfg(windows)]
    pub(in crate::native) fn persist(
        &self,
        temporary: tempfile::NamedTempFile,
    ) -> std::io::Result<File> {
        persist_record(temporary, &self.path)
    }
}

pub(in crate::native) use primitives::{EventListing, EventsDirectory, StatusLock, TurnClaimLock};

impl Store {
    pub(in crate::native) fn claim_terminal_handle(&self) -> Result<std::io::Result<()>> {
        let terminal_path = self.directory.join(TERMINAL_HANDLE_FILE);
        let closing_path = self.directory.join(TERMINAL_CLOSING_FILE);
        fault_point("claiming the terminal handle for close")?;
        let result = fs::rename(&terminal_path, &closing_path);
        if result.is_ok() {
            fault_point("syncing the claimed terminal handle's directory")?;
            sync_parent_directory(&closing_path)?;
        }
        Ok(result)
    }
    pub(in crate::native) fn unpublished_event(&self, name: &str) -> CoreRecordStore {
        self.record(CoreRecord::Events)
            .child(&format!("{UNPUBLISHED_EVENT_PREFIX}{name}"))
    }
    pub(in crate::native) fn sync_set_aside_event_directory(&self) -> Result<()> {
        fault_point("syncing a set-aside completion event's directory")?;
        let events = self.directory.join(EVENTS_DIRECTORY);
        sync_directory(&events)
            .with_context(|| format!("failed to sync state directory {}", events.display()))
    }
    pub(in crate::native) fn sync_committed_event_directory(&self) -> Result<()> {
        fault_point("syncing a committed completion event's directory")?;
        let events = self.directory.join(EVENTS_DIRECTORY);
        sync_directory(&events)
            .with_context(|| format!("failed to sync state directory {}", events.display()))
    }
}

impl RecordStore {
    /// Exclusive, compact evidence with no flush or fsync: used by Claude's timed hooks.
    pub(in crate::native) fn write_json_if_absent<T: Serialize>(&self, value: &T) -> Result<()> {
        let path = &self.path;
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)
            .with_context(|| format!("failed to create {}", path.display()))?;
        set_private_file_permissions(&file)?;
        file.write_all(&serde_json::to_vec(value)?)?;
        Ok(())
    }
    /// Appends the bytes `line` produces. The producer runs after the handle is open, so a
    /// timestamp it samples belongs to the write, not to the attempt to open the record.
    pub(in crate::native) fn append(&self, line: impl FnOnce() -> Vec<u8>) -> Result<()> {
        let mut file = OpenOptions::new().append(true).open(&self.path)?;
        file.write_all(&line())?;
        Ok(())
    }
}

impl RecordReader {
    pub(in crate::native) fn open(&self) -> std::io::Result<File> {
        OpenOptions::new().read(true).open(&self.path)
    }
    // Read by the WezTerm, tmux and Windows paths.
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    pub(in crate::native) fn raw_bytes(&self) -> std::io::Result<Vec<u8>> {
        fs::read(&self.path)
    }
}
impl RecordStore {
    #[cfg(windows)]
    pub(in crate::native) fn create_new(&self) -> std::io::Result<File> {
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&self.path)
    }
}

#[cfg(test)]
mod claim_retirement_tests;
#[cfg(test)]
mod read_policy_tests;
#[cfg(test)]
pub(super) mod tests;

pub(in crate::native) mod owner;
mod state;
pub(in crate::native) use owner::OwnerObservation;
#[cfg(test)]
pub(in crate::native) use owner::observe_owner;
pub(in crate::native) use state::{ResidualSurface, SessionState, SessionStatus, update_status};
pub(in crate::native) mod launch;

impl Store {
    /// Publish an accepted completion before repairing its session's dead owner.
    #[cfg(test)]
    pub(in crate::native) fn converge(&self) -> Result<()> {
        self.converge_until(crate::native::session::close::budget::close_deadline())
    }

    pub(in crate::native) fn converge_until(&self, deadline: std::time::Instant) -> Result<()> {
        // Repair owns recovery and preserves its damage while settling a dead owner.
        // An earlier recovery here both duplicated work and skipped that settlement
        // when a completion record could not be published.
        close::repair_dead_owner_until(
            self,
            deadline.min(crate::native::session::close::budget::close_deadline()),
        )?;
        Ok(())
    }

    /// `converge_until` for an attached result wait: outside a close budget each lifecycle
    /// and status lock is waited for only until `deadline`, and a lock that another holder
    /// keeps until then ends the convergence at that lock without an error and returns
    /// `false`. Repair takes such a lock for no damage, so it settles nothing on that basis.
    pub(in crate::native) fn converge_for_wait(
        &self,
        deadline: std::time::Instant,
    ) -> Result<bool> {
        match waiting_until(deadline, || self.converge_until(deadline)) {
            Ok(()) => Ok(true),
            Err(error) if contended(&error) => Ok(false),
            Err(error) => Err(error),
        }
    }
}
