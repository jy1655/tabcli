use super::*;
use std::process::Command;

const PARENT_SCOPE: &str = "Claude would approve the parent Git repository, not this exact workspace; use its own trust dialog";

fn git(workspace: &Path, args: &[&str]) {
    let mut command = Command::new("git");
    for (name, _) in std::env::vars_os() {
        if name
            .to_string_lossy()
            .to_ascii_uppercase()
            .starts_with("GIT_")
        {
            command.env_remove(name);
        }
    }
    let output = command
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env(
            "GIT_CONFIG_GLOBAL",
            if cfg!(windows) { "NUL" } else { "/dev/null" },
        )
        .current_dir(workspace)
        .args(args)
        .output()
        .unwrap();
    assert!(output.status.success(), "{args:?}: {output:?}");
}

#[test]
fn claude_scope_uses_the_nearest_filesystem_git_entry() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    let workspace = root.join("workspace");
    std::fs::create_dir(&workspace).unwrap();
    let no_repository = require_exact_claude_trust_scope(&workspace);
    git(&root, &["init", "--quiet"]);
    let parent_repository = require_exact_claude_trust_scope(&workspace);
    std::fs::create_dir(workspace.join(".git")).unwrap();
    let empty_git_directory = require_exact_claude_trust_scope(&workspace);
    std::fs::remove_dir(workspace.join(".git")).unwrap();
    git(&workspace, &["init", "--quiet"]);
    let nested_repository = require_exact_claude_trust_scope(&workspace);

    no_repository.unwrap();
    assert_eq!(parent_repository.unwrap_err().to_string(), PARENT_SCOPE);
    empty_git_directory.unwrap();
    nested_repository.unwrap();
}

#[test]
fn git_core_worktree_cannot_make_a_subdirectory_an_exact_claude_scope() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    let workspace = root.join("workspace");
    std::fs::create_dir(&workspace).unwrap();
    git(&root, &["init", "--quiet"]);
    let native = consent::native_key(&workspace).unwrap();
    git(&root, &["config", "--local", "core.worktree", &native]);
    assert_eq!(
        require_exact_claude_trust_scope(&workspace)
            .unwrap_err()
            .to_string(),
        PARENT_SCOPE
    );
}

#[cfg(unix)]
#[test]
fn ambient_git_overrides_cannot_make_a_subdirectory_an_exact_claude_scope() {
    const FIXTURE: &str = "TAB_TEST_CLAUDE_WORKTREE_SCOPE";
    if let Some(workspace) = std::env::var_os(FIXTURE) {
        assert_eq!(
            require_exact_claude_trust_scope(Path::new(&workspace))
                .unwrap_err()
                .to_string(),
            PARENT_SCOPE
        );
        return;
    }
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    let workspace = root.join("workspace");
    std::fs::create_dir(&workspace).unwrap();
    git(&root, &["init", "--quiet"]);
    let (_, module) = module_path!().split_once("::").unwrap();
    let test =
        format!("{module}::ambient_git_overrides_cannot_make_a_subdirectory_an_exact_claude_scope");
    let run = || {
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args(["--exact", &test])
            .env(FIXTURE, &workspace)
            .env("GIT_DIR", root.join(".git"))
            .env("GIT_WORK_TREE", &workspace);
        command
    };
    let ambient = run().output().unwrap();

    use std::os::unix::fs::PermissionsExt;
    let bin = root.join("bin");
    std::fs::create_dir(&bin).unwrap();
    let shim = bin.join("git");
    std::fs::write(&shim, "#!/bin/sh\nexit 99\n").unwrap();
    std::fs::set_permissions(&shim, std::fs::Permissions::from_mode(0o700)).unwrap();
    let with_shim = run().env("PATH", &bin).output().unwrap();
    for outcome in [ambient, with_shim] {
        let stdout = String::from_utf8_lossy(&outcome.stdout);
        assert!(
            outcome.status.success() && stdout.contains("1 passed"),
            "{stdout}"
        );
    }
}

fn nested_workspace() -> (tempfile::TempDir, PathBuf) {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    let workspace = root.join("workspace");
    std::fs::create_dir(&workspace).unwrap();
    std::fs::create_dir(root.join(".git")).unwrap();
    (directory, workspace)
}

#[test]
fn absent_claude_entry_does_not_require_exact_scope() {
    let (directory, workspace) = nested_workspace();
    let env = consent::Environment::at_home(directory.path());
    assert_eq!(
        workspace_trust(&workspace, &env, None).unwrap(),
        Trust::Absent
    );
}

fn list_workspace(workspace: &Path, env: &consent::Environment) -> Trust {
    let store = trust_store(env).unwrap();
    let native = consent::native_key(workspace).unwrap();
    let key = if cfg!(windows) {
        native.replace('\\', "/")
    } else {
        native
    };
    crate::native::session::primitives::write_json_atomic(
        &store,
        &serde_json::json!({"projects": {&key: {"hasTrustDialogAccepted": true}}}),
    )
    .unwrap();
    Trust::Trusted(Evidence {
        provider: "claude".into(),
        store,
        key,
    })
}

#[test]
fn listed_claude_workspace_with_its_own_git_file_preserves_exact_store_evidence() {
    let (directory, workspace) = nested_workspace();
    std::fs::write(workspace.join(".git"), "gitdir: unused/registration\n").unwrap();
    let env = consent::Environment::at_home(directory.path());
    let expected = list_workspace(&workspace, &env);
    assert_eq!(workspace_trust(&workspace, &env, None).unwrap(), expected);
}

// As a target of another provider's consent, a folder needs exact scope whether Claude's store
// lists it or not: the nearest `.git` entry sets the scope, and a parent's keeps consent out.
#[test]
fn consent_target_requires_exact_scope_with_or_without_an_entry() {
    for listed in [false, true] {
        let (directory, workspace) = nested_workspace();
        let env = consent::Environment::at_home(directory.path());
        if listed {
            list_workspace(&workspace, &env);
        }
        let answer = || consent_target(&workspace, &env);
        assert_eq!(
            answer().unwrap(),
            consent::ConsentTarget::Excludes(PARENT_SCOPE.to_owned()),
            "listed={listed}"
        );
        let git = workspace.join(".git");
        std::fs::write(&git, "gitdir: unused/registration\n").unwrap();
        assert_eq!(
            answer().unwrap(),
            consent::ConsentTarget::Receives,
            "listed={listed}"
        );
        std::fs::remove_file(&git).unwrap();
        std::fs::create_dir(&git).unwrap();
        assert_eq!(
            answer().unwrap(),
            consent::ConsentTarget::Receives,
            "listed={listed}"
        );
        std::fs::remove_dir(&git).unwrap();
        std::fs::remove_dir(workspace.parent().unwrap().join(".git")).unwrap();
        assert_eq!(
            answer().unwrap(),
            consent::ConsentTarget::Receives,
            "listed={listed}"
        );
        // A link at the folder's own `.git` is unreadable scope evidence.
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(directory.path(), &git).unwrap();
            assert_eq!(
                answer().unwrap_err().to_string(),
                "cannot verify Claude's Git workspace trust scope; use its own trust dialog",
                "listed={listed}"
            );
        }
    }
}

// Below a parent repository, evidence that cannot be read stays unreadable and is never consent
// kept out: Claude's store is read first, and the folder's own `.git` entry before any
// ancestor's.
#[test]
fn unreadable_evidence_below_a_parent_repository_stays_unreadable() {
    let (directory, workspace) = nested_workspace();
    let env = consent::Environment::at_home(directory.path());
    let store = trust_store(&env).unwrap();
    crate::native::session::primitives::write_private(&store, b"{").unwrap();
    let store_error = serde_json::from_str::<serde_json::Value>("{").unwrap_err();
    assert_eq!(
        consent_target(&workspace, &env).unwrap_err().to_string(),
        store_error.to_string()
    );
    std::fs::remove_file(&store).unwrap();
    assert_eq!(
        consent_target(&workspace, &env).unwrap(),
        consent::ConsentTarget::Excludes(PARENT_SCOPE.to_owned())
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        const UNVERIFIED: &str =
            "cannot verify Claude's Git workspace trust scope; use its own trust dialog";
        let git = workspace.join(".git");
        std::os::unix::fs::symlink(directory.path(), &git).unwrap();
        assert_eq!(
            consent_target(&workspace, &env).unwrap_err().to_string(),
            UNVERIFIED
        );
        std::fs::remove_file(&git).unwrap();
        let name = std::ffi::CString::new(git.as_os_str().as_encoded_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        assert_eq!(
            consent_target(&workspace, &env).unwrap_err().to_string(),
            UNVERIFIED
        );
        std::fs::remove_file(&git).unwrap();
        // A folder without search permission: the answer follows what this process can see of
        // the folder's own `.git`. A process that may not search it gets the I/O error; one that
        // may search it anyway (root, for example) sees no `.git` there, and the parent repository
        // sets the scope.
        std::fs::set_permissions(&workspace, std::fs::Permissions::from_mode(0o000)).unwrap();
        let probe = std::fs::symlink_metadata(&git).map_err(|error| error.kind());
        let answer = consent_target(&workspace, &env);
        std::fs::set_permissions(&workspace, std::fs::Permissions::from_mode(0o700)).unwrap();
        match probe {
            Err(std::io::ErrorKind::PermissionDenied) => assert_eq!(
                answer
                    .unwrap_err()
                    .downcast_ref::<std::io::Error>()
                    .map(std::io::Error::kind),
                Some(std::io::ErrorKind::PermissionDenied)
            ),
            Err(std::io::ErrorKind::NotFound) => assert_eq!(
                answer.unwrap(),
                consent::ConsentTarget::Excludes(PARENT_SCOPE.to_owned())
            ),
            probe => panic!("the folder's own .git was observed as {probe:?}"),
        }
    }
}

#[cfg(unix)]
#[test]
fn listed_workspace_with_a_git_symlink_refuses_scope() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    let workspace = root.join("workspace");
    std::fs::create_dir(&workspace).unwrap();
    let env = consent::Environment::at_home(&root);
    list_workspace(&workspace, &env);

    std::fs::write(root.join("file"), "").unwrap();
    std::fs::create_dir(root.join("directory")).unwrap();
    let link = workspace.join(".git");
    for target in ["file", "directory", "missing"] {
        std::os::unix::fs::symlink(root.join(target), &link).unwrap();
        assert_eq!(
            workspace_trust(&workspace, &env, None)
                .unwrap_err()
                .to_string(),
            "cannot verify Claude's Git workspace trust scope; use its own trust dialog",
        );
        std::fs::remove_file(&link).unwrap();
    }
}

#[cfg(unix)]
#[test]
fn literal_backslash_in_registered_main_path_cannot_supply_claude_readiness() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    let home = root.join(r"parent\name");
    std::fs::create_dir(&home).unwrap();
    let fixture = consent::registered(&home);
    let env = consent::Environment::at_home(&root);
    list_workspace(&fixture.repository, &env);
    assert_eq!(
        consent::main_worktree(&fixture.worktree, &mut |_| true).unwrap(),
        Some(fixture.repository),
    );
    assert!(!repository_is_trusted(&fixture.worktree, &env));
}

#[test]
fn an_observed_scope_change_keeps_the_dialog_manual_after_the_git_file_is_removed() {
    use consent::{Bypass, LaunchDialogAnswerer, LaunchFacts};

    let root = tempfile::tempdir().unwrap();
    let workspace = root.path().canonicalize().unwrap();
    let screen = scope_test_screen(&workspace);
    let facts = LaunchFacts {
        directory: &workspace,
        workspace: &workspace,
        bypass: Bypass::Off,
    };
    assert_eq!(ClaudeLaunchDialog.policy(facts).dialog_key(&screen), None);
    record_dialog_scope(&workspace, &workspace).unwrap();
    let policy = ClaudeLaunchDialog.policy(facts);
    assert_eq!(
        policy.dialog_key(&screen),
        Some(terminal::DialogKey::DownEnter)
    );
    let git = workspace.join(".git");
    std::fs::write(&git, "gitdir: unused/registration\n").unwrap();
    assert_eq!(policy.dialog_key(&screen), None);
    std::fs::remove_file(git).unwrap();
    assert_eq!(policy.dialog_key(&screen), None);
    assert!(record_dialog_scope(&workspace, &workspace).is_err());
}

fn scope_test_screen(workspace: &Path) -> String {
    let display = consent::native_key(workspace).unwrap();
    format!(
        "Accessing workspace:\n{display}\nQuick safety check: Is this a project you created or one you trust? (Like your own code, a well-known open source project, or work from your team). If not, take a moment to review what's in this folder first.\nClaude Code'll be able to read, edit, and execute files here.\nSecurity guide\n❯ No, exit\nYes, I trust this folder\nEnter to confirm · Esc to cancel"
    )
}

fn scope_test_key(directory: &Path, workspace: &Path) -> Option<terminal::DialogKey> {
    use consent::{Bypass, LaunchDialogAnswerer, LaunchFacts};

    ClaudeLaunchDialog
        .policy(LaunchFacts {
            directory,
            workspace,
            bypass: Bypass::Off,
        })
        .dialog_key(&scope_test_screen(workspace))
}

#[cfg(unix)]
#[test]
fn a_link_to_matching_scope_json_cannot_authorize_a_key() {
    let temp = tempfile::tempdir().unwrap();
    let workspace = temp.path().canonicalize().unwrap();
    let record = workspace.join(DIALOG_SCOPE_FILE);
    record_dialog_scope(&workspace, &workspace).unwrap();
    assert_eq!(
        scope_test_key(&workspace, &workspace),
        Some(terminal::DialogKey::DownEnter)
    );

    let target = workspace.join("other-scope.json");
    std::fs::rename(&record, &target).unwrap();
    std::os::unix::fs::symlink(&target, &record).unwrap();
    assert_eq!(scope_test_key(&workspace, &workspace), None);
    assert!(record_dialog_scope(&workspace, &workspace).is_err());
    assert!(std::fs::symlink_metadata(record).unwrap().is_symlink());
}

#[cfg(unix)]
#[test]
fn a_fifo_scope_record_is_refused_without_waiting_for_a_writer() {
    const FIXTURE: &str = "TAB_TEST_CLAUDE_SCOPE_FIFO_DIRECTORY";
    if let Some(directory) = std::env::var_os(FIXTURE) {
        let directory = PathBuf::from(directory);
        assert_eq!(scope_test_key(&directory, &directory), None);
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let directory = temp.path().canonicalize().unwrap();
    let path = directory.join(DIALOG_SCOPE_FILE);
    let name = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);

    let (_, module) = module_path!().split_once("::").unwrap();
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .args([
            "--exact",
            &format!("{module}::a_fifo_scope_record_is_refused_without_waiting_for_a_writer"),
        ])
        .env(FIXTURE, &directory);
    let output = crate::native::process_env::command_output_until(
        &mut command,
        std::time::Instant::now() + Duration::from_secs(5),
        "Claude scope FIFO probe",
    )
    .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success() && stdout.contains("1 passed"),
        "{stdout}"
    );
}

#[test]
fn oversized_scope_json_cannot_authorize_a_key() {
    let temp = tempfile::tempdir().unwrap();
    let workspace = temp.path().canonicalize().unwrap();
    record_dialog_scope(&workspace, &workspace).unwrap();
    let path = workspace.join(DIALOG_SCOPE_FILE);
    let mut bytes = std::fs::read(&path).unwrap();
    bytes.resize(256 * 1024 + 1, b' ');
    std::fs::write(path, bytes).unwrap();
    assert_eq!(scope_test_key(&workspace, &workspace), None);
}

#[test]
fn linked_worktree_dialog_with_only_the_launch_path_stays_manual() {
    let root = tempfile::tempdir().unwrap();
    let fixture = consent::registered(&root.path().canonicalize().unwrap());
    let workspace = consent::native_key(&fixture.worktree).unwrap();
    let screen = format!(
        "Accessing workspace:\n{workspace}\nQuick safety check: Is this a project you created or one you trust? (Like your own code, a well-known open source project, or work from your team). If not, take a moment to review what's in this folder first.\nClaude Code'll be able to read, edit, and execute files here.\nSecurity guide\n❯ No, exit\nYes, I trust this folder\nEnter to confirm · Esc to cancel"
    );
    assert_eq!(
        super::super::tests::scoped_dialog_key(&screen, &fixture.worktree, false),
        None
    );
}
