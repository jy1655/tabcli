//! Removal of closed session records past their retention window.
use super::args::{option_value, set_flag_once, set_once};
use crate::native::session::primitives::unix_ms;
use crate::native::session::{CoreRecord, Reader, SessionState};
use crate::native::{NativeCommand, session};
use anyhow::{Context, Result, bail};
use std::fs;
use std::path::Path;

#[derive(Debug)]
pub(crate) struct PruneRequest {
    closed_before_days: u64,
    explicit: bool,
    json: bool,
}

pub(super) fn parse(args: &[String]) -> Result<NativeCommand> {
    let mut closed_before_days = None;
    let mut explicit = false;
    let mut json = false;
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--closed-before-days" => {
                let value = option_value(args, &mut index, "--closed-before-days")?;
                let days = value
                    .parse::<u64>()
                    .with_context(|| format!("invalid retention days: {value}"))?;
                if days == 0 || days.checked_mul(86_400).is_none() {
                    bail!("--closed-before-days must be a positive supported day count");
                }
                set_once(&mut closed_before_days, days, "--closed-before-days")?;
            }
            "--explicit" => set_flag_once(&mut explicit, "--explicit")?,
            "--json" => set_flag_once(&mut json, "--json")?,
            option => bail!("unknown prune-sessions option: {option}"),
        }
        index += 1;
    }
    let closed_before_days =
        closed_before_days.context("prune-sessions requires --closed-before-days N")?;
    if !explicit {
        bail!("pruning closed session records requires --explicit");
    }
    Ok(NativeCommand::Prune(PruneRequest {
        closed_before_days,
        explicit,
        json,
    }))
}

pub(super) fn run(request: PruneRequest) -> Result<()> {
    if !request.explicit {
        bail!("pruning closed session records requires --explicit");
    }
    let retention_ms = u128::from(request.closed_before_days)
        .checked_mul(86_400_000)
        .context("closed-session retention window is too large")?;
    let now_unix_ms = unix_ms();
    let mut pruned = Pruned::default();
    let outcome = if retention_ms > now_unix_ms {
        Ok(())
    } else {
        prune_into(
            &Reader::state_root()?,
            now_unix_ms - retention_ms,
            &mut pruned,
        )
    };
    pruned.removed.sort();
    // An error that ends the run before anything was removed or failed reports alone, as
    // before; otherwise what was done is reported first.
    if outcome.is_ok() || !pruned.removed.is_empty() || !pruned.failed.is_empty() {
        println!("{}", report(&request, &pruned, outcome.is_ok())?);
    }
    outcome?;
    if !pruned.failed.is_empty() {
        bail!("failed to prune {} closed session(s)", pruned.failed.len());
    }
    Ok(())
}

fn report(request: &PruneRequest, pruned: &Pruned, finished: bool) -> Result<String> {
    if request.json {
        let failed: Vec<_> = pruned
            .failed
            .iter()
            .map(|(id, error)| serde_json::json!({"session": id, "error": format!("{error:#}")}))
            .collect();
        let mut value = serde_json::json!({
            "ok": finished && failed.is_empty(),
            "closed_before_days": request.closed_before_days,
            "pruned": pruned.removed,
        });
        if !failed.is_empty() {
            value["failed"] = failed.into();
        }
        return Ok(serde_json::to_string_pretty(&value)?);
    }
    if finished && pruned.removed.is_empty() && pruned.failed.is_empty() {
        return Ok("no eligible closed TAB sessions".to_owned());
    }
    let mut lines: Vec<String> = pruned
        .removed
        .iter()
        .map(|id| format!("pruned {id}"))
        .collect();
    lines.extend(pruned.failed.iter().map(|(id, error)| {
        format!(
            "failed {id}: {}",
            agent_bridge::terminal_safe_text(&format!("{error:#}"), false)
        )
    }));
    lines.push(format!("pruned {} closed session(s)", pruned.removed.len()));
    Ok(lines.join("\n"))
}

/// What one run removed, and the sessions it could not remove with the reason.
#[derive(Default)]
pub(super) struct Pruned {
    pub(super) removed: Vec<String>,
    pub(super) failed: Vec<(String, anyhow::Error)>,
}

/// The removals of one run without its report. A session that fails is an error here,
/// after the run went on with the others.
#[cfg(test)]
pub(super) fn prune_closed_sessions(root: &Path, cutoff_unix_ms: u128) -> Result<Vec<String>> {
    let mut pruned = Pruned::default();
    prune_into(root, cutoff_unix_ms, &mut pruned)?;
    if let Some((_, error)) = pruned.failed.into_iter().next() {
        return Err(error);
    }
    pruned.removed.sort();
    Ok(pruned.removed)
}

/// Removes the eligible closed sessions under `root` into `pruned`. A session whose owner
/// inspection, recheck or removal fails is recorded in `pruned.failed` and the run goes on;
/// an error of the state root itself ends the run and leaves what was done in `pruned`.
pub(super) fn prune_into(root: &Path, cutoff_unix_ms: u128, pruned: &mut Pruned) -> Result<()> {
    if !root.is_dir() {
        return Ok(());
    }
    let canonical_root = root
        .canonicalize()
        .with_context(|| format!("failed to resolve state directory {}", root.display()))?;
    for entry in session::enumerate::enumerate(root, session::enumerate::CheckOrder::FileTypeFirst)?
    {
        let entry = entry.map_err(session::enumerate::Fault::into_io)?;
        let id = entry.id;
        match prune_one(&canonical_root, &entry.directory, &id, cutoff_unix_ms) {
            Ok(true) => pruned.removed.push(id),
            Ok(false) => (),
            Err(error) => pruned.failed.push((id, error)),
        }
    }
    Ok(())
}

fn prune_one(
    canonical_root: &Path,
    directory: &Path,
    id: &str,
    cutoff_unix_ms: u128,
) -> Result<bool> {
    if !Reader::open_unchecked(directory)
        .record(CoreRecord::Manifest)
        .is_regular_file()?
    {
        return Ok(false);
    }
    let Ok(manifest) = Reader::open_unchecked(directory).manifest() else {
        return Ok(false);
    };
    if manifest.id != id {
        return Ok(false);
    }
    let closed = match Reader::open_unchecked(directory).closed_if_present() {
        Ok(Some(closed)) => closed,
        Ok(None) | Err(_) => return Ok(false),
    };
    let status = match Reader::open_unchecked(directory).status_if_present() {
        Ok(Some(status)) => status,
        Ok(None) | Err(_) => return Ok(false),
    };
    if closed.state != SessionState::Closed
        || status.state != SessionState::Closed
        || closed.updated_unix_ms > cutoff_unix_ms
        || status.updated_unix_ms > cutoff_unix_ms
        || Reader::open_unchecked(directory).has_active_session_capability()
        || Reader::open_unchecked(directory).native_owner_blocks_prune()?
    {
        return Ok(false);
    }
    let canonical_directory = directory
        .canonicalize()
        .with_context(|| format!("failed to resolve session directory {id}"))?;
    if canonical_directory.parent() != Some(canonical_root) {
        return Ok(false);
    }
    let metadata = fs::symlink_metadata(directory)
        .with_context(|| format!("failed to recheck session directory {id}"))?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Ok(false);
    }
    session::RecordStore::at(directory)
        .remove_directory_all()
        .with_context(|| format!("failed to prune closed session {id}"))?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::native::session::enumerate::{TestEntry, with_entries};
    use crate::native::session::test_support::lifecycle::write_test_manifest;
    use crate::native::session::{SessionStatus, Store};
    use std::path::PathBuf;

    fn closed_session(root: &Path, id: &str) -> PathBuf {
        let directory = root.join(id);
        fs::create_dir_all(directory.join("events")).unwrap();
        write_test_manifest(&directory);
        let status = SessionStatus {
            state: SessionState::Closed,
            generation: 2,
            updated_unix_ms: 5,
            exit_code: None,
            error: None,
            residual_surface: None,
        };
        let store = Store::open_unchecked(&directory);
        store.write_closed(&status).unwrap();
        store.write_status(&status).unwrap();
        directory
    }

    /// Keeps a file inside `directory` from being removed while it lives.
    struct Held {
        #[cfg(windows)]
        _file: fs::File,
        #[cfg(unix)]
        events: PathBuf,
    }

    impl Held {
        fn in_session(directory: &Path) -> Self {
            let held = directory.join("events").join("held.json");
            fs::write(&held, b"{}").unwrap();
            #[cfg(windows)]
            {
                use std::os::windows::fs::OpenOptionsExt;
                // Shared for reading only, so the file cannot be deleted while it is open.
                let file = fs::OpenOptions::new()
                    .read(true)
                    .share_mode(windows_sys::Win32::Storage::FileSystem::FILE_SHARE_READ)
                    .open(held)
                    .unwrap();
                Self { _file: file }
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let events = directory.join("events");
                fs::set_permissions(&events, fs::Permissions::from_mode(0o555)).unwrap();
                Self { events }
            }
        }
    }

    #[cfg(unix)]
    impl Drop for Held {
        fn drop(&mut self) {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&self.events, fs::Permissions::from_mode(0o755));
        }
    }

    fn entries(directories: &[&Path]) -> Vec<std::io::Result<TestEntry>> {
        directories
            .iter()
            .map(|directory| {
                Ok(TestEntry {
                    id: directory.file_name().unwrap().to_str().unwrap().into(),
                    directory: directory.to_path_buf(),
                    directory_kind: Ok(true),
                })
            })
            .collect()
    }

    #[test]
    fn a_session_that_cannot_be_removed_leaves_the_later_ones_pruned() {
        let root = tempfile::tempdir().unwrap();
        let held = closed_session(root.path(), "session-held");
        let free = closed_session(root.path(), "session-free");
        let _held = Held::in_session(&held);
        let result = with_entries(entries(&[&held, &free]), || {
            prune_closed_sessions(root.path(), 500)
        });
        assert!(!free.exists());
        let error = format!("{:#}", result.unwrap_err());
        assert!(
            error.starts_with("failed to prune closed session session-held"),
            "{error}"
        );
    }

    #[test]
    fn a_partial_prune_reports_its_removals_and_failures() {
        let root = tempfile::tempdir().unwrap();
        let held = closed_session(root.path(), "session-held");
        let free = closed_session(root.path(), "session-free");
        let _held = Held::in_session(&held);
        let mut pruned = Pruned::default();
        with_entries(entries(&[&held, &free]), || {
            prune_into(root.path(), 500, &mut pruned)
        })
        .unwrap();
        let request = |json: bool| {
            let mut args = vec!["--closed-before-days", "1", "--explicit"];
            if json {
                args.push("--json");
            }
            let args: Vec<String> = args.into_iter().map(str::to_owned).collect();
            let NativeCommand::Prune(request) = parse(&args).unwrap() else {
                panic!("not a prune command")
            };
            request
        };
        let value: serde_json::Value =
            serde_json::from_str(&report(&request(true), &pruned, true).unwrap()).unwrap();
        assert_eq!(value["ok"], false);
        assert_eq!(value["closed_before_days"], 1);
        assert_eq!(value["pruned"], serde_json::json!(["session-free"]));
        assert_eq!(value["failed"].as_array().unwrap().len(), 1);
        assert_eq!(value["failed"][0]["session"], "session-held");
        let error = value["failed"][0]["error"].as_str().unwrap();
        assert!(
            error.starts_with("failed to prune closed session session-held: "),
            "{error}"
        );
        let human = report(&request(false), &pruned, true).unwrap();
        let lines: Vec<_> = human.lines().collect();
        assert_eq!(lines[0], "pruned session-free");
        assert!(
            lines[1]
                .starts_with("failed session-held: failed to prune closed session session-held: ")
        );
        assert_eq!(lines[2], "pruned 1 closed session(s)");
        let clean = Pruned::default();
        let value: serde_json::Value =
            serde_json::from_str(&report(&request(true), &clean, true).unwrap()).unwrap();
        assert_eq!(
            value,
            serde_json::json!({"ok": true, "closed_before_days": 1, "pruned": []})
        );
        assert_eq!(
            report(&request(false), &clean, true).unwrap(),
            "no eligible closed TAB sessions"
        );
    }
}
