use anyhow::Result;
use std::path::Path;

use super::bound_host::*;
use super::{apple_terminal, iterm2, test_support, wezterm};
use std::{
    fs,
    os::unix::fs::PermissionsExt,
    process::{Command, Stdio},
};

type HostRunner = fn(&Path) -> Result<()>;

fn hosts() -> [(&'static str, HostRunner); 3] {
    [
        ("Terminal.app", apple_terminal::run_host),
        ("iTerm2", iterm2::run_host),
        ("WezTerm", wezterm::run_host),
    ]
}

#[test]
fn preflight_preserves_first_error_and_never_writes_a_log() {
    let root = tempfile::tempdir().unwrap();
    let relative = tempfile::Builder::new()
        .prefix("session-relative-")
        .tempdir_in(".")
        .unwrap();
    let relative_path = Path::new(".").join(relative.path().file_name().unwrap());
    assert!(!relative_path.is_absolute());
    let file = root.path().join("session-file");
    fs::write(&file, b"file").unwrap();
    let private = root.path().join("session-private");
    fs::create_dir(&private).unwrap();
    fs::set_permissions(&private, fs::Permissions::from_mode(0o700)).unwrap();
    let link = root.path().join("session-link");
    std::os::unix::fs::symlink(&private, &link).unwrap();
    let shared = root.path().join("invalid-shared");
    fs::create_dir(&shared).unwrap();
    fs::set_permissions(&shared, fs::Permissions::from_mode(0o750)).unwrap();
    let invalid = root.path().join("invalid-private");
    fs::create_dir(&invalid).unwrap();
    fs::set_permissions(&invalid, fs::Permissions::from_mode(0o700)).unwrap();
    // Existing bytes also must survive preflight, including invalid-id failure.
    for path in [relative_path.as_path(), &private, &shared, &invalid] {
        fs::write(
            path.join(crate::native::session::launch::LOG),
            b"existing log\n",
        )
        .unwrap();
    }
    for (name, run) in hosts() {
        let missing = root.path().join("session-missing");
        let cause = fs::symlink_metadata(&missing).unwrap_err().to_string();
        assert_eq!(
            format!("{:#}", run(&missing).unwrap_err()),
            format!(
                "no such {name} launch directory: {}: {cause}",
                missing.display()
            )
        );
        assert!(!missing.exists());
        for path in [relative_path.as_path(), &relative_path.join("missing")] {
            assert_eq!(
                format!("{:#}", run(path).unwrap_err()),
                format!("{name} launch directory must be absolute")
            );
        }
        // A refused relative path is never created on the way out.
        assert!(!relative_path.join("missing").exists());
        for path in [&file, &link] {
            assert_eq!(
                format!("{:#}", run(path).unwrap_err()),
                format!(
                    "refusing non-directory {name} launch path: {}",
                    path.display()
                )
            );
        }
        // The session-id check precedes the privacy check: a shared directory with an
        // invalid name is refused for its name.
        assert_eq!(
            format!("{:#}", run(&shared).unwrap_err()),
            "invalid TAB session id: \"invalid-shared\""
        );
        assert_eq!(
            format!("{:#}", run(&invalid).unwrap_err()),
            "invalid TAB session id: \"invalid-private\""
        );
        for path in [relative_path.as_path(), &private, &shared, &invalid] {
            assert_eq!(
                fs::read(path.join(crate::native::session::launch::LOG)).unwrap(),
                b"existing log\n"
            );
        }
    }
}

#[test]
fn every_host_admits_in_one_order_with_one_refusal_vocabulary() {
    use std::cell::Cell;
    let root = tempfile::tempdir().unwrap();
    let private = root.path().join("session-private");
    fs::create_dir(&private).unwrap();
    fs::set_permissions(&private, fs::Permissions::from_mode(0o700)).unwrap();
    let shared = root.path().join("session-shared");
    fs::create_dir(&shared).unwrap();
    fs::set_permissions(&shared, fs::Permissions::from_mode(0o750)).unwrap();
    let invalid = root.path().join("invalid-shared");
    fs::create_dir(&invalid).unwrap();
    fs::set_permissions(&invalid, fs::Permissions::from_mode(0o750)).unwrap();
    let file = root.path().join("session-file");
    fs::write(&file, "file").unwrap();
    let link = root.path().join("session-link");
    std::os::unix::fs::symlink(&private, &link).unwrap();
    let missing = root.path().join("session-missing");
    let relative = Path::new("session-relative");
    for name in ["Terminal.app", "iTerm2", "WezTerm", "Ghostty", "Warp"] {
        let spec = BoundHostSpec { name };
        for path in [
            &private, &shared, &invalid, &file, &link, &missing, relative,
        ] {
            let called = Cell::new(false);
            let result = run_bound_host(path, &spec, |id| {
                called.set(true);
                assert_eq!(id, "session-private");
                Ok(())
            });
            let expected = if path == relative {
                Some(format!("{name} launch directory must be absolute"))
            } else if path == invalid {
                Some("invalid TAB session id: \"invalid-shared\"".to_string())
            } else if path == missing {
                Some(format!(
                    "no such {name} launch directory: {}: {}",
                    path.display(),
                    fs::symlink_metadata(path).unwrap_err()
                ))
            } else if path == file || path == link {
                Some(format!(
                    "refusing non-directory {name} launch path: {}",
                    path.display()
                ))
            } else if path == shared {
                Some(format!(
                    "{name} launch directory is not private to the current user"
                ))
            } else {
                None
            };
            assert_eq!(
                result.err().map(|error| format!("{error:#}")),
                expected,
                "{name} {}",
                path.display()
            );
            assert_eq!(called.get(), expected.is_none());
        }
    }
}

#[test]
fn identity_binding_and_flush_failures_keep_exact_log_boundaries() {
    const PROBE: &str = "native::terminal::macos::bound_host_app_tests::failure_probe";
    for mode in [
        "terminal-identity",
        "iterm-missing",
        "iterm-empty",
        "wezterm-pane",
        "wezterm-socket",
        "iterm-bind",
        "wezterm-bind",
        "iterm-flush",
        "wezterm-flush",
    ] {
        let directory = tempfile::Builder::new()
            .prefix("session-host-")
            .tempdir()
            .unwrap();
        let output = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", PROBE, "--nocapture", "--test-threads=1"])
            .env("AB_BOUND_HOST_PROBE", mode)
            .env("AB_BOUND_HOST_DIRECTORY", directory.path())
            .env_remove("ITERM_SESSION_ID")
            .env_remove("WEZTERM_PANE")
            .env_remove("WEZTERM_UNIX_SOCKET")
            .stdin(Stdio::null())
            .output()
            .unwrap();
        println!("probe mode {mode}");
        crate::native::tests::assert_child_test_passed(&output, PROBE);
        // The probe passes without its variable too; only this line shows it checked `mode`.
        assert!(
            String::from_utf8_lossy(&output.stdout).contains(&format!("PROBE CHECKED {mode}\n")),
            "{mode}: {}",
            String::from_utf8_lossy(&output.stdout)
        );
    }
}

#[test]
fn failure_probe() {
    let Ok(mode) = std::env::var("AB_BOUND_HOST_PROBE") else {
        return;
    };
    let directory = std::path::PathBuf::from(std::env::var_os("AB_BOUND_HOST_DIRECTORY").unwrap());
    let is_iterm = mode.starts_with("iterm");
    let is_terminal = mode.starts_with("terminal");
    crate::native::session::primitives::set_private_directory_permissions(&directory).unwrap();
    let name = if is_terminal {
        "Terminal.app"
    } else if is_iterm {
        "iTerm2"
    } else {
        "WezTerm"
    };
    // This test only mutates environment inside its dedicated child process.
    unsafe {
        if mode == "iterm-empty" {
            std::env::set_var("ITERM_SESSION_ID", "a:");
        }
        if mode.ends_with("bind") || mode.ends_with("flush") {
            std::env::set_var("ITERM_SESSION_ID", "a:host-id");
            std::env::set_var("WEZTERM_PANE", "host-id");
            std::env::set_var("WEZTERM_UNIX_SOCKET", "/socket");
        }
        if mode == "wezterm-socket" {
            std::env::set_var("WEZTERM_PANE", "");
        }
    }
    let mut _wall = None;
    let expected = match mode.as_str() {
        "terminal-identity" => format!("{:#}", super::process::current_terminal_tty().unwrap_err()),
        "iterm-missing" => {
            "iTerm2 did not supply its session identity: environment variable not found".into()
        }
        "iterm-empty" => "empty iTerm2 session identity".into(),
        "wezterm-pane" => {
            "WezTerm did not name the pane of this host: environment variable not found".into()
        }
        "wezterm-socket" => "WezTerm did not name the GUI of this host".into(),
        _ if mode.ends_with("bind") => format!("missing {name} launch receipt"),
        _ => {
            use crate::native::session::{CoreRecord, SessionState, Store, launch, turn};
            _wall = Some(launch::test_support::FixedWall::at(
                launch::test_support::FIXED_WALL_UNIX_MS,
            ));
            let store = Store::open_unchecked(&directory);
            crate::native::session::update_status(&directory, SessionState::Launching, None, None)
                .unwrap();
            let claim = turn::claim(&store, &[]).unwrap();
            launch::begin(
                &store,
                claim.token(),
                std::time::Instant::now() + std::time::Duration::from_secs(10),
            )
            .unwrap();
            let mut receipt = launch::read(&store).unwrap().unwrap();
            receipt.deadline_unix_ms = launch::test_support::FIXED_WALL_UNIX_MS + 10_000;
            store
                .record(CoreRecord::Launch)
                .write_json(&receipt)
                .unwrap();
            claim.retain();
            let mut surface = serde_json::json!({
                "terminal": if is_iterm { "iterm2" } else { "wezterm" },
                "session_id": "host-id",
                "managed_session_id": directory.file_name().unwrap().to_str().unwrap(),
            });
            if !is_iterm {
                surface["wezterm_mux"] = serde_json::json!({"socket": "/socket", "pid": 1, "start_seconds": 1, "start_microseconds": 0, "owns_gui": false});
            }
            crate::native::session::primitives::write_json_atomic(
                &directory.join(crate::native::session::test_support::TERMINAL_HANDLE_FILE),
                &surface,
            )
            .unwrap();
            assert_ne!(
                unsafe { libc::tcflush(libc::STDIN_FILENO, libc::TCIFLUSH) },
                0
            );
            format!(
                "cannot discard {name} startup input: {}",
                std::io::Error::last_os_error()
            )
        }
    };
    let mut clock = crate::native::clock::FakeClock::new(std::time::Instant::now());
    let result = if is_terminal {
        apple_terminal::run_host(&directory)
    } else if is_iterm {
        iterm2::run_host_with_clock(&directory, &mut clock)
    } else {
        wezterm::run_host_with_clock(&directory, &mut clock)
    };
    let error = format!("{:#}", result.unwrap_err());
    assert_eq!(error, expected, "{mode}");
    let prefix = if is_terminal {
        "terminal_host_"
    } else if is_iterm {
        "iterm2_host_"
    } else {
        "wezterm_host_"
    };
    assert_eq!(
        test_support::host_log_messages(&directory, prefix),
        [format!("{prefix}refused: {expected}\n")]
    );
    println!("PROBE CHECKED {mode}");
}
