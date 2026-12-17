//! Removal of closed session records past their retention window.
use super::args::{option_value, set_flag_once, set_once};
use crate::native::session::primitives::{unix_ms, valid_session_id};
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

/// Removes the eligible closed sessions under `root` into `pruned`. A per-session error is
/// recorded in `pruned.failed` and the run continues. A state-root error ends the run and
/// leaves prior results in `pruned`.
pub(super) fn prune_into(root: &Path, cutoff_unix_ms: u128, pruned: &mut Pruned) -> Result<()> {
    match fs::metadata(root) {
        Ok(metadata) if metadata.is_dir() => (),
        Ok(_) => return Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => {
            return Err(error)
                .with_context(|| format!("failed to inspect state directory {}", root.display()));
        }
    }
    let canonical_root = root
        .canonicalize()
        .with_context(|| format!("failed to resolve state directory {}", root.display()))?;
    for entry in session::enumerate::enumerate(root, session::enumerate::CheckOrder::FileTypeFirst)?
    {
        let entry = match entry {
            Ok(entry) => entry,
            Err(session::enumerate::Fault::FileType { id, error }) if valid_session_id(&id) => {
                let error = anyhow::Error::new(error).context(format!(
                    "failed to read the file type of session entry {id}"
                ));
                pruned.failed.push((id, error));
                continue;
            }
            Err(fault) => return Err(fault.into_io().into()),
        };
        let id = entry.id;
        match prune_one(&canonical_root, &entry.directory, &id, cutoff_unix_ms) {
            Ok(true) => pruned.removed.push(id),
            Ok(false) => (),
            Err(error) => pruned.failed.push((id, error)),
        }
    }
    Ok(())
}

#[cfg(test)]
thread_local! {
    /// The id of a session whose removal fails with an injected error.
    static FAILING_REMOVAL: std::cell::RefCell<Option<String>> =
        const { std::cell::RefCell::new(None) };
}

fn remove_session_directory(directory: &Path, id: &str) -> std::io::Result<()> {
    #[cfg(test)]
    if FAILING_REMOVAL.with(|slot| slot.borrow().as_deref() == Some(id)) {
        return Err(std::io::Error::other("injected removal failure"));
    }
    #[cfg(not(test))]
    let _ = id;
    session::RecordStore::at(directory).remove_directory_all()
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
    remove_session_directory(directory, id)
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

    /// Runs `run` with the removal of session `id` failing.
    fn failing_removal<T>(id: &str, run: impl FnOnce() -> T) -> T {
        struct Reset;
        impl Drop for Reset {
            fn drop(&mut self) {
                FAILING_REMOVAL.with(|slot| slot.borrow_mut().take());
            }
        }
        FAILING_REMOVAL.with(|slot| *slot.borrow_mut() = Some(id.to_owned()));
        let _reset = Reset;
        run()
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

    const PARTIAL_PRUNE_CHILD: &str = "AGENT_BRIDGE_PARTIAL_PRUNE_TEST";
    const PARTIAL_PRUNE_SENTINEL: &str = "partial-prune-test-root";

    /// Runs the partial-prune test as a child whose role names `marker` as its root, with
    /// `state` as the state root override.
    fn partial_prune_child(marker: &Path, state: &Path) -> std::process::Output {
        std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "native::prune::tests::the_command_reports_a_partial_prune_before_it_fails",
                "--nocapture",
                "--test-threads=1",
            ])
            .env(PARTIAL_PRUNE_CHILD, marker)
            .env(crate::native::session::primitives::STATE_DIR_ENV, state)
            .output()
            .unwrap()
    }

    // The command boundary: what `prune-sessions --json` prints and returns when one
    // session cannot be removed and another can. The enumeration order is the file
    // system's; the tests below pin the failing session first.
    #[test]
    fn the_command_reports_a_partial_prune_before_it_fails() {
        if let Some(marker) = std::env::var_os(PARTIAL_PRUNE_CHILD) {
            // The child prunes only the temporary root its parent made: the role names it,
            // the state root override is that path, and the parent's sentinel is in it.
            let marker = PathBuf::from(marker);
            assert!(marker.is_absolute(), "the child role names no root");
            assert_eq!(
                std::env::var_os(crate::native::session::primitives::STATE_DIR_ENV).as_deref(),
                Some(marker.as_os_str()),
                "the state root override is not the child's root"
            );
            assert!(
                marker.join(PARTIAL_PRUNE_SENTINEL).is_file(),
                "the child's root has no sentinel"
            );
            println!("PRUNE_BEGIN");
            let outcome = failing_removal("session-held", || {
                crate::native::run(
                    crate::native::parse_args([
                        "prune-sessions",
                        "--closed-before-days",
                        "1",
                        "--explicit",
                        "--json",
                    ])
                    .unwrap(),
                )
            });
            println!("PRUNE_END");
            match outcome {
                Ok(()) => println!("OUTCOME ok"),
                Err(error) => println!("OUTCOME error: {error:#}"),
            }
            return;
        }
        let root = tempfile::tempdir().unwrap();
        let held = closed_session(root.path(), "session-held");
        let free = closed_session(root.path(), "session-free");
        fs::write(root.path().join(PARTIAL_PRUNE_SENTINEL), b"").unwrap();
        let output = partial_prune_child(root.path(), root.path());
        assert!(output.status.success(), "{output:?}");
        let text = String::from_utf8(output.stdout).unwrap();
        let printed = text
            .split("PRUNE_BEGIN\n")
            .nth(1)
            .unwrap()
            .split("PRUNE_END\n")
            .collect::<Vec<_>>();
        let value: serde_json::Value =
            serde_json::from_str(printed[0]).unwrap_or_else(|error| panic!("{error}: {text:?}"));
        assert_eq!(
            value,
            serde_json::json!({
                "ok": false,
                "closed_before_days": 1,
                "pruned": ["session-free"],
                "failed": [{
                    "session": "session-held",
                    "error": "failed to prune closed session session-held: injected removal failure",
                }],
            })
        );
        assert!(
            printed[1].starts_with("OUTCOME error: failed to prune 1 closed session(s)\n"),
            "{text:?}"
        );
        assert!(!free.exists());
        assert!(held.exists());
    }

    #[test]
    fn a_partial_prune_child_refuses_a_root_its_parent_did_not_mark() {
        let marked = tempfile::tempdir().unwrap();
        fs::write(marked.path().join(PARTIAL_PRUNE_SENTINEL), b"").unwrap();
        let other = tempfile::tempdir().unwrap();
        let eligible = closed_session(other.path(), "session-free");
        // Another root as the override, then a root without the sentinel.
        for marker in [marked.path(), other.path()] {
            let output = partial_prune_child(marker, other.path());
            assert!(!output.status.success(), "{output:?}");
            let text = String::from_utf8(output.stdout).unwrap();
            assert!(!text.contains("PRUNE_BEGIN"), "{text:?}");
            assert!(eligible.exists());
        }
    }

    #[test]
    fn a_session_that_cannot_be_removed_leaves_the_later_ones_pruned() {
        let root = tempfile::tempdir().unwrap();
        let held = closed_session(root.path(), "session-held");
        let free = closed_session(root.path(), "session-free");
        let result = failing_removal("session-held", || {
            with_entries(entries(&[&held, &free]), || {
                prune_closed_sessions(root.path(), 500)
            })
        });
        assert!(!free.exists());
        let error = format!("{:#}", result.unwrap_err());
        assert_eq!(
            error,
            "failed to prune closed session session-held: injected removal failure"
        );
    }

    #[test]
    fn a_session_whose_entry_type_cannot_be_read_is_reported_and_the_run_goes_on() {
        let root = tempfile::tempdir().unwrap();
        let unread = root.path().join("session-unread");
        let free = closed_session(root.path(), "session-free");
        let mut faults = vec![Ok(TestEntry {
            id: "session-unread".into(),
            directory: unread,
            directory_kind: Err(std::io::Error::other("kind fault")),
        })];
        faults.extend(entries(&[&free]));
        let mut pruned = Pruned::default();
        with_entries(faults, || prune_into(root.path(), 500, &mut pruned)).unwrap();
        assert_eq!(pruned.removed, ["session-free"]);
        assert_eq!(pruned.failed.len(), 1);
        assert_eq!(pruned.failed[0].0, "session-unread");
        assert_eq!(
            format!("{:#}", pruned.failed[0].1),
            "failed to read the file type of session entry session-unread: kind fault"
        );
        assert!(!free.exists());
    }

    #[cfg(unix)]
    #[test]
    fn a_state_root_that_cannot_be_inspected_is_an_error_and_an_absent_one_is_empty() {
        use std::os::unix::fs::PermissionsExt;
        let parent = tempfile::tempdir().unwrap();
        let absent = parent.path().join("absent");
        assert!(prune_closed_sessions(&absent, 500).unwrap().is_empty());
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        let locked = parent.path().join("locked");
        fs::create_dir(&locked).unwrap();
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
        let result = prune_closed_sessions(&locked.join("state"), 500);
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o700)).unwrap();
        let error = format!("{:#}", result.unwrap_err());
        assert!(
            error.starts_with("failed to inspect state directory "),
            "{error}"
        );
    }

    #[test]
    fn a_partial_prune_reports_its_removals_and_failures() {
        let root = tempfile::tempdir().unwrap();
        let held = closed_session(root.path(), "session-held");
        let free = closed_session(root.path(), "session-free");
        let mut pruned = Pruned::default();
        failing_removal("session-held", || {
            with_entries(entries(&[&held, &free]), || {
                prune_into(root.path(), 500, &mut pruned)
            })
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
        let human = report(&request(false), &pruned, true).unwrap();
        assert_eq!(
            human,
            "pruned session-free\nfailed session-held: failed to prune closed session session-held: injected removal failure\npruned 1 closed session(s)"
        );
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
