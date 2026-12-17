use crate::native::session::close as session_close;
#[test]
fn launch_context_does_not_depend_on_terminal_environment() {
    if !crate::native::process_env::tests::without_bridge_environment(
        module_path!(),
        "launch_context_does_not_depend_on_terminal_environment",
    ) {
        return;
    }

    let directory = Path::new("/custom state/session-e1");
    let wrapper = crate::native::process_env::tests::wrapper_for(directory);
    let (passed_directory, command) =
        host_launch_command(directory, "attempt-e1", &wrapper).unwrap();
    assert_eq!(passed_directory, directory.to_str().unwrap());
    assert!(command.contains("native-warp-host '/custom state/session-e1' 'attempt-e1'"));
    assert!(command.ends_with(&wrapper));
}

#[test]
fn actual_host_builder_routes_directory_and_attempt() {
    let directory = Path::new("/custom state/session-e1");
    let attempt = "0123456789abcdef0123456789ABCDEF";
    let (_, command) = host_launch_command(directory, attempt, "wrapper").unwrap();
    let invocation = command.split_once(" || exit; ").unwrap().0;
    let args = super::super::test_support::host_argv(invocation);
    assert_eq!(args, [HOST_COMMAND, directory.to_str().unwrap(), attempt]);
    assert!(
        matches!(crate::native::parse_args(args).unwrap(), crate::native::NativeCommand::Host(crate::native::terminal::host::HostCommand::Warp { directory: actual, attempt: token }) if actual == directory && token == attempt)
    );
}

#[test]
fn control_and_dispatch_drop_caller_session_environment() {
    let client = ControlClient {
        bundle: "/Applications/Warp.app".into(),
        executable: "/unused/warp".into(),
        inject_warpctrl: true,
        app_id: "test".into(),
        channel: "test".into(),
        scheme: "warp".into(),
        config_dir: "/unused".into(),
    };
    for command in [
        control_command(&client, &[]),
        dispatch_command(&client, "warp://test"),
    ] {
        crate::native::process_env::tests::assert_helper_environment(&command, &[]);
    }
}

use std::{cell::Cell, os::unix::process::CommandExt};

use super::*;

// The actions the fake endpoint offers: what TAB's production paths call, and no more.
const OFFERED_ACTIONS: &[&str] = &[
    "instance.inspect",
    "window.list",
    "tab.list",
    "tab.inspect",
    "tab.rename",
    "tab.close",
];

struct FakeRunner {
    directory: PathBuf,
    attempt: String,
    clients: Vec<ControlClient>,
    dispatched: bool,
    ambiguous: bool,
    wrong_rename_identity: bool,
    wrong_inspect_identity: bool,
    tab_present: bool,
    window_present: bool,
    siblings: Vec<String>,
    inspect_error: Option<&'static str>,
    instance_inspect_error: Option<&'static str>,
    cancel_close: bool,
    close_removes_tab: bool,
    write_offer: bool,
    multiple_instances: bool,
    missing_action: bool,
    block_control_binding: bool,
    calls: Vec<Vec<String>>,
    process_birth: Option<(u64, u64)>,
    birth_unreadable: bool,
    proof_failures: usize,
    proof_reply: Option<&'static str>,
    proof_selector_error: Option<&'static str>,
    proof_calls: usize,
    require_session_binding: bool,
    proof_executed: usize,
    offered_title: String,
    rename_error: Option<&'static str>,
    close_error: Option<&'static str>,
    reuse_window: bool,
    no_window: bool,
    uri_new_window: bool,
    dispatch_uncertain: bool,
    // How long the creating dispatch stalls, as a busy machine can.
    dispatch_delay: Duration,
    // The fake follows pinned d5d23e: `launch` is always handled, `tab_config`
    // only with TabConfigs (uri/mod.rs:142, 153).
    tab_configs_enabled: bool,
    launch_uri: bool,
    created: bool,
    home_tab: bool,
    launch_into_existing: bool,
}

impl FakeRunner {
    fn new(directory: &Path, attempt: &str) -> Self {
        Self {
            directory: directory.to_owned(),
            attempt: attempt.to_owned(),
            clients: Vec::new(),
            dispatched: false,
            ambiguous: false,
            wrong_rename_identity: false,
            wrong_inspect_identity: false,
            tab_present: true,
            window_present: true,
            siblings: Vec::new(),
            inspect_error: None,
            instance_inspect_error: None,
            cancel_close: false,
            close_removes_tab: true,
            write_offer: true,
            multiple_instances: false,
            missing_action: false,
            block_control_binding: false,
            calls: Vec::new(),
            process_birth: Some((100, 123)),
            birth_unreadable: false,
            proof_failures: 0,
            proof_reply: None,
            proof_selector_error: None,
            proof_calls: 0,
            require_session_binding: false,
            proof_executed: 0,
            offered_title: format!("agent-bridge-offer-{attempt}"),
            rename_error: None,
            close_error: None,
            reuse_window: false,
            no_window: false,
            uri_new_window: false,
            dispatch_uncertain: false,
            dispatch_delay: Duration::ZERO,
            tab_configs_enabled: true,
            launch_uri: false,
            created: false,
            home_tab: false,
            launch_into_existing: false,
        }
    }

    fn owned_window(&self) -> &'static str {
        if self.reuse_window && !self.no_window && !self.uri_new_window {
            "old-window"
        } else {
            "new-window"
        }
    }

    fn json(value: Value) -> CommandOutput {
        CommandOutput {
            success: true,
            stdout: serde_json::to_vec(&value).unwrap(),
            stderr: Vec::new(),
        }
    }

    fn error(code: &str) -> CommandOutput {
        CommandOutput {
            success: false,
            stdout: serde_json::to_vec(&json!({
                "ok": false,
                "error": {"code": code, "message": "fake error"}
            }))
            .unwrap(),
            stderr: Vec::new(),
        }
    }
}

impl WarpRunner for FakeRunner {
    fn control_clients(&mut self) -> Result<Vec<ControlClient>> {
        Ok(self.clients.clone())
    }

    fn attempt_token(&mut self) -> Result<String> {
        Ok(self.attempt.clone())
    }

    fn process_birth(&mut self, _pid: u32) -> Result<Option<(u64, u64)>> {
        if self.birth_unreadable {
            bail!("injected app birth unreadable");
        }
        Ok(self.process_birth)
    }

    fn control(
        &mut self,
        client: &ControlClient,
        args: &[String],
        deadline: Instant,
    ) -> Result<CommandOutput> {
        let command = control_command(client, args);
        assert_eq!(command.get_program(), client.executable.as_os_str());
        let mut expected = Vec::new();
        if client.inject_warpctrl {
            expected.push("--warpctrl".to_owned());
        }
        expected.extend(["--output-format".into(), "json".into()]);
        expected.extend_from_slice(args);
        assert_eq!(
            command.get_args().collect::<Vec<_>>(),
            expected.iter().map(OsStr::new).collect::<Vec<_>>()
        );
        self.calls.push(args.to_vec());
        let command = args.iter().take(2).map(String::as_str).collect::<Vec<_>>();
        Ok(match command.as_slice() {
            ["instance", "list"] => {
                let mut instances = vec![json!({
                    "instance_id": "instance-1", "pid": 42, "channel": "stable",
                    "app_id": "dev.warp.Warp-Stable", "protocol_version": 1
                })];
                if self.multiple_instances {
                    instances.push(json!({
                        "instance_id": "instance-2", "pid": 43, "channel": "stable",
                        "app_id": "dev.warp.Warp-Stable", "protocol_version": 1
                    }));
                }
                Self::json(json!({"instances": instances}))
            }
            ["instance", "inspect"] => {
                if let Some(code) = self.instance_inspect_error {
                    return Ok(Self::error(code));
                }
                let instance = args.last().unwrap();
                let actions = OFFERED_ACTIONS
                    .iter()
                    .filter(|name| !self.missing_action || **name != "tab.close")
                    .map(|name| json!({"name": name}))
                    .collect::<Vec<_>>();
                Self::json(json!({
                    "instance_id": instance,
                    "pid": if instance == "instance-1" { 42 } else { 43 },
                    "channel": "stable",
                    "app_id": "dev.warp.Warp-Stable",
                    "protocol_version": 1,
                    "actions": actions
                }))
            }
            ["window", "list"] => {
                if args.last().is_some_and(|instance| instance == "instance-2") {
                    return Ok(Self::json(
                        json!({"windows": [{"window_id": "second-window"}]}),
                    ));
                }
                let mut windows = if self.no_window {
                    Vec::new()
                } else {
                    vec![json!({"window_id": "old-window"})]
                };
                if self.created && self.owned_window() == "new-window" {
                    windows.push(json!({"window_id": "new-window"}));
                }
                if self.dispatched && self.ambiguous {
                    windows.push(json!({"window_id": "other-window"}));
                }
                Self::json(json!({"windows": windows}))
            }
            ["tab", "list"] => {
                let window = args.last().unwrap();
                let tabs = match window.as_str() {
                    "old-window" => {
                        let mut tabs =
                            vec![json!({"tab_id": "old-tab", "window_id": "old-window"})];
                        if self.created && self.owned_window() == "old-window" && self.tab_present {
                            tabs.push(json!({"tab_id": "new-tab", "window_id": "old-window"}));
                        }
                        tabs
                    }
                    "new-window" if !self.window_present => Vec::new(),
                    "new-window" => {
                        let mut tabs = self
                            .siblings
                            .iter()
                            .map(|id| json!({"tab_id": id, "window_id": "new-window"}))
                            .collect::<Vec<_>>();
                        if self.home_tab {
                            tabs.push(json!({"tab_id": "home-tab", "window_id": "new-window"}));
                        }
                        if self.tab_present {
                            tabs.insert(0, json!({"tab_id": "new-tab", "window_id": "new-window"}));
                        }
                        tabs
                    }
                    "other-window" => {
                        vec![json!({"tab_id": "other-tab", "window_id": "other-window"})]
                    }
                    "second-window" => {
                        vec![json!({"tab_id": "second-tab", "window_id": "second-window"})]
                    }
                    _ => Vec::new(),
                };
                Self::json(json!({"tabs": tabs}))
            }
            ["tab", "rename"] => {
                if args.iter().any(|arg| arg == "--tab-title") {
                    self.proof_calls += 1;
                    assert!(
                        !self.directory.join(CONTROL_FILE).exists(),
                        "proof precedes binding"
                    );
                    assert_eq!(args[3], "instance-1");
                    assert_eq!(args[5], self.owned_window());
                    let title = &args[7];
                    assert_eq!(title, &format!("agent-bridge-offer-{}", self.attempt));
                    assert_eq!(
                        args.last().unwrap(),
                        title,
                        "same-title proof cannot change the offer title"
                    );
                    if let Some(code) = self.proof_selector_error {
                        return Ok(Self::error(code));
                    }
                    if self.offered_title != *title {
                        return Ok(Self::error("missing_target"));
                    }
                    // Upstream selects a unique exact display title, then sets that same title.
                    self.proof_executed += 1;
                    if self.proof_failures > 0 {
                        self.proof_failures -= 1;
                        return match self.proof_reply {
                            Some("malformed") => Ok(CommandOutput {
                                success: true,
                                stdout: b"{".to_vec(),
                                stderr: Vec::new(),
                            }),
                            Some("timeout") => {
                                thread::sleep(deadline.saturating_duration_since(Instant::now()));
                                bail!("executed same-title proof, lost reply at timeout");
                            }
                            _ => bail!("executed same-title proof, reply lost"),
                        };
                    }
                    if self.block_control_binding {
                        write_new_json(
                            &self.directory.join(CONTROL_FILE),
                            &json!({"occupied": true}),
                        )?;
                    }
                    return Ok(Self::json(json!({
                        "action": if self.proof_reply == Some("wrong_action") { "tab.close" } else { "tab.rename" },
                        "ok": self.proof_reply != Some("not_ok"),
                        "instance_id": if self.proof_reply == Some("wrong_instance") { "wrong-instance" } else { "instance-1" },
                        "window_id": if self.proof_reply == Some("wrong_window") { "wrong-window" } else { self.owned_window() },
                        "tab_id": if self.proof_reply == Some("wrong_tab") { "wrong-tab" } else { "new-tab" },
                    })));
                }
                assert!(
                    self.directory.join(CONTROL_FILE).exists(),
                    "binding precedes mutation"
                );
                if self.require_session_binding {
                    let binding: TerminalSession = read_record(
                        &self.directory.join("proof-session-binding.json"),
                        "test session binding",
                    )?;
                    assert_eq!(
                        binding,
                        session(),
                        "exact session binding precedes final rename"
                    );
                }
                if let Some(code) = self.rename_error {
                    if code == "timeout" {
                        bail!("injected rename timeout");
                    }
                    if code == "malformed" {
                        return Ok(CommandOutput {
                            success: true,
                            stdout: b"{".to_vec(),
                            stderr: Vec::new(),
                        });
                    }
                    return Ok(Self::error(code));
                }
                Self::json(json!({
                    "action": "tab.rename", "ok": true, "instance_id": "instance-1",
                    "window_id": self.owned_window(),
                    "tab_id": if self.wrong_rename_identity { "wrong-tab" } else { "new-tab" }
                }))
            }
            ["tab", "inspect"] => {
                if args.iter().any(|arg| arg == "--tab-title") {
                    return Ok(Self::error("invalid_selector"));
                }
                if let Some(code) = self.inspect_error {
                    Self::error(code)
                } else if self.tab_present {
                    Self::json(json!({
                        "action": "tab.inspect",
                        "tab": {
                            "tab_id": if self.wrong_inspect_identity { "wrong-tab" } else { "new-tab" },
                            "window_id": self.owned_window()
                        }
                    }))
                } else {
                    Self::error("stale_target")
                }
            }
            ["tab", "close"] => {
                if let Some(code) = self.close_error {
                    if self.close_removes_tab {
                        self.tab_present = false;
                    }
                    return Ok(Self::error(code));
                }
                if self.cancel_close {
                    Self::error("target_state_conflict")
                } else {
                    if self.close_removes_tab {
                        self.tab_present = false;
                        if self.siblings.is_empty() && self.owned_window() != "old-window" {
                            self.window_present = false;
                        }
                    }
                    Self::json(json!({
                        "action": "tab.close", "ok": true, "instance_id": "instance-1"
                    }))
                }
            }
            _ => bail!("unexpected fake Warp command: {args:?}"),
        })
    }

    fn dispatch_uri(
        &mut self,
        client: &ControlClient,
        uri: &str,
        directory: &Path,
        attempt: &str,
        _deadline: Instant,
    ) -> Result<()> {
        std::thread::sleep(self.dispatch_delay);
        let command = dispatch_command(client, uri);
        assert_eq!(command.get_program(), OsStr::new("/usr/bin/open"));
        assert_eq!(
            command.get_args().collect::<Vec<_>>(),
            vec![OsStr::new("-a"), client.bundle.as_os_str(), OsStr::new(uri)]
        );
        assert_eq!(directory, self.directory);
        assert_eq!(attempt, self.attempt);
        assert!(!self.dispatched, "one URI creation only");
        self.dispatched = true;
        let name = format!("agent-bridge-{attempt}");
        let tab_config = client.config_dir.join(format!("{name}.toml"));
        let launch_config = client
            .config_dir
            .with_file_name("launch_configurations")
            .join(format!("{name}.yaml"));
        // Both routes must carry the same gate in front of the same launch command.
        let plan: HostPlan = read_record(&directory.join(HOST_PLAN_FILE), "plan").unwrap();
        let gated = gated_launch_command(
            &format!(
                "{} native-warp-host {} {}",
                shell_quote(std::env::current_exe().unwrap().as_os_str()),
                shell_quote(directory.as_os_str()),
                shell_quote(OsStr::new(attempt))
            ),
            &plan.command,
        );
        self.launch_uri = uri == format!("warp://launch/{name}");
        let new_window = if self.launch_uri {
            assert!(!tab_config.exists(), "one creation config only");
            let text = fs::read_to_string(&launch_config).unwrap();
            // Raw, a YAML 1.1 reader folds these as line breaks or refuses them.
            assert!(!text.chars().any(|character| {
                ('\u{7f}'..='\u{9f}').contains(&character)
                    || "\u{2028}\u{2029}\u{feff}\u{fffe}\u{ffff}".contains(character)
            }));
            // Pinned launch_config.rs:15-21, 37-47, 190-206, 278-290, 364-367.
            assert_eq!(
                serde_json::from_str::<Value>(&text).unwrap(),
                json!({
                    "name": name,
                    "active_window_index": 0,
                    "windows": [{
                        "active_tab_index": 0,
                        "tabs": [{
                            "title": format!("agent-bridge-offer-{attempt}"),
                            "layout": {"cwd": directory.to_str().unwrap()},
                            "commands": [{"exec": gated}]
                        }]
                    }]
                })
            );
            assert_eq!(
                fs::metadata(&launch_config).unwrap().permissions().mode() & 0o777,
                0o600
            );
            true
        } else {
            let new_window = uri == format!("warp://tab_config/{name}?new_window=true");
            assert!(new_window || uri == format!("warp://tab_config/{name}"));
            assert!(!launch_config.exists(), "one creation config only");
            let parsed: toml::Value = fs::read_to_string(&tab_config).unwrap().parse().unwrap();
            assert_eq!(
                parsed
                    .as_table()
                    .unwrap()
                    .keys()
                    .map(String::as_str)
                    .collect::<Vec<_>>(),
                ["name", "panes", "title"]
            );
            assert_eq!(
                parsed["panes"][0]
                    .as_table()
                    .unwrap()
                    .keys()
                    .map(String::as_str)
                    .collect::<Vec<_>>(),
                ["commands", "directory", "id", "type"]
            );
            assert_eq!(
                parsed["title"].as_str().unwrap(),
                format!("agent-bridge-offer-{attempt}")
            );
            assert_eq!(parsed["panes"].as_array().unwrap().len(), 1);
            assert_eq!(parsed["panes"][0]["id"].as_str(), Some("main"));
            assert_eq!(parsed["panes"][0]["type"].as_str(), Some("terminal"));
            assert_eq!(parsed["panes"][0]["directory"].as_str(), directory.to_str());
            assert_eq!(parsed["panes"][0]["commands"].as_array().unwrap().len(), 1);
            assert_eq!(
                parsed["panes"][0]["commands"][0].as_str(),
                Some(gated.as_str())
            );
            assert_eq!(
                fs::metadata(&tab_config).unwrap().permissions().mode() & 0o777,
                0o600
            );
            new_window
        };
        if self.launch_uri || self.tab_configs_enabled {
            self.created = true;
            self.uri_new_window = new_window && !self.launch_into_existing;
            // A window opened for a Tab Config is an empty workspace, which has a
            // tab of its own beside the configured one (uri/mod.rs:838-849,
            // root_view.rs:1231-1243, workspace/view.rs:4430-4461). A Launch
            // Configuration window holds its template's tabs only (3939-4034).
            self.home_tab = !self.launch_uri && (new_window || self.no_window);
            if self.write_offer {
                write_new_json(
                    &directory.join(HOST_OFFER_FILE),
                    &HostOffer {
                        schema: RECORD_SCHEMA,
                        attempt: attempt.into(),
                        directory: directory.to_owned(),
                        pid: 77,
                        tty: "/dev/ttys777".into(),
                    },
                )?;
            }
        }
        if self.dispatch_uncertain {
            bail!("injected lost URI dispatch reply");
        }
        Ok(())
    }

    fn pause(&mut self, _duration: Duration) {}
}

fn fixture() -> (tempfile::TempDir, ControlClient, String) {
    let temp = tempfile::tempdir().unwrap();
    let bundle = temp.path().join("Warp.app");
    let executable = bundle.join("Contents/Resources/bin/warpctrl");
    fs::create_dir_all(executable.parent().unwrap()).unwrap();
    File::create(&executable).unwrap();
    fs::set_permissions(&executable, fs::Permissions::from_mode(0o700)).unwrap();
    let bundle = bundle.canonicalize().unwrap();
    let executable = executable.canonicalize().unwrap();
    let client = ControlClient {
        bundle,
        executable,
        inject_warpctrl: false,
        app_id: "dev.warp.Warp-Stable".into(),
        channel: "stable".into(),
        scheme: "warp".into(),
        config_dir: temp.path().join("tab_configs"),
    };
    (temp, client, "0123456789abcdef0123456789abcdef".into())
}

fn session() -> TerminalSession {
    TerminalSession::new(TerminalKind::Warp, "instance-1".into())
        .with_location(Some("new-tab".into()), Some("new-window".into()))
        .with_binding(Some("session-test".into()))
}

#[test]
fn public_seam_uses_supplied_directory_without_global_rescue() {
    fn close_owned_surface_only(
        directory: &Path,
        session: &TerminalSession,
        deadline: Instant,
    ) -> Result<CloseOutcome> {
        super::super::close_owned_session(
            super::super::INSTALLED,
            directory,
            "session-test",
            session,
            OwnedSurfaceClose::SurfaceOnly,
            deadline,
        )
    }

    use crate::native::terminal;
    const CHILD: &str = "AB_WARP_DIRECTORY_TEST";
    const TEST: &str = "native::terminal::macos::warp::tests::public_seam_uses_supplied_directory_without_global_rescue";
    if std::env::var_os(CHILD).is_none() {
        let root = tempfile::tempdir().unwrap();
        let output = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", TEST, "--test-threads=1", "--nocapture"])
            .env(CHILD, "1")
            .env("AGENT_BRIDGE_NATIVE_STATE_DIR", root.path())
            .output()
            .unwrap();
        crate::native::tests::assert_child_ran_this_test(&output);
        return;
    }
    let (temp, client, attempt) = fixture();
    let directory = temp.path().join("session-test");
    let global = PathBuf::from(std::env::var_os("AGENT_BRIDGE_NATIVE_STATE_DIR").unwrap())
        .join("session-test");
    for path in [&directory, &global] {
        fs::create_dir(path).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
    }
    let binding = ControlBinding {
        schema: RECORD_SCHEMA,
        attempt: attempt.clone(),
        bundle: client.bundle.clone(),
        executable: client.executable.clone(),
        inject_warpctrl: false,
        app_id: client.app_id.clone(),
        channel: client.channel.clone(),
        scheme: client.scheme.clone(),
        instance_id: "instance-1".into(),
        pid: std::process::id(),
        protocol_version: 1,
        process_birth: process::macos_process_start(std::process::id()).unwrap(),
    };
    // The executable is a fixture, never a terminal application. Unexpected control fails.
    let inspect = json!({"instance_id":"instance-1", "pid":binding.pid,
        "protocol_version":1, "actions":[], "app_id":client.app_id, "channel":client.channel});
    let tab = json!({"action":"tab.inspect", "tab":{"tab_id":"new-tab", "window_id":"new-window"}});
    fs::write(&client.executable, format!("#!/bin/sh\ncase \"$3 $4\" in\n'instance inspect') echo '{}' ;;\n'tab inspect') echo '{}' ;;\n*) exit 99 ;;\nesac\n", inspect, tab)).unwrap();
    RecordStore::at(&global.join(CONTROL_FILE))
        .write_json(&binding)
        .unwrap();
    let offer = HostOffer {
        schema: RECORD_SCHEMA,
        attempt,
        directory: directory.clone(),
        pid: 1,
        tty: "/dev/fixture".into(),
    };
    RecordStore::at(&directory.join(HOST_OFFER_FILE))
        .write_json(&offer)
        .unwrap();
    RecordStore::at(&global.join(HOST_OFFER_FILE))
        .write_json(&HostOffer {
            schema: offer.schema,
            attempt: offer.attempt.clone(),
            directory: global.clone(),
            pid: offer.pid,
            tty: offer.tty.clone(),
        })
        .unwrap();
    fn snapshot(path: &Path) -> BTreeMap<PathBuf, Option<Vec<u8>>> {
        let mut records = BTreeMap::new();
        for entry in fs::read_dir(path).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                records.insert(path.clone(), None);
                records.extend(snapshot(&path));
            } else {
                records.insert(path.clone(), Some(fs::read(path).unwrap()));
            }
        }
        records
    }
    for state in ["missing", "damaged", "present", "absent"] {
        match state {
            "missing" => {}
            "damaged" => fs::write(directory.join(CONTROL_FILE), "broken").unwrap(),
            _ => {
                let mut supplied = binding.clone();
                if state == "absent" {
                    supplied.pid = i32::MAX as u32;
                }
                RecordStore::at(&directory.join(CONTROL_FILE))
                    .write_json(&supplied)
                    .unwrap();
            }
        }
        let before = (snapshot(temp.path()), snapshot(global.parent().unwrap()));
        let present = terminal::surface_present(&directory, &session(), Duration::from_secs(2));
        let verified =
            terminal::verify_posix_surface(&directory, &session(), Some(Duration::from_secs(2)));
        match state {
            "present" => {
                assert!(present.unwrap());
                assert_eq!(verified.unwrap().as_deref(), Some("/dev/fixture"));
            }
            "absent" => {
                assert!(!present.unwrap());
                assert!(verified.is_err());
            }
            _ => {
                assert!(present.is_err(), "global record rescued {state}");
                assert!(verified.is_err());
            }
        }
        for close in [terminal::close_session_until, close_owned_surface_only] {
            let result = close(
                &directory,
                &session(),
                Instant::now() + Duration::from_secs(2),
            );
            if state == "absent" {
                assert_eq!(result.unwrap(), CloseOutcome::Missing);
            } else {
                assert!(result.is_err());
            }
        }
        assert_eq!(
            before,
            (snapshot(temp.path()), snapshot(global.parent().unwrap()))
        );
    }
    // Doctor must observe this Reader's directory, not the process-global root.
    // Keep a valid, present handle and binding at the global root in every case.
    use crate::native::query::observation::judgment::SurfacePresence;
    use crate::native::{diagnostics, doctor, query::observation::SessionEvidence, session::Store};
    Store::open_unchecked(&global)
        .write_terminal(&session())
        .unwrap();
    for state in ["present", "absent", "malformed", "mismatched"] {
        let mut supplied = binding.clone();
        if state == "absent" {
            supplied.pid = i32::MAX as u32;
        }
        RecordStore::at(&directory.join(CONTROL_FILE))
            .write_json(&supplied)
            .unwrap();
        if state == "malformed" {
            fs::write(directory.join(CONTROL_FILE), "broken").unwrap();
        }
        let mut handle = session();
        if state == "mismatched" {
            handle.managed_session_id = Some("session-other".into());
        }
        Store::open_unchecked(&directory)
            .write_terminal(&handle)
            .unwrap();
        let before = (snapshot(temp.path()), snapshot(global.parent().unwrap()));
        let reader = Reader::open_unchecked(&directory);
        let evidence = SessionEvidence::read(&reader, Ok(false));
        let presence = evidence
            .judge_surface_presence(&reader, std::time::Instant::now() + Duration::from_secs(2));
        let check = doctor::surface_presence_check(presence);
        assert_eq!(check.id, "terminal_surface");
        match state {
            "present" => {
                assert_eq!(*presence, SurfacePresence::Present);
                assert_eq!(check.availability, diagnostics::Availability::Available);
                assert_eq!(check.reason_code, "terminal_surface_present");
            }
            "absent" => {
                assert_eq!(*presence, SurfacePresence::Missing);
                assert_eq!(check.availability, diagnostics::Availability::Unavailable);
                assert_eq!(check.reason_code, "terminal_surface_missing");
            }
            _ => {
                let SurfacePresence::Unverified(reason) = presence else {
                    panic!("{state}: {presence:?}")
                };
                assert_eq!(check.availability, diagnostics::Availability::Unknown);
                assert_eq!(check.reason_code, "terminal_surface_unverified");
                if state == "mismatched" {
                    assert!(
                        reason.contains("belongs to managed session session-other"),
                        "{reason}"
                    );
                }
                let rendered = serde_json::to_value(&check).unwrap();
                assert!(rendered["detail"].as_str().unwrap().contains(reason));
            }
        }
        assert_eq!(
            before,
            (snapshot(temp.path()), snapshot(global.parent().unwrap())),
            "{state}"
        );
    }
    for id in [None, Some("session-other".to_owned())] {
        let mut handle = session();
        handle.managed_session_id = id;
        let error =
            terminal::surface_present(&directory, &handle, Duration::from_secs(1)).unwrap_err();
        assert!(error.to_string().contains("managed session"), "{error:#}");
    }
    RecordStore::at(&directory.join(CONTROL_FILE))
        .write_json(&binding)
        .unwrap();
    let wrong_offer = HostOffer {
        directory: global.clone(),
        ..offer
    };
    RecordStore::at(&directory.join(HOST_OFFER_FILE))
        .write_json(&wrong_offer)
        .unwrap();
    assert!(
        terminal::verify_posix_surface(&directory, &session(), None)
            .unwrap_err()
            .to_string()
            .contains("host offer")
    );
    for close in [terminal::close_session_until, close_owned_surface_only] {
        assert!(
            close(&directory, &session(), Instant::now())
                .unwrap_err()
                .to_string()
                .contains("deadline")
        );
    }
    fs::set_permissions(&directory, fs::Permissions::from_mode(0o755)).unwrap();
    assert!(
        terminal::surface_present(&directory, &session(), Duration::from_secs(1))
            .unwrap_err()
            .to_string()
            .contains("private")
    );
    fs::set_permissions(&directory, fs::Permissions::from_mode(0o700)).unwrap();
    let link_parent = tempfile::tempdir().unwrap();
    let link = link_parent.path().join("session-test");
    fs::write(&link, "not a directory").unwrap();
    assert!(
        terminal::surface_present(&link, &session(), Duration::from_secs(1))
            .unwrap_err()
            .to_string()
            .contains("non-directory")
    );
    fs::remove_file(&link).unwrap();
    std::os::unix::fs::symlink(&directory, &link).unwrap();
    assert!(
        terminal::surface_present(&link, &session(), Duration::from_secs(1))
            .unwrap_err()
            .to_string()
            .contains("non-directory")
    );
}

// The adapter takes the clients and the attempt token from its runner, in that
// order, before the open protocol, and every later operation reaches the same runner.
#[test]
fn adapter_opens_and_observes_through_its_own_runner() {
    let (temp, client, attempt) = fixture();
    let directory = temp.path().join("session-test");
    fs::create_dir(&directory).unwrap();
    fs::set_permissions(&directory, fs::Permissions::from_mode(0o700)).unwrap();
    let mut runner = FakeRunner::new(&directory, &attempt);
    runner.clients = vec![client];
    let local = Adapter::with_runner(runner);
    let adapter: &dyn MacTerminalAdapter = &local;
    let bound = Cell::new(false);
    let session = adapter
        .open_bound_tab(
            MacosOpenMode::TabFirst,
            ". launch.sh",
            &directory,
            Instant::now() + Duration::from_secs(4),
            Box::new(|record| {
                assert_eq!(record.tab_id.as_deref(), Some("new-tab"));
                record.managed_session_id = Some("session-test".into());
                bound.set(true);
                Ok(())
            }),
            Box::new(|| panic!("successful open stays bound")),
        )
        .unwrap();
    assert!(bound.get());
    assert_eq!(session.kind, TerminalKind::Warp);
    let binding: ControlBinding = read_record(&directory.join(CONTROL_FILE), "binding").unwrap();
    assert_eq!(
        binding.attempt, attempt,
        "the attempt token is the runner's"
    );
    let calls_after_open = local.runner().calls.len();
    assert!(calls_after_open > 0);
    assert!(
        adapter
            .surface_present(&directory, &session, Duration::from_secs(2))
            .unwrap()
    );
    assert!(local.runner().calls.len() > calls_after_open);
}

#[test]
fn production_orchestration_binds_before_releasing_host() {
    let (temp, client, attempt) = fixture();
    let config_dir = client.config_dir.clone();
    let directory = temp.path().join("session");
    fs::create_dir(&directory).unwrap();
    let mut runner = FakeRunner::new(&directory, &attempt);
    let bound = Cell::new(false);
    let result = open_bound_tab_with(
        &mut runner,
        OpenRequest {
            force_new_window: false,
            clients: &[client],
            command: ". launch.sh",
            directory: &directory,
            deadline: Instant::now() + Duration::from_secs(2),
            cleanup_deadline: Instant::now() + Duration::from_secs(3),
            attempt: &attempt,
        },
        |record| {
            assert_eq!(record.tab_id.as_deref(), Some("new-tab"));
            bound.set(true);
            Ok(())
        },
        || Ok(()),
    )
    .unwrap();
    assert!(bound.get());
    assert_eq!(result.kind, TerminalKind::Warp);
    let decision: HostDecision =
        read_record(&directory.join(HOST_DECISION_FILE), "decision").unwrap();
    assert_eq!(decision.action, HostAction::Start);
    assert_eq!(fs::read_dir(config_dir).unwrap().count(), 0);
}

#[test]
fn global_snapshot_supports_multiple_instances_in_the_selected_bundle() {
    let (temp, client, attempt) = fixture();
    let directory = temp.path().join("session");
    fs::create_dir(&directory).unwrap();
    let mut runner = FakeRunner::new(&directory, &attempt);
    runner.multiple_instances = true;
    let result = open_bound_tab_with(
        &mut runner,
        OpenRequest {
            force_new_window: false,
            clients: &[client],
            command: "ignored",
            directory: &directory,
            deadline: Instant::now() + Duration::from_secs(2),
            cleanup_deadline: Instant::now() + Duration::from_secs(3),
            attempt: &attempt,
        },
        |_| Ok(()),
        || Ok(()),
    )
    .unwrap();
    assert_eq!(result.id, "instance-1");
    assert!(runner.calls.iter().any(|call| {
        call.starts_with(&["window".into(), "list".into()])
            && call.last().is_some_and(|value| value == "instance-2")
    }));
}

#[test]
fn missing_host_offer_aborts_without_binding_or_provider_start() {
    let (temp, client, attempt) = fixture();
    let directory = temp.path().join("session");
    fs::create_dir(&directory).unwrap();
    let mut runner = FakeRunner::new(&directory, &attempt);
    runner.write_offer = false;
    let bound = Cell::new(false);
    let error = open_bound_tab_with(
        &mut runner,
        OpenRequest {
            force_new_window: false,
            clients: &[client],
            command: "ignored",
            directory: &directory,
            deadline: Instant::now() + Duration::from_millis(100),
            cleanup_deadline: Instant::now() + Duration::from_secs(1),
            attempt: &attempt,
        },
        |_| {
            bound.set(true);
            Ok(())
        },
        || Ok(()),
    )
    .unwrap_err();
    assert!(format!("{error:#}").contains("deadline"));
    assert!(!bound.get());
    let decision: HostDecision =
        read_record(&directory.join(HOST_DECISION_FILE), "decision").unwrap();
    assert_eq!(decision.action, HostAction::Abort);
}

#[test]
fn unavailable_required_control_action_refuses_before_dispatch() {
    let (temp, client, attempt) = fixture();
    let directory = temp.path().join("session");
    fs::create_dir(&directory).unwrap();
    let mut runner = FakeRunner::new(&directory, &attempt);
    runner.missing_action = true;
    let error = open_bound_tab_with(
        &mut runner,
        OpenRequest {
            force_new_window: false,
            clients: &[client],
            command: "ignored",
            directory: &directory,
            deadline: Instant::now() + Duration::from_secs(1),
            cleanup_deadline: Instant::now() + Duration::from_secs(2),
            attempt: &attempt,
        },
        |_| bail!("must not bind"),
        || Ok(()),
    )
    .unwrap_err();
    // Only what a production path calls is required.
    assert!(
        format!("{error:#}").contains("lacks required actions: tab.close"),
        "{error:#}"
    );
    assert!(!runner.dispatched);
    assert!(!directory.join(HOST_PLAN_FILE).exists());
    assert!(!directory.join(HOST_DECISION_FILE).exists());
}

#[test]
fn ambiguous_delta_aborts_without_mutation_or_bind() {
    let (temp, client, attempt) = fixture();
    let directory = temp.path().join("session");
    fs::create_dir(&directory).unwrap();
    let mut runner = FakeRunner::new(&directory, &attempt);
    runner.ambiguous = true;
    let bound = Cell::new(false);
    let error = open_bound_tab_with(
        &mut runner,
        OpenRequest {
            force_new_window: false,
            clients: &[client],
            command: "ignored",
            directory: &directory,
            deadline: Instant::now() + Duration::from_secs(2),
            cleanup_deadline: Instant::now() + Duration::from_secs(3),
            attempt: &attempt,
        },
        |_| {
            bound.set(true);
            Ok(())
        },
        || Ok(()),
    )
    .unwrap_err();
    assert!(error.to_string().contains("exactly one new tab"));
    assert!(!bound.get());
    assert!(
        !runner
            .calls
            .iter()
            .any(|call| call.get(1).is_some_and(|value| value == "rename"))
    );
    let decision: HostDecision =
        read_record(&directory.join(HOST_DECISION_FILE), "decision").unwrap();
    assert_eq!(decision.action, HostAction::Abort);
}

#[test]
fn wrong_claim_identity_is_rejected_after_proven_binding() {
    let (temp, client, attempt) = fixture();
    let directory = temp.path().join("session");
    fs::create_dir(&directory).unwrap();
    let mut runner = FakeRunner::new(&directory, &attempt);
    runner.wrong_rename_identity = true;
    let error = open_bound_tab_with(
        &mut runner,
        OpenRequest {
            force_new_window: false,
            clients: &[client],
            command: "ignored",
            directory: &directory,
            deadline: Instant::now() + Duration::from_secs(2),
            cleanup_deadline: Instant::now() + Duration::from_secs(3),
            attempt: &attempt,
        },
        |_| Ok(()),
        || Ok(()),
    )
    .unwrap_err();
    assert!(format!("{error:#}").contains("wrong identity"));
    assert!(
        runner
            .calls
            .iter()
            .any(|call| call.get(1).is_some_and(|value| value == "close"))
    );
}

#[test]
fn binding_record_failure_aborts_then_cleans_the_exact_claim() {
    let (temp, client, attempt) = fixture();
    let directory = temp.path().join("session");
    fs::create_dir(&directory).unwrap();
    let mut runner = FakeRunner::new(&directory, &attempt);
    runner.block_control_binding = true;
    let error = open_bound_tab_with(
        &mut runner,
        OpenRequest {
            force_new_window: false,
            clients: &[client],
            command: "ignored",
            directory: &directory,
            deadline: Instant::now() + Duration::from_secs(2),
            cleanup_deadline: Instant::now() + Duration::from_secs(3),
            attempt: &attempt,
        },
        |_| bail!("must not bind"),
        || Ok(()),
    )
    .unwrap_err();
    assert!(format!("{error:#}").contains("control binding"));
    assert!(
        runner
            .calls
            .iter()
            .any(|call| call.get(1).is_some_and(|value| value == "close"))
    );
    let decision: HostDecision =
        read_record(&directory.join(HOST_DECISION_FILE), "decision").unwrap();
    assert_eq!(decision.action, HostAction::Abort);
}

fn failed_binding_launch_fixture(directory: &Path) -> crate::native::session::Store {
    use crate::native::session::{SessionState, launch, update_status};
    fs::create_dir(directory).unwrap();
    fs::set_permissions(directory, fs::Permissions::from_mode(0o700)).unwrap();
    fs::create_dir(directory.join("events")).unwrap();
    update_status(directory, SessionState::Launching, None, None).unwrap();
    let claim = crate::native::session::turn::claim(
        &crate::native::session::Store::open_unchecked(directory),
        &[],
    )
    .unwrap();
    let token = claim.token().to_owned();
    claim.retain();
    let store = crate::native::session::Store::open_unchecked(directory);
    launch::begin(&store, &token, Instant::now() + Duration::from_secs(30)).unwrap();
    store
}

fn failed_binding_launch(
    runner: &mut FakeRunner,
    client: ControlClient,
    attempt: &str,
) -> anyhow::Error {
    let directory = runner.directory.clone();
    runner.block_control_binding = true;
    open_bound_tab_with(
        runner,
        OpenRequest {
            force_new_window: false,
            clients: &[client],
            command: "ignored",
            directory: &directory,
            deadline: Instant::now() + Duration::from_secs(2),
            cleanup_deadline: Instant::now() + Duration::from_secs(3),
            attempt,
        },
        |_| panic!("binding write failed before bind"),
        || panic!("no binding to remove"),
    )
    .unwrap_err()
    .context("adapter creation failed")
}

#[test]
fn failed_binding_cleanup_retains_only_unconfirmed_warp_surface() {
    use crate::native::session::{SessionState, launch};
    use crate::native::{session::close, terminal::RetainedLaunchSurface};
    for cancel_close in [false, true] {
        let (temp, client, attempt) = fixture();
        let directory = temp.path().join("session");
        let store = failed_binding_launch_fixture(&directory);
        let mut runner = FakeRunner::new(&directory, &attempt);
        runner.cancel_close = cancel_close;
        let error = failed_binding_launch(&mut runner, client, &attempt);
        assert_eq!(
            error.downcast_ref::<RetainedLaunchSurface>().is_some(),
            cancel_close
        );
        assert!(
            !format!("{error:#}").contains(launch::RESIDUAL_SURFACE_MARKER),
            "the adapter must return only the typed handoff"
        );
        launch::terminal_failed(&store, &error).unwrap();
        assert_eq!(store.status().unwrap().state, SessionState::Failed);
        assert_eq!(runner.tab_present, cancel_close);
        assert_eq!(
            runner
                .calls
                .iter()
                .filter(|args| args.get(1).is_some_and(|s| s == "close"))
                .count(),
            1
        );
        let decision: HostDecision =
            read_record(&directory.join(HOST_DECISION_FILE), "decision").unwrap();
        assert_eq!(decision.action, HostAction::Abort);
        if cancel_close {
            let retained = store.terminal().unwrap();
            assert_eq!(retained, session_with_managed_id("session"));
            let message = store.status().unwrap().error.unwrap();
            for expected in [
                "instance-1",
                "new-tab",
                "new-window",
                launch::RESIDUAL_SURFACE_MARKER,
            ] {
                assert!(message.contains(expected), "{message}");
            }
            // A handle alone cannot replace Warp's missing app incarnation/control
            // record. Failed recovery must preserve the handle and failure evidence.
            assert!(
                close::close(
                    &store,
                    None,
                    crate::native::session::close::budget::close_deadline(),
                    |surface| {
                        load_binding(&directory, surface)?;
                        panic!("missing control binding grants no control access")
                    }
                )
                .is_err()
            );
            assert_eq!(store.terminal().unwrap(), retained);
            assert_eq!(store.status().unwrap().state, SessionState::Failed);
        } else {
            assert!(store.terminal().is_err());
            assert!(
                !store
                    .status()
                    .unwrap()
                    .error
                    .unwrap()
                    .contains(launch::RESIDUAL_SURFACE_MARKER)
            );
        }
    }
}

fn session_with_managed_id(id: &str) -> TerminalSession {
    session().with_binding(Some(id.to_owned()))
}

#[test]
fn failed_binding_warp_close_before_handoff_refuses_pending_creation() {
    use crate::native::{
        SessionState, launch,
        session::{CoreRecord, close},
    };
    let (temp, client, attempt) = fixture();
    let directory = temp.path().join("session");
    let store = failed_binding_launch_fixture(&directory);
    let before = fs::read(store.record(CoreRecord::Status).path()).unwrap();
    let claim = fs::read(store.record(CoreRecord::TurnClaim).path()).unwrap();
    let error = close::close(
        &store,
        None,
        crate::native::session::close::budget::close_deadline(),
        |_| panic!("no surface bound"),
    )
    .unwrap_err();
    assert!(format!("{error:#}").contains("launcher is still creating the surface"));
    assert_eq!(
        fs::read(store.record(CoreRecord::Status).path()).unwrap(),
        before
    );
    assert_eq!(
        fs::read(store.record(CoreRecord::TurnClaim).path()).unwrap(),
        claim
    );
    assert!(store.closed_if_present().unwrap().is_none());
    let mut runner = FakeRunner::new(&directory, &attempt);
    runner.cancel_close = true;
    let error = failed_binding_launch(&mut runner, client, &attempt);
    launch::terminal_failed(&store, &error).unwrap();
    assert_eq!(store.status().unwrap().state, SessionState::Failed);
    assert_eq!(
        store.terminal().unwrap(),
        session_with_managed_id("session")
    );
}

#[test]
fn failed_binding_warp_late_handoff_keeps_closed_residual_warning() {
    use crate::native::{
        SessionState, launch,
        session::{CoreRecord, close},
    };
    let (temp, client, attempt) = fixture();
    let directory = temp.path().join("session");
    let store = failed_binding_launch_fixture(&directory);
    let mut pending = launch::read(&store).unwrap().unwrap();
    pending.deadline_unix_ms = 0;
    store
        .record(CoreRecord::Launch)
        .write_json(&pending)
        .unwrap();
    close::close(
        &store,
        Some("earlier reason".into()),
        crate::native::session::close::budget::close_deadline(),
        |_| panic!("no surface bound"),
    )
    .unwrap();
    let mut runner = FakeRunner::new(&directory, &attempt);
    runner.cancel_close = true;
    let error = failed_binding_launch(&mut runner, client, &attempt);
    let reported = launch::terminal_failed(&store, &error).unwrap_err();
    let message = format!("{reported:#}");
    for expected in [
        "closed during the launch",
        "instance-1",
        "new-tab",
        "new-window",
        launch::RESIDUAL_SURFACE_MARKER,
    ] {
        assert!(message.contains(expected), "{message}");
    }
    let status = store.status().unwrap();
    assert_eq!(status.state, SessionState::Closed);
    assert!(
        status
            .error
            .as_deref()
            .unwrap()
            .starts_with("earlier reason; ")
    );
    assert!(status.error.as_deref().unwrap().contains(&message));
    assert!(
        fs::read_to_string(directory.join(launch::LOG))
            .unwrap()
            .contains(&message)
    );
    for _ in 0..2 {
        close::close(
            &store,
            None,
            crate::native::session::close::budget::close_deadline(),
            |_| panic!("closed session grants no close authority"),
        )
        .unwrap();
        assert!(store.terminal().is_err());
        assert_eq!(store.status().unwrap().error, status.error);
        assert_eq!(
            store.closed_if_present().unwrap().unwrap().error,
            status.error
        );
    }
    assert!(runner.tab_present);
    assert_eq!(
        runner
            .calls
            .iter()
            .filter(|args| args.get(1).is_some_and(|s| s == "close"))
            .count(),
        1
    );
}

#[test]
fn bind_failure_aborts_then_closes_exact_claim() {
    let (temp, client, attempt) = fixture();
    let directory = temp.path().join("session");
    fs::create_dir(&directory).unwrap();
    let mut runner = FakeRunner::new(&directory, &attempt);
    let unbound = Cell::new(false);
    let error = open_bound_tab_with(
        &mut runner,
        OpenRequest {
            force_new_window: false,
            clients: &[client],
            command: "ignored",
            directory: &directory,
            deadline: Instant::now() + Duration::from_secs(2),
            cleanup_deadline: Instant::now() + Duration::from_secs(3),
            attempt: &attempt,
        },
        |_| bail!("injected bind failure"),
        || {
            unbound.set(true);
            Ok(())
        },
    )
    .unwrap_err();
    assert!(format!("{error:#}").contains("injected bind failure"));
    assert!(unbound.get());
    assert!(
        runner
            .calls
            .iter()
            .any(|call| call.get(1).is_some_and(|value| value == "close"))
    );
    let decision: HostDecision =
        read_record(&directory.join(HOST_DECISION_FILE), "decision").unwrap();
    assert_eq!(decision.action, HostAction::Abort);
}

fn failed_start_fixture(action: Option<HostAction>, cancel_close: bool) -> (bool, bool, bool) {
    let (temp, client, attempt) = fixture();
    let directory = temp.path().join("session");
    fs::create_dir(&directory).unwrap();
    let durable_binding = directory.join("test-terminal-binding.json");
    let mut runner = FakeRunner::new(&directory, &attempt);
    runner.cancel_close = cancel_close;
    let unbound = Cell::new(false);
    let error = open_bound_tab_with(
        &mut runner,
        OpenRequest {
            force_new_window: false,
            clients: &[client],
            command: "ignored",
            directory: &directory,
            deadline: Instant::now() + Duration::from_secs(2),
            cleanup_deadline: Instant::now() + Duration::from_secs(3),
            attempt: &attempt,
        },
        |record| {
            record.managed_session_id = Some("session-test".into());
            write_new_json(&durable_binding, record)?;
            match action {
                Some(action) => write_decision(&directory, &attempt, action)?,
                None => fs::create_dir(directory.join(HOST_DECISION_FILE))?,
            }
            Ok(())
        },
        || {
            unbound.set(true);
            fs::remove_file(&durable_binding)?;
            Ok(())
        },
    )
    .unwrap_err();
    assert!(format!("{error:#}").contains("failed to release the bound Warp host"));
    if let Some(action) = action {
        let decision: HostDecision =
            read_record(&directory.join(HOST_DECISION_FILE), "decision").unwrap();
        assert_eq!(
            decision.action, action,
            "exclusive decision must not be overwritten"
        );
    }
    if durable_binding.exists() {
        let retained: TerminalSession = read_record(&durable_binding, "test binding").unwrap();
        assert_eq!(retained, session());
        let binding = load_binding(&directory, &retained).unwrap();
        assert_eq!(binding.attempt, attempt);
    }
    let cleanup_attempted = runner.calls.iter().any(|call| {
        call.starts_with(&["tab".into(), "inspect".into()]) && call.iter().any(|arg| arg == "--tab")
    });
    let outcome = (unbound.get(), durable_binding.exists(), cleanup_attempted);
    if cancel_close && durable_binding.exists() {
        runner.cancel_close = false;
        assert_eq!(
            close_exact(
                &mut runner,
                &load_binding(&directory, &session())
                    .unwrap()
                    .client()
                    .unwrap(),
                &session(),
                Instant::now() + Duration::from_secs(1)
            )
            .unwrap(),
            CloseOutcome::Closed,
        );
        fs::remove_file(&durable_binding).unwrap();
    }
    outcome
}

#[test]
fn abort_is_published_before_cleanup_when_no_decision_exists() {
    let temp = tempfile::tempdir().unwrap();
    let attempt = "0123456789abcdef0123456789abcdef";
    let mut guard = HostDecisionGuard::new(temp.path(), attempt);
    guard.abort_before_cleanup().unwrap();
    let decision: HostDecision =
        read_record(&temp.path().join(HOST_DECISION_FILE), "decision").unwrap();
    assert_eq!(decision.action, HostAction::Abort);
    assert!(guard.published);
}

#[test]
fn start_publication_failure_retains_binding_when_exact_cleanup_fails() {
    assert_eq!(
        failed_start_fixture(Some(HostAction::Abort), true),
        (false, true, true)
    );
}

#[test]
fn start_publication_failure_unbinds_after_confirmed_cleanup() {
    assert_eq!(
        failed_start_fixture(Some(HostAction::Abort), false),
        (true, false, true)
    );
}

#[test]
fn start_publication_failure_preserves_existing_start_decision() {
    assert_eq!(
        failed_start_fixture(Some(HostAction::Start), false),
        (false, true, false)
    );
}

#[test]
fn start_publication_failure_does_not_clean_with_unverified_abort() {
    assert_eq!(failed_start_fixture(None, false), (false, true, false));
}

#[test]
fn bind_that_outlives_startup_deadline_aborts_before_provider_start() {
    let (temp, client, attempt) = fixture();
    let directory = temp.path().join("session");
    fs::create_dir(&directory).unwrap();
    let mut runner = FakeRunner::new(&directory, &attempt);
    let unbound = Cell::new(false);
    let error = open_bound_tab_with(
        &mut runner,
        OpenRequest {
            force_new_window: false,
            clients: &[client],
            command: "ignored",
            directory: &directory,
            deadline: Instant::now() + Duration::from_millis(100),
            cleanup_deadline: Instant::now() + Duration::from_secs(1),
            attempt: &attempt,
        },
        |_| {
            thread::sleep(Duration::from_millis(150));
            Ok(())
        },
        || {
            unbound.set(true);
            Ok(())
        },
    )
    .unwrap_err();
    assert!(format!("{error:#}").contains("deadline expired"));
    assert!(unbound.get());
    let decision: HostDecision =
        read_record(&directory.join(HOST_DECISION_FILE), "decision").unwrap();
    assert_eq!(decision.action, HostAction::Abort);
}

#[test]
fn absence_is_distinct_from_control_failure() {
    let (temp, client, attempt) = fixture();
    let directory = temp.path().join("session");
    fs::create_dir(&directory).unwrap();
    let mut runner = FakeRunner::new(&directory, &attempt);
    runner.tab_present = false;
    assert!(
        !tab_present_with(
            &mut runner,
            &client,
            &session(),
            Instant::now() + Duration::from_secs(1)
        )
        .unwrap()
    );
    runner.inspect_error = Some("unauthorized");
    assert!(
        tab_present_with(
            &mut runner,
            &client,
            &session(),
            Instant::now() + Duration::from_secs(1)
        )
        .unwrap_err()
        .to_string()
        .contains("unauthorized")
    );
}

#[test]
fn tab_first_regression_close_race_requires_exact_disappearance() {
    for code in ["stale_target", "missing_target"] {
        let (temp, client, attempt) = fixture();
        let mut runner = FakeRunner::new(temp.path(), &attempt);
        runner.close_error = Some(code);
        let outcome = close_exact(
            &mut runner,
            &client,
            &session(),
            Instant::now() + Duration::from_millis(100),
        );
        eprintln!("tab.close race {code}: {outcome:?}");
        assert_eq!(outcome.unwrap(), CloseOutcome::Closed);
        assert_eq!(runner.calls.last().unwrap()[..2], ["tab", "inspect"]);
    }
}

#[test]
fn tab_first_regression_verified_death_needs_no_control_call() {
    let (temp, client, attempt) = fixture();
    let binding: ControlBinding = serde_json::from_value(json!({
        "schema": RECORD_SCHEMA, "attempt": attempt, "bundle": client.bundle,
        "executable": client.executable, "inject_warpctrl": false,
        "app_id": client.app_id, "channel": client.channel, "scheme": client.scheme,
        "instance_id": "instance-1", "pid": 42, "protocol_version": 1,
        "process_birth": [100, 123],
    }))
    .unwrap();
    let mut runner = FakeRunner::new(temp.path(), &attempt);
    runner.process_birth = None;
    let outcome = bound_instance_present(
        &mut runner,
        &client,
        &binding,
        Instant::now() + Duration::from_secs(1),
    );
    eprintln!(
        "verified process death: {outcome:?}; CLI calls={:?}",
        runner.calls
    );
    assert!(!outcome.unwrap());
    assert!(runner.calls.is_empty());
}

#[test]
fn tab_first_verified_death_precedes_missing_bundle_resolution() {
    let (temp, client, attempt) = fixture();
    let binding: ControlBinding = serde_json::from_value(json!({
        "schema": RECORD_SCHEMA, "attempt": attempt, "bundle": client.bundle,
        "executable": client.executable, "inject_warpctrl": false,
        "app_id": client.app_id, "channel": client.channel, "scheme": client.scheme,
        "instance_id": "instance-1", "pid": 42, "protocol_version": 1,
        "process_birth": [100, 123],
    }))
    .unwrap();
    fs::remove_dir_all(&client.bundle).unwrap();
    let mut runner = FakeRunner::new(temp.path(), &attempt);
    runner.process_birth = None;
    assert!(
        binding_client_if_present(
            &mut runner,
            &binding,
            Instant::now() + Duration::from_secs(1)
        )
        .unwrap()
        .is_none()
    );
    assert!(runner.calls.is_empty());
    runner.process_birth = Some((100, 123));
    assert!(
        binding_client_if_present(
            &mut runner,
            &binding,
            Instant::now() + Duration::from_secs(1)
        )
        .is_err()
    );
}

#[test]
fn tab_first_config_schema_round_trips_quoted_paths_and_commands() {
    let (temp, client, attempt) = fixture();
    let directory = temp.path().join("한글 'quoted' \"path\"\nline");
    fs::create_dir(&directory).unwrap();
    let command = "source '/a quoted/path'; printf '%s' \"line\\n\"";
    let path = write_tab_config(
        &client,
        "private-name",
        "private-title",
        &directory,
        &attempt,
        command,
    )
    .unwrap();
    let config: toml::Value = fs::read_to_string(&path).unwrap().parse().unwrap();
    assert_eq!(config["name"].as_str(), Some("private-name"));
    assert_eq!(config["title"].as_str(), Some("private-title"));
    assert_eq!(config["panes"][0]["directory"].as_str(), directory.to_str());
    assert!(
        config["panes"][0]["commands"][0]
            .as_str()
            .unwrap()
            .ends_with(command)
    );
    assert_eq!(config["panes"][0]["type"].as_str(), Some("terminal"));
    assert_eq!(path.extension().unwrap(), "toml");
}

#[test]
fn tab_first_close_race_error_does_not_itself_prove_absence() {
    for code in ["stale_target", "missing_target", "unauthorized"] {
        let (temp, client, attempt) = fixture();
        let mut runner = FakeRunner::new(temp.path(), &attempt);
        runner.close_error = Some(code);
        runner.close_removes_tab = false;
        let error = close_exact(
            &mut runner,
            &client,
            &session(),
            Instant::now() + Duration::from_millis(15),
        )
        .unwrap_err();
        if code == "unauthorized" {
            assert!(error.to_string().contains("unauthorized"));
            assert_eq!(runner.calls.len(), 2);
        } else {
            // Either the loop or its inner Control call can observe the deadline.
            let message = error.to_string();
            assert!(
                message.contains("remains present") || message.contains("deadline is exhausted"),
                "{message}"
            );
            assert!(runner.calls.len() > 2);
        }
    }
}

#[test]
fn tab_first_existing_window_and_explicit_new_window_and_no_workspace() {
    for (no_window, force_new_window) in
        [(false, false), (false, true), (true, false), (true, true)]
    {
        let (temp, client, attempt) = fixture();
        let directory = temp.path().join("session");
        fs::create_dir(&directory).unwrap();
        let mut runner = FakeRunner::new(&directory, &attempt);
        runner.reuse_window = true;
        runner.no_window = no_window;
        let bound = Cell::new(false);
        let result = open_bound_tab_with(
            &mut runner,
            OpenRequest {
                clients: std::slice::from_ref(&client),
                command: "ignored",
                directory: &directory,
                deadline: Instant::now() + Duration::from_secs(1),
                cleanup_deadline: Instant::now() + Duration::from_secs(2),
                attempt: &attempt,
                force_new_window,
            },
            |session| {
                assert!(directory.join(CONTROL_FILE).exists());
                assert_eq!(
                    session.window_id.as_deref(),
                    Some(if no_window || force_new_window {
                        "new-window"
                    } else {
                        "old-window"
                    })
                );
                bound.set(true);
                Ok(())
            },
            || Ok(()),
        )
        .unwrap();
        assert!(bound.get());
        assert_eq!(runner.proof_calls, 1);
        // A window is a Launch Configuration; only a tab is a Tab Config.
        assert_eq!(runner.launch_uri, no_window || force_new_window);
        assert!(!creation_config_remains(&client, &attempt));
        close_exact(
            &mut runner,
            &client,
            &result,
            Instant::now() + Duration::from_secs(1),
        )
        .unwrap();
        if !no_window && !force_new_window {
            assert!(
                runner.window_present,
                "existing workspace and sibling tab remain"
            );
        }
        assert!(
            !runner
                .calls
                .iter()
                .any(|call| call.first().is_some_and(|s| s == "window")
                    && call.get(1).is_some_and(|s| s == "close"))
        );
        assert!(
            runner
                .calls
                .iter()
                .filter(|call| call.get(1).is_some_and(|s| s == "close"))
                .all(|call| call.last().is_some_and(|s| s == "new-tab"))
        );
    }
}

#[test]
fn tab_first_concurrent_delta_in_existing_window_never_grants_authority() {
    let (temp, client, attempt) = fixture();
    let directory = temp.path().join("session");
    fs::create_dir(&directory).unwrap();
    let mut runner = FakeRunner::new(&directory, &attempt);
    runner.reuse_window = true;
    runner.ambiguous = true;
    let bound = Cell::new(false);
    assert!(proof_open_fixture(&mut runner, &client, &directory, &attempt, &bound).is_err());
    assert!(!bound.get());
    assert_eq!(runner.proof_calls, 0);
    assert!(
        !runner
            .calls
            .iter()
            .any(|call| call.get(1).is_some_and(|s| s == "rename" || s == "close"))
    );
}

#[test]
fn tab_first_uncertain_dispatch_and_unknown_capability_never_retry_creation() {
    for uncertain in [false, true] {
        let (temp, client, attempt) = fixture();
        let directory = temp.path().join("session");
        fs::create_dir(&directory).unwrap();
        let mut runner = FakeRunner::new(&directory, &attempt);
        runner.dispatch_uncertain = uncertain;
        runner.write_offer = false;
        let bound = Cell::new(false);
        let error =
            proof_open_fixture(&mut runner, &client, &directory, &attempt, &bound).unwrap_err();
        assert!(runner.dispatched && !runner.launch_uri && !bound.get());
        assert!(
            runner
                .calls
                .iter()
                .all(|call| call.get(1).is_none_or(|s| s != "rename" && s != "close"))
        );
        if !uncertain {
            assert!(format!("{error:#}").contains("feature enablement is unverified"));
        }
        let decision: HostDecision =
            read_record(&directory.join(HOST_DECISION_FILE), "decision").unwrap();
        assert_eq!(decision.action, HostAction::Abort);
    }
}

#[test]
fn inspect_responses_must_name_the_exact_recorded_targets() {
    let (temp, client, attempt) = fixture();
    let directory = temp.path().join("session");
    fs::create_dir(&directory).unwrap();
    let mut runner = FakeRunner::new(&directory, &attempt);
    runner.wrong_inspect_identity = true;

    assert!(
        tab_present_with(
            &mut runner,
            &client,
            &session(),
            Instant::now() + Duration::from_secs(1)
        )
        .unwrap_err()
        .to_string()
        .contains("wrong exact target identity")
    );
}

#[test]
fn bound_instance_rejects_pid_reuse_and_distinguishes_actual_absence() {
    let (temp, client, attempt) = fixture();
    let directory = temp.path().join("session");
    fs::create_dir(&directory).unwrap();
    let mut runner = FakeRunner::new(&directory, &attempt);
    let mut binding = ControlBinding {
        schema: RECORD_SCHEMA,
        attempt,
        bundle: client.bundle.clone(),
        executable: client.executable.clone(),
        inject_warpctrl: client.inject_warpctrl,
        app_id: client.app_id.clone(),
        channel: client.channel.clone(),
        scheme: client.scheme.clone(),
        instance_id: "instance-1".into(),
        pid: 99,
        protocol_version: 1,
        process_birth: Some((100, 123)),
    };
    let error = bound_instance_present(
        &mut runner,
        &client,
        &binding,
        Instant::now() + Duration::from_secs(1),
    )
    .unwrap_err();
    assert!(error.to_string().contains("identity no longer matches"));

    binding.pid = 42;
    runner.instance_inspect_error = Some("no_instance");
    runner.process_birth = None;
    assert!(
        !bound_instance_present(
            &mut runner,
            &client,
            &binding,
            Instant::now() + Duration::from_secs(1),
        )
        .unwrap()
    );
}

#[test]
fn close_preserves_user_siblings_without_requiring_window_disappearance() {
    let (temp, client, attempt) = fixture();
    let directory = temp.path().join("session");
    fs::create_dir(&directory).unwrap();
    let mut runner = FakeRunner::new(&directory, &attempt);
    runner.siblings.push("user-tab".into());
    let outcome = close_exact(
        &mut runner,
        &client,
        &session(),
        Instant::now() + Duration::from_secs(1),
    )
    .unwrap();
    assert_eq!(outcome, CloseOutcome::Closed);
    assert!(runner.window_present);
    assert_eq!(runner.siblings, ["user-tab"]);
    assert!(
        !runner
            .calls
            .iter()
            .any(|call| call.first().is_some_and(|value| value == "window")
                && call.get(1).is_some_and(|value| value == "close"))
    );
}

#[test]
fn close_warning_cancellation_is_an_error_and_record_corruption_is_rejected() {
    let (temp, client, attempt) = fixture();
    let directory = temp.path().join("session");
    fs::create_dir(&directory).unwrap();
    let mut runner = FakeRunner::new(&directory, &attempt);
    runner.cancel_close = true;
    let error = close_exact(
        &mut runner,
        &client,
        &session(),
        Instant::now() + Duration::from_secs(1),
    )
    .unwrap_err();
    assert!(error.to_string().contains("target_state_conflict"));

    let corrupt = directory.join(CONTROL_FILE);
    fs::write(&corrupt, b"not-json").unwrap();
    assert!(read_record::<ControlBinding>(&corrupt, "binding").is_err());
    fs::remove_file(&corrupt).unwrap();
    assert!(read_record::<ControlBinding>(&corrupt, "binding").is_err());
}

#[test]
fn close_ack_is_not_closure_until_exact_tab_disappears() {
    let (temp, client, attempt) = fixture();
    let directory = temp.path().join("session");
    fs::create_dir(&directory).unwrap();
    let mut runner = FakeRunner::new(&directory, &attempt);
    runner.close_removes_tab = false;
    let error = close_exact(
        &mut runner,
        &client,
        &session(),
        Instant::now() + Duration::from_millis(100),
    )
    .unwrap_err();
    // Both deadline observations retain the surface; an acknowledgement is not absence.
    let message = error.to_string();
    assert!(
        message.contains("remains present") || message.contains("deadline is exhausted"),
        "{message}"
    );

    runner.close_removes_tab = true;
    let outcome = close_exact(
        &mut runner,
        &client,
        &session(),
        Instant::now() + Duration::from_secs(1),
    )
    .unwrap();
    assert_eq!(outcome, CloseOutcome::Closed);
}

#[test]
fn bundled_discovery_and_dispatch_ignore_invoking_terminal() {
    const CASE_ENV: &str = "AGENT_BRIDGE_WARP_HOST_FIXTURE";
    const TEST_NAME: &str = "native::terminal::macos::warp::tests::bundled_discovery_and_dispatch_ignore_invoking_terminal";
    let cases = [
        ("warp", Some("WarpTerminal"), false),
        ("iterm", Some("iTerm.app"), false),
        ("terminal", Some("Apple_Terminal"), false),
        ("wezterm", Some("WezTerm"), true),
        ("empty", None, false),
        ("unknown", Some("unknown-host"), false),
        ("conflict", Some("iTerm.app"), true),
    ];
    let Some(case) = std::env::var_os(CASE_ENV) else {
        // Child test processes isolate simulated host variables from this test
        // harness and from concurrent tests; no global environment is changed.
        for (name, term_program, conflict) in cases {
            let mut child = Command::new(std::env::current_exe().unwrap());
            child.args(["--exact", TEST_NAME, "--test-threads=1", "--nocapture"]);
            child.env(CASE_ENV, name);
            for variable in [
                "TERM_PROGRAM",
                "TERM",
                "ITERM_SESSION_ID",
                "TERM_SESSION_ID",
                "WEZTERM_PANE",
                "WEZTERM_UNIX_SOCKET",
                "WEZTERM_UNIX_DOMAIN",
                "WEZTERM_EXECUTABLE",
            ] {
                child.env_remove(variable);
            }
            if let Some(term_program) = term_program {
                child.env("TERM_PROGRAM", term_program);
            }
            if name == "iterm" || name == "conflict" {
                child.env("ITERM_SESSION_ID", "caller-iterm-session");
            }
            if name == "terminal" || name == "conflict" {
                child.env("TERM_SESSION_ID", "caller-terminal-session");
            }
            if conflict {
                child.env("WEZTERM_PANE", "unrelated-caller-pane");
                child.env("WEZTERM_UNIX_SOCKET", "/not-an-owned-mux/socket");
                child.env("WEZTERM_UNIX_DOMAIN", "unrelated-remote-domain");
                child.env("WEZTERM_EXECUTABLE", "/not-an-owned-app/wezterm");
            }
            let output = child.output().unwrap();
            println!("host case {name}");
            crate::native::tests::assert_child_ran_this_test(&output);
        }
        return;
    };
    let case = case.to_str().unwrap();
    let (_, expected_term, _) = cases.iter().find(|(name, _, _)| *name == case).unwrap();
    assert_eq!(
        std::env::var("TERM_PROGRAM").ok().as_deref(),
        *expected_term
    );
    assert_eq!(
        crate::native::terminal::select_for(Some(TerminalKind::Warp)).unwrap(),
        crate::native::terminal::Selection::Kind(TerminalKind::Warp)
    );

    // Exercise both documented bundled routes without executing either file.
    for embedded in [false, true] {
        let temp = tempfile::tempdir().unwrap();
        let config_home = temp.path().join("config-home");
        let roots = [
            temp.path().join("system-applications"),
            temp.path().join("user-applications"),
        ];
        let bundle = roots[usize::from(embedded)].join("Warp.app");
        let executable = bundle.join(if embedded {
            "Contents/MacOS/stable"
        } else {
            "Contents/Resources/bin/warpctrl"
        });
        fs::create_dir_all(executable.parent().unwrap()).unwrap();
        // The fake reachable app has initialized its channel configuration root.
        fs::create_dir_all(config_home.join(".warp")).unwrap();
        File::create(&executable).unwrap();
        fs::set_permissions(&executable, fs::Permissions::from_mode(0o700)).unwrap();
        let clients = control_clients_in(&roots, &config_home).unwrap();
        assert_eq!(clients.len(), 1);
        assert_eq!(clients[0].bundle, bundle.canonicalize().unwrap());
        assert_eq!(clients[0].executable, executable.canonicalize().unwrap());
        assert_eq!(clients[0].inject_warpctrl, embedded);
        let directory = temp.path().join("session");
        fs::create_dir(&directory).unwrap();
        let attempt = "0123456789abcdef0123456789abcdef";
        let mut runner = FakeRunner::new(&directory, attempt);
        let result = open_bound_tab_with(
            &mut runner,
            OpenRequest {
                force_new_window: false,
                clients: &clients,
                command: "ignored",
                directory: &directory,
                deadline: Instant::now() + Duration::from_secs(2),
                cleanup_deadline: Instant::now() + Duration::from_secs(3),
                attempt,
            },
            |record| {
                assert_eq!(record.kind, TerminalKind::Warp);
                assert_eq!(record.tab_id.as_deref(), Some("new-tab"));
                assert_eq!(record.window_id.as_deref(), Some("new-window"));
                Ok(())
            },
            || Ok(()),
        )
        .unwrap();
        assert!(runner.dispatched);
        assert_eq!(result.kind, TerminalKind::Warp);
        assert_ne!(result.tab_id.as_deref(), Some("unrelated-caller-pane"));
        let binding = load_binding(&directory, &result).unwrap();
        assert_eq!(binding.executable, executable.canonicalize().unwrap());
        assert_eq!(binding.app_id, "dev.warp.Warp-Stable");
        let decision: HostDecision =
            read_record(&directory.join(HOST_DECISION_FILE), "decision").unwrap();
        assert_eq!(decision.action, HostAction::Start);
    }
}

#[test]
fn bundle_resolver_accepts_embedded_control_mode_without_wrapper() {
    let temp = tempfile::tempdir().unwrap();
    let bundle = temp.path().join("Warp.app");
    let embedded = bundle.join("Contents/MacOS/stable");
    fs::create_dir_all(embedded.parent().unwrap()).unwrap();
    File::create(&embedded).unwrap();
    fs::set_permissions(&embedded, fs::Permissions::from_mode(0o700)).unwrap();
    let client = client_for_bundle(&bundle, BUNDLE_SPECS[0], temp.path())
        .unwrap()
        .unwrap();
    assert!(client.inject_warpctrl);
    assert_eq!(client.executable, embedded.canonicalize().unwrap());
}

#[test]
fn preview_style_user_owned_config_symlink_resolves_to_private_target() {
    use std::os::unix::fs::symlink;

    let temp = tempfile::tempdir().unwrap();
    let target = temp.path().join("stable-launch-configurations");
    fs::create_dir(&target).unwrap();
    fs::set_permissions(&target, fs::Permissions::from_mode(0o700)).unwrap();
    let preview = temp.path().join("preview-launch-configurations");
    symlink(&target, &preview).unwrap();
    assert_eq!(
        ensure_private_config_directory(&preview).unwrap(),
        target.canonicalize().unwrap()
    );
    fs::set_permissions(&target, fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(
        ensure_private_config_directory(&preview).unwrap(),
        target.canonicalize().unwrap()
    );
    for mode in [0o775, 0o702] {
        fs::set_permissions(&target, fs::Permissions::from_mode(mode)).unwrap();
        assert_eq!(
            ensure_private_config_directory(&preview)
                .unwrap_err()
                .to_string(),
            "Warp launch configuration directory is not privately writable"
        );
    }
}

#[test]
fn warp_input_is_never_staged() {
    let failure = send_file(&session(), Path::new("ignored"), Instant::now()).unwrap_err();
    assert!(!failure.delivery_may_have_occurred());
    assert!(failure.error().to_string().contains("cannot submit"));
}

// This child executes the real host/attestation functions in its own PTY process.
#[test]
fn warp_r2_owned_process_probe() {
    let Ok(mode) = std::env::var("WARP_R2_PROBE_MODE") else {
        return;
    };
    let directory = PathBuf::from(std::env::var_os("WARP_R2_PROBE_DIR").unwrap());
    let attempt = "0123456789abcdef0123456789abcdef";
    if mode == "host" {
        if let Err(error) = run_host(&directory, attempt) {
            eprintln!("{error:#}");
            std::process::exit(7);
        }
    } else {
        let result = ownership::current_native_session_owner("session-warp-r2-probe");
        let value = match result {
            Ok(owner) => json!({"ok": true, "pid": owner.pid, "group": owner.process_group}),
            Err(error) => json!({"ok": false, "error": format!("{error:#}")}),
        };
        write_new_json(&directory.join("owner-probe.json"), &value).unwrap();
    }
}

#[test]
fn warp_r2_real_host_and_owner_attestation_through_private_pty() {
    real_host_fixture(Some(HostAction::Start), false);
    real_host_fixture(Some(HostAction::Abort), false);
    real_host_fixture(None, false);
    real_host_fixture(Some(HostAction::Start), true);
}

fn real_host_fixture(action: Option<HostAction>, invalid_plan: bool) {
    use std::os::fd::{AsRawFd, FromRawFd};
    let temp = tempfile::tempdir().unwrap();
    let directory = temp.path().join("session-warp-r2-probe");
    fs::create_dir(&directory).unwrap();
    fs::set_permissions(&directory, fs::Permissions::from_mode(0o700)).unwrap();
    let executable = std::env::current_exe().unwrap();
    let probe = format!(
        "{} --exact native::terminal::macos::warp::tests::warp_r2_owned_process_probe --nocapture --test-threads=1",
        shell_quote(executable.as_os_str())
    );
    let owner_command = format!("WARP_R2_PROBE_MODE=owner {probe}");
    write_new_json(
        &directory.join(HOST_PLAN_FILE),
        &HostPlan {
            schema: RECORD_SCHEMA,
            attempt: "0123456789abcdef0123456789abcdef".into(),
            command: format!("{owner_command}; :"),
            deadline_unix_ms: wall_ms().unwrap() + 2000,
            decision_timeout_ms: 200,
        },
    )
    .unwrap();
    if invalid_plan {
        fs::write(directory.join(HOST_PLAN_FILE), b"{").unwrap();
    }
    if let Some(action) = action {
        write_decision(&directory, "0123456789abcdef0123456789abcdef", action).unwrap();
    }
    let mut master = -1;
    let mut slave = -1;
    assert_eq!(
        unsafe {
            libc::openpty(
                &mut master,
                &mut slave,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        },
        0
    );
    let master = unsafe { File::from_raw_fd(master) };
    let slave = unsafe { File::from_raw_fd(slave) };
    let shell_command = format!(
        "{}; exit",
        gated_launch_command(&format!("WARP_R2_PROBE_MODE=host {probe}"), &owner_command)
    );
    let mut command = Command::new("/bin/zsh");
    command
        .args(["-f", "-i", "-c", &shell_command])
        .env("WARP_R2_PROBE_DIR", &directory)
        .stdin(slave.try_clone().unwrap())
        .stdout(slave.try_clone().unwrap())
        .stderr(slave.try_clone().unwrap());
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() == -1 || libc::ioctl(0, libc::TIOCSCTTY as libc::c_ulong, 0) == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = command.spawn().unwrap();
    // Drain concurrently so a full PTY never blocks the owned child.
    let fd = master.as_raw_fd();
    unsafe {
        libc::fcntl(fd, libc::F_SETFL, libc::O_NONBLOCK);
    }
    let mut master = master;
    let deadline = Instant::now() + Duration::from_secs(8);
    let mut output = Vec::new();
    loop {
        let mut bytes = [0u8; 4096];
        if let Ok(n) = master.read(&mut bytes) {
            output.extend_from_slice(&bytes[..n]);
        }
        if child.try_wait().unwrap().is_some() {
            break;
        }
        if Instant::now() >= deadline {
            child.kill().unwrap();
            let _ = child.wait();
            panic!(
                "owned host fixture timed out: {}",
                String::from_utf8_lossy(&output)
            );
        }
        thread::sleep(Duration::from_millis(10));
    }
    if action != Some(HostAction::Start) || invalid_plan {
        assert!(
            !directory.join("owner-probe.json").exists(),
            "aborted or timed-out gate must exit its launch shell"
        );
        assert!(!child.wait().unwrap().success());
        return;
    }
    let value: Value =
        serde_json::from_slice(&fs::read(directory.join("owner-probe.json")).unwrap()).unwrap();
    eprintln!(
        "actual host/current_native_session_owner: {value}; PTY: {}",
        String::from_utf8_lossy(&output)
    );
    assert_eq!(
        value["ok"], true,
        "real host must preserve a separate foreground native-session job: {value}"
    );
}

#[test]
fn warp_r2_rename_failure_retains_proven_binding_and_aborts() {
    let (temp, client, attempt) = fixture();
    let directory = temp.path().join("session");
    fs::create_dir(&directory).unwrap();
    let mut runner = FakeRunner::new(&directory, &attempt);
    runner.wrong_rename_identity = true;
    runner.cancel_close = true;
    let bound = Cell::new(false);
    let error = open_bound_tab_with(
        &mut runner,
        OpenRequest {
            force_new_window: false,
            clients: &[client],
            command: "ignored",
            directory: &directory,
            deadline: Instant::now() + Duration::from_secs(1),
            cleanup_deadline: Instant::now() + Duration::from_secs(2),
            attempt: &attempt,
        },
        |_| {
            bound.set(true);
            Ok(())
        },
        || Ok(()),
    )
    .unwrap_err();
    assert!(
        bound.get(),
        "title proof must be durably bound before rename: {error:#}"
    );
    assert!(directory.join(CONTROL_FILE).exists());
    let decision: HostDecision =
        read_record(&directory.join(HOST_DECISION_FILE), "decision").unwrap();
    assert_eq!(decision.action, HostAction::Abort);
}

#[test]
fn warp_r2_proof_official_route_binds_before_final_rename() {
    let (temp, client, attempt) = fixture();
    let directory = temp.path().join("session");
    fs::create_dir(&directory).unwrap();
    let mut runner = FakeRunner::new(&directory, &attempt);
    runner.require_session_binding = true;
    let result = open_bound_tab_with(
        &mut runner,
        OpenRequest {
            force_new_window: false,
            clients: &[client],
            command: "ignored",
            directory: &directory,
            deadline: Instant::now() + Duration::from_secs(1),
            cleanup_deadline: Instant::now() + Duration::from_secs(2),
            attempt: &attempt,
        },
        |record| {
            assert!(directory.join(CONTROL_FILE).exists());
            assert!(!directory.join(HOST_DECISION_FILE).exists());
            record.managed_session_id = Some("session-test".into());
            write_new_json(&directory.join("proof-session-binding.json"), record)?;
            Ok(())
        },
        || Ok(()),
    );
    assert!(
        result.is_ok(),
        "pinned official same-title rename must provide proof instead of unsupported title inspect: {result:?}"
    );
    assert_eq!(runner.proof_executed, 1);
    let mutations = runner
        .calls
        .iter()
        .filter(|args| args.get(1).is_some_and(|arg| arg == "rename"))
        .collect::<Vec<_>>();
    assert_eq!(mutations.len(), 2);
    assert!(mutations[0].iter().any(|arg| arg == "--tab-title"));
    assert!(mutations[1].iter().any(|arg| arg == "--tab"));
}

#[test]
fn warp_r2_rename_errors_fence_and_retain_exact_retry() {
    for code in ["target_state_conflict", "malformed", "timeout"] {
        let (temp, client, attempt) = fixture();
        let directory = temp.path().join("session");
        fs::create_dir(&directory).unwrap();
        let mut runner = FakeRunner::new(&directory, &attempt);
        runner.rename_error = Some(code);
        runner.cancel_close = true;
        let bound = Cell::new(false);
        let unbound = Cell::new(false);
        let error = open_bound_tab_with(
            &mut runner,
            OpenRequest {
                force_new_window: false,
                clients: std::slice::from_ref(&client),
                command: "ignored",
                directory: &directory,
                deadline: Instant::now() + Duration::from_secs(1),
                cleanup_deadline: Instant::now() + Duration::from_secs(2),
                attempt: &attempt,
            },
            |_| {
                bound.set(true);
                Ok(())
            },
            || {
                unbound.set(true);
                Ok(())
            },
        )
        .unwrap_err();
        assert!(bound.get() && !unbound.get(), "{code}: {error:#}");
        let binding: ControlBinding =
            read_record(&directory.join(CONTROL_FILE), "binding").unwrap();
        let decision: HostDecision =
            read_record(&directory.join(HOST_DECISION_FILE), "decision").unwrap();
        assert_eq!(decision.action, HostAction::Abort);
        runner.cancel_close = false;
        assert_eq!(
            close_bound_exact(
                &mut runner,
                &client,
                &session(),
                &binding,
                Instant::now() + Duration::from_secs(1)
            )
            .unwrap(),
            CloseOutcome::Closed
        );
    }
}

#[test]
fn warp_r2_app_birth_and_official_no_instance_semantics() {
    let (temp, client, attempt) = fixture();
    let mut runner = FakeRunner::new(temp.path(), &attempt);
    let mut binding = ControlBinding {
        schema: RECORD_SCHEMA,
        attempt,
        bundle: client.bundle.clone(),
        executable: client.executable.clone(),
        inject_warpctrl: false,
        app_id: client.app_id.clone(),
        channel: client.channel.clone(),
        scheme: client.scheme.clone(),
        instance_id: "instance-1".into(),
        pid: 42,
        protocol_version: 1,
        process_birth: Some((100, 123)),
    };
    runner.instance_inspect_error = Some("no_instance");
    assert!(
        bound_instance_present(
            &mut runner,
            &client,
            &binding,
            Instant::now() + Duration::from_secs(1)
        )
        .is_err()
    );
    runner.process_birth = None;
    assert!(
        !bound_instance_present(
            &mut runner,
            &client,
            &binding,
            Instant::now() + Duration::from_secs(1)
        )
        .unwrap()
    );
    runner.process_birth = Some((101, 0));
    let calls = runner.calls.len();
    assert!(
        bound_instance_present(
            &mut runner,
            &client,
            &binding,
            Instant::now() + Duration::from_secs(1)
        )
        .is_err()
    );
    assert_eq!(
        runner.calls.len(),
        calls,
        "reused app must never be controlled"
    );
    runner.birth_unreadable = true;
    assert_eq!(
        recorded_process_present(&mut runner, &binding)
            .unwrap_err()
            .to_string(),
        "injected app birth unreadable"
    );
    assert_eq!(
        runner.calls.len(),
        calls,
        "unknown app must never be controlled"
    );
    runner.birth_unreadable = false;
    binding.process_birth = None;
    assert!(
        bound_instance_present(
            &mut runner,
            &client,
            &binding,
            Instant::now() + Duration::from_secs(1)
        )
        .is_err()
    );
}

#[test]
fn warp_r2_oss_channel_matches_pinned_upstream_display() {
    let spec = BUNDLE_SPECS
        .iter()
        .find(|spec| spec.bundle_name == "WarpOss.app")
        .unwrap();
    // crates/warp_core/src/channel/mod.rs:75-83 at d5d23e6119b39edb8c95580a60b68fcd4a2d5a1b.
    assert_eq!(spec.channel, "warp-oss");
}

struct ProofBirthRunner {
    fake: FakeRunner,
    injected_birth: Option<Option<(u64, u64)>>,
}

impl WarpRunner for ProofBirthRunner {
    fn control_clients(&mut self) -> Result<Vec<ControlClient>> {
        self.fake.control_clients()
    }
    fn attempt_token(&mut self) -> Result<String> {
        self.fake.attempt_token()
    }
    fn process_birth(&mut self, pid: u32) -> Result<Option<(u64, u64)>> {
        match self.injected_birth {
            Some(birth) => Ok(birth),
            None => process::macos_process_start(pid),
        }
    }
    fn control(
        &mut self,
        client: &ControlClient,
        args: &[String],
        deadline: Instant,
    ) -> Result<CommandOutput> {
        self.fake.control(client, args, deadline)
    }
    fn dispatch_uri(
        &mut self,
        client: &ControlClient,
        uri: &str,
        directory: &Path,
        attempt: &str,
        deadline: Instant,
    ) -> Result<()> {
        self.fake
            .dispatch_uri(client, uri, directory, attempt, deadline)
    }
}

#[test]
fn warp_r2_proof_regression_official_no_instance_after_verified_death() {
    let (temp, client, attempt) = fixture();
    let mut child = Command::new("/bin/sleep").arg("30").spawn().unwrap();
    let pid = child.id();
    let birth_result = process::macos_process_start(pid);
    child.kill().unwrap();
    child.wait().unwrap();
    let birth = birth_result.unwrap().expect("owned probe alive");
    assert_eq!(
        process::macos_process_start(pid).unwrap(),
        None,
        "owned probe death must be verified independently"
    );
    let binding: ControlBinding = serde_json::from_value(json!({
        "schema": RECORD_SCHEMA, "attempt": attempt, "bundle": client.bundle, "executable": client.executable,
        "inject_warpctrl": false, "app_id": client.app_id, "channel": client.channel, "scheme": client.scheme,
        "instance_id": "instance-1", "pid": pid, "protocol_version": 1, "process_birth": birth,
    })).unwrap();
    let mut runner = ProofBirthRunner {
        fake: FakeRunner::new(temp.path(), &attempt),
        injected_birth: None,
    };
    runner.fake.instance_inspect_error = Some("no_instance");
    let observed = bound_instance_present(
        &mut runner,
        &client,
        &binding,
        Instant::now() + Duration::from_secs(1),
    );
    eprintln!(
        "verified owned process death pid={pid} birth={birth:?}; official no_instance result={observed:?}"
    );
    assert!(
        !observed.unwrap(),
        "verified dead recorded process must establish absence without any CLI"
    );
    assert!(runner.fake.calls.is_empty());
}

#[test]
fn warp_r2_proof_regression_reused_app_pid_never_controls() {
    let (temp, client, attempt) = fixture();
    let binding: ControlBinding = serde_json::from_value(json!({
        "schema": RECORD_SCHEMA, "attempt": attempt, "bundle": client.bundle, "executable": client.executable,
        "inject_warpctrl": false, "app_id": client.app_id, "channel": client.channel, "scheme": client.scheme,
        "instance_id": "instance-1", "pid": 42, "protocol_version": 1, "process_birth": [100, 123],
    })).unwrap();
    let mut runner = ProofBirthRunner {
        fake: FakeRunner::new(temp.path(), &attempt),
        injected_birth: Some(Some((101, 0))),
    };
    let observed = bound_instance_present(
        &mut runner,
        &client,
        &binding,
        Instant::now() + Duration::from_secs(1),
    );
    eprintln!(
        "reused PID fixture old=(100,123) current=(101,0); result={observed:?}; control calls={:?}",
        runner.fake.calls
    );
    assert!(
        observed.is_err(),
        "reused PID must never be accepted by matching endpoint metadata"
    );
    assert!(
        runner.fake.calls.is_empty(),
        "reused PID must fail before any app control"
    );
}

fn proof_open_fixture(
    runner: &mut FakeRunner,
    client: &ControlClient,
    directory: &Path,
    attempt: &str,
    bound: &Cell<bool>,
) -> Result<TerminalSession> {
    mode_open_fixture(runner, client, directory, attempt, bound, false)
}

fn mode_open_fixture(
    runner: &mut FakeRunner,
    client: &ControlClient,
    directory: &Path,
    attempt: &str,
    bound: &Cell<bool>,
    force_new_window: bool,
) -> Result<TerminalSession> {
    open_fixture_within(
        runner,
        client,
        directory,
        attempt,
        bound,
        force_new_window,
        Duration::from_secs(3),
    )
}

// `launch` bounds the whole fake launch, its title proof included. Both deadlines come from
// one start in production's order: cleanup keeps its reserve after the launch deadline, so a
// close that the launch attempts is made, and recorded, rather than refused for time.
fn open_fixture_within(
    runner: &mut FakeRunner,
    client: &ControlClient,
    directory: &Path,
    attempt: &str,
    bound: &Cell<bool>,
    force_new_window: bool,
    launch: Duration,
) -> Result<TerminalSession> {
    let deadline = Instant::now() + launch;
    open_bound_tab_with(
        runner,
        OpenRequest {
            force_new_window,
            clients: std::slice::from_ref(client),
            command: "ignored",
            directory,
            deadline,
            cleanup_deadline: deadline + STARTUP_CLEANUP_RESERVE,
            attempt,
        },
        |_| {
            assert!(directory.join(CONTROL_FILE).exists());
            assert!(!directory.join(HOST_DECISION_FILE).exists());
            bound.set(true);
            Ok(())
        },
        || Ok(()),
    )
}

#[test]
fn warp_r2_proof_uncertain_executed_reply_reacquires_same_title() {
    // A hung first proof call spends a third of what the launch deadline leaves, by design,
    // and the launch's work after the proof has the rest. With 450 ms that rest was about
    // 250 ms on an idle Mac, and a macOS runner ran out of it once ("Warp launch deadline
    // expired after binding and before provider start"); 300 ms more work after the proof
    // reproduces that for the timeout case alone. The cases test the reacquisition, not the
    // deadline: 3 s leaves about 2 s after the hung call.
    const LAUNCH: Duration = Duration::from_secs(3);
    for code in ["lost", "malformed", "timeout"] {
        let (temp, client, attempt) = fixture();
        let directory = temp.path().join("session");
        fs::create_dir(&directory).unwrap();
        let mut runner = FakeRunner::new(&directory, &attempt);
        runner.proof_failures = 1;
        runner.proof_reply = Some(code);
        let bound = Cell::new(false);
        open_fixture_within(
            &mut runner,
            &client,
            &directory,
            &attempt,
            &bound,
            false,
            LAUNCH,
        )
        .unwrap();
        assert!(bound.get());
        assert_eq!(runner.proof_calls, 2);
        assert_eq!(runner.proof_executed, 2);
        assert_eq!(
            runner.offered_title,
            format!("agent-bridge-offer-{attempt}")
        );
        assert!(
            !runner
                .calls
                .iter()
                .any(|args| args.get(1).is_some_and(|arg| arg == "close"))
        );
    }
}

#[test]
fn warp_r2_proof_wrong_identity_or_ack_never_binds_or_closes() {
    for code in [
        "wrong_instance",
        "wrong_window",
        "wrong_tab",
        "wrong_action",
        "not_ok",
    ] {
        let (temp, client, attempt) = fixture();
        let directory = temp.path().join("session");
        fs::create_dir(&directory).unwrap();
        let mut runner = FakeRunner::new(&directory, &attempt);
        runner.proof_reply = Some(code);
        // A busy macOS runner stalled one such launch for about 500 ms, which spent the 450 ms
        // the fixture used to give the whole launch, so the deadline answered before the proof.
        runner.dispatch_delay = Duration::from_millis(500);
        let bound = Cell::new(false);
        let error =
            proof_open_fixture(&mut runner, &client, &directory, &attempt, &bound).unwrap_err();
        assert!(
            format!("{error:#}").contains("wrong exact target"),
            "{error:#}"
        );
        assert!(!bound.get() && !directory.join(CONTROL_FILE).exists());
        assert_eq!(runner.proof_calls, 1);
        assert!(
            !runner
                .calls
                .iter()
                .any(|args| args.get(1).is_some_and(|arg| arg == "close")
                    || args.iter().any(|arg| arg == "--tab")
                        && args.get(1).is_some_and(|arg| arg == "rename"))
        );
        let decision: HostDecision =
            read_record(&directory.join(HOST_DECISION_FILE), "decision").unwrap();
        assert_eq!(decision.action, HostAction::Abort);
    }
}

#[test]
fn warp_r2_proof_ambiguous_removed_title_and_exhausted_reply_preserve_unproven_surface() {
    for code in [
        "ambiguous_target",
        "missing_target",
        "removed",
        "lost",
        "timeout",
    ] {
        let (temp, client, attempt) = fixture();
        let directory = temp.path().join("session");
        fs::create_dir(&directory).unwrap();
        let mut runner = FakeRunner::new(&directory, &attempt);
        match code {
            "removed" => runner.offered_title = "user-changed-title".into(),
            "lost" | "timeout" => {
                runner.proof_failures = 99;
                runner.proof_reply = Some(code);
            }
            _ => runner.proof_selector_error = Some(code),
        }
        let bound = Cell::new(false);
        // The "timeout" case spends the whole launch budget, so it is kept short.
        let error = open_fixture_within(
            &mut runner,
            &client,
            &directory,
            &attempt,
            &bound,
            false,
            Duration::from_secs(1),
        )
        .unwrap_err();
        assert!(error.to_string().contains("residual launch tab"));
        assert!(!bound.get() && !directory.join(CONTROL_FILE).exists());
        assert!(runner.proof_calls <= 3);
        if code == "lost" {
            assert_eq!(runner.proof_calls, 3);
        }
        assert!(
            !runner
                .calls
                .iter()
                .any(|args| args.get(1).is_some_and(|arg| arg == "close"))
        );
        let decision: HostDecision =
            read_record(&directory.join(HOST_DECISION_FILE), "decision").unwrap();
        assert_eq!(decision.action, HostAction::Abort);
    }
}

fn creation_config_remains(client: &ControlClient, attempt: &str) -> bool {
    client
        .config_dir
        .join(format!("agent-bridge-{attempt}.toml"))
        .exists()
        || client
            .config_dir
            .with_file_name("launch_configurations")
            .join(format!("agent-bridge-{attempt}.yaml"))
            .exists()
}

fn assert_unproven_surface_untouched(runner: &FakeRunner, directory: &Path, case: &str) {
    assert!(
        runner.calls.iter().all(|call| call
            .get(1)
            .is_none_or(|action| action != "rename" && action != "close")),
        "{case}: an unproven surface was mutated"
    );
    assert!(!directory.join(CONTROL_FILE).exists(), "{case}");
    let decision: HostDecision =
        read_record(&directory.join(HOST_DECISION_FILE), "decision").unwrap();
    assert_eq!(decision.action, HostAction::Abort, "{case}");
}

// R3 finding 7. A window asked for, or needed because no window can take a tab,
// must not depend on TabConfigs, and must hold the launch tab alone.
#[test]
fn g4_r20_window_route_is_the_ungated_launch_configuration() {
    let mut failures = Vec::new();
    for (no_window, force_new_window) in [(false, true), (true, true), (true, false)] {
        for tab_configs_enabled in [false, true] {
            let case = format!(
                "no_window={no_window} force_new_window={force_new_window} tab_configs_enabled={tab_configs_enabled}"
            );
            let (temp, client, attempt) = fixture();
            let directory = temp.path().join("session");
            fs::create_dir(&directory).unwrap();
            let mut runner = FakeRunner::new(&directory, &attempt);
            runner.reuse_window = true;
            runner.no_window = no_window;
            runner.tab_configs_enabled = tab_configs_enabled;
            let bound = Cell::new(false);
            match mode_open_fixture(
                &mut runner,
                &client,
                &directory,
                &attempt,
                &bound,
                force_new_window,
            ) {
                Ok(session) => {
                    assert!(bound.get() && runner.launch_uri, "{case}");
                    assert_eq!(session.window_id.as_deref(), Some("new-window"), "{case}");
                    assert_eq!(session.tab_id.as_deref(), Some("new-tab"), "{case}");
                    let decision: HostDecision =
                        read_record(&directory.join(HOST_DECISION_FILE), "decision").unwrap();
                    assert_eq!(decision.action, HostAction::Start, "{case}");
                }
                Err(error) => failures.push(format!("{case}: {error:#}")),
            }
            assert!(!creation_config_remains(&client, &attempt), "{case}");
        }
    }
    eprintln!("window route failures: {failures:#?}");
    assert!(failures.is_empty(), "{failures:#?}");
}

// The tab route stays the first choice while a window exists. Its uncertainty is
// never read as "no tab capability": one dispatch, no window, no mutation.
#[test]
fn g4_r20_uncertain_tab_request_never_becomes_a_window() {
    for case in ["tab_configs_off", "no_offer", "lost_reply", "ambiguous"] {
        let (temp, client, attempt) = fixture();
        let directory = temp.path().join("session");
        fs::create_dir(&directory).unwrap();
        let mut runner = FakeRunner::new(&directory, &attempt);
        runner.reuse_window = true;
        match case {
            "tab_configs_off" => runner.tab_configs_enabled = false,
            "no_offer" => runner.write_offer = false,
            "lost_reply" => runner.dispatch_uncertain = true,
            _ => runner.ambiguous = true,
        }
        let bound = Cell::new(false);
        let error = mode_open_fixture(&mut runner, &client, &directory, &attempt, &bound, false)
            .unwrap_err();
        // The fake refuses a second dispatch, so this is the only creation request.
        assert!(
            runner.dispatched && !runner.launch_uri && !bound.get(),
            "{case}: {error:#}"
        );
        assert_unproven_surface_untouched(&runner, &directory, case);
        assert!(!creation_config_remains(&client, &attempt), "{case}");
        if case == "tab_configs_off" {
            assert!(format!("{error:#}").contains("feature enablement is unverified"));
        }
    }
}

#[test]
fn g4_r20_window_route_partial_transitions_preserve_the_unproven_surface() {
    for case in ["no_offer", "lost_reply", "existing_window", "ambiguous"] {
        let (temp, client, attempt) = fixture();
        let directory = temp.path().join("session");
        fs::create_dir(&directory).unwrap();
        let mut runner = FakeRunner::new(&directory, &attempt);
        runner.reuse_window = true;
        match case {
            "no_offer" => runner.write_offer = false,
            "lost_reply" => runner.dispatch_uncertain = true,
            "existing_window" => runner.launch_into_existing = true,
            _ => runner.ambiguous = true,
        }
        let bound = Cell::new(false);
        let error = mode_open_fixture(&mut runner, &client, &directory, &attempt, &bound, true)
            .unwrap_err();
        assert!(
            runner.launch_uri,
            "{case}: a window must be requested through the Launch Configuration: {error:#}"
        );
        assert!(runner.dispatched && !bound.get(), "{case}: {error:#}");
        assert_unproven_surface_untouched(&runner, &directory, case);
        assert!(!creation_config_remains(&client, &attempt), "{case}");
        if case == "existing_window" {
            assert!(format!("{error:#}").contains("new-window request"));
        }
    }
}

#[test]
fn g4_r20_creation_configs_carry_quoted_and_unicode_text_exactly() {
    for force_new_window in [false, true] {
        let (temp, client, attempt) = fixture();
        // NEL, LS and DEL are what a YAML 1.1 or TOML reader treats unlike JSON.
        let directory = temp
            .path()
            .join("한글 'quoted' \"path\"\nline \u{85}\u{2028}\u{7f} end");
        fs::create_dir(&directory).unwrap();
        let mut runner = FakeRunner::new(&directory, &attempt);
        runner.reuse_window = true;
        // The fake compares the parsed document with this directory and command.
        let result = open_bound_tab_with(
            &mut runner,
            OpenRequest {
                force_new_window,
                clients: std::slice::from_ref(&client),
                command: "source '/a quoted/path'; printf '%s' \"line\\n\"",
                directory: &directory,
                deadline: Instant::now() + Duration::from_secs(1),
                cleanup_deadline: Instant::now() + Duration::from_secs(2),
                attempt: &attempt,
            },
            |_| Ok(()),
            || Ok(()),
        );
        assert_eq!(runner.launch_uri, force_new_window, "{result:?}");
        result.unwrap();
    }
}

use crate::native::session::primitives::read_json;
use crate::native::session::test_support::{TERMINAL_CLOSE_INTENT_FILE, TERMINAL_HANDLE_FILE};
use crate::native::terminal::ownership::NativeProcessIdentity;
use crate::native::tests::write_attested_apple_terminal_state;

// The records and identities of a Warp live-owner close whose owner and shell both attest:
// the owner leads the foreground group of its TTY, and its parent shell, recorded with the
// owner, leads a group of its own on the same TTY.
#[cfg(target_os = "macos")]
fn live_owner_close_fixture() -> (
    tempfile::TempDir,
    NativeSessionOwner,
    terminal::TerminalSession,
    NativeProcessIdentity,
    NativeProcessIdentity,
) {
    let directory = tempfile::tempdir().unwrap();
    let mut owner = write_attested_apple_terminal_state(directory.path(), "ready", 4242);
    let shell = NativeProcessIdentity {
        birth: crate::native::terminal::ownership::ProcessBirth::Macos(1, 0),
        pid: 4000,
        parent_pid: 3000,
        terminal_tty_device: 7,
        process_group: 4000,
        terminal_process_group: 4242,
    };
    owner.terminal_shell = Some(crate::native::terminal::ownership::TerminalShellIdentity {
        linux_birth: None,
        pid: shell.pid,
        process_group: shell.process_group,
        terminal_tty_device: shell.terminal_tty_device,
        process_start_seconds: shell.birth.macos().unwrap().0,
        process_start_microseconds: shell.birth.macos().unwrap().1,
    });
    write_owner(directory.path(), &owner);
    let mut handle: terminal::TerminalSession =
        read_json(&directory.path().join(TERMINAL_HANDLE_FILE)).unwrap();
    handle.kind = terminal::TerminalKind::Warp;
    crate::native::session::primitives::write_json_atomic(
        &directory.path().join(TERMINAL_HANDLE_FILE),
        &handle,
    )
    .unwrap();
    let live = NativeProcessIdentity {
        birth: crate::native::terminal::ownership::ProcessBirth::Macos(1_790_000_000, 42),
        pid: 4242,
        parent_pid: 4000,
        terminal_tty_device: 7,
        process_group: 4242,
        terminal_process_group: 4242,
    };
    (directory, owner, handle, live, shell)
}

#[cfg(target_os = "macos")]
fn write_owner(directory: &Path, owner: &NativeSessionOwner) {
    crate::native::session::primitives::write_json_atomic(
        &directory.join(crate::native::session::test_support::SESSION_OWNER_FILE),
        owner,
    )
    .unwrap();
}

// The fixture's processes as the system would report them: the owner answers `live`, and the
// shell answers its reads in turn, the proof's read first and the stop's second.
#[cfg(target_os = "macos")]
fn fixture_processes(
    live: NativeProcessIdentity,
    shell_reads: Vec<Result<NativeProcessIdentity>>,
) -> impl Fn(u32) -> Result<NativeProcessIdentity> {
    let shell_reads = std::cell::RefCell::new(shell_reads.into_iter());
    move |pid| match pid {
        4242 => Ok(live),
        4000 => shell_reads
            .borrow_mut()
            .next()
            .expect("the shell is read at most twice"),
        _ => panic!("unexpected process {pid}"),
    }
}

#[cfg(target_os = "macos")]
fn fixture_tty_device(path: &Path) -> Result<u64> {
    assert_eq!(path, Path::new("/dev/ttys999"));
    Ok(7)
}

#[cfg(target_os = "macos")]
#[test]
fn warp_close_records_intent_before_stopping_only_attested_group() {
    let (directory, _, handle, live, shell) = live_owner_close_fixture();
    let processes = fixture_processes(live, vec![Ok(shell), Ok(shell)]);
    let result = stop_live_owner(
        directory.path(),
        "session-owner123",
        &handle,
        ProcessReads {
            identity: &processes,
            tty_device: &fixture_tty_device,
        },
        |group| {
            assert_eq!(group, 4242);
            assert!(
                session_close::terminal_close_intent_owner(
                    &Reader::open_unchecked(directory.path()),
                    &handle,
                    terminal::surface_outlives_owner(&handle)
                )?
                .is_some()
            );
            bail!("injected still-running group: adapter must not run")
        },
        crate::native::session::close::budget::close_deadline(),
    );
    assert!(result.unwrap_err().to_string().contains("still-running"));
    assert!(directory.path().join(TERMINAL_HANDLE_FILE).exists());
    fs::remove_file(directory.path().join(TERMINAL_CLOSE_INTENT_FILE)).unwrap();
    let changed = NativeProcessIdentity {
        birth: crate::native::terminal::ownership::ProcessBirth::Macos(
            live.birth.macos().unwrap().0,
            43,
        ),
        ..live
    };
    let processes = fixture_processes(changed, vec![]);
    assert!(
        stop_live_owner(
            directory.path(),
            "session-owner123",
            &handle,
            ProcessReads {
                identity: &processes,
                tty_device: &fixture_tty_device,
            },
            |_| panic!("changed owner must not be signalled"),
            crate::native::session::close::budget::close_deadline()
        )
        .is_err()
    );
    assert!(!directory.path().join(TERMINAL_CLOSE_INTENT_FILE).exists());
}

// Warp stops only an owner bound to this session: an unbound legacy record and one bound to
// another session are refused by the ownership proof before any intent is recorded or signal
// sent.
#[cfg(target_os = "macos")]
#[test]
fn warp_close_refuses_an_unbound_or_foreign_owner_before_recording_an_intent() {
    for binding in [None, Some("session-other456")] {
        let (directory, mut owner, handle, live, shell) = live_owner_close_fixture();
        owner.managed_session_id = binding.map(str::to_owned);
        write_owner(directory.path(), &owner);
        let processes = fixture_processes(live, vec![Ok(shell), Ok(shell)]);
        let error = stop_live_owner(
            directory.path(),
            "session-owner123",
            &handle,
            ProcessReads {
                identity: &processes,
                tty_device: &fixture_tty_device,
            },
            |_| panic!("{binding:?}: an owner not bound to this session is not signalled"),
            crate::native::session::close::budget::close_deadline(),
        )
        .unwrap_err();
        assert_eq!(
            error.to_string(),
            "native-session owner is not bound to this managed session"
        );
        assert!(!directory.path().join(TERMINAL_CLOSE_INTENT_FILE).exists());
    }
}

// The shell is read again after the ownership proof: one that no longer holds the owner's
// foreground job, has ended or cannot be inspected refuses the Warp close before its intent
// and before any stop, with the shell check's or the read's own words.
#[cfg(target_os = "macos")]
#[test]
fn warp_close_refuses_a_changed_shell_before_intent_and_stop() {
    for (case, expected) in [
        (
            "parent",
            "Warp shell no longer owns the native-session process",
        ),
        ("tty", "Warp shell is attached to a different TTY"),
        ("job", "Warp shell does not own the expected foreground job"),
        ("incarnation", "Warp shell identity changed"),
        ("ended", "failed to inspect native-session process 4000"),
        (
            "uninspectable",
            "macOS returned an incomplete identity for native-session process 4000",
        ),
    ] {
        let (directory, _, handle, live, shell) = live_owner_close_fixture();
        let second_read = match case {
            "parent" => Ok(NativeProcessIdentity { pid: 4001, ..shell }),
            "tty" => Ok(NativeProcessIdentity {
                terminal_tty_device: 8,
                ..shell
            }),
            "job" => Ok(NativeProcessIdentity {
                terminal_process_group: 7777,
                ..shell
            }),
            "incarnation" => Ok(NativeProcessIdentity {
                birth: crate::native::terminal::ownership::ProcessBirth::Macos(
                    shell.birth.macos().unwrap().0,
                    1,
                ),
                ..shell
            }),
            "ended" => Err(std::io::Error::from_raw_os_error(libc::ESRCH))
                .context("failed to inspect native-session process 4000"),
            _ => Err(anyhow!(
                "macOS returned an incomplete identity for native-session process 4000"
            )),
        };
        let processes = fixture_processes(live, vec![Ok(shell), second_read]);
        let error = stop_live_owner(
            directory.path(),
            "session-owner123",
            &handle,
            ProcessReads {
                identity: &processes,
                tty_device: &fixture_tty_device,
            },
            |_| panic!("{case}: a changed shell is not stopped"),
            crate::native::session::close::budget::close_deadline(),
        )
        .unwrap_err();
        assert_eq!(error.to_string(), expected, "{case}");
        assert!(!directory.path().join(TERMINAL_CLOSE_INTENT_FILE).exists());
    }
}

// The close budget is checked before the proof, before the intent and again before the stop:
// an expiry at the first check reads nothing, one at the second records nothing, and one at
// the third keeps the intent and stops nothing.
#[cfg(target_os = "macos")]
#[test]
fn warp_close_deadline_expiry_at_each_check() {
    for unexpired_reads in 0..=3 {
        let (directory, _, handle, live, shell) = live_owner_close_fixture();
        let start = Instant::now();
        let deadline = start + Duration::from_secs(60);
        let clock = crate::native::clock::ExpiresAtRead::new(start, deadline, unexpired_reads);
        let reads = clock.reads();
        let _scope = crate::native::session::close::budget::Scope::with_clock(clock);
        let processes = fixture_processes(live, vec![Ok(shell), Ok(shell)]);
        let observed = Cell::new(0);
        let counted = |pid| {
            observed.set(observed.get() + 1);
            processes(pid)
        };
        let stops = Cell::new(0);
        let result = stop_live_owner(
            directory.path(),
            "session-owner123",
            &handle,
            ProcessReads {
                identity: &counted,
                tty_device: &fixture_tty_device,
            },
            |group| {
                assert_eq!(group, 4242);
                stops.set(stops.get() + 1);
                Ok(())
            },
            deadline,
        );
        let intent = directory.path().join(TERMINAL_CLOSE_INTENT_FILE).exists();
        // (expired, process reads, intent recorded, stops, budget reads)
        let expected = match unexpired_reads {
            0 => (true, 0, false, 0, 1),
            1 => (true, 3, false, 0, 2),
            2 => (true, 3, true, 0, 3),
            _ => (false, 3, true, 1, 3),
        };
        let expired = match &result {
            Ok(()) => false,
            Err(error) => {
                assert!(
                    error.to_string().contains("close deadline expired"),
                    "{error:#}"
                );
                true
            }
        };
        assert_eq!(
            (expired, observed.get(), intent, stops.get(), reads.get()),
            expected,
            "{unexpired_reads}"
        );
    }
}

// The live-owner close attests its owner before it records or stops anything: without an
// owner record the close sends nothing to Warp. The message names the kind.
#[cfg(target_os = "macos")]
#[test]
fn warp_live_owner_close_without_an_owner_record_sends_nothing() {
    let (directory, _, handle, _, _) = live_owner_close_fixture();
    fs::remove_file(
        directory
            .path()
            .join(crate::native::session::test_support::SESSION_OWNER_FILE),
    )
    .unwrap();
    let local = Adapter::with_runner(FakeRunner::new(directory.path(), "unused"));
    let error = local
        .close_owned_session(
            directory.path(),
            "session-owner123",
            &handle,
            OwnedSurfaceClose::LiveOwner,
            crate::native::session::close::budget::close_deadline(),
        )
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        "Warp ownership requires a live native-session owner"
    );
    assert!(local.runner().calls.is_empty());
    assert!(!directory.path().join(TERMINAL_CLOSE_INTENT_FILE).exists());
}

// The live-owner close checks the budget before it attests: an expired budget reads no
// owner and sends nothing.
#[cfg(target_os = "macos")]
#[test]
fn warp_live_owner_close_checks_the_budget_before_attesting() {
    let (directory, _, handle, _, _) = live_owner_close_fixture();
    fs::remove_file(
        directory
            .path()
            .join(crate::native::session::test_support::SESSION_OWNER_FILE),
    )
    .unwrap();
    let start = Instant::now();
    let deadline = start + Duration::from_secs(60);
    let clock = crate::native::clock::ExpiresAtRead::new(start, deadline, 0);
    let reads = clock.reads();
    let _scope = crate::native::session::close::budget::Scope::with_clock(clock);
    let local = Adapter::with_runner(FakeRunner::new(directory.path(), "unused"));
    let error = local
        .close_owned_session(
            directory.path(),
            "session-owner123",
            &handle,
            OwnedSurfaceClose::LiveOwner,
            deadline,
        )
        .unwrap_err();
    assert!(error.to_string().contains("close deadline expired"));
    assert_eq!(reads.get(), 1);
    assert!(local.runner().calls.is_empty());
    assert!(!directory.path().join(TERMINAL_CLOSE_INTENT_FILE).exists());
}
