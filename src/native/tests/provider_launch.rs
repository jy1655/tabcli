use super::*;
#[cfg(unix)]
use crate::native::provider_installation::{
    check_provider_version, check_provider_version_until, resolve_provider_from_path,
};
use crate::native::provider_installation::{provider_version_text, version_probe_command};
use crate::native::session::launch::launcher::bridge_shell_command;
#[cfg(unix)]
use crate::native::session::launch::wrapper::provision;
use crate::native::session::launch::wrapper::{STDERR_ENV, STDOUT_ENV, configure_provider_launch};
use crate::native::session::primitives::read_json;
#[cfg(unix)]
use crate::native::session::primitives::{write_json_atomic, write_private};
#[cfg(unix)]
use crate::native::session::test_support::PROVIDER_PROCESS_FILE;
use crate::native::session::{SessionState, update_status};
#[cfg(unix)]
use crate::native::session::{SessionStatus, launch};
use crate::native::{delegation_prompt, process_env, provider, sanitize_title};
use std::fs;
use std::path::Path;
#[cfg(unix)]
use std::path::PathBuf;
#[cfg(unix)]
use std::time::{Duration, Instant};

#[cfg(unix)]
#[test]
fn shell_quoting_handles_apostrophes_without_executing_them() {
    assert_eq!(
        shell_quote(std::ffi::OsStr::new("/tmp/user's bridge")),
        "'/tmp/user'\"'\"'s bridge'"
    );
}

#[test]
fn bridge_shell_command_quotes_the_workspace_and_executable() {
    let command = bridge_shell_command(
        Path::new("/tmp/project; touch nope"),
        Path::new("/tmp/state root"),
        Path::new("/tmp/TAB tools/bin"),
        "session-safe123",
    )
    .unwrap();
    #[cfg(unix)]
    assert!(command.contains("cd '/tmp/project; touch nope' && AGENT_BRIDGE_LAUNCH_STDERR_FD=3 AGENT_BRIDGE_LAUNCH_STDOUT_FD=4 AGENT_BRIDGE_NATIVE_STATE_DIR='/tmp/state root' '/tmp/TAB tools/bin' native-session 'session-safe123'"));
    #[cfg(windows)]
    assert!(command.contains("Set-Location -LiteralPath '/tmp/project; touch nope' -ErrorAction Stop; $env:AGENT_BRIDGE_NATIVE_STATE_DIR = '/tmp/state root'; & '/tmp/TAB tools/bin' native-session 'session-safe123'"));
}

#[test]
fn managed_shell_exits_after_the_native_session_instead_of_accepting_late_input() {
    let command = bridge_shell_command(
        Path::new("/tmp/workspace"),
        Path::new("/tmp/state"),
        Path::new("/tmp/bridge"),
        "session-safe123",
    )
    .unwrap();

    #[cfg(unix)]
    assert!(command.ends_with("exit \"$bridge_status\""));
    #[cfg(windows)]
    assert!(command.ends_with("exit $bridgeStatus"));
}

#[test]
fn bridge_shell_command_rejects_controls_in_dynamic_components() {
    for control in ['\0', '\n', '\t', '\r', '\u{1b}', '\u{7f}'] {
        let unsafe_value = format!("unsafe{control}value");
        for result in [
            bridge_shell_command(
                Path::new(&unsafe_value),
                Path::new("/tmp/state"),
                Path::new("/tmp/bridge"),
                "session-safe123",
            ),
            bridge_shell_command(
                Path::new("/tmp/workspace"),
                Path::new(&unsafe_value),
                Path::new("/tmp/bridge"),
                "session-safe123",
            ),
            bridge_shell_command(
                Path::new("/tmp/workspace"),
                Path::new("/tmp/state"),
                Path::new(&unsafe_value),
                "session-safe123",
            ),
            bridge_shell_command(
                Path::new("/tmp/workspace"),
                Path::new("/tmp/state"),
                Path::new("/tmp/bridge"),
                &unsafe_value,
            ),
        ] {
            assert!(
                result.is_err(),
                "accepted terminal control U+{:04X}",
                u32::from(control)
            );
        }
    }
}

#[test]
fn launch_command_refuses_non_unicode_paths() {
    #[cfg(unix)]
    let inexact = {
        use std::os::unix::ffi::OsStringExt;
        std::ffi::OsString::from_vec(b"/tmp/state-\xff".to_vec())
    };
    #[cfg(windows)]
    let inexact = {
        use std::os::windows::ffi::OsStringExt;
        std::ffi::OsString::from_wide(&[0xD800])
    };
    let inexact = Path::new(&inexact);
    let normal = Path::new("/tmp/normal");
    for (workspace, root, executable, field) in [
        (inexact, normal, normal, "workspace"),
        (normal, inexact, normal, "state root"),
        (normal, normal, inexact, "TAB executable"),
    ] {
        let result = bridge_shell_command(workspace, root, executable, "session-safe123");
        assert_eq!(
            result.unwrap_err().to_string(),
            format!("{field} path is not Unicode text")
        );
    }
}

#[cfg(unix)]
#[test]
fn ghostty_path_can_contain_a_non_unicode_entry() {
    use std::os::unix::ffi::OsStrExt;
    crate::native::session::launch::launcher::validate_shell_command_component(
        std::ffi::OsStr::from_bytes(b"/usr/bin:/opt/\xff/bin"),
        "Ghostty launch PATH",
    )
    .unwrap();
}

#[cfg(unix)]
#[test]
fn provider_resolution_rejects_relative_path_entries() {
    use std::os::unix::fs::PermissionsExt;

    let cwd = std::env::current_dir().unwrap();
    let root = tempfile::Builder::new()
        .prefix("relative-provider-")
        .tempdir_in(&cwd)
        .unwrap();
    let relative = root.path().strip_prefix(&cwd).unwrap();
    let executable = root.path().join("codex");
    fs::write(&executable, "#!/bin/sh\nexit 0\n").unwrap();
    fs::set_permissions(&executable, fs::Permissions::from_mode(0o700)).unwrap();

    assert!(resolve_provider_from_path(FirstPartyCli::Codex, relative.as_os_str()).is_err());
}

// #396: the shared layer adds no visible framing, so no caller text can forge a line of it.
#[test]
fn the_shared_prompt_carries_no_delegation_header_or_source_line() {
    assert_eq!(delegation_prompt("\n review this \n"), "review this");
}

// #396: the prompt no longer names its Request source, so the receipt keeps it. The launch
// Claim and every follow-up Claim write their receipt in `create_turn_claim_locked`.
#[test]
fn request_receipts_keep_the_source_that_the_prompt_no_longer_shows() {
    const VARIABLE: &str = "AGENT_BRIDGE_NATIVE_SESSION_ID";
    let root = tempfile::tempdir().unwrap();
    let previous = std::env::var_os(VARIABLE);
    let mut sources = Vec::new();
    for (name, value) in [("external", None), ("managed", Some("session-parent1"))] {
        let directory = root.path().join(format!("session-{name}"));
        fs::create_dir(&directory).unwrap();
        fs::create_dir(directory.join("events")).unwrap();
        update_status(&directory, SessionState::Launching, None, None).unwrap();
        // SAFETY: the test harness runs serially (`--test-threads=1`); the value is set for
        // this claim only and restored before the test ends.
        match value {
            Some(value) => unsafe { std::env::set_var(VARIABLE, value) },
            None => unsafe { std::env::remove_var(VARIABLE) },
        }
        let claim = turn::claim(&Store::open_unchecked(&directory), &[]);
        match &previous {
            Some(previous) => unsafe { std::env::set_var(VARIABLE, previous) },
            None => unsafe { std::env::remove_var(VARIABLE) },
        }
        let claim = claim.unwrap();
        let receipt: serde_json::Value = read_json(
            &directory
                .join("requests")
                .join(format!("{}.json", claim.token())),
        )
        .unwrap();
        claim.retain();
        sources.push(receipt["source"].clone());
    }
    assert_eq!(
        sources,
        [
            serde_json::json!("external"),
            serde_json::json!("session-parent1")
        ]
    );
}

#[test]
fn session_metadata_titles_drop_control_characters_and_are_bounded() {
    assert_eq!(sanitize_title(" Review\nTab\t ").unwrap(), "Review Tab");
    assert_eq!(
        sanitize_title(&"x".repeat(200)).unwrap().chars().count(),
        80
    );
    assert!(sanitize_title("\n\t").is_err());
}

// The wrapper runs exactly the adapter's plan: its complete argument list, in the
// workspace, with the adapter's environment removals applied and TAB's session
// variables set. Claude's removal list is non-empty, so a dropped list is observable; an
// inherited CLAUDE_CODE_CHILD_SESSION is the marker that would stop the managed session
// from registering its inbox (issue #42), and the Codex caller markers of a Codex tool
// shell must not reach it either (#111). The fake provider records only the selected
// names, never the host's whole environment.
#[cfg(unix)]
#[test]
fn native_session_runs_the_adapters_complete_plan_with_its_environment() {
    use std::os::unix::fs::PermissionsExt;

    const CODEX_HOME_SENTINEL: &str = "/codex-home-sentinel";
    let codex_markers = process_env::tests::CODEX_CALLER_MARKERS;
    let recorded = ["CLAUDE_CODE_CHILD_SESSION", "CODEX_HOME"]
        .into_iter()
        .chain(codex_markers)
        .chain([
            SESSION_DIR_ENV,
            "AGENT_BRIDGE_NATIVE_SESSION_ID",
            "AGENT_BRIDGE_EXECUTABLE",
            STDERR_ENV,
            STDOUT_ENV,
        ])
        .collect::<Vec<_>>()
        .join("|");
    let root = tempfile::tempdir().unwrap();
    let provider = root.path().join("fake-claude");
    fs::write(
        &provider,
        [
            "#!/bin/sh\n",
            "if [ \"$1\" = \"--version\" ]; then printf '2.1.302 (Claude Code)\\n'; exit 0; fi\n",
            "printf '%s\\n' \"$@\" > \"$AGENT_BRIDGE_NATIVE_SESSION_DIR/argv.txt\"\n",
            "pwd > \"$AGENT_BRIDGE_NATIVE_SESSION_DIR/cwd.txt\"\n",
            "[ -e \"$AGENT_BRIDGE_NATIVE_SESSION_DIR/claude-dialog-scope.json\" ] && : > \"$AGENT_BRIDGE_NATIVE_SESSION_DIR/scope-at-start\"\n",
            &format!(
                "env | grep -E '^({recorded})=' > \"$AGENT_BRIDGE_NATIVE_SESSION_DIR/env.txt\"\n"
            ),
            "i=0\n",
            "until grep -q '\"awaiting-initial-input\"' \"$AGENT_BRIDGE_NATIVE_SESSION_DIR/status.json\" 2>/dev/null; do\n",
            "  i=$((i + 1)); [ \"$i\" -gt 500 ] && exit 3; sleep 0.01\n",
            "done\n",
            "cp \"$AGENT_BRIDGE_NATIVE_SESSION_DIR/status.json\" \"$AGENT_BRIDGE_NATIVE_SESSION_DIR/status-at-run.json\"\n",
            "[ -e \"$AGENT_BRIDGE_NATIVE_SESSION_DIR/initial-prompt.txt\" ] || exit 4\n",
            "exit 0\n",
        ]
        .concat(),
    )
    .unwrap();
    fs::set_permissions(&provider, fs::Permissions::from_mode(0o700)).unwrap();

    let directory = root.path().join("session-safe123");
    fs::create_dir(&directory).unwrap();
    fs::create_dir(directory.join("events")).unwrap();
    let workspace = root.path().join("workspace");
    fs::create_dir(&workspace).unwrap();
    write_json_atomic(
        &directory.join("manifest.json"),
        &SessionManifest {
            schema: SESSION_SCHEMA,
            id: "session-safe123".to_owned(),
            provider: "claude".to_owned(),
            provider_path: provider,
            provider_version: "2.1.302 (Claude Code)".to_owned(),
            workspace: workspace.clone(),
            title: "Claude test".to_owned(),
            model: Some("Fable5".to_owned()),
            effort: Some("high".to_owned()),
            yolo: true,
            created_unix_ms: unix_ms(),
        },
    )
    .unwrap();
    write_private(&directory.join("initial-prompt.txt"), b"claude prompt").unwrap();

    update_status(&directory, SessionState::Launching, None, None).unwrap();
    let claim = turn::claim(&Store::open_unchecked(&directory), &[]).unwrap();
    claim.retain();
    // Synthetic caller values; the previous values are restored after this spawn.
    let caller = [
        ("CLAUDE_CODE_CHILD_SESSION", "inherited-from-parent"),
        ("CODEX_HOME", CODEX_HOME_SENTINEL),
    ]
    .into_iter()
    .chain(codex_markers.map(|name| (name, "codex-caller-sentinel")))
    .map(|(name, value)| (name, value, std::env::var_os(name)))
    .collect::<Vec<_>>();
    // SAFETY: the test harness runs serially (`--test-threads=1`); the values are set for
    // this spawn only and restored before the test ends.
    for (name, value, _) in &caller {
        unsafe { std::env::set_var(name, value) };
    }
    let result = provision(&directory);
    for (name, _, previous) in &caller {
        match previous {
            Some(previous) => unsafe { std::env::set_var(name, previous) },
            None => unsafe { std::env::remove_var(name) },
        }
    }
    launch::finalize(&Store::open_unchecked(&directory), &result).unwrap();
    result.unwrap();

    let arguments = fs::read_to_string(directory.join("argv.txt")).unwrap();
    assert_eq!(
        arguments.lines().collect::<Vec<_>>(),
        vec![
            "--dangerously-skip-permissions",
            "--effort",
            "high",
            "--model",
            "Fable",
            "--settings",
            directory.join("claude-settings.json").to_str().unwrap(),
            "--name",
            "session-safe123",
            "--plugin-dir",
            directory.join("claude-mod").to_str().unwrap(),
            "--plugin-dir",
            directory.join("claude-question-mod").to_str().unwrap(),
        ]
    );
    assert_eq!(
        fs::read_to_string(directory.join("cwd.txt"))
            .unwrap()
            .trim(),
        workspace.canonicalize().unwrap().to_string_lossy()
    );
    // The scope record of Claude's launch dialog was in the Session's directory when its
    // provider started.
    assert!(directory.join("scope-at-start").is_file());
    let environment = fs::read_to_string(directory.join("env.txt")).unwrap();
    let variable = |name: &str| {
        environment
            .lines()
            .find_map(|line| {
                line.strip_prefix(name)
                    .and_then(|rest| rest.strip_prefix('='))
            })
            .map(str::to_owned)
    };
    assert_eq!(variable("CLAUDE_CODE_CHILD_SESSION"), None, "{environment}");
    for name in codex_markers {
        assert_eq!(variable(name), None, "{name}: {environment}");
    }
    // Codex configuration is the user's, not a caller marker.
    assert_eq!(
        variable("CODEX_HOME").as_deref(),
        Some(CODEX_HOME_SENTINEL),
        "{environment}"
    );
    assert_eq!(
        variable(SESSION_DIR_ENV).as_deref(),
        Some(directory.to_str().unwrap())
    );
    assert_eq!(
        variable("AGENT_BRIDGE_NATIVE_SESSION_ID").as_deref(),
        Some("session-safe123")
    );
    assert_eq!(
        variable("AGENT_BRIDGE_EXECUTABLE").map(PathBuf::from),
        Some(std::env::current_exe().unwrap())
    );
    assert_eq!(variable(STDERR_ENV), None);
    assert_eq!(variable(STDOUT_ENV), None);
    let record: ProviderProcessRecord = read_json(&directory.join(PROVIDER_PROCESS_FILE)).unwrap();
    assert_eq!(record.schema, 1);
    assert_eq!(record.managed_session_id, "session-safe123");
    assert_ne!(record.pid, 0);
    assert!(record.spawned_unix_ms > 0);
    let at_run: SessionStatus = read_json(&directory.join("status-at-run.json")).unwrap();
    assert_eq!(at_run.state, SessionState::AwaitingInitialInput);
    assert_eq!(
        fs::read(directory.join("initial-prompt.txt")).unwrap(),
        b"claude prompt"
    );
    let status: SessionStatus = read_json(&directory.join("status.json")).unwrap();
    assert_eq!(status.state.as_str(), "exited");
    let log = fs::read_to_string(directory.join("launch.log")).unwrap();
    assert!(log.contains("provider_exit_code=Some(0)"), "{log}");
}

#[test]
fn provider_launch_and_version_builders_preserve_their_exact_environments() {
    for provider in agent_bridge::supported_clis() {
        let removals = provider::probe_environment_removals(*provider);
        let executable = Path::new("unused");
        let directory = Path::new(".");
        let mut command =
            process_env::provider_command(executable, directory, vec![], removals).unwrap();
        configure_provider_launch(&mut command, directory, directory, "session-e1", executable);
        process_env::tests::assert_provider_environment(
            &command,
            removals,
            &[
                (SESSION_DIR_ENV, Some(directory.as_os_str())),
                (
                    "AGENT_BRIDGE_NATIVE_SESSION_ID",
                    Some(std::ffi::OsStr::new("session-e1")),
                ),
                ("AGENT_BRIDGE_EXECUTABLE", Some(executable.as_os_str())),
                (STDERR_ENV, None),
                (STDOUT_ENV, None),
            ],
        );
        process_env::tests::assert_provider_environment(
            &version_probe_command(*provider, executable).unwrap(),
            removals,
            &[],
        );
    }
}

#[test]
fn provider_version_text_selects_trimmed_lossy_stdout_before_stderr() {
    for (stdout, stderr, expected) in [
        (
            &b" \tcodex-cli 0.147.0\r\n"[..],
            &b"different"[..],
            "codex-cli 0.147.0",
        ),
        (b"", b" \tagy 1.1.12\r\n", "agy 1.1.12"),
        (b" \t\r\n", b" agy 1.1.12 \n", "agy 1.1.12"),
        ("\u{2003}\u{00a0}\n".as_bytes(), b"agy 1.1.12", "agy 1.1.12"),
        (b" \t\n", b" \r\n", ""),
        (b"development build", b"agy 1.1.12", "development build"),
        (b"\xff", b"agy 1.1.12", "\u{fffd}"),
        (b" \t\n", b" \xff \n", "\u{fffd}"),
        (
            b"  banner\nagy 1.1.12\nextra  \n",
            b"ignored",
            "banner\nagy 1.1.12\nextra",
        ),
    ] {
        assert_eq!(provider_version_text(stdout, stderr), expected);
    }
}

#[cfg(unix)]
#[test]
fn provider_version_check_preserves_output_selection_and_failures() {
    use std::os::unix::fs::PermissionsExt;

    let root = tempfile::tempdir().unwrap();
    let executable = root.path().join("provider");
    let nonzero = format!(
        "{} --version exited with exit status: 7",
        executable.display()
    );
    for (status, stdout, stderr, expected) in [
        (0, "agy 1.1.12", "agy 1.1.11", Ok("agy 1.1.12")),
        (0, " \t\n", "agy 1.1.12", Ok("agy 1.1.12")),
        (
            0,
            "agy 1.1.11",
            "agy 1.1.12",
            Err("agy is too old: found \"agy 1.1.11\", require >= 1.1.12"),
        ),
        (
            0,
            "development build",
            "agy 1.1.12",
            Err("could not parse a semantic version from \"development build\""),
        ),
        (
            0,
            " \t\n",
            " \r\n",
            Err("could not parse a semantic version from \"\""),
        ),
        (7, "agy 1.1.12", "failed", Err(nonzero.as_str())),
    ] {
        fs::write(&executable, format!(
            "#!/bin/sh\n[ \"$#\" -eq 1 ] && [ \"$1\" = '--version' ] || exit 99\nprintf '%s' '{stdout}'\nprintf '%s' '{stderr}' >&2\nexit {status}\n"
        )).unwrap();
        fs::set_permissions(&executable, fs::Permissions::from_mode(0o700)).unwrap();
        for bounded in [false, true] {
            let actual = if bounded {
                check_provider_version_until(
                    FirstPartyCli::Agy,
                    &executable,
                    Some(Instant::now() + Duration::from_secs(5)),
                )
            } else {
                check_provider_version(FirstPartyCli::Agy, &executable)
            }
            .map_err(|error| {
                // Only the version floor is a capability gate; parse and exit errors are not.
                assert_eq!(
                    crate::native::failure_kind::classify(&error)
                        == Some(crate::native::failure_kind::FailureKind::Unsupported),
                    error.to_string().contains(" is too old: found "),
                    "{error:#}"
                );
                error.to_string()
            });
            assert_eq!(
                actual.as_deref().map_err(String::as_str),
                expected,
                "bounded={bounded}, exit={status}, stdout={stdout:?}"
            );
        }
    }
}

// The launch gates keep the texts of their own executors when the probe cannot start.
#[cfg(unix)]
#[test]
fn provider_version_check_keeps_each_executors_start_failure_text() {
    let root = tempfile::tempdir().unwrap();
    let executable = root.path().join("absent-provider");
    let unbounded = check_provider_version(FirstPartyCli::Agy, &executable).unwrap_err();
    let bounded = check_provider_version_until(
        FirstPartyCli::Agy,
        &executable,
        Some(Instant::now() + Duration::from_secs(5)),
    )
    .unwrap_err();
    for error in [&unbounded, &bounded] {
        assert_eq!(
            crate::native::failure_kind::classify(error),
            None,
            "{error:#}"
        );
    }
    assert_eq!(
        format!("{unbounded:#}"),
        format!(
            "failed to query {} --version: No such file or directory (os error 2)",
            executable.display()
        )
    );
    assert_eq!(
        format!("{bounded:#}"),
        format!(
            "failed to start {} --version: No such file or directory (os error 2)",
            executable.display()
        )
    );
}

// Resolution reads only absolute PATH entries and returns the first executable regular file
// by its canonical path; otherwise it refuses with one text.
#[cfg(unix)]
#[test]
fn provider_resolution_keeps_its_candidate_rules_and_refusal_text() {
    use std::os::unix::fs::PermissionsExt;

    let root = tempfile::tempdir().unwrap();
    let directory = root.path().join("directory");
    fs::create_dir_all(directory.join("codex")).unwrap();
    fs::set_permissions(directory.join("codex"), fs::Permissions::from_mode(0o700)).unwrap();
    let plain = root.path().join("plain");
    fs::create_dir(&plain).unwrap();
    fs::write(plain.join("codex"), "#!/bin/sh\n").unwrap();
    fs::set_permissions(plain.join("codex"), fs::Permissions::from_mode(0o600)).unwrap();
    let skipped = std::env::join_paths([&directory, &plain]).unwrap();
    assert_eq!(
        format!(
            "{:#}",
            resolve_provider_from_path(FirstPartyCli::Codex, &skipped).unwrap_err()
        ),
        "codex was not found on an absolute PATH entry"
    );
    let installed = root.path().join("installed");
    fs::create_dir(&installed).unwrap();
    fs::write(installed.join("codex-real"), "#!/bin/sh\n").unwrap();
    fs::set_permissions(
        installed.join("codex-real"),
        fs::Permissions::from_mode(0o700),
    )
    .unwrap();
    let linked = root.path().join("linked");
    fs::create_dir(&linked).unwrap();
    std::os::unix::fs::symlink(installed.join("codex-real"), linked.join("codex")).unwrap();
    let path = std::env::join_paths([&directory, &plain, &linked]).unwrap();
    assert_eq!(
        resolve_provider_from_path(FirstPartyCli::Codex, &path).unwrap(),
        installed.join("codex-real").canonicalize().unwrap()
    );
}
