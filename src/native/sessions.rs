//! The `sessions` listing over a state root.
use super::args::{
    resolve_explicit_workspace, set_flag_once, set_once, text_option_value, unicode_option_value,
    workspace_option_value,
};
use crate::native::clock::SystemClock;
use crate::native::reopen::read_resumed_from;
use crate::native::session::{Reader, Store};
use crate::native::{NativeCommand, session, terminal};
use agent_bridge::{FirstPartyCli, terminal_safe_text};
use anyhow::{Result, bail};
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::str::FromStr;

#[derive(Debug)]
pub(crate) struct SessionsRequest {
    pub(crate) json: bool,
    workspace: Option<PathBuf>,
    provider: Option<FirstPartyCli>,
    state: Option<String>,
    sort_updated: bool,
}

pub(super) fn parse(args: &[impl AsRef<OsStr>]) -> Result<NativeCommand> {
    let mut json = false;
    let mut workspace = None;
    let mut provider = None;
    let mut state = None;
    let mut sort = None;
    let mut index = 0;
    while index < args.len() {
        match args[index].as_ref().to_string_lossy().as_ref() {
            "--json" => set_flag_once(&mut json, "--json")?,
            "--workspace" => set_once(
                &mut workspace,
                workspace_option_value(args, &mut index)?,
                "--workspace",
            )?,
            "--provider" => set_once(
                &mut provider,
                FirstPartyCli::from_str(&text_option_value(args, &mut index, "--provider")?)
                    .map_err(anyhow::Error::msg)?,
                "--provider",
            )?,
            "--state" => set_once(
                &mut state,
                unicode_option_value(args, &mut index, "--state")?,
                "--state",
            )?,
            "--sort" => {
                let value = text_option_value(args, &mut index, "--sort")?;
                if !matches!(value.as_ref(), "id" | "updated") {
                    bail!("--sort must be id or updated")
                }
                set_once(&mut sort, value.into_owned(), "--sort")?;
            }
            option => bail!("unknown sessions option: {option}"),
        }
        index += 1;
    }
    let workspace = workspace.map(resolve_explicit_workspace).transpose()?;
    Ok(NativeCommand::Sessions(SessionsRequest {
        json,
        workspace,
        provider,
        state,
        sort_updated: sort.as_deref() == Some("updated"),
    }))
}

pub(super) fn run(request: SessionsRequest) -> Result<()> {
    let sessions = sessions_in(&Reader::state_root()?, &request)?;
    if request.json {
        println!("{}", serde_json::to_string_pretty(&sessions)?);
    } else if sessions.is_empty() {
        println!("no native TAB sessions");
    } else {
        for session in sessions {
            println!(
                "{}\t{}\t{}\t{}\tterminal={}\tyolo={}\t{} result(s)",
                session["id"].as_str().unwrap_or("?"),
                terminal_safe_text(session["state"].as_str().unwrap_or("unknown"), false),
                terminal_safe_text(session["provider"].as_str().unwrap_or("?"), false),
                terminal_safe_text(session["workspace"].as_str().unwrap_or("?"), false),
                session["terminal"].as_str().unwrap_or("unknown"),
                session["yolo"].as_bool().unwrap_or(false),
                session["results"].as_u64().unwrap_or(0),
            );
        }
    }
    Ok(())
}

/// The `sessions` listing over one state root. Listing is also a lifecycle-lock holder: it
/// converges interrupted completions and closes and repairs dead owners before it reads,
/// without waiting for a lifecycle lock another process holds.
pub(super) fn sessions_in(
    root: &Path,
    request: &SessionsRequest,
) -> Result<Vec<serde_json::Value>> {
    sessions_query(root, request, true)
}

// Ownership discovery must not recover, repair, or otherwise change shared records.
pub(super) fn sessions_in_read_only(
    root: &Path,
    request: &SessionsRequest,
) -> Result<Vec<serde_json::Value>> {
    sessions_query(root, request, false)
}

fn sessions_query(
    root: &Path,
    request: &SessionsRequest,
    repair: bool,
) -> Result<Vec<serde_json::Value>> {
    let mut sessions = Vec::new();
    let mut clock = SystemClock;
    let mut origin_environment = session::origin::OriginEnvironment::production(&mut clock);
    if root.is_dir() {
        for entry in
            session::enumerate::enumerate(root, session::enumerate::CheckOrder::FileTypeFirst)?
        {
            let entry = entry.map_err(session::enumerate::Fault::into_io)?;
            let directory = entry.directory;
            let Ok(manifest) = Reader::open_unchecked(&directory).manifest() else {
                continue;
            };
            if !(session::enumerate::Scope {
                workspace: request.workspace.as_ref(),
                provider: request.provider,
            })
            .admits(&manifest)
            {
                continue;
            }
            // Repair runs completion recovery first itself, unconditionally and under the
            // same lifecycle lock, so a listing publishes every finished turn before it
            // decides on the owner without a separate recovery pass. A settled close leaves
            // Repair nothing to do, and a lifecycle lock another process holds leaves the
            // session to that holder: the row is read from the records as they are.
            let store = Store::open_unchecked(&directory);
            if repair && !session::close::close_settled(&store) {
                let _ = session::primitives::without_lifecycle_wait(|| {
                    session::close::repair_dead_owner(&store)
                });
            }
            let status = Reader::open_unchecked(&directory).status().ok();
            let state = status
                .as_ref()
                .map(|value| value.state.as_str())
                .unwrap_or("unknown");
            if request.state.as_ref().is_some_and(|filter| filter != state) {
                continue;
            }
            let terminal = Reader::open_unchecked(&directory).terminal().ok();
            // Observation only, whether or not this listing repaired above.
            let mut reference_budget =
                session::origin::ReadBudget::for_query(None, origin_environment.clock);
            let reference = session::origin::read_reference(
                &Reader::open_unchecked(&directory),
                &mut reference_budget,
                origin_environment.clock,
            );
            let mut origin_budget =
                session::origin::ReadBudget::for_query(None, origin_environment.clock);
            let origin = session::origin::observe(
                root,
                reference,
                &mut origin_budget,
                &mut origin_environment,
            );
            let mut value = serde_json::json!({
                "id": manifest.id,
                "provider": manifest.provider,
                "workspace": manifest.workspace,
                "title": manifest.title,
                "yolo": manifest.yolo,
                "state": status.as_ref().map(|value| value.state.as_str()).unwrap_or("unknown"),
                "terminal": terminal.as_ref().map(|value| value.kind.as_str()),
                "terminal_session_id": terminal.as_ref().map(|value| value.id.as_str()),
                "terminal_tab_id": terminal.as_ref().and_then(|value| value.tab_id.as_deref()),
                "terminal_window_id": terminal.as_ref().and_then(|value| value.window_id.as_deref()),
                "iterm_session_id": terminal.as_ref()
                    .filter(|value| value.kind == terminal::TerminalKind::Iterm2)
                    .map(|value| value.id.as_str()),
                "created_unix_ms": manifest.created_unix_ms,
                "updated_unix_ms": status.as_ref().map(|value| value.updated_unix_ms),
                "error": status.as_ref().and_then(|value| value.error.as_deref()),
                "model": manifest.model,
                "effort": manifest.effort,
                "resumed_from": read_resumed_from(&directory).ok().flatten(),
                "results": Reader::open_unchecked(&directory).published_result_count().unwrap_or(0),
            });
            origin.add_fields(&mut value);
            sessions.push(value);
        }
    }
    sessions.sort_by(|left, right| {
        let by_id = left["id"].as_str().cmp(&right["id"].as_str());
        if request.sort_updated {
            right["updated_unix_ms"]
                .as_u64()
                .cmp(&left["updated_unix_ms"].as_u64())
                .then(by_id)
        } else {
            by_id
        }
    });
    Ok(sessions)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::native::session::primitives::close_io_test::{self, Point};
    use crate::native::session::test_support::lifecycle::write_test_manifest;
    use crate::native::session::{CoreRecord, SessionState, SessionStatus};
    use std::cell::{Cell, RefCell};
    use std::fs::{self, File};
    use std::rc::Rc;

    const LIFECYCLE: Point = Point::BeforeLock("turn claim lifecycle");

    fn listing() -> SessionsRequest {
        let NativeCommand::Sessions(request) =
            crate::native::parse_args(["sessions", "--json"]).unwrap()
        else {
            panic!("not a sessions command")
        };
        request
    }

    fn status(state: SessionState, error: Option<&str>) -> SessionStatus {
        SessionStatus {
            state,
            generation: 2,
            updated_unix_ms: 5,
            exit_code: None,
            error: error.map(str::to_owned),
            residual_surface: None,
        }
    }

    /// A session whose close finished: the tombstone and the status agree and nothing is
    /// left to settle. Written as an older version leaves it, without a lock file.
    fn settled_close(root: &Path, id: &str) -> Store {
        let directory = root.join(id);
        fs::create_dir_all(directory.join("events")).unwrap();
        write_test_manifest(&directory);
        let store = Store::open_unchecked(&directory);
        store
            .write_closed(&status(SessionState::Closed, Some("closed")))
            .unwrap();
        store
            .write_status(&status(SessionState::Closed, Some("closed")))
            .unwrap();
        store
    }

    fn entries(directory: &Path) -> Vec<String> {
        let mut names: Vec<_> = fs::read_dir(directory)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    /// The rows and the number of lifecycle lock attempts of one listing.
    fn listed_with_lock_count(root: &Path) -> (Vec<serde_json::Value>, usize) {
        let attempts = Rc::new(Cell::new(0));
        let counted = Rc::clone(&attempts);
        let rows = close_io_test::during(
            move |point| {
                if point == LIFECYCLE {
                    counted.set(counted.get() + 1);
                }
            },
            || sessions_in(root, &listing()).unwrap(),
        );
        (rows, attempts.get())
    }

    #[test]
    fn listing_a_settled_close_takes_no_lock_and_writes_nothing() {
        let root = tempfile::tempdir().unwrap();
        let store = settled_close(root.path(), "session-settled");
        let before = entries(store.directory());
        let bytes = |record| store.record(record).bytes().unwrap();
        let (status_before, closed_before) = (bytes(CoreRecord::Status), bytes(CoreRecord::Closed));
        let (rows, attempts) = listed_with_lock_count(root.path());
        assert_eq!(attempts, 0);
        assert_eq!(entries(store.directory()), before);
        assert_eq!(bytes(CoreRecord::Status), status_before);
        assert_eq!(bytes(CoreRecord::Closed), closed_before);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["state"], "closed");
    }

    #[test]
    fn listing_repairs_a_close_that_is_not_settled() {
        let mismatched = |store: &Store| {
            store
                .write_status(&status(SessionState::Closed, Some("other")))
                .unwrap()
        };
        let leftover =
            |record| move |store: &Store| fs::write(store.record(record).path(), b"{}").unwrap();
        type Damage = Box<dyn Fn(&Store)>;
        let cases: Vec<(&str, Damage)> = vec![
            (
                "no tombstone",
                Box::new(|store: &Store| {
                    fs::remove_file(store.record(CoreRecord::Closed).path()).unwrap()
                }),
            ),
            (
                "tombstone not closed",
                Box::new(|store: &Store| {
                    let working = status(SessionState::Working, Some("closed"));
                    store.write_closed(&working).unwrap();
                    store.write_status(&working).unwrap();
                }),
            ),
            ("status differs", Box::new(mismatched)),
            (
                "status unreadable",
                Box::new(|store: &Store| {
                    fs::write(store.record(CoreRecord::Status).path(), b"{").unwrap()
                }),
            ),
            (
                "completion journal",
                Box::new(leftover(CoreRecord::Completion)),
            ),
            ("turn claim", Box::new(leftover(CoreRecord::TurnClaim))),
            (
                "legacy pending",
                Box::new(leftover(CoreRecord::LegacyResumePending)),
            ),
            (
                "legacy running",
                Box::new(leftover(CoreRecord::LegacyResumeRunning)),
            ),
        ];
        for (case, damage) in cases {
            let root = tempfile::tempdir().unwrap();
            damage(&settled_close(root.path(), "session-unsettled"));
            let (_, attempts) = listed_with_lock_count(root.path());
            assert!(attempts > 0, "{case}");
        }
    }

    #[test]
    fn listing_does_not_wait_for_a_lifecycle_lock_another_holder_has() {
        let root = tempfile::tempdir().unwrap();
        let directory = root.path().join("session-busy");
        fs::create_dir_all(directory.join("events")).unwrap();
        write_test_manifest(&directory);
        let store = Store::open_unchecked(&directory);
        store
            .write_status(&status(SessionState::Working, None))
            .unwrap();
        let held = File::create(directory.join("turn.claim.lock")).unwrap();
        held.lock().unwrap();
        let status_before = store.record(CoreRecord::Status).bytes().unwrap();
        let rows = close_io_test::during(
            |point| assert_ne!(point, Point::BlockingLock, "the listing waits for the lock"),
            || sessions_in(root.path(), &listing()).unwrap(),
        );
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["state"], "working");
        assert_eq!(
            store.record(CoreRecord::Status).bytes().unwrap(),
            status_before
        );
        drop(held);
    }

    // A listing that finds the recovery lock held stops Repair there: it does not go on to
    // close a dead owner's session whose completion the holder may still publish.
    #[test]
    fn a_busy_recovery_lock_ends_repair_before_the_owner_is_judged() {
        use crate::native::process_identity::{Gone, ProcessObservation};
        use crate::native::session::owner::{ControlAttestation, OwnerAttestation};
        use crate::native::terminal::ownership::NativeSessionOwner;
        let root = tempfile::tempdir().unwrap();
        let directory = root.path().join("session-dead");
        fs::create_dir_all(directory.join("events")).unwrap();
        write_test_manifest(&directory);
        let store = Store::open_unchecked(&directory);
        store
            .write_status(&status(SessionState::Working, None))
            .unwrap();
        store
            .write_owner(&NativeSessionOwner {
                pid: 4242,
                ..Default::default()
            })
            .unwrap();
        // The holder has the lock during recovery and releases it before the next attempt.
        let holder: Rc<RefCell<Option<File>>> = Rc::default();
        let attempts = Rc::new(Cell::new(0));
        let (hook_holder, hook_attempts, lock_path) = (
            Rc::clone(&holder),
            Rc::clone(&attempts),
            directory.join("turn.claim.lock"),
        );
        let judged = Cell::new(false);
        let result = close_io_test::during(
            move |point| {
                assert_ne!(point, Point::BlockingLock, "Repair waits for the lock");
                if point != LIFECYCLE {
                    return;
                }
                hook_attempts.set(hook_attempts.get() + 1);
                let mut slot = hook_holder.borrow_mut();
                match slot.take() {
                    Some(file) => drop(file),
                    None if hook_attempts.get() == 1 => {
                        let file = File::open(&lock_path).unwrap();
                        file.lock().unwrap();
                        *slot = Some(file);
                    }
                    None => (),
                }
            },
            || {
                session::primitives::without_lifecycle_wait(|| {
                    session::close::repair_dead_owner_attested_with(&store, |_| {
                        judged.set(true);
                        OwnerAttestation {
                            process: ProcessObservation::Gone(Gone::Exited),
                            control: ControlAttestation::NotRecorded,
                            pid_alive: Some(false),
                        }
                    })
                })
            },
        );
        assert!(
            result
                .unwrap_err()
                .is::<session::primitives::LifecycleBusy>()
        );
        assert!(!judged.get());
        assert!(store.closed_if_present().unwrap().is_none());
        assert_eq!(attempts.get(), 1);
        drop(holder);
    }
}
