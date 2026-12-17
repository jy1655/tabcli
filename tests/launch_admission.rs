//! The Codex memory workspace launch admission (#216), through the public command. Each
//! case runs the installed binary with an explicit HOME, USERPROFILE and CODEX_HOME, so no
//! test changes this process's environment. Every supported platform selects a surface
//! before this admission without opening it (Linux tmux since #389), so `ask` reaches the
//! refusal on each.
#![cfg(any(target_os = "macos", target_os = "linux", windows))]
use serde_json::Value;
use std::{
    path::{Path, PathBuf},
    process::{Command, Output},
};

struct Fixture {
    _directory: tempfile::TempDir,
    base: PathBuf,
    root: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let directory = tempfile::tempdir().unwrap();
        let base = directory.path().canonicalize().unwrap();
        Self {
            root: base.join("state"),
            base,
            _directory: directory,
        }
    }

    fn directory(&self, relative: &str) -> PathBuf {
        let path = self.base.join(relative);
        std::fs::create_dir_all(&path).unwrap();
        path.canonicalize().unwrap()
    }

    fn command(&self, args: &[&str], environment: &[(&str, &Path)]) -> Output {
        self.command_builder(args, environment).output().unwrap()
    }

    fn command_builder(&self, args: &[&str], environment: &[(&str, &Path)]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_tabcli"));
        command
            .args(args)
            .current_dir(&self.base)
            .env("AGENT_BRIDGE_NATIVE_STATE_DIR", &self.root)
            .env_remove("AGENT_BRIDGE_NATIVE_SESSION_ID")
            .env_remove("HC_TERMINAL_ID")
            .env_remove("HOME")
            .env_remove("USERPROFILE")
            .env_remove("CODEX_HOME")
            .stdin(std::process::Stdio::null());
        for (name, value) in environment {
            command.env(name, value);
        }
        command
    }

    fn ask(&self, provider: &str, workspace: &Path, environment: &[(&str, &Path)]) -> Output {
        self.command(
            &[
                "ask",
                provider,
                "--workspace",
                workspace.to_str().unwrap(),
                "--prompt",
                "must not be delivered",
                "--json",
            ],
            environment,
        )
    }
}

fn refusal(workspace: &Path, memory: &Path) -> String {
    format!(
        "launch refused: workspace {} is within the Codex memory workspace {}; codex-memory-workspace is refuse. To allow launches here, run 'tabcli settings codex-memory-workspace allow' in the same state root.",
        workspace.display(),
        memory.display()
    )
}

fn error_of(output: &Output) -> String {
    assert!(!output.status.success(), "{output:?}");
    let reply: Value = serde_json::from_slice(&output.stdout).unwrap_or(Value::Null);
    reply["error"]
        .as_str()
        .map(str::to_owned)
        .unwrap_or_else(|| String::from_utf8_lossy(&output.stderr).into_owned())
}

#[test]
fn ask_refuses_the_memory_workspace_for_every_provider_before_any_record_exists() {
    let fixture = Fixture::new();
    let home = fixture.directory("home");
    let memory = fixture.directory("home/.codex/memories");
    let inside = fixture.directory("home/.codex/memories/rollouts");
    for provider in ["codex", "claude", "agy", "pi"] {
        for workspace in [&memory, &inside] {
            let output = fixture.ask(provider, workspace, &[("HOME", &home)]);
            let error = error_of(&output);
            assert!(error.contains(&refusal(workspace, &memory)), "{error}");
            assert!(!fixture.root.exists(), "{provider}: a record was created");
        }
    }
}

// A worktree removed under the caller leaves a current directory that no longer exists, which
// only macOS and Linux allow; an explicit --workspace does not need it.
#[cfg(unix)]
#[test]
fn ask_with_a_workspace_does_not_read_a_removed_current_directory() {
    let fixture = Fixture::new();
    let home = fixture.directory("home");
    let memory = fixture.directory("home/.codex/memories");
    let removed = fixture.directory("removed");
    let ask = fixture.command_builder(
        &[
            "ask",
            "codex",
            "--workspace",
            memory.to_str().unwrap(),
            "--prompt",
            "must not be delivered",
            "--json",
        ],
        &[("HOME", &home)],
    );
    // The shell enters the directory and removes it before it becomes TAB.
    let mut command = Command::new("sh");
    command
        .args(["-c", r#"cd "$1" && rmdir "$1" && shift && exec "$@""#, "sh"])
        .arg(&removed)
        .arg(ask.get_program())
        .args(ask.get_args())
        .stdin(std::process::Stdio::null());
    for (name, value) in ask.get_envs() {
        match value {
            Some(value) => command.env(name, value),
            None => command.env_remove(name),
        };
    }
    let output = command.output().unwrap();
    assert!(!removed.exists());
    let error = error_of(&output);
    assert!(error.contains(&refusal(&memory, &memory)), "{error}");
    assert!(!fixture.root.exists(), "a record was created");
}

#[test]
fn the_caller_environment_names_the_codex_home_and_the_workspace_does_not() {
    let fixture = Fixture::new();
    let home = fixture.directory("home");
    let profile = fixture.directory("profile");
    // HOME is used before USERPROFILE, as for workspace trust.
    let home_memory = fixture.directory("home/.codex/memories");
    let profile_memory = fixture.directory("profile/.codex/memories");
    let output = fixture.ask(
        "codex",
        &home_memory,
        &[("HOME", &home), ("USERPROFILE", &profile)],
    );
    assert!(error_of(&output).contains(&refusal(&home_memory, &home_memory)));
    let output = fixture.ask("codex", &profile_memory, &[("USERPROFILE", &profile)]);
    assert!(error_of(&output).contains(&refusal(&profile_memory, &profile_memory)));

    // CODEX_HOME replaces the default home; a relative value is relative to the caller's
    // working directory, never to --workspace.
    let custom_memory = fixture.directory("custom/memories");
    let output = fixture.ask(
        "codex",
        &custom_memory,
        &[("HOME", &home), ("CODEX_HOME", Path::new("custom"))],
    );
    assert!(error_of(&output).contains(&refusal(&custom_memory, &custom_memory)));
    // An empty CODEX_HOME is not rejected: it names the caller's working directory.
    let cwd_memory = fixture.directory("memories");
    let output = fixture.ask(
        "codex",
        &cwd_memory,
        &[("HOME", &home), ("CODEX_HOME", Path::new(""))],
    );
    assert!(error_of(&output).contains(&refusal(&cwd_memory, &cwd_memory)));

    // Without HOME and USERPROFILE the Codex home cannot be resolved, even with CODEX_HOME.
    let output = fixture.ask(
        "codex",
        &custom_memory,
        &[("CODEX_HOME", &fixture.base.join("custom"))],
    );
    assert!(
        error_of(&output).contains(
            "cannot locate the Codex memory workspace: no user home for workspace trust lookup"
        ),
        "{output:?}"
    );
    assert!(!fixture.root.exists());
}

#[test]
fn the_settings_command_reports_and_changes_the_admission() {
    let fixture = Fixture::new();
    let shown = fixture.command(&["settings", "--json"], &[]);
    assert!(shown.status.success(), "{shown:?}");
    let shown: Value = serde_json::from_slice(&shown.stdout).unwrap();
    assert_eq!(shown["codex_memory_workspace"], "refuse");
    assert!(!fixture.root.exists());

    let invalid = fixture.command(&["settings", "codex-memory-workspace", "yes"], &[]);
    assert!(!invalid.status.success());
    assert!(
        String::from_utf8_lossy(&invalid.stderr)
            .contains("codex-memory-workspace is refuse or allow, not \"yes\"")
    );
    assert!(!fixture.root.exists());

    let home = fixture.directory("home");
    let changed = fixture.command(
        &["settings", "codex-memory-workspace", "allow", "--json"],
        &[("HOME", &home)],
    );
    assert!(changed.status.success(), "{changed:?}");
    let changed: Value = serde_json::from_slice(&changed.stdout).unwrap();
    assert_eq!(changed["codex_memory_workspace"], "allow");
}

#[cfg(target_os = "linux")]
#[test]
fn ask_refuses_non_unicode_paths_before_creating_the_state_root() {
    use std::os::unix::{ffi::OsStrExt, fs::PermissionsExt};

    let fixture = Fixture::new();
    let workspace = fixture
        .base
        .join(std::ffi::OsStr::from_bytes(b"workspace-\xff"));
    std::fs::create_dir(&workspace).unwrap();
    let bin = fixture.directory("bin");
    let codex = bin.join("codex");
    std::fs::write(&codex, "#!/bin/sh\necho 'codex-cli 0.169.0'\n").unwrap();
    std::fs::set_permissions(&codex, std::fs::Permissions::from_mode(0o755)).unwrap();
    for explicit in [false, true] {
        let mut command = Command::new(env!("CARGO_BIN_EXE_tabcli"));
        command.args(["ask", "codex", "--terminal", "tmux", "--prompt", "test"]);
        if explicit {
            command.arg("--workspace").arg(&workspace);
        }
        let output = command
            .current_dir(&workspace)
            .env("HOME", &fixture.base)
            .env("PATH", &bin)
            .env_remove("CODEX_HOME")
            .env_remove("AGENT_BRIDGE_NATIVE_SESSION_ID")
            .env("AGENT_BRIDGE_NATIVE_STATE_DIR", &fixture.root)
            .output()
            .unwrap();
        assert!(!output.status.success());
        assert!(!fixture.root.exists(), "created the state root: {output:?}");
        assert_eq!(
            String::from_utf8(output.stderr).unwrap().trim(),
            "Error: workspace path is not Unicode text"
        );
    }
}

fn non_unicode_value(prefix: &str) -> std::ffi::OsString {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStringExt;
        std::ffi::OsString::from_vec(prefix.bytes().chain([0xff]).collect())
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStringExt;
        let units: Vec<_> = prefix.encode_utf16().chain([0xd800]).collect();
        std::ffi::OsString::from_wide(&units)
    }
}

fn compare_argument_refusal(
    errors: &mut Vec<String>,
    fixture: &Fixture,
    args: &[&str],
    value: &std::ffi::OsStr,
    expected: &str,
    json: bool,
) {
    let bin = fixture.directory("empty-path");
    let mut command = fixture.command_builder(args, &[("HOME", &fixture.base), ("PATH", &bin)]);
    command.arg(value);
    if json {
        command.arg("--json");
    }
    let output = command.output().unwrap();
    let actual = if output.status.success() {
        "command succeeded".to_owned()
    } else {
        let error = error_of(&output);
        error
            .trim()
            .strip_prefix("Error: ")
            .unwrap_or(error.trim())
            .to_owned()
    };
    if actual != expected {
        errors.push(format!("{args:?}: expected {expected:?}, got {actual:?}"));
    }
    if fixture.root.exists() {
        errors.push(format!("{args:?}: created the state root"));
    }
}

#[test]
fn consent_refuses_non_unicode_operands_before_using_a_decoy_directory() {
    let mut errors = Vec::new();
    for action in ["inspect", "revoke", "reset"] {
        let fixture = Fixture::new();
        fixture.directory("workspace-\u{fffd}");
        compare_argument_refusal(
            &mut errors,
            &fixture,
            &["consent", action],
            fixture
                .base
                .join(non_unicode_value("workspace-"))
                .as_os_str(),
            "consent PATH is not Unicode text",
            false,
        );
    }
    assert!(errors.is_empty(), "{}", errors.join("\n"));
}

#[test]
fn workspace_filters_refuse_non_unicode_paths_before_using_a_decoy_directory() {
    let mut errors = Vec::new();
    for args in [
        &["sessions", "--workspace"][..],
        &["status", "--workspace"],
        &["search", "needle", "--workspace"],
    ] {
        let fixture = Fixture::new();
        fixture.directory("workspace-\u{fffd}");
        compare_argument_refusal(
            &mut errors,
            &fixture,
            args,
            fixture
                .base
                .join(non_unicode_value("workspace-"))
                .as_os_str(),
            "--workspace path is not Unicode text",
            true,
        );
    }
    assert!(errors.is_empty(), "{}", errors.join("\n"));
}

#[test]
fn launch_and_follow_up_refuse_non_unicode_text_options_before_using_them() {
    let mut errors = Vec::new();
    let value = non_unicode_value("value-");
    for (command, target) in [
        ("ask", "codex"),
        ("reopen", "session-absent"),
        ("tell", "session-absent"),
        ("self-test", "codex"),
    ] {
        for option in ["--prompt", "--title", "--model", "--effort"] {
            let mut args = vec![command, target];
            match (command, option) {
                ("tell", "--title" | "--model" | "--effort") => continue,
                ("self-test", "--prompt" | "--title") => continue,
                ("self-test", _) | (_, "--prompt") => {}
                _ => args.extend(["--prompt", "fixture"]),
            }
            args.push(option);
            compare_argument_refusal(
                &mut errors,
                &Fixture::new(),
                &args,
                &value,
                &format!("{option} is not Unicode text"),
                false,
            );
        }
    }
    assert!(errors.is_empty(), "{}", errors.join("\n"));
}

#[test]
fn prompt_file_refuses_a_non_unicode_path_even_when_the_replacement_spelling_exists() {
    let fixture = Fixture::new();
    let path = fixture.base.join(non_unicode_value("prompt-"));
    #[cfg(target_os = "linux")]
    std::fs::write(&path, "the requested file").unwrap();
    std::fs::write(fixture.base.join("prompt-\u{fffd}"), "").unwrap();
    for (command, target) in [
        ("ask", "codex"),
        ("tell", "session-target"),
        ("reopen", "session-target"),
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_tabcli"))
            .args([command, target, "--prompt-file"])
            .arg(&path)
            .env("AGENT_BRIDGE_NATIVE_STATE_DIR", &fixture.root)
            .output()
            .unwrap();
        assert_eq!(
            error_of(&output).trim(),
            "Error: --prompt-file path is not Unicode text",
            "{command}"
        );
        assert!(!fixture.root.exists());
    }
}

// The refusal a command gave, without its `Error: ` prefix, or what it did instead.
fn outcome(output: &Output) -> String {
    match output.status.code() {
        Some(101) => format!(
            "panicked: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ),
        _ if output.status.success() => "command succeeded".to_owned(),
        _ => {
            let error = error_of(output);
            let error = error.trim();
            error.strip_prefix("Error: ").unwrap_or(error).to_owned()
        }
    }
}

// A Unicode spelling of a directory whose own name is not Unicode text: `.` inside it, and on
// Linux a symlink. Every command that resolves the workspace refuses it as `ask` does, under
// the command's own error output, and none panics or creates the state root.
#[cfg(any(target_os = "linux", windows))]
#[test]
fn commands_refuse_a_workspace_that_resolves_to_a_non_unicode_path() {
    let fixture = Fixture::new();
    let workspace = fixture.base.join(non_unicode_value("workspace-"));
    std::fs::create_dir(&workspace).unwrap();
    #[cfg(target_os = "linux")]
    std::os::unix::fs::symlink(&workspace, fixture.base.join("link")).unwrap();
    let spellings = [
        Some((workspace.clone(), ".")),
        cfg!(target_os = "linux").then(|| (fixture.base.clone(), "link")),
    ];
    let empty = fixture.directory("empty-path");
    let mut cases = Vec::new();
    for (directory, spelling) in spellings.iter().flatten() {
        for args in [
            &["status", "--workspace", spelling, "--json"][..],
            &["status", "--workspace", spelling],
            &["search", "needle", "--workspace", spelling, "--json"],
            &["sessions", "--workspace", spelling, "--json"],
            &["consent", "inspect", spelling, "--json"],
            &["consent", "revoke", spelling, "--json"],
            &["consent", "reset", spelling, "--json"],
        ] {
            cases.push((directory, args.to_vec()));
        }
    }
    // Without --workspace, these commands take the current directory as the workspace.
    for args in [
        &["status", "--json"][..],
        &["search", "needle", "--json"],
        &["doctor", "--provider", "codex", "--json"],
    ] {
        cases.push((&workspace, args.to_vec()));
    }
    let mut errors = Vec::new();
    for (directory, args) in cases {
        let output = Command::new(env!("CARGO_BIN_EXE_tabcli"))
            .args(&args)
            .current_dir(directory)
            .env("AGENT_BRIDGE_NATIVE_STATE_DIR", &fixture.root)
            .env("HOME", &fixture.base)
            .env("PATH", &empty)
            .env_remove("AGENT_BRIDGE_NATIVE_SESSION_ID")
            .env_remove("HC_TERMINAL_ID")
            .output()
            .unwrap();
        let actual = outcome(&output);
        if actual != "workspace path is not Unicode text" {
            errors.push(format!("{args:?}: {actual}"));
        }
        if fixture.root.exists() {
            errors.push(format!("{args:?}: created the state root"));
            std::fs::remove_dir_all(&fixture.root).unwrap();
        }
    }
    assert!(errors.is_empty(), "{}", errors.join("\n"));
}

// A Windows junction keeps its own Unicode spelling as the current directory, while its target's
// name is not Unicode text: doctor refuses it as `status` does.
#[cfg(windows)]
#[test]
fn doctor_refuses_a_junction_to_a_non_unicode_directory() {
    let fixture = Fixture::new();
    let target = fixture.base.join(non_unicode_value("workspace-"));
    std::fs::create_dir(&target).unwrap();
    let junction = fixture.base.join("junction");
    let created = Command::new("cmd")
        .args(["/C", "mklink", "/J"])
        .arg(&junction)
        .arg(&target)
        .output()
        .unwrap();
    assert!(created.status.success(), "{created:?}");
    let empty = fixture.directory("empty-path");
    for args in [
        &["doctor", "--provider", "codex", "--json"][..],
        &["status", "--json"],
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_tabcli"))
            .args(args)
            .current_dir(&junction)
            .env("AGENT_BRIDGE_NATIVE_STATE_DIR", &fixture.root)
            .env("PATH", &empty)
            .env_remove("AGENT_BRIDGE_NATIVE_SESSION_ID")
            .env_remove("HC_TERMINAL_ID")
            .output()
            .unwrap();
        assert_eq!(
            outcome(&output),
            "workspace path is not Unicode text",
            "{args:?}"
        );
    }
}

// A provider found on a PATH entry whose name is not Unicode text: `ask` refuses it before the
// state root exists, and doctor reports the refusal in the executable row. On Linux the tmux of
// that entry stays usable; doctor's evidence carries no path for it.
#[cfg(any(target_os = "linux", windows))]
#[test]
fn a_provider_on_a_non_unicode_path_entry_is_refused_before_the_session_exists() {
    let fixture = Fixture::new();
    let bin = fixture.base.join(non_unicode_value("bin-"));
    std::fs::create_dir(&bin).unwrap();
    #[cfg(target_os = "linux")]
    for (name, version) in [("codex", "codex-cli 0.169.0"), ("tmux", "tmux 3.4")] {
        use std::os::unix::fs::PermissionsExt;
        let file = bin.join(name);
        std::fs::write(&file, format!("#!/bin/sh\necho '{version}'\n")).unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    #[cfg(windows)]
    std::fs::write(bin.join("codex.exe"), b"").unwrap();
    let workspace = fixture.directory("workspace");
    let run = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_tabcli"))
            .args(args)
            .current_dir(&workspace)
            .env("AGENT_BRIDGE_NATIVE_STATE_DIR", &fixture.root)
            .env("HOME", &fixture.base)
            .env("PATH", &bin)
            .env_remove("AGENT_BRIDGE_NATIVE_SESSION_ID")
            .env_remove("HC_TERMINAL_ID")
            .output()
            .unwrap()
    };
    let refusal = "codex executable path is not Unicode text";
    let output = run(&["ask", "codex", "--prompt", "test", "--json"]);
    assert_eq!(outcome(&output), refusal);
    assert!(!fixture.root.exists(), "created the state root");
    for probe in [false, true] {
        let mut args = vec!["doctor", "--provider", "codex", "--json"];
        if probe {
            args.push("--probe");
        }
        let output = run(&args);
        assert!(output.status.success(), "{}", outcome(&output));
        let report: Value = serde_json::from_slice(&output.stdout).unwrap();
        let row = |id: &str| {
            report["checks"]
                .as_array()
                .unwrap()
                .iter()
                .find(|check| check["id"] == id)
                .cloned()
                .unwrap_or_else(|| panic!("no {id} row: {report:#}"))
        };
        let executable = row("provider_executable");
        assert_eq!(executable["availability"], "unavailable");
        assert_eq!(executable["detail"], refusal);
        assert_eq!(report["scope"]["executable"], Value::Null);
        #[cfg(target_os = "linux")]
        {
            let tmux = row("tmux");
            assert_eq!(tmux["reason_code"], "tmux_found", "{tmux}");
            assert_eq!(tmux["evidence"]["path"], Value::Null, "{tmux}");
        }
    }
}

// `settings` reports its file beneath the state root; a root that is not Unicode text is
// refused, as `ask` refuses it, before anything is written there.
#[test]
fn settings_refuse_a_non_unicode_state_root_before_creating_it() {
    let fixture = Fixture::new();
    let root = fixture.base.join(non_unicode_value("state-"));
    let mut errors = Vec::new();
    for args in [
        &["settings", "--json"][..],
        &["settings", "macos-open-mode", "tab-first"],
    ] {
        let output = fixture
            .command_builder(args, &[])
            .env("AGENT_BRIDGE_NATIVE_STATE_DIR", &root)
            .output()
            .unwrap();
        let actual = outcome(&output);
        if actual != "state root path is not Unicode text" {
            errors.push(format!("{args:?}: {actual}"));
        }
        if root.exists() {
            errors.push(format!("{args:?}: created the state root"));
        }
    }
    assert!(errors.is_empty(), "{}", errors.join("\n"));
}

#[test]
fn free_text_filters_refuse_non_unicode_values() {
    let mut errors = Vec::new();
    let value = non_unicode_value("value-");
    for (args, expected) in [
        (&["search"][..], "search QUERY is not Unicode text"),
        (&["sessions", "--state"], "--state is not Unicode text"),
    ] {
        compare_argument_refusal(&mut errors, &Fixture::new(), args, &value, expected, true);
    }
    assert!(errors.is_empty(), "{}", errors.join("\n"));
    // The error envelope does not echo a query it refused.
    let output = Fixture::new()
        .command_builder(&["search"], &[])
        .arg(&value)
        .arg("--json")
        .output()
        .unwrap();
    let reply: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(reply["query"], Value::Null, "{reply}");
}

#[cfg(target_os = "linux")]
mod herdr_launch {
    use super::*;
    use std::{
        ffi::{CString, OsStr},
        fs::{self, File, OpenOptions},
        io::{BufRead, BufReader, Write},
        os::unix::{
            ffi::OsStrExt,
            fs::{OpenOptionsExt, PermissionsExt},
            net::{UnixListener, UnixStream},
        },
        process::Stdio,
        time::{Duration, Instant},
    };

    const TIMEOUT: Duration = Duration::from_secs(10);

    fn socket_directory() -> tempfile::TempDir {
        tempfile::Builder::new()
            .prefix("tla")
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir_in("/tmp")
            .unwrap()
    }

    fn installed_codex(fixture: &Fixture) -> PathBuf {
        let bin = fixture.directory("bin");
        let codex = bin.join("codex");
        fs::write(&codex, "#!/bin/sh\necho 'codex-cli 0.169.0'\n").unwrap();
        fs::set_permissions(&codex, fs::Permissions::from_mode(0o755)).unwrap();
        bin
    }

    fn ask(fixture: &Fixture, bin: &Path, timeout: &str) -> Command {
        let mut command = fixture.command_builder(
            &[
                "ask",
                "codex",
                "--terminal",
                "herdr",
                "--prompt",
                "test",
                "--timeout-secs",
                timeout,
                "--json",
            ],
            &[("USERPROFILE", &fixture.base), ("PATH", bin)],
        );
        for name in [
            "HC_SESSION",
            "HC_SOCKET",
            "XDG_STATE_HOME",
            "XDG_RUNTIME_DIR",
            "XDG_CONFIG_HOME",
        ] {
            command.env_remove(name);
        }
        command
    }

    fn run_core(stream: UnixStream) -> bool {
        stream.set_read_timeout(Some(TIMEOUT)).unwrap();
        let mut stream = BufReader::new(stream);
        let mut line = String::new();
        if stream.read_line(&mut line).unwrap() == 0 {
            return false;
        }
        let hello: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(hello["method"], "hello");
        let reply = serde_json::json!({
            "jsonrpc": "2.0", "id": hello["id"],
            "result": {
                "generation": 1, "version": "0.1.21", "core": {"id": "fixture"},
                "methods": ["terminal.run", "terminal.get", "terminal.kill", "terminal.rm",
                            "terminal.send", "terminal.read"]
            }
        });
        writeln!(stream.get_mut(), "{reply}").unwrap();
        line.clear();
        stream.read_line(&mut line).unwrap();
        let run: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(run["method"], "terminal.run");
        let reply = serde_json::json!({
            "jsonrpc": "2.0", "id": run["id"],
            "error": {"code": -32000, "message": "fixture refused", "data": {"kind": "spawn_failed"}}
        });
        writeln!(stream.get_mut(), "{reply}").unwrap();
        true
    }

    fn scripted_core(socket: &Path) -> std::thread::JoinHandle<bool> {
        let listener = UnixListener::bind(socket).unwrap();
        std::thread::spawn(move || run_core(listener.accept().unwrap().0))
    }

    fn join_core(socket: &Path, core: std::thread::JoinHandle<bool>) -> bool {
        // Release the fixture if TAB never connected.
        drop(UnixStream::connect(socket));
        core.join().unwrap()
    }

    #[test]
    fn ask_refuses_a_non_unicode_herdr_socket_before_creating_the_state_root() {
        for with_home in [false, true] {
            let fixture = Fixture::new();
            let bin = installed_codex(&fixture);
            let directory = socket_directory();
            let socket = directory.path().join(OsStr::from_bytes(b"core-\xff.sock"));
            let core = scripted_core(&socket);
            let mut command = ask(&fixture, &bin, "15");
            command.env("HC_SOCKET", &socket);
            if with_home {
                command.env("HOME", &fixture.base);
            }
            let output = command.output().unwrap();
            let reached_core = join_core(&socket, core);
            let error = error_of(&output);
            assert!(
                !fixture.root.exists() && !reached_core,
                "HOME set: {with_home}, state root exists: {}, reached core: {reached_core}, error: {error}",
                fixture.root.exists()
            );
            assert_eq!(error, "HC_SOCKET path is not Unicode text");
        }
    }

    fn make_config_fifo(config: &Path) {
        let path = CString::new(config.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
    }

    fn config_writer(config: &Path) -> File {
        let deadline = Instant::now() + TIMEOUT;
        loop {
            match OpenOptions::new()
                .write(true)
                .custom_flags(libc::O_NONBLOCK)
                .open(config)
            {
                Ok(file) => return file,
                Err(error)
                    if error.raw_os_error() == Some(libc::ENXIO) && Instant::now() < deadline =>
                {
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(error) => panic!("Herdr config reader did not open the FIFO: {error}"),
            }
        }
    }

    #[test]
    fn explicit_herdr_discovery_can_use_more_than_the_caller_check_budget() {
        let fixture = Fixture::new();
        let bin = installed_codex(&fixture);
        let socket_dir = socket_directory();
        let socket = socket_dir.path().join("configured.sock");
        let core = scripted_core(&socket);
        let config_home = fixture.directory("config");
        let config = fixture.directory("config/herdr-core").join("config.toml");
        make_config_fifo(&config);
        let child = ask(&fixture, &bin, "45")
            .env("HOME", &fixture.base)
            .env("XDG_CONFIG_HOME", &config_home)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut writer = config_writer(&config);
        // The reader has opened the FIFO. Release a valid config after the caller-check
        // limit and within the launch's 30-second budget, which reserves two for cleanup.
        std::thread::sleep(Duration::from_secs(12));
        let config_written = writeln!(writer, "socket = {:?}", socket.to_str().unwrap());
        drop(writer);
        let output = child.wait_with_output().unwrap();
        let reached_core = join_core(&socket, core);
        let error = error_of(&output);
        assert!(
            reached_core
                && error.ends_with("Herdr refused terminal.run (spawn_failed): fixture refused"),
            "configuration write: {config_written:?}, reached core: {reached_core}, error: {error}"
        );
    }

    #[test]
    fn ask_opens_the_herdr_endpoint_selected_before_the_config_changes() {
        let fixture = Fixture::new();
        let bin = installed_codex(&fixture);
        let socket_dir = socket_directory();
        let socket = socket_dir.path().join("configured.sock");
        let core = scripted_core(&socket);
        let config_home = fixture.directory("config");
        let config_dir = fixture.directory("config/herdr-core");
        let config = config_dir.join("config.toml");
        let new_config = config_dir.join("next.toml");
        fs::write(&new_config, "# use the runtime directory\n").unwrap();
        let runtime = socket_dir.path().join(OsStr::from_bytes(b"runtime-\xff"));
        make_config_fifo(&config);
        let child = ask(&fixture, &bin, "15")
            .env("HOME", &fixture.base)
            .env("XDG_CONFIG_HOME", &config_home)
            .env("XDG_RUNTIME_DIR", &runtime)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut first_config = config_writer(&config);
        // TAB already holds the first file open. Any later open sees the replacement.
        fs::rename(&new_config, &config).unwrap();
        writeln!(first_config, "socket = {:?}", socket.to_str().unwrap()).unwrap();
        drop(first_config);
        let output = child.wait_with_output().unwrap();
        let reached_core = join_core(&socket, core);
        let error = error_of(&output);
        assert!(reached_core && error.contains("fixture refused"), "{error}");

        let reply: Value = serde_json::from_slice(&output.stdout).unwrap();
        let id = reply["session"].as_str().unwrap();
        let closed = fixture.command(&["close-session", id, "--explicit", "--json"], &[]);
        assert!(closed.status.success(), "{closed:?}");
        let session = fixture.root.join(id);
        for name in ["closed.json", "status.json"] {
            let path = session.join(name);
            let mut record: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
            record["updated_unix_ms"] = serde_json::json!(1);
            fs::write(path, serde_json::to_vec(&record).unwrap()).unwrap();
        }
        let pruned = fixture.command(
            &[
                "prune-sessions",
                "--closed-before-days",
                "1",
                "--explicit",
                "--json",
            ],
            &[],
        );
        assert!(pruned.status.success(), "{pruned:?}");
        assert!(!session.exists());
    }
}
