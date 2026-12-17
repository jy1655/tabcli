mod support;
use support::{entries, manifest, status, success, write};

use serde_json::{Value, json};
use std::{
    fs,
    path::PathBuf,
    process::{Command, Output},
};

struct Fixture {
    root: tempfile::TempDir,
    directory: PathBuf,
}

// Restricts a fixture directory to the current user, so that a file created inside it is a
// store that the trust-store check accepts. On Windows the inherited rules are replaced by one
// full-control rule for the current token's user, named by its SID (a name alone can resolve
// to another account of the same name); the owner of what is created inside stays the token's
// user, or its default owner on an elevated runner, both of which the check accepts. On Unix
// the temporary directory already belongs to the user alone and a file's mode is what the
// check reads.
#[cfg(windows)]
fn make_private(directory: &std::path::Path) {
    let output = std::process::Command::new("whoami")
        .args(["/user", "/fo", "csv", "/nh"])
        .output()
        .expect("whoami runs");
    assert!(output.status.success(), "{output:?}");
    // Lossy: the account name can be non-ASCII in a legacy code page; the SID is ASCII.
    let line = String::from_utf8_lossy(&output.stdout);
    let sid = line
        .trim()
        .rsplit(',')
        .next()
        .map(|field| field.trim_matches('"'))
        .filter(|sid| sid.starts_with("S-1-"))
        .unwrap_or_else(|| panic!("whoami /user did not report a SID: {line:?}"))
        .to_owned();
    let output = std::process::Command::new("icacls")
        .arg(directory)
        .args([
            "/inheritance:r",
            "/grant:r",
            &format!("*{sid}:(OI)(CI)F"),
            "/q",
        ])
        .output()
        .expect("icacls runs");
    assert!(output.status.success(), "{output:?}");
}

#[cfg(not(windows))]
fn make_private(_: &std::path::Path) {}

impl Fixture {
    fn new(provider: &str) -> Self {
        let root = tempfile::tempdir().unwrap();
        let directory = root.path().join("session-doctor");
        fs::create_dir(&directory).unwrap();
        fs::create_dir(directory.join("events")).unwrap();
        let version = match provider {
            "codex" => "0.153.2",
            "claude" => "2.1.280",
            "agy" => "1.1.12",
            _ => "0.84.1",
        };
        let mut manifest = manifest(
            "session-doctor",
            provider,
            &root.path().join("provider"),
            version,
            root.path(),
            "doctor fixture",
        );
        manifest["model"] = json!("recorded-model");
        write(&directory.join("manifest.json"), &manifest);
        write(&directory.join("status.json"), &status("ready", 2, None));
        Self { root, directory }
    }

    fn run(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_tabcli"))
            .args(args)
            .env("AGENT_BRIDGE_NATIVE_STATE_DIR", self.root.path())
            // A probe that applies runs zsh startup files; never the developer's own.
            .env("ZDOTDIR", self.root.path())
            .output()
            .unwrap()
    }

    fn run_with_env(&self, args: &[&str], env: &[(&str, Option<&str>)]) -> Output {
        let mut command = Command::new(env!("CARGO_BIN_EXE_tabcli"));
        command
            .args(args)
            .env("AGENT_BRIDGE_NATIVE_STATE_DIR", self.root.path())
            .env("ZDOTDIR", self.root.path());
        for (key, value) in env {
            match value {
                Some(value) => command.env(key, value),
                None => command.env_remove(key),
            };
        }
        command.output().unwrap()
    }

    fn doctor(&self) -> Value {
        report(self.run(&["doctor", "session-doctor", "--json"]))
    }

    fn claim(&self, error: Option<&str>) {
        fs::write(self.directory.join("turn.claim"), "123-456-0\n").unwrap();
        fs::create_dir(self.directory.join("requests")).unwrap();
        write(
            &self.directory.join("requests/123-456-0.json"),
            &support::receipt("request-exact", "123-456-0", "event-1.json"),
        );
        write(
            &self.directory.join("status.json"),
            &status("working", 3, error),
        );
    }
}

fn report(output: Output) -> Value {
    let report = success(output);
    assert_eq!(report["ok"], true);
    report
}
fn check<'a>(report: &'a Value, id: &str) -> &'a Value {
    report["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["id"] == id)
        .unwrap()
}
#[test]
fn diagnostics_preserve_uncertain_delivery_and_address_the_exact_request() {
    let fixture = Fixture::new("claude");
    fixture.claim(Some("delivery could not be confirmed"));
    write(
        &fixture.directory.join("claude-settings.json"),
        &json!({"crossSessionInbound":"accept"}),
    );
    let before = entries(fixture.root.path());
    let value = fixture.doctor();
    assert_eq!(check(&value, "turn")["availability"], "unknown");
    assert_eq!(check(&value, "turn")["reason_code"], "delivery_unconfirmed");
    assert_eq!(
        check(&value, "turn")["next_action"],
        "tabcli result session-doctor --request request-exact --json"
    );
    assert_eq!(check(&value, "claude_messaging")["availability"], "unknown");
    assert_eq!(
        check(&value, "claude_inbound_setting")["reason_code"],
        "claude_inbound_configured"
    );
    assert_eq!(value["configured"]["model"], "recorded-model");
    assert_eq!(entries(fixture.root.path()), before);
}

#[test]
fn active_and_recovery_states_are_diagnosed_without_repair() {
    let fixture = Fixture::new("codex");
    fixture.claim(None);
    assert_eq!(
        check(&fixture.doctor(), "turn")["reason_code"],
        "turn_in_progress"
    );
    write(
        &fixture.directory.join("turn.completion.json"),
        &json!({
            "schema":1,"claim_token":"123-456-0","event_file":"event-1.json",
            "event":{"provider":"codex","message":"not published","error":null,
                "provider_session_id":null,"turn_id":null,"created_unix_ms":4},
            "status_error":null,"status_state":"ready"
        }),
    );
    let before = entries(fixture.root.path());
    let value = fixture.doctor();
    assert_eq!(
        check(&value, "completion")["reason_code"],
        "recovery_required"
    );
    assert_eq!(
        check(&value, "completion")["next_command"],
        json!([
            "tabcli",
            "sessions",
            "--workspace",
            fixture.root.path(),
            "--json"
        ])
    );
    assert_eq!(entries(fixture.root.path()), before);
}

#[test]
fn codex_terminal_diagnosis_keeps_state_identity_and_strict_reread_policy() {
    for (state, provenance) in [
        ("completed", Some("codex_transcript_task_complete")),
        ("failed", Some("codex_transcript_turn_aborted")),
        ("cancelled", Some("codex_notify")),
        ("completed", Some("future_signal")),
        ("completed", None),
        ("pending", Some("codex_notify")),
        ("invalid_utf8", Some("codex_notify")),
    ] {
        let fixture = Fixture::new("codex");
        fixture.claim(None);
        if state != "pending" {
            fs::remove_file(fixture.directory.join("turn.claim")).unwrap();
        }
        // Joined as production joins it: the reason below compares this path's text.
        let event_path = fixture.directory.join("events").join("event-1.json");
        write(
            &event_path,
            &json!({
                "provider":"codex", "message":"answer", "provenance":provenance,
                "provider_session_id":null, "turn_id":null, "created_unix_ms":7,
                "error":if matches!(state, "failed" | "cancelled") { Some("failure") } else { None },
                "cancelled":state == "cancelled"
            }),
        );
        if state == "invalid_utf8" {
            let mut bytes = fs::read(&event_path).unwrap();
            let at = bytes.windows(6).position(|part| part == b"answer").unwrap();
            bytes[at] = 0xff;
            fs::write(&event_path, bytes).unwrap();
            // The ordinary result query reads the event strictly too: it reports the event
            // unreadable instead of a repaired success.
            let ordinary = fixture.run(&[
                "result",
                "session-doctor",
                "--request",
                "request-exact",
                "--json",
            ]);
            assert!(!ordinary.status.success());
            let text = format!(
                "{}{}",
                String::from_utf8_lossy(&ordinary.stdout),
                String::from_utf8_lossy(&ordinary.stderr)
            );
            assert!(
                text.contains("stream did not contain valid UTF-8"),
                "{text}"
            );
        }
        let before = entries(fixture.root.path());
        let value = fixture.doctor();
        let terminal = &check(&value, "codex_lifecycle")["evidence"]["terminal_outcome"];
        if state == "invalid_utf8" {
            // The request's observation reads the event strictly and reports it unreadable
            // before the diagnosis's own strict re-read; the reason is that read error's
            // outer context, as for every other unreadable event.
            assert_eq!(terminal["observation"], "unavailable");
            assert_eq!(
                terminal["reason"],
                format!("failed to read {}", event_path.display()),
                "{terminal}"
            );
        } else if state == "pending" || provenance.is_none() {
            assert_eq!(terminal, &json!({"observation":"not_observed"}));
        } else {
            let kind = match provenance.unwrap() {
                "codex_transcript_task_complete" => "task_complete",
                "codex_transcript_turn_aborted" => "turn_aborted",
                "codex_notify" => "agent-turn-complete",
                _ => "not_observed",
            };
            assert_eq!(
                terminal,
                &json!({"observation":"observed", "record":{
                    "request_id":"request-exact", "event_id":"event-1.json", "request_state":state,
                    "provenance":provenance, "kind":kind, "created_unix_ms":7
                }})
            );
        }
        assert_eq!(entries(fixture.root.path()), before, "{state}");
    }
}

#[test]
fn partial_record_diagnostics_keep_independent_evidence_and_check_order() {
    for damaged in [
        "none",
        "cancel.json",
        "hold.json",
        "native-session.json",
        "terminal.closed.json",
        "manifest.json",
    ] {
        let fixture = Fixture::new("pi");
        fs::File::create(fixture.directory.join("turn.claim.lock")).unwrap();
        fs::write(fixture.directory.join("status.json"), "{").unwrap();
        write(
            &fixture.directory.join("cancel.json"),
            &json!({
                "schema":1, "request_id":"request-exact", "claim_token":"123-456-0", "created_unix_ms":1
            }),
        );
        write(
            &fixture.directory.join("hold.json"),
            &json!({"held":true, "created_unix_ms":1}),
        );
        write(
            &fixture.directory.join("native-session.json"),
            &json!({"pid":0, "managed_session_id":"session-doctor"}),
        );
        write(
            &fixture.directory.join("terminal.closed.json"),
            &json!({"consumed":true}),
        );
        if damaged != "none" {
            fs::write(fixture.directory.join(damaged), "{").unwrap();
        }
        let before = entries(fixture.root.path());
        let value = fixture.doctor();
        let rows = value["checks"].as_array().unwrap();
        assert_eq!(
            rows.iter()
                .skip(1)
                .take(10)
                .map(|row| row["id"].as_str().unwrap())
                .collect::<Vec<_>>(),
            [
                "session_records",
                "session_state",
                "turn",
                "completion",
                "launch_stage",
                "cancel",
                "origin",
                "owner",
                "terminal_record",
                "hold"
            ],
            "{damaged}"
        );
        assert_eq!(
            check(&value, "session_records")["reason_code"],
            "records_unreadable"
        );
        assert_eq!(
            check(&value, "cancel")["reason_code"],
            if damaged == "cancel.json" {
                "cancel_unreadable"
            } else {
                "cancel_recorded"
            },
            "{damaged}"
        );
        assert_eq!(
            check(&value, "hold")["reason_code"],
            if damaged == "hold.json" {
                "hold_unreadable"
            } else {
                "session_held"
            },
            "{damaged}"
        );
        assert_eq!(
            check(&value, "owner")["reason_code"],
            if damaged == "native-session.json" {
                "owner_unreadable"
            } else {
                "owner_exited"
            },
            "{damaged}"
        );
        assert_eq!(
            check(&value, "terminal_record")["reason_code"],
            if damaged == "terminal.closed.json" {
                "terminal_tombstone_unreadable"
            } else {
                "terminal_consumed"
            },
            "{damaged}"
        );
        assert_eq!(value["configured"].is_null(), damaged == "manifest.json");
        assert_eq!(value["observations"], json!({}));
        assert_eq!(entries(fixture.root.path()), before, "{damaged}");
    }
}

#[test]
fn missing_corrupt_and_locked_records_produce_unknown_without_writes() {
    let fixture = Fixture::new("claude");
    let absent = report(fixture.run(&["doctor", "session-absent", "--json"]));
    assert_eq!(
        check(&absent, "session_records")["reason_code"],
        "session_unavailable"
    );
    // The origin is reported as unobserved, not omitted.
    assert_eq!(check(&absent, "origin")["availability"], "unknown");
    assert_eq!(check(&absent, "origin")["reason_code"], "origin_unverified");
    assert!(!fixture.root.path().join("session-absent").exists());
    let lock = fs::File::create(fixture.directory.join("turn.claim.lock")).unwrap();
    let before = entries(fixture.root.path());
    lock.lock().unwrap();
    let value = fixture.doctor();
    assert_eq!(check(&value, "session_records")["availability"], "unknown");
    assert_eq!(
        check(&value, "session_records")["reason_code"],
        "records_busy"
    );
    for id in ["turn", "completion", "session_state"] {
        assert_eq!(check(&value, id)["availability"], "unknown");
    }
    // Windows locks also prevent a second handle from reading the locked bytes.
    drop(lock);
    assert_eq!(entries(fixture.root.path()), before);
    fs::write(fixture.directory.join("status.json"), "not json").unwrap();
    let before = entries(fixture.root.path());
    assert_eq!(
        check(&fixture.doctor(), "session_records")["reason_code"],
        "records_unreadable"
    );
    assert_eq!(entries(fixture.root.path()), before);
}

#[test]
fn owner_missing_dead_or_bound_elsewhere_is_not_reported_as_live() {
    let fixture = Fixture::new("pi");
    assert_eq!(check(&fixture.doctor(), "owner")["availability"], "unknown");
    write(
        &fixture.directory.join("native-session.json"),
        &json!({"pid":0,"managed_session_id":"session-doctor"}),
    );
    assert_eq!(
        check(&fixture.doctor(), "owner")["reason_code"],
        "owner_exited"
    );
    write(
        &fixture.directory.join("native-session.json"),
        &json!({"pid":std::process::id(),"managed_session_id":"session-unrelated"}),
    );
    assert_eq!(
        check(&fixture.doctor(), "owner")["reason_code"],
        "owner_session_mismatch"
    );
    fs::write(fixture.directory.join("native-session.json"), "bad owner").unwrap();
    assert_eq!(check(&fixture.doctor(), "owner")["availability"], "unknown");
}

/// B3: macOS refuses to inspect a PID beyond its range, so a bound record with a recorded
/// birth has an Unknown attestation beside a false PID hint. It is unverified, not exited.
#[cfg(target_os = "macos")]
#[test]
fn an_unknown_owner_attestation_is_unverified_whatever_its_pid_hint() {
    let fixture = Fixture::new("pi");
    write(
        &fixture.directory.join("native-session.json"),
        &json!({"pid": u32::MAX, "managed_session_id": "session-doctor",
            "process_start_seconds": 10, "process_start_microseconds": 20}),
    );
    let before = entries(fixture.root.path());
    let value = fixture.doctor();
    let owner = check(&value, "owner");
    assert_eq!(owner["availability"], "unknown");
    assert_eq!(owner["reason_code"], "owner_unverified");
    assert_eq!(owner["evidence"]["process_alive"], false);
    assert!(owner["evidence"]["identity_matches"].is_null());
    assert!(
        owner["evidence"]["error"]
            .as_str()
            .unwrap()
            .contains("PID is out of range")
    );
    assert_eq!(entries(fixture.root.path()), before);
}

#[test]
fn provider_fallbacks_and_unreadable_request_index_remain_explicit() {
    for provider in ["agy", "pi"] {
        let fixture = Fixture::new(provider);
        fs::create_dir(fixture.directory.join("requests")).unwrap();
        fs::write(
            fixture.directory.join("requests/123-456-0.json"),
            "bad receipt",
        )
        .unwrap();
        let value = fixture.doctor();
        assert_eq!(
            check(&value, &format!("{provider}_follow_up"))["reason_code"],
            format!("{provider}_terminal_fallback")
        );
        assert_eq!(check(&value, "request_index")["availability"], "unknown");
    }
}

// A session without a terminal record: off macOS the platform alone rules the probe out.
#[test]
fn a_session_without_a_terminal_record_probes_no_shell_off_macos() {
    let fixture = Fixture::new("pi");
    let value = report(fixture.run(&["doctor", "session-doctor", "--probe", "--json"]));
    assert_eq!(
        check(&value, "shell_environment")["reason_code"],
        if cfg!(target_os = "macos") {
            "shell_environment_probe_context_unavailable"
        } else {
            "shell_environment_probe_not_applicable"
        }
    );
}

#[test]
fn doctor_requires_an_explicit_unambiguous_target() {
    let fixture = Fixture::new("codex");
    for args in [
        vec!["doctor"],
        vec!["doctor", "../session-doctor"],
        vec!["doctor", "session-doctor", "--provider", "codex"],
        vec!["doctor", "--provider", "codex", "--probe", "--probe"],
        vec!["doctor", "session-doctor", "session-other"],
        vec!["doctor", "--provider", "other"],
    ] {
        assert!(!fixture.run(&args).status.success(), "{args:?}");
    }
}

#[cfg(unix)]
#[test]
fn only_opt_in_probe_executes_local_cli_and_keeps_session_records_identical() {
    use std::os::unix::fs::PermissionsExt;
    let fixture = Fixture::new("codex");
    let executable = fixture.root.path().join("provider");
    // Each invocation logs its argument count, first and last argument outside the root, at
    // the path the environment names.
    let calls = tempfile::tempdir().unwrap();
    let log = calls.path().join("calls");
    let env = [("PROVIDER_CALL_LOG", log.to_str())];
    fs::write(&executable, "#!/bin/sh\nfor last; do :; done\nprintf '%s %s %s\\n' \"$#\" \"$1\" \"$last\" >> \"$PROVIDER_CALL_LOG\"\ncase \"$*\" in\n--version) printf 'codex-cli 0.153.2\\n';;\n'app-server daemon version') printf '{\"status\":\"running\",\"appServerVersion\":\"0.153.2\"}\\n';;\n*) exit 99;;\nesac\n").unwrap();
    let logged = || fs::read_to_string(&log).unwrap_or_default();
    fs::set_permissions(&executable, fs::Permissions::from_mode(0o700)).unwrap();
    write(
        &fixture.directory.join("events/event-1.json"),
        &json!({
            "provider":"codex","message":"complete","error":null,
            "provider_session_id":"00000000-0000-0000-0000-000000000123","turn_id":"turn-1","created_unix_ms":3
        }),
    );
    let before = entries(fixture.root.path());
    let passive = report(fixture.run_with_env(&["doctor", "session-doctor", "--json"], &env));
    assert_eq!(
        check(&passive, "provider_version")["availability"],
        "unknown"
    );
    assert_eq!(
        check(&passive, "codex_daemon")["reason_code"],
        "probe_not_requested"
    );
    assert_eq!(logged(), "");
    let value =
        report(fixture.run_with_env(&["doctor", "session-doctor", "--probe", "--json"], &env));
    // The version, the daemon version and the hook-trust app-server, nothing else.
    assert_eq!(
        logged(),
        "1 --version --version\n3 app-server version\n3 -c app-server\n"
    );
    assert_eq!(
        check(&value, "provider_version")["reason_code"],
        "version_supported"
    );
    assert_eq!(
        check(&value, "codex_daemon")["reason_code"],
        "codex_daemon_compatible"
    );
    assert_eq!(
        check(&value, "codex_thread")["reason_code"],
        "codex_thread_recorded"
    );
    assert_eq!(entries(fixture.root.path()), before);
}

#[cfg(unix)]
#[test]
fn default_never_invokes_provider_even_when_executable_would_mutate_state() {
    use std::os::unix::fs::PermissionsExt;
    let fixture = Fixture::new("claude");
    let executable = fixture.root.path().join("provider");
    fs::write(
        &executable,
        "#!/bin/sh\nprintf called > \"$0.called\"\nexit 99\n",
    )
    .unwrap();
    fs::set_permissions(&executable, fs::Permissions::from_mode(0o700)).unwrap();
    let before = entries(fixture.root.path());
    fixture.doctor();
    assert_eq!(entries(fixture.root.path()), before);
}

#[test]
fn provider_only_diagnostics_do_not_create_or_scan_a_session_store() {
    let root = tempfile::tempdir().unwrap();
    let missing = root.path().join("absent-store");
    let value = report(
        Command::new(env!("CARGO_BIN_EXE_tabcli"))
            .args(["doctor", "--provider", "claude", "--json"])
            .env("AGENT_BRIDGE_NATIVE_STATE_DIR", &missing)
            .output()
            .unwrap(),
    );
    assert!(value["session"].is_null());
    assert_eq!(check(&value, "claude_messaging")["availability"], "unknown");
    for id in ["claude_completion", "claude_completion_diagnostic"] {
        assert_eq!(check(&value, id)["reason_code"], "session_required");
        assert_eq!(check(&value, id)["evidence"]["source"], "no_session_scope");
    }
    // A session relation has no meaning without a session.
    assert!(
        !value["checks"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c["id"] == "origin")
    );
    assert!(!missing.exists());
}

#[cfg(unix)]
#[test]
fn probe_does_not_hold_the_completion_lifecycle_lock() {
    use std::{
        os::unix::fs::PermissionsExt,
        process::Stdio,
        thread,
        time::{Duration, Instant},
    };
    let fixture = Fixture::new("claude");
    let executable = fixture.root.path().join("provider");
    fs::write(
        &executable,
        r#"#!/bin/sh
test "$1" = --version || exit 99
: > "$AB_DOCTOR_TEST_DIR/probe-started"
while test ! -f "$AB_DOCTOR_TEST_DIR/probe-release"; do sleep 0.02; done
printf '2.1.302\n'
"#,
    )
    .unwrap();
    fs::set_permissions(&executable, fs::Permissions::from_mode(0o700)).unwrap();
    let lock = fs::File::create(fixture.directory.join("turn.claim.lock")).unwrap();
    let before = entries(&fixture.directory);
    let mut child = Command::new(env!("CARGO_BIN_EXE_tabcli"))
        .args(["doctor", "session-doctor", "--probe", "--json"])
        .env("AGENT_BRIDGE_NATIVE_STATE_DIR", fixture.root.path())
        .env("ZDOTDIR", fixture.root.path())
        .env("AB_DOCTOR_TEST_DIR", fixture.root.path())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while !fixture.root.path().join("probe-started").exists() {
        if child.try_wait().unwrap().is_some() || Instant::now() >= deadline {
            let _ = child.kill();
            panic!(
                "probe did not reach the handshake: {:?}",
                child.wait_with_output().unwrap()
            );
        }
        thread::sleep(Duration::from_millis(10));
    }
    // The probe is deliberately paused: this assertion does not depend on a fast CLI.
    let acquired = lock.try_lock().is_ok();
    if acquired {
        lock.unlock().unwrap();
    }
    fs::write(fixture.root.path().join("probe-release"), b"continue").unwrap();
    let value = report(child.wait_with_output().unwrap());
    assert!(acquired, "doctor blocked completion writers while probing");
    assert_eq!(
        check(&value, "provider_version")["reason_code"],
        "version_supported"
    );
    assert_eq!(entries(&fixture.directory), before);
}

#[cfg(unix)]
#[test]
fn missing_workspace_does_not_hide_the_installed_version_or_probe_another_daemon() {
    use std::os::unix::fs::PermissionsExt;
    let fixture = Fixture::new("codex");
    let executable = fixture.root.path().join("provider");
    fs::write(&executable, "#!/bin/sh\nif test \"$1\" = --version; then printf 'codex-cli 0.156.0\\n'; else printf called > \"$0.daemon-called\"; exit 99; fi\n").unwrap();
    fs::set_permissions(&executable, fs::Permissions::from_mode(0o700)).unwrap();
    let path = fixture.directory.join("manifest.json");
    let mut manifest: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    manifest["workspace"] = json!(fixture.root.path().join("removed-worktree"));
    write(&path, &manifest);
    let before = entries(fixture.root.path());
    let value = report(fixture.run(&["doctor", "session-doctor", "--probe", "--json"]));
    assert_eq!(
        check(&value, "provider_version")["reason_code"],
        "version_supported"
    );
    assert_eq!(check(&value, "workspace")["availability"], "unavailable");
    assert_eq!(
        check(&value, "codex_daemon")["reason_code"],
        "workspace_unavailable"
    );
    assert_eq!(entries(fixture.root.path()), before);
}

#[test]
fn terminal_close_markers_are_reported_without_consuming_or_resuming_them() {
    let fixture = Fixture::new("claude");
    write(
        &fixture.directory.join("terminal.closing.json"),
        &json!({
            "terminal":"herdr", "session_id":"owned-surface", "managed_session_id":"session-doctor"
        }),
    );
    let before = entries(fixture.root.path());
    assert_eq!(
        check(&fixture.doctor(), "terminal_record")["reason_code"],
        "terminal_close_in_progress"
    );
    assert_eq!(entries(fixture.root.path()), before);
    write(
        &fixture.directory.join("terminal.closed.json"),
        &json!({"consumed":true,"terminal":"herdr"}),
    );
    let before = entries(fixture.root.path());
    assert_eq!(
        check(&fixture.doctor(), "terminal_record")["reason_code"],
        "terminal_consumed"
    );
    assert_eq!(entries(fixture.root.path()), before);
    write(
        &fixture.directory.join("native-session.json"),
        &json!({"pid":0}),
    );
    let value = fixture.doctor();
    assert_eq!(
        check(&value, "owner")["reason_code"],
        "owner_unbound_legacy"
    );
    assert_eq!(check(&value, "owner")["evidence"]["process_alive"], false);
}

#[cfg(target_os = "macos")]
#[test]
fn legacy_iterm_handle_uses_the_existing_binding_contract() {
    let fixture = Fixture::new("claude");
    write(
        &fixture.directory.join("terminal.json"),
        &json!({"iterm_session_id":"legacy-surface"}),
    );
    assert_eq!(
        check(&fixture.doctor(), "terminal_record")["reason_code"],
        "terminal_record_found"
    );
    assert_eq!(check(&fixture.doctor(), "owner")["availability"], "unknown");
}

#[test]
fn claude_doctor_reports_inherited_claude_code_session_markers_without_changing_files() {
    let fixture = Fixture::new("claude");
    let before = entries(fixture.root.path());
    // The test process itself may run inside a Claude Code session, so every marker is
    // cleared first and only the two under test are reintroduced.
    const MARKERS: [&str; 14] = [
        "AI_AGENT",
        "CLAUDE_CODE_BRIDGE_SESSION_ID",
        "CLAUDE_CODE_CHILD_SESSION",
        "CLAUDECODE",
        "CLAUDE_CODE_SESSION_ID",
        "CLAUDE_PID",
        "CLAUDE_CODE_MESSAGING_SOCKET",
        "CLAUDE_CODE_MESSAGING_TOKEN",
        "CLAUDE_CODE_SESSION_ATTENDED",
        "CLAUDE_CODE_ENTRYPOINT",
        "CLAUDE_CODE_EXECPATH",
        "CLAUDE_EFFORT",
        "CODEX_COMPANION_SESSION_ID",
        "CODEX_COMPANION_TRANSCRIPT_PATH",
    ];
    let cleared = MARKERS.map(|marker| (marker, None));
    let mut inside_env = cleared.to_vec();
    inside_env.extend([
        ("CLAUDE_CODE_CHILD_SESSION", Some("1")),
        ("CLAUDECODE", Some("1")),
    ]);
    let inside = report(fixture.run_with_env(&["doctor", "session-doctor", "--json"], &inside_env));
    let markers = check(&inside, "claude_caller_markers");
    assert_eq!(markers["availability"], "available");
    assert_eq!(
        markers["reason_code"],
        "claude_caller_markers_removed_at_launch"
    );
    assert_eq!(
        markers["evidence"]["inherited"],
        json!(["CLAUDE_CODE_CHILD_SESSION", "CLAUDECODE"])
    );

    let outside = report(fixture.run_with_env(&["doctor", "session-doctor", "--json"], &cleared));
    assert_eq!(
        check(&outside, "claude_caller_markers")["reason_code"],
        "claude_caller_markers_absent"
    );
    assert_eq!(entries(fixture.root.path()), before);
}

#[test]
fn claude_doctor_reports_completion_records_without_attaching_them_to_a_request() {
    let fixture = Fixture::new("claude");
    fixture.claim(None);
    let legacy = fixture.doctor();
    assert_eq!(
        check(&legacy, "claude_completion")["reason_code"],
        "claude_completion_mode_absent"
    );
    assert_eq!(
        check(&legacy, "claude_completion_diagnostic")["reason_code"],
        "claude_completion_diagnostic_not_recorded"
    );
    write(
        &fixture.directory.join("claude-completion-mode.json"),
        &json!({"schema": 1, "mode": "native_v1",
            "reason": "macos_stable_2_1_302_or_newer", "claude_version": "2.1.302"}),
    );
    let pending = fixture.doctor();
    assert_eq!(
        check(&pending, "claude_completion")["reason_code"],
        "claude_completion_readiness_not_observed"
    );
    write(
        &fixture.directory.join("claude-mod-ready.json"),
        &json!({"schema": 1, "revision": 1, "conversation": "00000000-0000-4000-8000-000000000249"}),
    );
    write(
        &fixture.directory.join("claude-mod-diagnostic.json"),
        &json!({"schema": 1, "event": "turn.complete", "reason": "unbound \u{1b}[2J completion"}),
    );
    let before = entries(fixture.root.path());
    let value = fixture.doctor();
    let completion = check(&value, "claude_completion");
    assert_eq!(completion["availability"], "unknown");
    assert_eq!(
        completion["reason_code"],
        "claude_completion_readiness_recorded"
    );
    assert_eq!(completion["evidence"]["source"], "session_records");
    let diagnostic = check(&value, "claude_completion_diagnostic");
    assert_eq!(diagnostic["availability"], "unknown");
    assert_eq!(
        diagnostic["evidence"]["latest_diagnostic"]["reason"],
        "unbound \\u{1b}[2J completion"
    );
    // A request is pending, but the rejection names none and is not attributed to it.
    assert!(!diagnostic.to_string().contains("request-exact"));

    let human = fixture.run(&["doctor", "session-doctor"]);
    assert!(human.status.success());
    let stdout = String::from_utf8(human.stdout).unwrap();
    assert!(stdout.contains("[unknown] claude_completion (claude_completion_readiness_recorded)"));
    assert!(stdout.contains(
        "[unknown] claude_completion_diagnostic (claude_completion_diagnostic_recorded)"
    ));
    assert!(!stdout.contains('\u{1b}'));
    assert_eq!(entries(fixture.root.path()), before);
}

#[test]
fn reopen_marker_is_reported_with_its_release_condition_without_writes() {
    let fixture = Fixture::new("claude");
    let refused = fixture.root.path().join("session-reopened");
    fs::create_dir(&refused).unwrap();
    write(
        &refused.join("status.json"),
        &json!({"state":"failed", "generation":3, "updated_unix_ms":3, "exit_code":null,
            "error":"reopen refused (reopen-conflict): held by pid 4242"}),
    );
    let marker = |reopened_by: Value| {
        write(
            &fixture.directory.join("reopen.marker.json"),
            &json!({"schema":1, "claim":"1-2-3",
                "provider_session_id":"6928ca1c-1234-4abc-8def-0123456789ab",
                "reopened_by":reopened_by, "created_unix_ms":1}),
        );
    };
    let refusal = |gate: &str, cleanup: Option<&str>| {
        write(
            &refused.join("reopen.refusal.json"),
            &json!({"schema":2, "phase":"launch", "gate":gate,
                "detail":"detected; no prompt was delivered", "created_unix_ms":2,
                "cleanup":cleanup, "cleanup_detail":cleanup.map(|_| "no owner record")}),
        );
    };
    let observe = |reason: &str, availability: &str| -> Value {
        let before = entries(fixture.root.path());
        let value = fixture.doctor();
        assert_eq!(entries(fixture.root.path()), before, "{reason}");
        let check = check(&value, "reopen_marker");
        assert_eq!(check["reason_code"], reason, "{check}");
        assert_eq!(check["availability"], availability, "{check}");
        check.clone()
    };
    assert!(
        fixture.doctor()["checks"]
            .as_array()
            .unwrap()
            .iter()
            .all(|check| check["id"] != "reopen_marker"),
        "a session without a marker has no marker check"
    );
    marker(Value::Null);
    observe("reopen_in_progress", "unavailable");
    for (target, detail) in [
        ("../session-reopened", "invalid session id"),
        ("session-missing", "records of session-missing are missing"),
    ] {
        marker(json!(target));
        let consumed = observe("reopen_marker_consumed", "unavailable");
        assert_eq!(consumed["evidence"]["reopened_by"], target);
        assert_eq!(consumed["evidence"]["gate"], Value::Null);
        assert_eq!(consumed["evidence"]["cleanup"], Value::Null);
        assert!(
            consumed["detail"].as_str().unwrap().contains(detail),
            "{consumed}"
        );
        assert!(
            !consumed["detail"]
                .as_str()
                .unwrap()
                .contains("recorded no launch refusal")
        );
    }
    marker(json!("session-reopened"));
    let consumed = observe("reopen_marker_consumed", "unavailable");
    assert_eq!(consumed["evidence"]["reopened_by"], "session-reopened");
    assert_eq!(consumed["evidence"]["gate"], Value::Null);
    refusal("reopen-conflict", Some("pending"));
    let retained = observe("reopen_marker_retained", "unavailable");
    assert_eq!(retained["evidence"]["gate"], "reopen-conflict");
    assert_eq!(retained["evidence"]["recorded_cleanup"], "pending");
    assert!(
        retained["evidence"]["cleanup"]
            .as_str()
            .unwrap()
            .contains("no provider process record"),
        "{retained}"
    );
    assert!(
        retained["detail"]
            .as_str()
            .unwrap()
            .contains("until the provider process of session-reopened is verified gone"),
        "{retained}"
    );
    // A dead launch wrapper and a closed surface are not evidence while the recorded
    // provider process (this test process stands in for it) is still running.
    write(
        &refused.join("native-session.json"),
        &json!({"pid":0, "managed_session_id":"session-reopened"}),
    );
    write(
        &refused.join("status.json"),
        &json!({"state":"closed", "generation":4, "updated_unix_ms":4, "exit_code":null,
            "error":"reopen refused (reopen-conflict): held by pid 4242"}),
    );
    write(
        &refused.join("closed.json"),
        &json!({"state":"closed", "generation":4, "updated_unix_ms":4, "exit_code":null,
            "error":null}),
    );
    write(
        &refused.join("terminal.closed.json"),
        &json!({"consumed":true}),
    );
    let provider_record = |pid: u32| {
        write(
            &refused.join("provider-process.json"),
            &json!({"schema":1, "managed_session_id":"session-reopened", "pid":pid,
                "spawned_unix_ms":2}),
        );
    };
    provider_record(std::process::id());
    let retained = observe("reopen_marker_retained", "unavailable");
    assert_eq!(
        retained["evidence"]["cleanup"],
        format!(
            "the refused launch may still hold the conversation: provider process {} of refused session session-reopened is still running",
            std::process::id()
        )
    );
    provider_record(0);
    let reconcilable = observe("reopen_marker_reconcilable", "available");
    assert_eq!(
        reconcilable["evidence"]["cleanup"],
        "provider process 0 is verified gone (it has exited) and the refused session's surface was closed"
    );
    fs::write(refused.join("provider-process.json"), "not json").unwrap();
    let unverified = observe("reopen_marker_unverified", "unknown");
    assert_eq!(unverified["evidence"]["gate"], "reopen-conflict");
    assert_eq!(unverified["evidence"]["cleanup"], Value::Null);
    assert!(
        unverified["detail"]
            .as_str()
            .unwrap()
            .contains("Cleanup could not be verified")
    );
    fs::remove_file(refused.join("provider-process.json")).unwrap();
    fs::remove_file(refused.join("native-session.json")).unwrap();
    refusal("provider-unsupported", None);
    let reconcilable = observe("reopen_marker_reconcilable", "available");
    assert_eq!(
        reconcilable["evidence"]["cleanup"],
        "no provider process was spawned"
    );
    assert_eq!(reconcilable["evidence"]["recorded_cleanup"], Value::Null);
    fs::write(fixture.directory.join("reopen.marker.json"), "not json").unwrap();
    observe("reopen_marker_unreadable", "unknown");
}

#[derive(Clone, Copy)]
enum ReopenTargetLock {
    Absent,
    Available,
    Busy,
}

fn check_failed_reopen_lock(
    lock_state: ReopenTargetLock,
    availability: &str,
    reason: &str,
) -> Value {
    const TARGET: &str = "session-refused";
    let fixture = Fixture::new("claude");
    let closed = status("closed", 3, None);
    write(&fixture.directory.join("status.json"), &closed);
    write(&fixture.directory.join("closed.json"), &closed);
    write(
        &fixture.directory.join("reopen.marker.json"),
        &json!({"schema":1, "claim":"1-2-3",
            "provider_session_id":"6928ca1c-1234-4abc-8def-0123456789ab",
            "reopened_by":TARGET, "created_unix_ms":1}),
    );

    let target = fixture.root.path().join(TARGET);
    fs::create_dir_all(target.join("events")).unwrap();
    write(
        &target.join("manifest.json"),
        &manifest(
            TARGET,
            "claude",
            &fixture.root.path().join("provider"),
            "2.1.280",
            fixture.root.path(),
            "refused reopen fixture",
        ),
    );
    write(&target.join("status.json"), &status("failed", 3, None));
    write(
        &target.join("reopen.refusal.json"),
        &json!({"schema":3, "phase":"launch", "gate":"launch-failed",
            "detail":"launch refused", "created_unix_ms":3, "claim_token":"1-2-4"}),
    );
    write(
        &target.join("launch.json"),
        &json!({"schema":1, "claim_token":"1-2-4", "deadline_unix_ms":2, "phase":"pending"}),
    );
    write(
        &target.join("hold.json"),
        &json!({"held":true, "created_unix_ms":4}),
    );
    let lock_path = target.join("turn.claim.lock");
    let existing_lock = !matches!(lock_state, ReopenTargetLock::Absent);
    if existing_lock {
        fs::write(&lock_path, b"existing lock").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&lock_path, fs::Permissions::from_mode(0o644)).unwrap();
        }
    }
    let snapshot = || {
        entries(&target)
            .into_iter()
            .map(|(path, bytes)| {
                #[cfg(unix)]
                let mode = {
                    use std::os::unix::fs::PermissionsExt;
                    fs::metadata(&path).unwrap().permissions().mode()
                };
                #[cfg(not(unix))]
                let mode = fs::metadata(&path).unwrap().permissions().readonly();
                (path, (bytes, mode))
            })
            .collect::<std::collections::BTreeMap<_, _>>()
    };
    let inspect = || success(fixture.run(&["inspect", TARGET, "--json"]));
    let before = inspect();
    let (tell_state, tell_reason) = if existing_lock {
        ("refused", "session_held")
    } else {
        ("unknown", "lifecycle_lock_absent")
    };
    let tell = &before["capabilities"]["tell"];
    assert_eq!(tell["state"], tell_state);
    assert_eq!(tell["reason"], tell_reason);
    let records = snapshot();
    let doctor = if matches!(lock_state, ReopenTargetLock::Busy) {
        let lock = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&lock_path)
            .unwrap();
        lock.try_lock().unwrap();
        fixture.doctor()
    } else {
        fixture.doctor()
    };
    let after = snapshot();
    assert!(
        after.keys().eq(records.keys()),
        "doctor changed the directory entries: {:?} -> {:?}",
        records.keys(),
        after.keys()
    );
    for (path, (bytes, mode)) in records {
        assert_eq!(after[&path].0, bytes, "bytes of {}", path.display());
        assert_eq!(after[&path].1, mode, "mode of {}", path.display());
    }
    assert_eq!(&inspect()["capabilities"]["tell"], tell);
    let marker = check(&doctor, "reopen_marker");
    assert_eq!(marker["availability"], availability, "{marker}");
    assert_eq!(marker["reason_code"], reason, "{marker}");
    marker.clone()
}

#[test]
fn doctor_leaves_absent_lifecycle_lock_absent() {
    let marker = check_failed_reopen_lock(
        ReopenTargetLock::Absent,
        "unknown",
        "reopen_marker_unverified",
    );
    assert_eq!(
        marker["detail"],
        "The reopen as session-refused was refused at launch (gate launch-failed). Cleanup could not be verified: the target has no lifecycle lock file available. Doctor does not create one. The next reopen attempts to acquire the lock and checks whether the marker can be released."
    );
}

#[test]
fn doctor_preserves_existing_lifecycle_lock() {
    check_failed_reopen_lock(
        ReopenTargetLock::Available,
        "available",
        "reopen_marker_reconcilable",
    );
}

#[test]
fn doctor_reports_busy_lifecycle_lock_without_writes() {
    check_failed_reopen_lock(
        ReopenTargetLock::Busy,
        "unavailable",
        "reopen_marker_retained",
    );
}

// Every provider's version probe removes both callers' identities. Non-Claude probes
// retain Claude execution hints; Claude's existing full removal list still removes them.
#[cfg(unix)]
#[test]
fn version_probes_drop_the_adapters_environment_removals() {
    use std::os::unix::fs::PermissionsExt;
    for provider in ["claude", "codex", "agy", "pi"] {
        let fixture = Fixture::new(provider);
        let executable = fixture.root.path().join("provider");
        fs::write(
            &executable,
            r#"#!/bin/sh
if [ -n "${CODEX_THREAD_ID}${CLAUDE_CODE_CHILD_SESSION}${CODEX_COMPANION_SESSION_ID}${CLAUDE_CODE_MESSAGING_TOKEN}" ]; then
  echo 'inherited caller identity'; exit 0
fi
if [ "$AB_EXPECT_CLAUDE_HINTS" = yes ]; then
  if [ "$AI_AGENT" != 'fixture-ai' ] || [ "$CLAUDE_EFFORT" != 'fixture-effort' ] ||
     [ "$CLAUDE_CODE_ENTRYPOINT" != 'fixture-entrypoint' ] || [ "$CLAUDE_CODE_EXECPATH" != 'fixture-execpath' ]; then
    echo 'lost execution hint'; exit 0
  fi
elif [ -n "${AI_AGENT}${CLAUDE_EFFORT}${CLAUDE_CODE_ENTRYPOINT}${CLAUDE_CODE_EXECPATH}" ]; then
  echo 'changed Claude full removal list'; exit 0
fi
echo '2.1.302 (Claude Code)'
"#,
        )
        .unwrap();
        fs::set_permissions(&executable, fs::Permissions::from_mode(0o700)).unwrap();
        let report = report(fixture.run_with_env(
            &["doctor", "session-doctor", "--probe", "--json"],
            &[
                ("CLAUDE_CODE_CHILD_SESSION", Some("1")),
                ("CODEX_THREAD_ID", Some("caller-thread")),
                ("CODEX_COMPANION_SESSION_ID", Some("caller-companion")),
                ("CLAUDE_CODE_MESSAGING_TOKEN", Some("synthetic-inbox-token")),
                ("AI_AGENT", Some("fixture-ai")),
                ("CLAUDE_EFFORT", Some("fixture-effort")),
                ("CLAUDE_CODE_ENTRYPOINT", Some("fixture-entrypoint")),
                ("CLAUDE_CODE_EXECPATH", Some("fixture-execpath")),
                (
                    "AB_EXPECT_CLAUDE_HINTS",
                    Some(if provider == "claude" { "no" } else { "yes" }),
                ),
            ],
        ));
        let version = check(&report, "provider_version");
        assert_eq!(
            version["evidence"]["current_version"], "2.1.302 (Claude Code)",
            "{provider}: {version}"
        );
        assert_eq!(
            version["reason_code"], "version_supported",
            "{provider}: {version}"
        );
    }
}

#[cfg(unix)]
#[test]
fn claude_version_probe_requires_stable_native_completion_version() {
    use std::os::unix::fs::PermissionsExt;

    for (version, availability, reason) in [
        ("2.1.301", "unavailable", "version_unsupported"),
        ("2.1.309-beta.1", "unavailable", "version_unsupported"),
        ("2.1.302", "available", "version_supported"),
        ("2.1.309", "available", "version_supported"),
    ] {
        let fixture = Fixture::new("claude");
        let executable = fixture.root.path().join("provider");
        let current = format!("{version} (Claude Code)");
        fs::write(
            &executable,
            format!(
                "#!/bin/sh\n[ \"$#\" -eq 1 ] && [ \"$1\" = '--version' ] || exit 99\nprintf '%s' '{current}'\n"
            ),
        )
        .unwrap();
        fs::set_permissions(&executable, fs::Permissions::from_mode(0o700)).unwrap();
        let before = entries(&fixture.directory);
        let value = report(fixture.run(&["doctor", "session-doctor", "--probe", "--json"]));
        let check = check(&value, "provider_version");
        assert_eq!(check["availability"], availability, "{version}");
        assert_eq!(check["reason_code"], reason, "{version}");
        assert_eq!(check["evidence"]["current_version"], current);
        assert_eq!(entries(&fixture.directory), before);
    }
}

#[cfg(unix)]
#[test]
fn version_probe_preserves_text_classification_and_scope() {
    use std::os::unix::fs::PermissionsExt;

    for (status, stdout, stderr, availability, reason, expected) in [
        (
            0,
            "agy 1.1.12",
            "agy 1.1.11",
            "available",
            "version_supported",
            Some("agy 1.1.12"),
        ),
        (
            0,
            " \t\n",
            "agy 1.1.12",
            "available",
            "version_supported",
            Some("agy 1.1.12"),
        ),
        (
            0,
            "agy 1.1.11",
            "agy 1.1.12",
            "unavailable",
            "version_unsupported",
            Some("agy 1.1.11"),
        ),
        (
            0,
            "development build",
            "agy 1.1.12",
            "unknown",
            "version_unrecognized",
            Some("development build"),
        ),
        (
            0,
            " \t\n",
            " \r\n",
            "unknown",
            "version_unrecognized",
            Some(""),
        ),
        (
            7,
            "agy 1.1.12",
            "failed",
            "unknown",
            "version_probe_failed",
            None,
        ),
    ] {
        let fixture = Fixture::new("agy");
        let executable = fixture.root.path().join("provider");
        fs::write(&executable, format!(
            "#!/bin/sh\n[ \"$#\" -eq 1 ] && [ \"$1\" = '--version' ] || exit 99\nprintf '%s' '{stdout}'\nprintf '%s' '{stderr}' >&2\nexit {status}\n"
        )).unwrap();
        fs::set_permissions(&executable, fs::Permissions::from_mode(0o700)).unwrap();
        let before = entries(&fixture.directory);
        let value = report(fixture.run(&["doctor", "session-doctor", "--probe", "--json"]));
        let version = check(&value, "provider_version");
        assert_eq!(version["availability"], availability);
        assert_eq!(version["reason_code"], reason);
        assert_eq!(value["scope"]["current_version"], json!(expected));
        if let Some(expected) = expected {
            assert_eq!(version["evidence"]["current_version"], expected);
            assert_eq!(
                version["detail"],
                "Current CLI version; required minimum 1.1.12"
            );
            assert_eq!(
                version["next_action"],
                "CLI version is only one gate; inspect the provider-specific checks."
            );
        } else {
            assert_eq!(version["evidence"], Value::Null);
            assert_eq!(
                version["detail"],
                "Version probe exited with exit status: 7"
            );
            assert_eq!(
                version["next_action"],
                "Inspect the provider installation; a failed probe does not prove availability."
            );
        }
        assert_eq!(entries(&fixture.directory), before);
    }
}

#[test]
fn consent_diagnostics_preserve_raw_values_and_only_known_verified_is_available() {
    let fixture = Fixture::new("pi");
    let path = fixture.directory.join("workspace-consent.json");
    for raw in [
        "null",
        "true",
        "42",
        "\"verified\"",
        "[\"verified\"]",
        "{}",
        r#"{"state":42,"extra":"kept"}"#,
        r#"{"state":"future","applied":"future-marker"}"#,
        r#"{"state":"verified","extra":{"kept":true}}"#,
        "{",
    ] {
        fs::write(&path, raw).unwrap();
        let before = entries(fixture.root.path());
        let expected = serde_json::from_str::<Value>(raw)
            .unwrap_or_else(|error| json!({"state":"unreadable", "detail":error.to_string()}));
        let value = fixture.doctor();
        let consent = check(&value, "workspace_consent");
        assert_eq!(consent["evidence"], expected, "{raw}");
        assert_eq!(value["scope"]["consent_state"], expected["state"], "{raw}");
        assert_eq!(
            consent["availability"],
            if expected["state"] == "verified" {
                "available"
            } else {
                "unknown"
            },
            "{raw}"
        );
        assert_eq!(entries(fixture.root.path()), before, "{raw}");
    }
}

#[test]
fn scope_reports_launch_inputs_and_reuses_consent_observation() {
    let fixture = Fixture::new("pi");
    let path = fixture.directory.join("manifest.json");
    let mut manifest: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    manifest["provider_path"] = json!(env!("CARGO_BIN_EXE_tabcli"));
    manifest["effort"] = json!("high");
    write(&path, &manifest);
    write(
        &fixture.directory.join("workspace-consent.json"),
        &json!({"state":"verified", "provider":"pi"}),
    );
    let before = entries(fixture.root.path());
    let value = fixture.doctor();
    assert_eq!(
        value["scope"],
        json!({
            "session":"session-doctor", "provider":"pi",
            "executable":env!("CARGO_BIN_EXE_tabcli"), "executable_source":"launch_record",
            "current_version":null, "model":"recorded-model", "effort":"high",
            "workspace":fixture.root.path(), "probe":false, "probe_budget_ms":5000,
            "consent_state":"verified"
        })
    );
    assert_eq!(
        value["scope"]["consent_state"],
        check(&value, "workspace_consent")["evidence"]["state"]
    );
    assert_eq!(value["configured"]["provider_version_at_launch"], "0.84.1");
    assert_eq!(
        value["observations"],
        json!({
            "stored_state":"ready", "generation":2, "updated_unix_ms":2, "session_error":null,
            "active_request_id":null, "active_request_state":null, "recovery_required":false,
            "origin":null, "origin_observation":{"kind":"unknown", "request_id":null,
                "stored_state":null, "ended":null, "reason":"initial_request_unavailable",
                "detail":"no launch record names the initial request", "derived_from":"records"}
        })
    );
    assert_eq!(
        value["checks"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c["id"].as_str().unwrap())
            .collect::<Vec<_>>(),
        [
            "platform",
            "session_records",
            "session_state",
            "turn",
            "completion",
            "launch_stage",
            "cancel",
            "origin",
            "owner",
            "terminal_record",
            "hold",
            "provider_executable",
            "provider_version",
            "workspace",
            "workspace_consent",
            "pi_follow_up",
            "pi_provider_credentials",
            "shell_environment",
            "state_root"
        ]
    );
    let human = fixture.run(&["doctor", "session-doctor"]);
    assert!(human.status.success());
    assert!(
        String::from_utf8(human.stdout)
            .unwrap()
            .starts_with("scope: {")
    );
    assert_eq!(entries(fixture.root.path()), before);
}

#[test]
fn scope_keeps_unusable_launch_paths_null_without_path_substitution() {
    let fixture = Fixture::new("pi");
    let path = fixture.directory.join("manifest.json");
    let mut manifest: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    for (executable, reason) in [
        (PathBuf::from("relative-pi"), "executable_path_unverified"),
        (
            fixture.root.path().join("missing-pi"),
            "executable_unavailable",
        ),
    ] {
        manifest["provider_path"] = json!(executable);
        write(&path, &manifest);
        let before = entries(fixture.root.path());
        let value = report(fixture.run(&["doctor", "session-doctor", "--probe", "--json"]));
        assert_eq!(check(&value, "provider_executable")["reason_code"], reason);
        assert_eq!(
            check(&value, "provider_version")["reason_code"],
            "executable_unavailable"
        );
        assert!(value["scope"]["executable"].is_null());
        assert!(value["scope"]["executable_source"].is_null());
        assert!(value["scope"]["current_version"].is_null());
        assert_eq!(value["configured"]["provider_path"], json!(executable));
        assert_eq!(entries(fixture.root.path()), before);
    }
}

#[test]
fn scope_of_damaged_or_unrecognized_manifest_keeps_unknown_checks() {
    let fixture = Fixture::new("unrecognized");
    let value = fixture.doctor();
    assert!(value["scope"]["provider"].is_null());
    assert!(value["scope"]["executable"].is_null());
    assert_eq!(value["scope"]["workspace"], json!(fixture.root.path()));
    assert_eq!(
        check(&value, "provider")["reason_code"],
        "provider_unrecognized"
    );
    fs::write(fixture.directory.join("manifest.json"), "not json").unwrap();
    let before = entries(fixture.root.path());
    let value = fixture.doctor();
    assert_eq!(
        value["scope"],
        json!({
            "session":"session-doctor", "provider":null, "executable":null,
            "executable_source":null, "current_version":null, "model":null, "effort":null,
            "workspace":std::env::current_dir().unwrap(), "probe":false,
            "probe_budget_ms":5000, "consent_state":null
        })
    );
    for id in ["session_records", "session_state", "turn", "completion"] {
        assert_eq!(check(&value, id)["availability"], "unknown");
        assert_eq!(check(&value, id)["reason_code"], "records_unreadable");
    }
    assert_eq!(check(&value, "owner")["reason_code"], "owner_unverified");
    assert_eq!(
        check(&value, "terminal_record")["reason_code"],
        "terminal_record_missing"
    );
    assert_eq!(value["observations"], json!({}));
    assert_eq!(entries(fixture.root.path()), before);
}

#[cfg(unix)]
#[test]
fn scope_reports_resolved_path_and_only_successful_current_version() {
    use std::os::unix::fs::PermissionsExt;
    let fixture = Fixture::new("pi");
    let executable = fixture.root.path().join("pi");
    fs::write(&executable, "#!/bin/sh\nprintf '1.0.0\\n'\n").unwrap();
    fs::set_permissions(&executable, fs::Permissions::from_mode(0o700)).unwrap();
    let run = |probe: bool| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_tabcli"));
        command
            .args(["doctor", "--provider", "pi", "--json"])
            .env("ZDOTDIR", fixture.root.path())
            .env("PATH", fixture.root.path())
            .env(
                "AGENT_BRIDGE_NATIVE_STATE_DIR",
                fixture.root.path().join("absent-store"),
            )
            .current_dir(fixture.root.path());
        if probe {
            command.arg("--probe");
        }
        report(command.output().unwrap())
    };
    let before = entries(fixture.root.path());
    let value = run(false);
    assert_eq!(
        value["scope"],
        json!({
            "session":null, "provider":"pi", "executable":executable.canonicalize().unwrap(),
            "executable_source":"resolved_path", "current_version":null,
            "model":null, "effort":null, "workspace":fixture.root.path().canonicalize().unwrap(),
            "probe":false, "probe_budget_ms":5000, "consent_state":null
        })
    );
    let value = run(true);
    assert_eq!(value["scope"]["current_version"], "1.0.0");
    assert_eq!(value["scope"]["probe"], true);
    assert_eq!(entries(fixture.root.path()), before);
    // The same probe target in a session comes from its launch record.
    let path = fixture.directory.join("manifest.json");
    let mut manifest: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    manifest["provider_path"] = json!(executable);
    write(&path, &manifest);
    let value = report(fixture.run(&["doctor", "session-doctor", "--probe", "--json"]));
    assert_eq!(value["scope"]["executable_source"], "launch_record");
    assert_eq!(value["scope"]["current_version"], "1.0.0");
    fs::write(&executable, "#!/bin/sh\nexit 1\n").unwrap();
    let value = run(true);
    assert!(value["scope"]["current_version"].is_null());
    assert_eq!(
        check(&value, "provider_version")["reason_code"],
        "version_probe_failed"
    );
    fs::remove_file(&executable).unwrap();
    let value = run(true);
    assert!(value["scope"]["executable"].is_null());
    assert!(value["scope"]["executable_source"].is_null());
    assert!(value["scope"]["current_version"].is_null());
}

#[cfg(unix)]
#[test]
fn scope_cwd_failure_does_not_hide_missing_or_damaged_session_checks() {
    let fixture = Fixture::new("pi");
    fs::write(fixture.directory.join("manifest.json"), "not json").unwrap();
    let before = entries(fixture.root.path());
    for (session, reason, availability) in [
        ("session-absent", "session_unavailable", "unavailable"),
        ("session-doctor", "records_unreadable", "unknown"),
    ] {
        let cwd = tempfile::tempdir().unwrap();
        // Delete only this child's cwd before exec; the test process keeps its cwd.
        let value = report(
            Command::new("/bin/sh")
                .args([
                    "-c",
                    r#"cd "$1" && rmdir "$1" && exec "$2" doctor "$3" --json"#,
                    "doctor-deleted-cwd",
                ])
                .arg(cwd.path())
                .arg(env!("CARGO_BIN_EXE_tabcli"))
                .arg(session)
                .env("AGENT_BRIDGE_NATIVE_STATE_DIR", fixture.root.path())
                .output()
                .unwrap(),
        );
        assert!(!cwd.path().exists());
        assert!(value["scope"]["workspace"].is_null());
        assert_eq!(value["scope"]["session"], session);
        assert_eq!(check(&value, "session_records")["reason_code"], reason);
        assert_eq!(
            check(&value, "session_records")["availability"],
            availability
        );
        for id in ["session_state", "turn", "completion"] {
            assert_eq!(check(&value, id)["availability"], "unknown");
            assert_eq!(check(&value, id)["reason_code"], reason);
            assert_eq!(
                check(&value, id)["detail"],
                "No consistent session snapshot was available; missing evidence is not a ready or completed state."
            );
        }
        if session == "session-doctor" {
            assert_eq!(check(&value, "owner")["reason_code"], "owner_unverified");
            assert_eq!(
                check(&value, "terminal_record")["reason_code"],
                "terminal_record_missing"
            );
        }
        assert_eq!(value["observations"], json!({}));
        assert_eq!(entries(fixture.root.path()), before);
        assert!(!fixture.root.path().join("session-absent").exists());
    }
}

#[test]
fn hold_check_reports_each_part_without_changing_other_checks() {
    let fixture = Fixture::new("claude");
    let original = fixture.doctor();
    assert_eq!(check(&original, "hold")["availability"], "available");
    assert_eq!(check(&original, "hold")["reason_code"], "not_held");
    for (record, availability, reason) in [
        (
            json!({"held":true,"created_unix_ms":1}),
            "unavailable",
            "session_held",
        ),
        (json!({"held":false}), "unknown", "hold_unreadable"),
    ] {
        write(&fixture.directory.join("hold.json"), &record);
        let before = entries(fixture.root.path());
        let report = fixture.doctor();
        let hold = check(&report, "hold");
        assert_eq!(hold["availability"], availability);
        assert_eq!(hold["reason_code"], reason);
        if reason == "session_held" {
            assert!(
                hold["next_action"]
                    .as_str()
                    .unwrap()
                    .contains("hold session-doctor --release")
            );
        }
        let projection = |report: &Value| {
            report["checks"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|c| c["id"] != "hold")
                .map(|c| {
                    let mut c = c.clone();
                    c.as_object_mut().unwrap().remove("observed_unix_ms");
                    c
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(projection(&report), projection(&original));
        assert_eq!(entries(fixture.root.path()), before);
    }
    write(
        &fixture.directory.join("hold.json"),
        &json!({"held":true,"created_unix_ms":1}),
    );
    let closed =
        json!({"state":"closed","generation":3,"updated_unix_ms":3,"exit_code":null,"error":null});
    write(&fixture.directory.join("closed.json"), &closed);
    for status_caught_up in [false, true] {
        if status_caught_up {
            write(&fixture.directory.join("status.json"), &closed);
        }
        let report = fixture.doctor();
        assert_eq!(check(&report, "hold")["reason_code"], "session_held");
        assert!(
            !check(&report, "hold")["next_action"]
                .as_str()
                .unwrap()
                .contains("--release")
        );
    }
}

// The Agy workspace-trust row, through the public command and a controlled caller
// environment: TAB locates Agy's store under HOME, otherwise USERPROFILE, and reports
// what it observed without answering the dialog. Every row keeps the same fields.
#[test]
fn agy_workspace_trust_rows_are_observed_from_the_callers_home() {
    const OBSERVATION: &str =
        "Observation only: doctor never answers the dialog or edits Agy's settings.";
    const WITHHELD: &str = "Every paste (the Windows initial prompt and every follow-up) is withheld meanwhile, because a paste onto the dialog is lost and its Enter would approve the folder. On macOS and Linux, TAB passes the initial prompt as a launch argument. Before 1.5.32 Agy runs it behind the trust dialog. From 1.5.32 Agy waits for the answer and exits without running the prompt on a decline.";
    const RECOVERY: &str = "If the managed terminal shows the trust dialog, approve it there and send the prompt again; if it shows the composer or the prompt is still withheld afterwards, close this session and start a new one";
    let fixture = Fixture::new("agy");
    let home = tempfile::tempdir().unwrap();
    // A provider store is evidence only when nobody but the user can change it. The temporary
    // directory inherits what the system allows, and a PC with the Codex sandbox lets another
    // account modify its files, so the home is made private the way TAB's own records are
    // before the store is written (#240).
    make_private(home.path());
    fs::create_dir_all(home.path().join(".gemini/antigravity-cli")).unwrap();
    // Spelled as the Agy adapter spells it: one literal under the home, so the
    // evidence row compares equal on Windows, where a second join would use `\`.
    let store = home.path().join(".gemini/antigravity-cli/settings.json");
    let log = fixture.directory.join("agy.log");
    // The recorded workspace, as the manifest spells it.
    let workspace = fixture.root.path().to_str().unwrap().to_owned();
    let home_str = home.path().to_str().unwrap();
    let doctor = |env: &[(&str, Option<&str>)]| {
        let report = report(fixture.run_with_env(&["doctor", "session-doctor", "--json"], env));
        check(&report, "agy_workspace_trust").clone()
    };
    let recovering_next_action = format!(
        "{OBSERVATION} {RECOVERY}. A later ask applies shared consent itself: exact trust from another provider, or the trust of the main working tree of a verified linked git worktree."
    );
    let evidence = json!({"workspace": workspace, "store": store, "log": log});
    let with_home = [("HOME", Some(home_str)), ("USERPROFILE", None)];

    // Neither HOME nor USERPROFILE: the store cannot be located, and the command goes on.
    let row = doctor(&[("HOME", None), ("USERPROFILE", None)]);
    assert_eq!(row["availability"], "unknown");
    assert_eq!(row["reason_code"], "agy_trust_store_unlocated");
    assert_eq!(row["detail"], "no user home for workspace trust lookup");
    assert_eq!(
        row["next_action"],
        "Inspect the managed terminal; doctor never answers the dialog."
    );
    assert!(row["evidence"].is_null(), "{row}");

    // No store under the home: the workspace is untrusted.
    let row = doctor(&with_home);
    assert_eq!(row["availability"], "unavailable");
    assert_eq!(row["reason_code"], "agy_workspace_untrusted");
    assert_eq!(
        row["detail"],
        format!(
            "Agy's own trust store does not list this exact workspace, and Agy keeps its workspace-trust dialog over the composer until such a workspace is approved. {WITHHELD}"
        )
    );
    assert_eq!(row["next_action"], recovering_next_action);
    assert_eq!(row["evidence"], evidence);
    // USERPROFILE locates the same store when HOME is unset.
    let row = doctor(&[("HOME", None), ("USERPROFILE", Some(home_str))]);
    assert_eq!(row["reason_code"], "agy_workspace_untrusted");
    assert_eq!(row["evidence"], evidence);

    // The store lists the workspace, but this session's log does not show the load.
    write(&store, &json!({"trustedWorkspaces": [workspace]}));
    let row = doctor(&with_home);
    assert_eq!(row["availability"], "unknown");
    assert_eq!(row["reason_code"], "agy_session_trust_unverified");
    assert_eq!(
        row["detail"],
        format!(
            "Agy's own trust store lists this exact workspace, but this session's agy.log does not show that this session loaded the workspace customizations. Either this session still shows its own workspace-trust dialog, as it does after the workspace was approved in another session, or the log is missing or no longer holds that line. {WITHHELD}"
        )
    );
    assert_eq!(row["next_action"], recovering_next_action);
    assert_eq!(row["evidence"], evidence);

    // The log shows the load from a goroutine other than the main one: trusted.
    fs::write(
        &log,
        "I0924 16:41:07.819578       1 hooks_manager.go:53] loaded 0 named hooks from 0 hooks.json file(s)\nI0924 16:41:20.814059     406 hooks_manager.go:53] loaded 0 named hooks from 0 hooks.json file(s)\n",
    )
    .unwrap();
    let row = doctor(&with_home);
    assert_eq!(row["availability"], "available");
    assert_eq!(row["reason_code"], "agy_workspace_trusted");
    assert_eq!(
        row["detail"],
        "Agy's own trust store lists this exact workspace and this session's agy.log shows that it loaded the workspace customizations, so no workspace-trust dialog covers the composer."
    );
    assert_eq!(row["next_action"], OBSERVATION);
    assert_eq!(row["evidence"], evidence);

    // A store that is not Agy's shape is reported as unreadable, with the same evidence.
    write(&store, &json!({"trustedWorkspaces":true}));
    let row = doctor(&with_home);
    assert_eq!(row["availability"], "unknown");
    assert_eq!(row["reason_code"], "agy_trust_evidence_unreadable");
    assert_eq!(
        row["detail"],
        "Agy's trust store or this session's agy.log could not be read, so the dialog state is unobserved: Agy trustedWorkspaces is not an array"
    );
    assert_eq!(
        row["next_action"],
        format!(
            "{OBSERVATION} Repair or restore the file named in the detail (Agy's settings, this session's workspace consent record or its log); TAB pastes nothing into this session while it cannot be read."
        )
    );
    assert_eq!(row["evidence"], evidence);
}

// A whole check as the report prints it, without its observation time: every other field,
// including an absent next command, is part of the row.
fn row(report: &Value, id: &str) -> Value {
    let mut row = check(report, id).clone();
    let observed = row.as_object_mut().unwrap().remove("observed_unix_ms");
    assert!(
        observed.and_then(|value| value.as_u64()).unwrap() > 0,
        "{id}"
    );
    row
}

fn expected_row(
    id: &str,
    availability: &str,
    reason: &str,
    detail: &str,
    next_action: &str,
    evidence: Value,
) -> Value {
    json!({
        "id": id, "availability": availability, "reason_code": reason, "detail": detail,
        "next_action": next_action, "evidence": evidence,
    })
}

const EXECUTABLE_FOUND: (&str, &str) = (
    "Provider executable found; presence alone does not establish runtime capability.",
    "Use --probe to read its current version.",
);
const EXECUTABLE_UNAVAILABLE_NEXT: &str = "Check the provider installation and PATH; existing sessions retain their recorded executable path.";
const NO_EXECUTABLE_FOR_PROBE: (&str, &str) = (
    "No unambiguous executable is available for a version probe.",
    "Inspect the provider_executable check.",
);
const PROBE_NOT_REQUESTED: (&str, &str) = (
    "Current CLI version was not queried. A launch-recorded version is historical evidence only.",
    "Add --probe for bounded local version checks; no model or message is sent.",
);

// The executable row of a session comes from its recorded path alone, and the version row
// of an unusable path names the executable row instead of probing.
#[test]
fn provider_executable_rows_keep_each_recorded_path_outcome() {
    let fixture = Fixture::new("pi");
    let path = fixture.directory.join("manifest.json");
    let mut manifest: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    let usable = PathBuf::from(env!("CARGO_BIN_EXE_tabcli"));
    // A regular file without an execute bit; Windows has no such bit to lack.
    let plain = cfg!(unix).then(|| {
        let plain = fixture.root.path().join("plain-pi");
        fs::write(&plain, "#!/bin/sh\nexit 0\n").unwrap();
        plain
    });
    let unusable = [
        fixture.root.path().join("missing-pi"),
        fixture.root.path().to_path_buf(),
    ]
    .into_iter()
    .chain(plain)
    .collect::<Vec<_>>();
    let mut rows = |executable: &PathBuf, probe: bool| {
        manifest["provider_path"] = json!(executable);
        write(&path, &manifest);
        let before = entries(fixture.root.path());
        let mut args = vec!["doctor", "session-doctor", "--json"];
        if probe {
            args.push("--probe");
        }
        let value = report(fixture.run(&args));
        assert_eq!(entries(fixture.root.path()), before);
        (
            row(&value, "provider_executable"),
            row(&value, "provider_version"),
        )
    };

    let (executable, version) = rows(&usable, false);
    assert_eq!(
        executable,
        expected_row(
            "provider_executable",
            "available",
            "executable_found",
            EXECUTABLE_FOUND.0,
            EXECUTABLE_FOUND.1,
            json!({"path": usable}),
        )
    );
    assert_eq!(
        version,
        expected_row(
            "provider_version",
            "unknown",
            "probe_not_requested",
            PROBE_NOT_REQUESTED.0,
            PROBE_NOT_REQUESTED.1,
            json!({"minimum_version": "0.84.1"}),
        )
    );

    let relative = PathBuf::from("relative-pi");
    let (executable, version) = rows(&relative, true);
    assert_eq!(
        executable,
        expected_row(
            "provider_executable",
            "unknown",
            "executable_path_unverified",
            "The recorded executable path is relative; doctor does not substitute a PATH lookup for it.",
            "Inspect the original launch configuration.",
            json!({"path": "relative-pi"}),
        )
    );
    assert_eq!(
        version,
        expected_row(
            "provider_version",
            "unknown",
            "executable_unavailable",
            NO_EXECUTABLE_FOR_PROBE.0,
            NO_EXECUTABLE_FOR_PROBE.1,
            Value::Null,
        )
    );

    for executable_path in &unusable {
        let (executable, version) = rows(executable_path, true);
        assert_eq!(
            executable,
            expected_row(
                "provider_executable",
                "unavailable",
                "executable_unavailable",
                &format!(
                    "Provider executable is missing, not executable, or not absolute: {}",
                    executable_path.display()
                ),
                EXECUTABLE_UNAVAILABLE_NEXT,
                Value::Null,
            ),
            "{executable_path:?}"
        );
        assert_eq!(
            version,
            expected_row(
                "provider_version",
                "unknown",
                "executable_unavailable",
                NO_EXECUTABLE_FOR_PROBE.0,
                NO_EXECUTABLE_FOR_PROBE.1,
                Value::Null,
            ),
            "{executable_path:?}"
        );
    }
}

// Without a session the executable is resolved from PATH: only an executable regular file
// on an absolute entry counts, and a resolution failure is reported with its own text.
#[test]
fn provider_executable_rows_keep_each_path_resolution_outcome() {
    let root = tempfile::tempdir().unwrap();
    let empty = root.path().join("empty");
    fs::create_dir(&empty).unwrap();
    let run = |path: Option<&std::ffi::OsStr>| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_tabcli"));
        command
            .args(["doctor", "--provider", "pi", "--probe", "--json"])
            .env("ZDOTDIR", root.path())
            .env(
                "AGENT_BRIDGE_NATIVE_STATE_DIR",
                root.path().join("absent-store"),
            )
            .current_dir(root.path());
        match path {
            Some(path) => command.env("PATH", path),
            None => command.env_remove("PATH"),
        };
        let value = report(command.output().unwrap());
        (
            row(&value, "provider_executable"),
            row(&value, "provider_version"),
        )
    };
    let unavailable = |detail: &str| {
        (
            expected_row(
                "provider_executable",
                "unavailable",
                "executable_unavailable",
                detail,
                EXECUTABLE_UNAVAILABLE_NEXT,
                Value::Null,
            ),
            expected_row(
                "provider_version",
                "unknown",
                "executable_unavailable",
                NO_EXECUTABLE_FOR_PROBE.0,
                NO_EXECUTABLE_FOR_PROBE.1,
                Value::Null,
            ),
        )
    };
    let not_found = unavailable("pi was not found on an absolute PATH entry");
    assert_eq!(run(Some(empty.as_os_str())), not_found);

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(run(None), unavailable("PATH is not set"));
        // A relative entry, a directory named like the provider and a regular file without
        // an execute bit are all skipped.
        let relative = tempfile::Builder::new()
            .prefix("relative-provider-")
            .tempdir_in(root.path())
            .unwrap();
        let skipped_executable = relative.path().join("pi");
        fs::write(&skipped_executable, "#!/bin/sh\nprintf '1.0.0\\n'\n").unwrap();
        fs::set_permissions(&skipped_executable, fs::Permissions::from_mode(0o700)).unwrap();
        let directory = root.path().join("directory");
        fs::create_dir_all(directory.join("pi")).unwrap();
        fs::set_permissions(directory.join("pi"), fs::Permissions::from_mode(0o700)).unwrap();
        let plain = root.path().join("plain");
        fs::create_dir(&plain).unwrap();
        fs::write(plain.join("pi"), "#!/bin/sh\nprintf '1.0.0\\n'\n").unwrap();
        fs::set_permissions(plain.join("pi"), fs::Permissions::from_mode(0o600)).unwrap();
        let skipped = std::env::join_paths([
            relative.path().strip_prefix(root.path()).unwrap(),
            &directory,
            &plain,
        ])
        .unwrap();
        assert_eq!(run(Some(&skipped)), not_found);

        // The first usable candidate is reported by its canonical path.
        let installed = root.path().join("installed");
        fs::create_dir(&installed).unwrap();
        fs::write(installed.join("pi-real"), "#!/bin/sh\nprintf '1.0.0\\n'\n").unwrap();
        fs::set_permissions(installed.join("pi-real"), fs::Permissions::from_mode(0o700)).unwrap();
        let linked = root.path().join("linked");
        fs::create_dir(&linked).unwrap();
        std::os::unix::fs::symlink(installed.join("pi-real"), linked.join("pi")).unwrap();
        let path = std::env::join_paths([&directory, &plain, &linked, &installed]).unwrap();
        let canonical = installed.join("pi-real").canonicalize().unwrap();
        let (executable, version) = run(Some(&path));
        assert_eq!(
            executable,
            expected_row(
                "provider_executable",
                "available",
                "executable_found",
                EXECUTABLE_FOUND.0,
                EXECUTABLE_FOUND.1,
                json!({"path": canonical}),
            )
        );
        assert_eq!(
            version,
            expected_row(
                "provider_version",
                "available",
                "version_supported",
                "Current CLI version; required minimum 0.84.1",
                "CLI version is only one gate; inspect the provider-specific checks.",
                json!({"current_version": "1.0.0"}),
            )
        );
    }
}

// Every outcome of the opt-in version probe, as whole rows: the text read, the verdict, a
// nonzero exit, a probe that failed before it produced an output, and no probe at all.
#[cfg(unix)]
#[test]
fn provider_version_rows_keep_each_probe_outcome() {
    use std::os::unix::fs::PermissionsExt;
    const READ: (&str, &str) = (
        "Current CLI version; required minimum 1.1.12",
        "CLI version is only one gate; inspect the provider-specific checks.",
    );
    const FAILED_NEXT: &str =
        "Inspect the provider installation; a failed probe does not prove availability.";
    let fixture = Fixture::new("agy");
    let executable = fixture.root.path().join("provider");
    let oversized = "dd if=/dev/zero bs=1024 count=80 2>/dev/null | tr '\\000' a";
    for (body, availability, reason, detail, next_action, evidence, scope) in [
        (
            "printf 'agy 1.1.12\\n'",
            "available",
            "version_supported",
            READ.0.to_owned(),
            READ.1,
            json!({"current_version": "agy 1.1.12"}),
            json!("agy 1.1.12"),
        ),
        (
            "printf 'agy 1.1.11\\n'",
            "unavailable",
            "version_unsupported",
            READ.0.to_owned(),
            READ.1,
            json!({"current_version": "agy 1.1.11"}),
            json!("agy 1.1.11"),
        ),
        (
            "printf 'development build\\n'",
            "unknown",
            "version_unrecognized",
            READ.0.to_owned(),
            READ.1,
            json!({"current_version": "development build"}),
            json!("development build"),
        ),
        (
            "printf 'agy 1.1.12\\n'; exit 3",
            "unknown",
            "version_probe_failed",
            "Version probe exited with exit status: 3".to_owned(),
            FAILED_NEXT,
            Value::Null,
            Value::Null,
        ),
        (
            oversized,
            "unknown",
            "version_probe_failed",
            "diagnostic probe output limit exceeded".to_owned(),
            FAILED_NEXT,
            Value::Null,
            Value::Null,
        ),
    ] {
        fs::write(
            &executable,
            format!("#!/bin/sh\n[ \"$#\" -eq 1 ] && [ \"$1\" = '--version' ] || exit 99\n{body}\n"),
        )
        .unwrap();
        fs::set_permissions(&executable, fs::Permissions::from_mode(0o700)).unwrap();
        let before = entries(fixture.root.path());
        let value = report(fixture.run(&["doctor", "session-doctor", "--probe", "--json"]));
        assert_eq!(
            row(&value, "provider_version"),
            expected_row(
                "provider_version",
                availability,
                reason,
                &detail,
                next_action,
                evidence
            ),
            "{body}"
        );
        assert_eq!(value["scope"]["current_version"], scope, "{body}");
        assert_eq!(value["scope"]["executable"], json!(executable), "{body}");
        assert_eq!(entries(fixture.root.path()), before);
    }
    // Without --probe the executable is not run.
    fs::write(
        &executable,
        "#!/bin/sh\nprintf called > \"$0.called\"\nexit 99\n",
    )
    .unwrap();
    let value = fixture.doctor();
    assert_eq!(
        row(&value, "provider_version"),
        expected_row(
            "provider_version",
            "unknown",
            "probe_not_requested",
            PROBE_NOT_REQUESTED.0,
            PROBE_NOT_REQUESTED.1,
            json!({"minimum_version": "1.1.12"}),
        )
    );
    assert!(value["scope"]["current_version"].is_null());
    assert!(!fixture.root.path().join("provider.called").exists());
}

// The workspace row observes the recorded directory without touching it.
#[test]
fn workspace_rows_keep_each_directory_outcome() {
    const DETAIL: &str = "Working directory observation; CLI version checks do not depend on this directory, except the one that decides an automatic Herdr choice, which runs where doctor runs, as ask's does.";
    const NEXT: &str =
        "Restore or inspect the recorded directory before workspace-relative operations.";
    let fixture = Fixture::new("pi");
    let path = fixture.directory.join("manifest.json");
    let mut manifest: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    let file = fixture.root.path().join("workspace-file");
    fs::write(&file, "not a directory").unwrap();
    // On Unix a path below a regular file fails with another error than not-found.
    let unreadable = cfg!(unix).then(|| (file.join("child"), "unknown", "workspace_unreadable"));
    let cases = [
        (
            fixture.root.path().to_path_buf(),
            "available",
            "workspace_present",
        ),
        (file.clone(), "unavailable", "workspace_not_directory"),
        (
            fixture.root.path().join("removed-worktree"),
            "unavailable",
            "workspace_missing",
        ),
    ]
    .into_iter()
    .chain(unreadable);
    for (workspace, availability, reason) in cases {
        manifest["workspace"] = json!(workspace);
        write(&path, &manifest);
        let before = entries(fixture.root.path());
        let value = fixture.doctor();
        assert_eq!(
            row(&value, "workspace"),
            expected_row(
                "workspace",
                availability,
                reason,
                DETAIL,
                NEXT,
                json!({"path": workspace})
            ),
            "{workspace:?}"
        );
        assert_eq!(value["scope"]["workspace"], json!(workspace));
        assert_eq!(entries(fixture.root.path()), before);
    }
}

// #376: a launch whose shell startup files never finished names that stage in doctor and in
// the timeline, from the launch-owned host record, without writing anything.
#[test]
fn a_failed_launch_host_names_its_stage_in_doctor_and_the_timeline() {
    let fixture = Fixture::new("codex");
    write(
        &fixture.directory.join("launch.json"),
        &json!({"schema": 1, "claim_token": "123-456-0", "deadline_unix_ms": 1_000_000u64,
            "phase": "pending"}),
    );
    write(
        &fixture.directory.join("status.json"),
        &status(
            "failed",
            3,
            Some("terminal shell environment could not be prepared"),
        ),
    );
    let host = json!({
        "schema": 1, "managed_session_id": "session-doctor", "claim_token": "123-456-0",
        "terminal": "iterm2", "stage": "environment_preparing",
        "host": {"pid": 4242, "start_seconds": 1_700_000_000u64, "start_microseconds": 5},
        "updated_unix_ms": 900_000u64, "elapsed_ms": 10_400, "capture_budget_ms": 10_000,
        "capture_elapsed_ms": 10_010, "variables": null, "background_children_stopped": null,
        "failure": {"reason": "capture_timeout", "exit_code": null, "signal": null}
    });
    write(&fixture.directory.join("launch-host.json"), &host);
    let before = entries(fixture.root.path());

    let value = fixture.doctor();
    let row = check(&value, "launch_stage");
    assert_eq!(row["availability"], "unavailable", "{row}");
    assert_eq!(row["reason_code"], "launch_host_failed");
    let detail = row["detail"].as_str().unwrap();
    assert!(detail.contains("environment_preparing"), "{detail}");
    assert!(detail.contains("capture_timeout"), "{detail}");
    assert_eq!(row["evidence"]["record"]["terminal"], "iterm2");
    assert_eq!(
        check(&value, "shell_environment")["reason_code"],
        "shell_environment_probe_not_requested"
    );

    // With --probe the recorded terminal decides; the fixture ZDOTDIR has no startup files.
    let value = report(fixture.run(&["doctor", "session-doctor", "--probe", "--json"]));
    let row = check(&value, "shell_environment");
    if cfg!(target_os = "macos") {
        assert!(
            [
                "shell_environment_ready",
                "shell_environment_probe_budget_exhausted"
            ]
            .contains(&row["reason_code"].as_str().unwrap()),
            "{row}"
        );
        assert_eq!(row["evidence"]["source"], "current_caller");
        assert_eq!(row["evidence"]["terminal"], "iterm2");
    } else {
        assert_eq!(row["reason_code"], "shell_environment_probe_not_applicable");
    }

    // Another claim's record says nothing about this launch.
    let mut other = host.clone();
    other["claim_token"] = json!("999-999-0");
    write(&fixture.directory.join("launch-host.json"), &other);
    assert_eq!(
        check(&fixture.doctor(), "launch_stage")["reason_code"],
        "launch_host_identity_mismatch"
    );
    write(&fixture.directory.join("launch-host.json"), &host);

    let timeline = report(fixture.run(&["inspect", "session-doctor", "--timeline", "--json"]));
    let entry = timeline.to_string().contains(r#""stage":"launch_host""#);
    assert!(entry, "{timeline}");
    let text = timeline.to_string();
    assert!(text.contains(r#""capture_timeout""#), "{text}");
    assert!(text.contains(r#""environment_preparing""#), "{text}");

    assert_eq!(entries(fixture.root.path()), before);
}

// A present launch host record that the timeline rejects makes it incomplete; a valid one
// does not change completeness.
#[test]
fn a_rejected_launch_host_record_makes_the_timeline_incomplete() {
    let fixture = Fixture::new("codex");
    write(
        &fixture.directory.join("launch.json"),
        &json!({"schema": 1, "claim_token": "123-456-0", "deadline_unix_ms": 1_000_000u64,
            "phase": "pending"}),
    );
    let timeline = || report(fixture.run(&["inspect", "session-doctor", "--timeline", "--json"]));
    let baseline = timeline()["incomplete"].clone();
    let host = json!({
        "schema": 1, "managed_session_id": "session-doctor", "claim_token": "123-456-0",
        "terminal": "wezterm", "stage": "launch_shell_starting",
        "host": {"pid": 4242, "start_seconds": 1_700_000_000u64, "start_microseconds": 5},
        "updated_unix_ms": 900_000u64, "elapsed_ms": 1_600, "capture_budget_ms": 10_000,
        "capture_elapsed_ms": 1_540, "variables": 46, "background_children_stopped": 0,
        "failure": null
    });
    let path = fixture.directory.join("launch-host.json");
    write(&path, &host);
    assert_eq!(timeline()["incomplete"], baseline);
    let mut other_schema = host.clone();
    other_schema["schema"] = json!(2);
    let mut other_claim = host.clone();
    other_claim["claim_token"] = json!("999-999-0");
    for (case, bytes) in [
        ("malformed", b"{".to_vec()),
        ("schema 2", serde_json::to_vec(&other_schema).unwrap()),
        ("another launch", serde_json::to_vec(&other_claim).unwrap()),
        ("oversized", vec![b' '; 16 * 1024 + 1]),
    ] {
        fs::write(&path, bytes).unwrap();
        let value = timeline();
        assert_eq!(value["incomplete"], true, "{case}: {value}");
        assert!(
            value.to_string().contains(r#""stage":"launch_host""#),
            "{case}: {value}"
        );
    }
}

// The tombstone names a terminal this system runs without a launch host or shell capture.
#[test]
fn a_closed_session_s_tombstone_names_its_terminal_for_doctor() {
    let fixture = Fixture::new("codex");
    let kind = match std::env::consts::OS {
        "linux" => "tmux",
        "windows" => "windows-console",
        _ => "ghostty",
    };
    write(
        &fixture.directory.join("terminal.closed.json"),
        &json!({"consumed": true, "terminal": kind}),
    );
    let value = report(fixture.run(&["doctor", "session-doctor", "--probe", "--json"]));
    assert_eq!(
        check(&value, "launch_stage")["reason_code"],
        "launch_stage_not_applicable"
    );
    assert_eq!(
        check(&value, "shell_environment")["reason_code"],
        "shell_environment_probe_not_applicable"
    );
}

#[cfg(any(target_os = "macos", target_os = "linux", windows))]
#[test]
fn copied_session_doctor_reports_the_launch_without_running_local_diagnostics() {
    let fixture = Fixture::new("claude");
    let path = fixture.directory.join("manifest.json");
    let mut manifest: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    manifest["provider_path"] = json!(env!("CARGO_BIN_EXE_tabcli"));
    manifest["resumed_from"] =
        json!({"session":"source","provider_session_id":"saved","event_id":"first"});
    write(&path, &manifest);
    let kind = if cfg!(windows) {
        "tmux"
    } else {
        "windows-console"
    };
    write(
        &fixture.directory.join("terminal.json"),
        &json!({"terminal":kind,"session_id":"surface","managed_session_id":"session-doctor"}),
    );
    let before = entries(&fixture.directory);
    for probe in [false, true] {
        let mut args = vec!["doctor", "session-doctor", "--json"];
        if probe {
            args.push("--probe");
        }
        let value = report(fixture.run(&args));
        assert_eq!(
            value["configured"]["provider_path"],
            env!("CARGO_BIN_EXE_tabcli")
        );
        for field in ["executable", "executable_source"] {
            assert_eq!(
                value["scope"].get(field),
                Some(&Value::Null),
                "{field}, probe={probe}"
            );
        }
        assert_eq!(value["scope"]["current_version"], Value::Null);
        let rows = value["checks"].as_array().unwrap();
        for local in [
            "claude_resumed_conversation_holders",
            "provider_version",
            "shell_environment",
        ] {
            assert!(
                rows.iter().all(|row| row["id"] != local),
                "{local}, probe={probe}"
            );
        }
        assert_eq!(entries(&fixture.directory), before);
    }
}
