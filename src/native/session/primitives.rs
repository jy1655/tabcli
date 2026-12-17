//! Record I/O and durability; lifecycle decisions remain in native.
use super::*;

mod durable;
mod locks;
mod state_root;

// Preserve the existing namespace, including helpers now used only inside a child.
#[cfg(test)]
pub(in crate::native) use durable::with_step_at;
#[cfg(all(test, any(target_os = "macos", target_os = "linux", windows)))]
pub(in crate::native) use durable::with_sync_delay;
#[allow(unused_imports)]
pub(in crate::native) use durable::{
    RemovalFailure, SyncKind, create_private, fault_point, fault_point_keeping_temporary,
    fill_private, persist_record, record_publication_read, record_sync, remove_file_durably,
    remove_file_if_present, rename_session_file, sync_directory, sync_directory_entries, sync_file,
    sync_parent_directory, write_json_atomic, write_private,
};
#[cfg(test)]
pub(in crate::native) use durable::{
    SyncRecord, injected_fault, injected_sync_failure, with_fault_at, with_fault_budget,
    with_publication_read_log, with_sync_failure, with_sync_log,
};
#[cfg(any(unix, windows))]
pub(in crate::native) use durable::{
    set_private_directory_permissions, set_private_file_permissions,
};
#[cfg(test)]
pub(in crate::native) use locks::with_turn_claim_release_hook;
pub(in crate::native) use locks::{
    StatusLock, TurnClaimLock, contended, lock_status, lock_turn_claim, try_lock,
    trying_lifecycle_once, waiting_until,
};
#[allow(unused_imports)]
pub(in crate::native) use state_root::{
    StateRootDurabilityReceipt, create_directory, create_root_directories, create_state_root,
    create_state_root_with, default_state_root, home_directories, same_directory,
    session_directory, session_directory_in, state_root, state_root_durability_receipt_present,
    sync_state_root_ancestry, validate_hook_directory,
};

pub(in crate::native) const STATE_DIR_ENV: &str = "AGENT_BRIDGE_NATIVE_STATE_DIR";
pub(in crate::native) const SESSION_DIR_ENV: &str = "AGENT_BRIDGE_NATIVE_SESSION_DIR";

pub(in crate::native) fn valid_session_id(value: &str) -> bool {
    value.starts_with("session-")
        && value.len() <= 96
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

pub(in crate::native) fn require_valid_session_id(value: &str) -> Result<()> {
    if !valid_session_id(value) {
        bail!("invalid TAB session id: {value:?}");
    }
    Ok(())
}

// macOS repair deliberately retains a surface that may outlive its owner. That
// cleanup obligation must not turn a known process exit into a request timeout.
// This only diagnoses a dead PID: a reused/live PID or an unknown identity is not
// proof of death, and nothing here consumes the surface or the pending claim.
pub(in crate::native) fn unix_ms() -> u128 {
    #[cfg(test)]
    if let Some(now) = super::tests::FIXED_UNIX_MS.get() {
        return now;
    }
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
}

/// The Request source recorded when the caller is not a managed session.
pub(in crate::native) const EXTERNAL_SOURCE: &str = "external";

pub(in crate::native) fn delegation_source() -> String {
    std::env::var("AGENT_BRIDGE_NATIVE_SESSION_ID").unwrap_or_else(|_| EXTERNAL_SOURCE.to_owned())
}

pub(in crate::native) fn is_regular_file(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => Ok(metadata.is_file() && !metadata.file_type().is_symlink()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error).with_context(|| format!("failed to inspect {}", path.display())),
    }
}

/// The raw bytes of a required regular session file; a missing file is
/// `failed to read {path}` with its I/O cause.
pub(in crate::native) fn read_regular_bytes(path: &Path) -> Result<Vec<u8>> {
    read_regular_bytes_if_present(path)?.map_or_else(
        || {
            Err(std::io::Error::from(std::io::ErrorKind::NotFound))
                .with_context(|| format!("failed to read {}", path.display()))
        },
        Ok,
    )
}

pub(in crate::native) fn read_regular_text_if_present(path: &Path) -> Result<Option<String>> {
    Ok(read_regular_bytes_if_present(path)?
        .map(|bytes| String::from_utf8_lossy(&bytes).into_owned()))
}

/// The raw bytes of a regular session file, `None` when it is missing: the core read
/// policy's [`read_regular_record`] without a bound.
pub(in crate::native) fn read_regular_bytes_if_present(path: &Path) -> Result<Option<Vec<u8>>> {
    Ok(read_regular_record(path, None)?.ok())
}

/// The core read policy's one read. The entry at `path` must be a regular file reached
/// without a link at its final component: a link, dangling or not, a directory or any other
/// non-regular entry is refused, never followed. The file is read whole or, with `limit`,
/// within that many bytes. A missing file is `Ok(Err(absence))`, the platform's own report of
/// that absence, for a reader that requires the file. The check and the read are two steps,
/// as in every query that reads this way.
pub(in crate::native) fn read_regular_record(
    path: &Path,
    limit: Option<u64>,
) -> Result<std::result::Result<Vec<u8>, std::io::Error>> {
    use std::io::Read as _;
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Err(error)),
        Err(error) => {
            return Err(error).with_context(|| format!("failed to inspect {}", path.display()));
        }
    };
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        bail!("refusing non-regular session file: {}", path.display());
    }
    #[cfg(test)]
    record_check_test::checked(path);
    let Some(limit) = limit else {
        return fs::read(path)
            .map(Ok)
            .with_context(|| format!("failed to read {}", path.display()));
    };
    let over_limit = |size: u64| {
        anyhow::anyhow!(
            "record is {size} bytes, over the {limit} byte read limit: {}",
            path.display()
        )
    };
    if metadata.len() > limit {
        return Err(over_limit(metadata.len()));
    }
    let file = File::open(path).with_context(|| format!("failed to read {}", path.display()))?;
    let mut bytes = Vec::with_capacity(metadata.len() as usize);
    file.take(limit + 1)
        .read_to_end(&mut bytes)
        .with_context(|| format!("failed to read {}", path.display()))?;
    if bytes.len() as u64 > limit {
        return Err(over_limit(bytes.len() as u64));
    }
    Ok(Ok(bytes))
}

/// A core record's bytes as strict UTF-8 text. Invalid bytes are reported as the text
/// readers report them (`fs::read_to_string`), under `failed to read {path}`.
pub(in crate::native) fn strict_text(path: &Path, bytes: Vec<u8>) -> Result<String> {
    String::from_utf8(bytes).map_err(|_| invalid_record_text(path))
}

pub(super) fn invalid_record_text(path: &Path) -> anyhow::Error {
    anyhow::Error::from(std::io::Error::new(
        std::io::ErrorKind::InvalidData,
        "stream did not contain valid UTF-8",
    ))
    .context(format!("failed to read {}", path.display()))
}
pub(in crate::native) fn read_manifest(directory: &Path) -> Result<SessionManifest> {
    // The manifest decides a session's scope (workspace, provider) for every read-only
    // query, so it is read like every other session record: a link at `manifest.json`
    // would let content outside the state root steer a search or an attach, and is
    // refused rather than followed.
    let path = directory.join(crate::native::session::MANIFEST_FILE);
    let bytes = read_regular_bytes(&path)?;
    let expected_id = directory
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default();
    record::manifest(&bytes, expected_id).map_err(|error| error.in_path(&path))
}

pub(in crate::native) fn read_json<T: for<'de> Deserialize<'de>>(path: &Path) -> Result<T> {
    read_json_with(path, |text| serde_json::from_str(text))
}

pub(in crate::native) fn read_json_with<T>(
    path: &Path,
    shape: impl FnOnce(&str) -> serde_json::Result<T>,
) -> Result<T> {
    let text =
        fs::read_to_string(path).with_context(|| format!("failed to read {}", path.display()))?;
    shape(&text).with_context(|| format!("invalid JSON in {}", path.display()))
}

// Test builds only: a hook that runs on this thread after a regular record passed its file
// check and before it is opened.
#[cfg(test)]
pub(in crate::native) mod record_check_test {
    use std::{cell::RefCell, path::Path};
    type Hook = Box<dyn FnMut(&Path)>;
    thread_local! {
        static HOOK: RefCell<Option<Hook>> = const { RefCell::new(None) };
    }
    pub(super) fn checked(path: &Path) {
        let hook = HOOK.with(|slot| slot.borrow_mut().take());
        if let Some(mut hook) = hook {
            hook(path);
            HOOK.with(|slot| {
                slot.borrow_mut().get_or_insert(hook);
            });
        }
    }
    pub(in crate::native) fn during<T>(
        hook: impl FnMut(&Path) + 'static,
        run: impl FnOnce() -> T,
    ) -> T {
        struct Reset;
        impl Drop for Reset {
            fn drop(&mut self) {
                HOOK.with(|slot| slot.borrow_mut().take());
            }
        }
        let _reset = Reset;
        HOOK.with(|slot| *slot.borrow_mut() = Some(Box::new(hook)));
        run()
    }
}

// Observe the actual I/O boundary, not time spent reaching it. Test callbacks
// may synchronize a worker or advance its thread-local close clock.
#[cfg(test)]
pub(in crate::native) mod close_io_test {
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(in crate::native) enum Point {
        BeforeLock(&'static str),
        BlockingLock,
        WouldBlock(&'static str),
        /// The pause of a deadline-bounded lock wait before its next try.
        LockRetryIn(std::time::Duration),
        #[cfg(windows)]
        RecordReplaceRetry,
    }
    type Hook = Box<dyn FnMut(Point)>;
    thread_local! {
        static HOOK: std::cell::RefCell<Option<Hook>> = const { std::cell::RefCell::new(None) };
    }
    pub(in crate::native::session) fn at(point: Point) {
        HOOK.with(|slot| {
            if let Some(hook) = slot.borrow_mut().as_mut() {
                hook(point);
            }
        });
    }
    pub(in crate::native) fn during<T>(
        hook: impl FnMut(Point) + 'static,
        run: impl FnOnce() -> T,
    ) -> T {
        struct Reset(Option<Hook>);
        impl Drop for Reset {
            fn drop(&mut self) {
                HOOK.with(|slot| *slot.borrow_mut() = self.0.take());
            }
        }
        let _reset = Reset(HOOK.with(|slot| slot.replace(Some(Box::new(hook)))));
        run()
    }
}

/// What stands at a session's `events` path when it is safe to say anything about it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(in crate::native) enum EventsDirectory {
    /// A real directory inside the session directory.
    Present,
    /// Nothing at all: the session holds no event record.
    Missing,
}

/// Inspects a session's `events` path with `symlink_metadata`, so a symlink or Windows
/// junction is rejected rather than followed, as is a non-directory file or an unreadable
/// entry. A missing path is reported, not rejected: readers and lifecycle steps decide
/// what an absent directory means for them.
pub(in crate::native) fn events_directory_state(directory: &Path) -> Result<EventsDirectory> {
    let events = directory.join(crate::native::session::EVENTS_DIRECTORY);
    match fs::symlink_metadata(&events) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            bail!("events directory is a symlink")
        }
        Ok(metadata) if !metadata.is_dir() => bail!("events is not a directory"),
        Ok(_) => Ok(EventsDirectory::Present),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(EventsDirectory::Missing),
        Err(error) => bail!("events directory is unreadable: {error}"),
    }
}

/// A session's `events` must be a real directory inside the session directory before any
/// record under it is opened: the shared event listing turns a missing `events` directory
/// into an empty list, a search must not present that damage as "no results", and a link
/// planted there would carry a publication read outside the state root. Built on
/// [`events_directory_state`], so a link is rejected rather than followed.
pub(in crate::native) fn require_events_directory(directory: &Path) -> Result<()> {
    match events_directory_state(directory)? {
        EventsDirectory::Present => Ok(()),
        EventsDirectory::Missing => bail!("events directory is missing"),
    }
}

#[cfg(test)]
pub(in crate::native) fn write_event(directory: &Path, event: &SessionEvent) -> Result<()> {
    write_json_atomic(
        &directory
            .join(crate::native::session::EVENTS_DIRECTORY)
            .join(new_event_file_name()?),
        event,
    )
}

pub(in crate::native) fn new_event_file_name() -> Result<String> {
    Ok(format!(
        "event-{}-{}.json",
        SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos(),
        std::process::id()
    ))
}

pub(in crate::native) fn valid_event_file_name(name: &str) -> bool {
    name.starts_with("event-")
        && name.ends_with(".json")
        && name.len() <= 128
        && Path::new(name).file_name().and_then(|value| value.to_str()) == Some(name)
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.'))
}

/// What a listing of a session's `events` directory does with the entries it finds.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(in crate::native) enum EventListing {
    /// Every regular file with an event name; any other entry is passed over.
    Regular,
    /// The whole listing or no answer: past `limit` entries, each counted whatever its
    /// name, the listing gives none, and an entry with an event name that is not a regular
    /// file is an error. For a reader that must not pass over history it cannot read.
    Complete { limit: usize },
}

/// The one listing of a session's `events` directory: its event file names, sorted.
/// `events` must be a real directory of the session, checked as [`events_directory_state`]
/// does, so a link (or a Windows junction), a non-directory or an unreadable path is an
/// error rather than followed or listed as empty; a missing directory lists nothing.
/// `Ok(None)` is an [`EventListing::Complete`] listing past its limit.
pub(super) fn event_names(directory: &Path, listing: EventListing) -> Result<Option<Vec<String>>> {
    let mut names = Vec::new();
    if events_directory_state(directory)? == EventsDirectory::Missing {
        return Ok(Some(names));
    }
    let events = directory.join(crate::native::session::EVENTS_DIRECTORY);
    for (seen, entry) in fs::read_dir(events)?.enumerate() {
        if let EventListing::Complete { limit } = listing
            && seen >= limit
        {
            return Ok(None);
        }
        let entry = entry?;
        match listing {
            EventListing::Regular => {
                if entry.file_type()?.is_file()
                    && let Some(name) = entry.file_name().to_str()
                    && valid_event_file_name(name)
                {
                    names.push(name.to_owned());
                }
            }
            EventListing::Complete { .. } => {
                if let Some(name) = entry.file_name().to_str()
                    && valid_event_file_name(name)
                {
                    if !entry.file_type()?.is_file() {
                        bail!(
                            "refusing non-regular session file: {}",
                            entry.path().display()
                        );
                    }
                    names.push(name.to_owned());
                }
            }
        }
    }
    names.sort();
    Ok(Some(names))
}

/// The paths of a session's regular event files: [`event_names`] with
/// [`EventListing::Regular`], which has no entry bound and so always answers.
pub(in crate::native) fn event_paths(directory: &Path) -> Result<Vec<PathBuf>> {
    let events = directory.join(crate::native::session::EVENTS_DIRECTORY);
    Ok(event_names(directory, EventListing::Regular)?
        .unwrap_or_default()
        .into_iter()
        .map(|name| events.join(name))
        .collect())
}
