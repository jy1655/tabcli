use super::super::HerdrSurface;
use super::*;
use crate::native::{
    clock::FakeClock,
    session::{CoreRecord, SessionState, update_status},
};
use std::fs;
use std::time::{Duration, Instant};
#[cfg(unix)]
use std::{cell::Cell, os::unix::fs::PermissionsExt};

const HOST_BIRTH: HerdrHostBirth = HerdrHostBirth::Macos {
    host_start_seconds: 1,
    host_start_microseconds: 0,
};

fn refusal_log(store: &Store) -> String {
    fs::read_to_string(store.directory().join(launch::LOG)).unwrap()
}

fn bound_fixture(
    kind: TerminalKind,
) -> (
    launch::test_support::FixedWall,
    tempfile::TempDir,
    Store,
    TerminalSession,
) {
    let (wall, root, store, _) = launch::test_support::fixed_pending_launch(
        "session-host-",
        &std::env::temp_dir(),
        Duration::from_secs(30),
    );
    let id = store.directory().file_name().unwrap().to_str().unwrap();
    let mut surface = TerminalSession::new(kind, "t7".into());
    if kind == TerminalKind::Herdr {
        surface = surface.with_herdr_core(
            HerdrSurface {
                socket: "test-endpoint".into(),
                core_id: "test-core".into(),
                created_ms: 1,
                host_pid: std::process::id(),
                birth: HOST_BIRTH,
            },
            "test-launch",
        );
    }
    surface.managed_session_id = Some(id.into());
    #[cfg(windows)]
    crate::native::session::primitives::set_private_directory_permissions(store.directory())
        .unwrap();
    store
        .record(CoreRecord::Terminal)
        .write_json(&surface)
        .unwrap();
    (wall, root, store, surface)
}

#[test]
fn a_reused_herdr_host_pid_cannot_record_a_failure() {
    for birth in [
        Some(HerdrHostBirth::Macos {
            host_start_seconds: 2,
            host_start_microseconds: 0,
        }),
        None,
    ] {
        let (_wall, _root, store, surface) = bound_fixture(TerminalKind::Herdr);
        let error = run_handoff_with(
            store.directory(),
            TerminalKind::Herdr,
            &mut FakeClock::new(Instant::now()),
            |bound| {
                assert_eq!(bound, &surface);
                assert_eq!(bound.herdr_core().unwrap().host_pid, std::process::id());
                Ok(())
            },
            || bail!("fixture could not flush startup input"),
            || -> Result<()> { panic!("failed input flush allowed handoff") },
            || birth,
        )
        .unwrap_err();
        assert_eq!(error.to_string(), "fixture could not flush startup input");
        assert!(
            refusal_log(&store)
                .contains("herdr_host_refused: fixture could not flush startup input")
        );
        assert!(
            store
                .record(CoreRecord::LaunchHost)
                .bytes()
                .unwrap()
                .is_none()
        );
    }
}

#[cfg(any(target_os = "linux", windows))]
fn check_refused_directory(initial_log: Option<&[u8]>) {
    let root = tempfile::tempdir().unwrap();
    #[cfg(target_os = "linux")]
    let kinds = [TerminalKind::Herdr, TerminalKind::Tmux];
    #[cfg(windows)]
    let kinds = [TerminalKind::Herdr];
    for kind in kinds {
        let directory = root.path().join(format!("session-{}", kind.as_str()));
        fs::create_dir(&directory).unwrap();
        let log = directory.join(launch::LOG);
        if let Some(bytes) = initial_log {
            crate::native::session::primitives::write_private(&log, bytes).unwrap();
        }
        #[cfg(target_os = "linux")]
        fs::set_permissions(&directory, fs::Permissions::from_mode(0o770)).unwrap();
        #[cfg(windows)]
        {
            crate::native::session::primitives::set_private_directory_permissions(&directory)
                .unwrap();
            super::windows_tests::icacls(&directory, "*S-1-1-0:(W)");
        }
        use super::super::host;
        let command = host::parse(
            kind.registration().host_command,
            &[
                directory.to_str().unwrap().to_owned(),
                host::LAUNCH_COMMAND_FLAG.to_owned(),
                "must not run".to_owned(),
            ],
        )
        .unwrap();
        let error = host::run(command).unwrap_err();
        assert_eq!(
            error.to_string(),
            format!(
                "{} launch directory is not private to the current user",
                kind.display_name()
            )
        );
        assert_eq!(
            fs::read_dir(&directory).unwrap().count(),
            usize::from(initial_log.is_some())
        );
        if let Some(bytes) = initial_log {
            assert_eq!(fs::read(&log).unwrap(), bytes);
        }
    }
}

#[cfg(any(target_os = "linux", windows))]
#[test]
fn refused_directory_keeps_its_existing_log() {
    check_refused_directory(Some(b"existing log\n"));
}

#[cfg(any(target_os = "linux", windows))]
#[test]
fn refused_directory_stays_empty() {
    check_refused_directory(None);
}

#[test]
fn a_bound_herdr_input_failure_settles_while_the_launch_is_still_pending() {
    let (_wall, _root, store, surface) = bound_fixture(TerminalKind::Herdr);
    let error = run_handoff_with(
        store.directory(),
        TerminalKind::Herdr,
        &mut FakeClock::new(Instant::now()),
        |bound| {
            assert_eq!(bound, &surface);
            Ok(())
        },
        || bail!("fixture could not flush startup input"),
        || -> Result<()> { panic!("failed input flush allowed handoff") },
        || {
            assert!(
                refusal_log(&store)
                    .contains("herdr_host_refused: fixture could not flush startup input")
            );
            assert!(
                store
                    .record(CoreRecord::LaunchHost)
                    .bytes()
                    .unwrap()
                    .is_none()
            );
            Some(HOST_BIRTH)
        },
    )
    .unwrap_err();
    assert_eq!(error.to_string(), "fixture could not flush startup input");

    // No provider owner and no deadline expiry. A finished Herdr terminal remains present.
    assert!(launch::repair(&store).unwrap());
    let status = store.status().unwrap();
    assert_eq!(status.state, SessionState::Failed);
    assert!(status.error.unwrap().contains("input_flush_failed"));
}

#[test]
fn a_late_herdr_handoff_failure_cannot_retire_a_changed_launch() {
    use launch::test_support::{Change, apply};
    for change in [
        "none",
        "close",
        "claim",
        "spawning",
        "binding",
        "already recorded",
    ] {
        let (wall, _root, store, surface) = bound_fixture(TerminalKind::Herdr);
        let receipt = launch::read(&store).unwrap().unwrap();
        let fail = || {
            run_handoff_with(
                store.directory(),
                TerminalKind::Herdr,
                &mut FakeClock::new(Instant::now()),
                |_| Ok(()),
                || Ok(()),
                || -> Result<()> {
                    match change {
                        "close" => apply(&store, &[Change::Tombstone]),
                        "claim" => apply(&store, &[Change::ClaimOther]),
                        "spawning" => apply(&store, &[Change::ReceiptSpawning]),
                        "binding" => {
                            let mut changed = surface.clone();
                            changed.id = "t8".into();
                            store.record(CoreRecord::Terminal).write_json(&changed)?;
                        }
                        _ => {}
                    }
                    bail!("fixture could not start shell")
                },
                || Some(HOST_BIRTH),
            )
            .unwrap_err()
        };
        let record = store.record(CoreRecord::LaunchHost);
        if change == "already recorded" {
            // Any existing stage or failure is authoritative for its own host.
            launch::host::initialize(&store, &receipt.claim_token, TerminalKind::Herdr).unwrap();
        }
        let before = record.bytes().unwrap();
        assert_eq!(
            fail().to_string(),
            "fixture could not start shell",
            "{change}"
        );
        if change == "none" {
            assert!(
                refusal_log(&store).contains("herdr_host_refused: fixture could not start shell")
            );
            assert!(matches!(launch::host::observe(&store, Some(&receipt)),
                launch::host::HostObservation::Recorded(host)
                if host.failure.as_ref().is_some_and(|failure| failure.reason == FailureReason::LaunchShellExecFailed)));
            let first = record.bytes().unwrap();
            wall.advance(1);
            assert_eq!(fail().to_string(), "fixture could not start shell");
            assert_eq!(record.bytes().unwrap(), first);
        } else {
            assert_eq!(record.bytes().unwrap(), before, "{change}");
        }
    }
}

#[cfg(unix)]
#[test]
fn admission_refuses_relative_link_shared_and_invalid_before_callback() {
    let temp = tempfile::tempdir().unwrap();
    let private = temp.path().join("session-private");
    fs::create_dir(&private).unwrap();
    fs::set_permissions(&private, fs::Permissions::from_mode(0o700)).unwrap();
    let link = temp.path().join("session-link");
    std::os::unix::fs::symlink(&private, &link).unwrap();
    let invalid = temp.path().join("invalid id");
    fs::create_dir(&invalid).unwrap();
    fs::set_permissions(&invalid, fs::Permissions::from_mode(0o700)).unwrap();
    let spec = BoundHostSpec { name: "test host" };
    for path in [Path::new("session-relative"), &link, &invalid] {
        assert!(run_bound_host(path, &spec, |_| -> Result<()> { panic!("refused path") }).is_err());
    }
    let called = Cell::new(false);
    run_bound_host(&private, &spec, |id| {
        assert_eq!(id, "session-private");
        called.set(true);
        Ok(())
    })
    .unwrap();
    assert!(called.get());
    fs::set_permissions(&private, fs::Permissions::from_mode(0o770)).unwrap();
    assert!(run_bound_host(&private, &spec, |_| -> Result<()> { panic!("shared path") }).is_err());
}

#[test]
fn handoff_rechecks_pending_claim_and_exact_binding_before_input_flush() {
    for change in [
        "none",
        "closed",
        "claim",
        "binding",
        "environment",
        "expired",
    ] {
        let (_wall, _root, store, surface) = bound_fixture(TerminalKind::Herdr);
        let steps = std::cell::RefCell::new(Vec::new());
        let result = run_handoff_with(
            store.directory(),
            TerminalKind::Herdr,
            &mut FakeClock::new(Instant::now()),
            |bound| {
                assert_eq!(bound, &surface);
                steps.borrow_mut().push("validate");
                match change {
                    "closed" => update_status(store.directory(), SessionState::Closed, None, None)?,
                    "claim" => {
                        store.record(CoreRecord::TurnClaim).remove()?;
                        store
                            .record(CoreRecord::TurnClaim)
                            .write_private(b"different-claim")?;
                    }
                    "binding" => {
                        let mut changed = surface.clone();
                        changed.id = "replacement".into();
                        store.record(CoreRecord::Terminal).write_json(&changed)?;
                    }
                    "environment" => bail!("wrong host environment"),
                    "expired" => launch::test_support::apply(
                        &store,
                        &[launch::test_support::Change::ReceiptExpired],
                    ),
                    _ => {}
                }
                Ok(())
            },
            || {
                steps.borrow_mut().push("flush");
                Ok(())
            },
            || {
                steps.borrow_mut().push("handoff");
                Ok(())
            },
            || panic!("no recorded failure after validation"),
        );
        assert_eq!(result.is_ok(), change == "none", "{change}: {result:?}");
        assert!(
            store
                .record(CoreRecord::LaunchHost)
                .bytes()
                .unwrap()
                .is_none()
        );

        assert_eq!(
            *steps.borrow(),
            if change == "none" {
                vec!["validate", "flush", "handoff"]
            } else {
                vec!["validate"]
            }
        );
    }
}

#[cfg(unix)]
#[test]
fn a_tmux_handoff_failure_is_logged_without_a_host_record() {
    let (_wall, _root, store, _) = bound_fixture(TerminalKind::Tmux);
    let error = run_handoff_with(
        store.directory(),
        TerminalKind::Tmux,
        &mut FakeClock::new(Instant::now()),
        |_| Ok(()),
        || Ok(()),
        || -> Result<()> { bail!("fixture could not start bash") },
        || panic!("tmux does not look up a Herdr process birth"),
    )
    .unwrap_err();
    assert_eq!(error.to_string(), "fixture could not start bash");
    assert!(refusal_log(&store).contains("tmux_host_refused: fixture could not start bash"));
    assert!(
        store
            .record(CoreRecord::LaunchHost)
            .bytes()
            .unwrap()
            .is_none()
    );
}

// Every kind whose host runs the admission, and the Windows console, whose host does not.
#[cfg(unix)]
const KINDS: [TerminalKind; 8] = [
    TerminalKind::Herdr,
    TerminalKind::Tmux,
    TerminalKind::Iterm2,
    TerminalKind::WezTerm,
    TerminalKind::AppleTerminal,
    TerminalKind::Ghostty,
    TerminalKind::Warp,
    TerminalKind::WindowsConsole,
];

// The launch hosts whose admission the launcher runs before it opens a surface: the hosts
// this platform runs, which run as this process's account (tmux), an account TAB does not
// attest (the macOS applications) or the core's (Herdr, judged here only for what needs no
// account, and by the adapter for the rest on the connection that creates the terminal). A
// host this platform cannot run judges nothing, so an unsupported surface keeps its own
// refusal.
#[cfg(unix)]
fn judged_by_the_launcher(kind: TerminalKind) -> bool {
    match kind {
        TerminalKind::Tmux => cfg!(target_os = "linux"),
        TerminalKind::Iterm2
        | TerminalKind::WezTerm
        | TerminalKind::AppleTerminal
        | TerminalKind::Ghostty
        | TerminalKind::Warp => cfg!(target_os = "macos"),
        TerminalKind::Herdr => true,
        TerminalKind::WindowsConsole => false,
    }
}

// The launcher's check is the host's own admission: it refuses exactly the directories that
// admission refuses, with the host's reason, for a host this platform runs and whose account
// is not another process's; any other kind is not judged here. (A read that fails other than
// by the directory's absence is left to the host:
// `a_session_directory_the_launcher_cannot_read_is_left_to_the_launch_host`.)
#[cfg(unix)]
#[test]
fn the_launcher_refuses_exactly_what_the_launch_host_would_refuse() {
    let temp = tempfile::tempdir().unwrap();
    let private = temp.path().join("session-private");
    fs::create_dir(&private).unwrap();
    fs::set_permissions(&private, fs::Permissions::from_mode(0o700)).unwrap();
    let shared = temp.path().join("session-shared");
    fs::create_dir(&shared).unwrap();
    fs::set_permissions(&shared, fs::Permissions::from_mode(0o750)).unwrap();
    let link = temp.path().join("session-link");
    std::os::unix::fs::symlink(&private, &link).unwrap();
    let invalid = temp.path().join("invalid id");
    fs::create_dir(&invalid).unwrap();
    fs::set_permissions(&invalid, fs::Permissions::from_mode(0o700)).unwrap();
    let missing = temp.path().join("session-missing");
    for directory in [
        private.as_path(),
        &shared,
        &link,
        &invalid,
        &missing,
        Path::new("session-relative"),
    ] {
        for kind in KINDS {
            let spec = BoundHostSpec {
                name: kind.display_name(),
            };
            let host = run_bound_host(directory, &spec, |_| Ok(()));
            let launcher = refuse_before_launch(directory, kind);
            if !judged_by_the_launcher(kind) {
                launcher.unwrap();
                continue;
            }
            match host {
                Ok(()) => launcher.unwrap(),
                Err(refusal) => assert_eq!(
                    format!("{:#}", launcher.unwrap_err()),
                    format!(
                        "the {} launch host would refuse the session directory {}: {refusal:#}",
                        kind.display_name(),
                        directory.display()
                    ),
                    "{kind:?} {}",
                    directory.display()
                ),
            }
        }
    }
    let judged = if cfg!(target_os = "linux") {
        TerminalKind::Tmux
    } else {
        TerminalKind::Iterm2
    };
    assert!(refuse_before_launch(&private, judged).is_ok());
    assert_eq!(
        format!("{:#}", refuse_before_launch(&shared, judged).unwrap_err()),
        format!(
            "the {name} launch host would refuse the session directory {}: {name} launch directory is not private to the current user",
            shared.display(),
            name = judged.display_name()
        )
    );
}

// The launcher refuses only what it observed: a read of the session directory that fails for a
// reason other than its absence (here a loop of symbolic links above it) is not a refusal, and
// the launch goes on for the host to decide, whose own admission still refuses it.
#[cfg(unix)]
#[test]
fn a_session_directory_the_launcher_cannot_read_is_left_to_the_launch_host() {
    let temp = tempfile::tempdir().unwrap();
    let looped = temp.path().join("loop");
    std::os::unix::fs::symlink(&looped, &looped).unwrap();
    let directory = looped.join("session-unread");
    let spec = BoundHostSpec { name: "Herdr" };
    let host = format!(
        "{:#}",
        run_bound_host(&directory, &spec, |_| Ok(())).unwrap_err()
    );
    assert!(host.starts_with("no such Herdr launch directory"), "{host}");
    for kind in KINDS {
        refuse_before_launch(&directory, kind).unwrap();
    }
    let own = HostAccount::of_uid(unsafe { libc::geteuid() });
    refuse_before_core_launch(&directory, TerminalKind::Herdr, Some(&own)).unwrap();
    refuse_before_core_launch(&directory, TerminalKind::Herdr, None).unwrap();
}

// The Herdr adapter refuses on the core's connection under its own context; the refusal keeps
// its type there, so the launcher settles it as a refusal and records only its fixed reason.
#[cfg(unix)]
#[test]
fn a_refusal_keeps_its_type_and_fixed_reason_under_the_adapters_context() {
    let temp = tempfile::tempdir().unwrap();
    let shared = temp.path().join("session-typed");
    fs::create_dir(&shared).unwrap();
    fs::set_permissions(&shared, fs::Permissions::from_mode(0o750)).unwrap();
    let own = HostAccount::of_uid(unsafe { libc::geteuid() });
    let error = refuse_before_core_launch(&shared, TerminalKind::Herdr, Some(&own))
        .unwrap_err()
        .context("the Herdr terminal was not created");
    let refusal = error
        .downcast_ref::<super::super::DirectoryRefusal>()
        .unwrap();
    assert_eq!(
        refusal.recorded(),
        "the Herdr launch host would refuse the session directory"
    );
    assert!(
        format!("{error:#}").contains(&shared.display().to_string()),
        "{error:#}"
    );
}

// A host that a core starts runs as the core: the check is made for the core's account, and
// when this process's own account would be admitted the refusal names both accounts. When the
// connection could not name the core's account, the owner is left to the host and only what
// needs no account is judged.
#[cfg(unix)]
#[test]
fn a_core_started_host_is_judged_for_the_cores_account() {
    let temp = tempfile::tempdir().unwrap();
    let private = temp.path().join("session-core");
    fs::create_dir(&private).unwrap();
    fs::set_permissions(&private, fs::Permissions::from_mode(0o700)).unwrap();
    let own = unsafe { libc::geteuid() };
    let this = HostAccount::of_uid(own);
    refuse_before_core_launch(&private, TerminalKind::Herdr, Some(&this)).unwrap();
    refuse_before_core_launch(&private, TerminalKind::Herdr, None).unwrap();
    let other = HostAccount::of_uid(own.wrapping_add(1));
    let refusal =
        refuse_before_core_launch(&private, TerminalKind::Herdr, Some(&other)).unwrap_err();
    assert_eq!(
        format!("{refusal:#}"),
        format!(
            "the Herdr launch host would refuse the session directory {}: Herdr launch directory is not private to the current user; TAB runs as uid {own} and the Herdr Core as uid {}; run TAB as the core's user",
            private.display(),
            own.wrapping_add(1)
        )
    );
    // A directory neither account would admit is refused for its own reason alone, and with
    // no account known as well.
    fs::set_permissions(&private, fs::Permissions::from_mode(0o770)).unwrap();
    for core in [Some(&other), None] {
        let text = format!(
            "{:#}",
            refuse_before_core_launch(&private, TerminalKind::Herdr, core).unwrap_err()
        );
        assert!(text.ends_with("not private to the current user"), "{text}");
    }
    let link = temp.path().join("session-link");
    std::os::unix::fs::symlink(&private, &link).unwrap();
    let text = format!(
        "{:#}",
        refuse_before_core_launch(&link, TerminalKind::Herdr, None).unwrap_err()
    );
    assert!(
        text.contains("refusing non-directory Herdr launch path"),
        "{text}"
    );
}

// What the refusal tells a user whose TAB and core give their files different owners on
// Windows: the observed case (TAB elevated, the core not) names elevation and what to do.
#[test]
fn the_elevation_advice_names_the_observed_case() {
    let observed = elevation_advice("Herdr", Some(true), Some(false));
    assert!(
        observed.starts_with("TAB is running elevated and the Herdr Core is not:"),
        "{observed}"
    );
    assert!(
        observed.contains("Run TAB without elevation, as the core runs"),
        "{observed}"
    );
    for (tab, core, words) in [
        (
            Some(false),
            Some(true),
            "TAB (not elevated) and the Herdr Core (elevated)",
        ),
        (
            Some(true),
            Some(true),
            "TAB (elevated) and the Herdr Core (elevated)",
        ),
        (
            None,
            Some(false),
            "TAB (elevation unknown) and the Herdr Core (not elevated)",
        ),
    ] {
        let advice = elevation_advice("Herdr", tab, core);
        assert!(advice.starts_with(words), "{advice}");
        assert!(
            advice.ends_with("run TAB with the core's account and elevation"),
            "{advice}"
        );
    }
}

// The launch host is given its session directory as text. A path that cannot be sent as text
// exactly is refused by the launcher's admission before any Surface exists: the host would
// look for another directory.
#[cfg(unix)]
#[test]
fn a_session_directory_that_cannot_be_sent_as_text_is_refused_before_any_surface() {
    use std::os::unix::ffi::OsStrExt;
    let directory = Path::new(std::ffi::OsStr::from_bytes(b"/tmp/state-\xff/session-text"));
    let refusal = refuse_before_launch(directory, TerminalKind::Herdr).unwrap_err();
    assert_eq!(
        format!("{refusal:#}"),
        format!(
            "the Herdr launch host would refuse the session directory {}: Herdr launch directory is not Unicode text, which is how the launch host is given it",
            directory.display()
        )
    );
}

// A tmux pane host runs in a server this process starts, so the launcher judges its directory
// for this process's account; Herdr's host runs as its core, whose account the launcher does
// not know. A directory the test process creates is its own, so no directory fixture tells
// the two judgments apart.
#[test]
fn the_launcher_judges_tmux_for_this_process_and_herdr_without_an_account() {
    assert!(matches!(
        super::judged_by_the_launcher(TerminalKind::Herdr),
        Some(Judged::AccountUnknown)
    ));
    if cfg!(target_os = "linux") {
        assert!(matches!(
            super::judged_by_the_launcher(TerminalKind::Tmux),
            Some(Judged::Own)
        ));
    }
}

// A tmux pane host is given the exact bytes of its session directory, so a private directory
// whose path is not Unicode text passes the launcher's admission for tmux; Herdr's host is
// given text, so the same directory is refused for Herdr.
#[cfg(target_os = "linux")]
#[test]
fn a_tmux_pane_host_is_given_the_bytes_of_a_directory_that_is_not_text() {
    use std::os::unix::ffi::OsStrExt;
    let temp = tempfile::tempdir().unwrap();
    let parent = temp.path().join(std::ffi::OsStr::from_bytes(b"state-\xff"));
    fs::create_dir(&parent).unwrap();
    let directory = parent.join("session-bytes");
    fs::create_dir(&directory).unwrap();
    fs::set_permissions(&directory, fs::Permissions::from_mode(0o700)).unwrap();
    refuse_before_launch(&directory, TerminalKind::Tmux).unwrap();
    let refusal = refuse_before_launch(&directory, TerminalKind::Herdr).unwrap_err();
    assert_eq!(
        format!("{refusal:#}"),
        format!(
            "the Herdr launch host would refuse the session directory {}: Herdr launch directory is not Unicode text, which is how the launch host is given it",
            directory.display()
        )
    );
}

// Temporary: the registration's readers give, for every kind on this OS, what the per-kind
// tables they replaced gave (copied verbatim from `bound_host.rs` at 5ea6d9b). Removed before
// merge, so that no second table stays in the tree.
#[test]
fn the_registration_judges_as_the_table_it_replaced() {
    fn label(judged: Option<Judged<'_>>) -> Option<&'static str> {
        judged.map(|judged| match judged {
            Judged::Own => "own",
            Judged::For(_) => "for",
            Judged::AccountUnknown => "account unknown",
        })
    }
    fn table_judged_by_the_launcher(kind: TerminalKind) -> Option<Judged<'static>> {
        match kind {
            TerminalKind::Tmux => cfg!(target_os = "linux").then_some(Judged::Own),
            TerminalKind::Iterm2
            | TerminalKind::WezTerm
            | TerminalKind::AppleTerminal
            | TerminalKind::Ghostty
            | TerminalKind::Warp => cfg!(target_os = "macos").then_some(Judged::AccountUnknown),
            TerminalKind::Herdr => Some(Judged::AccountUnknown),
            TerminalKind::WindowsConsole => None,
        }
    }
    const fn table_sends_directory_as_text(kind: TerminalKind) -> bool {
        !matches!(kind, TerminalKind::Tmux | TerminalKind::WindowsConsole)
    }
    for kind in TerminalKind::ALL {
        let registration = (
            label(super::judged_by_the_launcher(kind)),
            super::sends_directory_as_text(kind),
        );
        let table = (
            label(table_judged_by_the_launcher(kind)),
            table_sends_directory_as_text(kind),
        );
        eprintln!("{kind:?}: registration {registration:?}, table {table:?}");
        assert_eq!(registration, table, "{kind:?}");
    }
}

// A macOS terminal application's host is given its session directory as text.
#[cfg(target_os = "macos")]
#[test]
fn a_macos_application_is_given_its_directory_as_text() {
    use std::os::unix::ffi::OsStrExt;
    let directory = Path::new(std::ffi::OsStr::from_bytes(b"/tmp/state-\xff/session-text"));
    let refusal = refuse_before_launch(directory, TerminalKind::Iterm2).unwrap_err();
    assert_eq!(
        format!("{refusal:#}"),
        format!(
            "the iTerm2 launch host would refuse the session directory {}: iTerm2 launch directory is not Unicode text, which is how the launch host is given it",
            directory.display()
        )
    );
}

// The launcher judges no kind this OS does not run, so that kind's surface keeps its own
// refusal: even a session directory that does not exist passes the launcher's check.
#[test]
fn the_launcher_judges_no_kind_this_os_does_not_run() {
    let temp = tempfile::tempdir().unwrap();
    let missing = temp.path().join("session-missing");
    for kind in TerminalKind::ALL {
        if !kind.supported_on_this_platform() {
            refuse_before_launch(&missing, kind).unwrap();
        }
    }
}
