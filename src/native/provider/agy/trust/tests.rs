use super::super::diagnostics::workspace_trust_check;
use super::super::readiness::STARTUP_COMPLETED_MARKER;
use super::super::test_support::{
    FakeClock, HOOKS_LOADED, REAL_FAILURE_STARTUP, REAL_MACOS_INITIAL_TURN, REAL_QUIET_STARTUP,
    REAL_STARTUP_RELOAD_AFTER_STARTUP, REAL_SUCCESS_STARTUP, REAL_TRUST_RELOAD_AFTER_PASTE, glog,
    settled_startup_log,
};
use super::super::{AGY_LOG_FILE, STARTUP_POLL_INTERVAL, TRUST_RECOVERY, TRUST_STORE_MISSING};
use super::*;
use std::fs;
use std::path::Path;
use std::time::{Duration, Instant};

// What tells a trusted Agy process from one whose dialog is still open, in the
// recorded logs of both platforms: a `hooks_manager.go` line from a goroutine
// other than the main one. The two delivered Windows pastes (session-udT6uY,
// session-M8QFPp) had it at startup; every lost paste logged it only after the
// paste's own Enter approved the dialog; session-IQHEwf, which was never
// approved, never logged it.
#[test]
fn workspace_customization_load_is_read_from_the_sessions_own_log() {
    let macos_before_approval = &REAL_MACOS_INITIAL_TURN[..REAL_MACOS_INITIAL_TURN
        .rfind("I0924 21:32:19.637013")
        .unwrap()];
    for (log, loaded, what) in [
        (
            REAL_SUCCESS_STARTUP,
            true,
            "session-udT6uY, trusted at startup",
        ),
        (
            REAL_STARTUP_RELOAD_AFTER_STARTUP,
            true,
            "session-M8QFPp, trusted at startup",
        ),
        (
            REAL_FAILURE_STARTUP,
            false,
            "session-fMqSQc before its paste",
        ),
        (REAL_QUIET_STARTUP, false, "session-IQHEwf, never approved"),
        (
            macos_before_approval,
            false,
            "session-QMFk6F before its paste",
        ),
        (
            REAL_MACOS_INITIAL_TURN,
            true,
            "session-QMFk6F after the paste approved the dialog",
        ),
        (
            REAL_TRUST_RELOAD_AFTER_PASTE,
            true,
            "session-U2yPxX trust reload",
        ),
    ] {
        assert_eq!(
            workspace_customizations_loaded(log.as_bytes()),
            loaded,
            "{what}"
        );
    }
    assert!(
        workspace_customizations_loaded(settled_startup_log().as_bytes()),
        "session-fMqSQc after the paste approved the dialog"
    );
    // The main goroutine's line while the store manager is built is not the load,
    // and a line still being written is not evidence yet.
    let main_only = glog("16:41:07.819578", 1, "hooks_manager.go:53", HOOKS_LOADED);
    assert!(!workspace_customizations_loaded(main_only.as_bytes()));
    let partial = glog("16:41:20.814059", 406, "hooks_manager.go:53", HOOKS_LOADED);
    assert!(!workspace_customizations_loaded(
        partial.trim_end().as_bytes()
    ));
    assert!(workspace_customizations_loaded(partial.as_bytes()));
    // A field that is not a goroutine id is not evidence either.
    let not_an_id = partial.replace("     406 ", "     4o6 ");
    assert!(!workspace_customizations_loaded(not_an_id.as_bytes()));
}

// The fix for that state: no paste, before any terminal input, until Agy's own
// trust store lists the exact workspace and this session's own log shows the
// workspace customization load. A parent entry does not count, a dialog approved
// in another session leaves this session's dialog open, a log without the load
// line is reported as unverified rather than as an open dialog, an unreadable
// store proves nothing, and an approval during the wait releases the paste.
// A session directory with the status record the shared wait reads; no manifest, which
// the production entry reads before the wait.
fn session_with_status(root: &Path, name: &str, state: &str) -> std::path::PathBuf {
    let directory = root.join(name);
    fs::create_dir(&directory).unwrap();
    write_status(&directory, state);
    directory
}

fn write_status(directory: &Path, state: &str) {
    fs::write(
        directory.join("status.json"),
        format!(
            r#"{{"state":"{state}","generation":2,"updated_unix_ms":2,"exit_code":null,"error":null}}"#
        ),
    )
    .unwrap();
}

#[test]
fn the_trust_wait_ends_when_the_session_has_ended() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let start = Instant::now();
    let wait = Duration::from_secs(60);

    // Issue #60: the launcher of a closed session went on waiting until its
    // deadline. The session is looked at before every look at the trust evidence:
    // the session closes during the second poll's look at the evidence, and the
    // third poll ends the wait before it looks again.
    let closing = session_with_status(&root, "session-closing", "awaiting-initial-input");
    let mut clock = FakeClock::new(start);
    let mut polls = 0;
    let error = wait_for_workspace_trust_evidence(
        &closing,
        start + wait,
        &mut clock,
        || Ok(()),
        &mut || {
            polls += 1;
            if polls == 2 {
                write_status(&closing, "closed");
            }
            Ok(Some(TRUST_STORE_MISSING))
        },
    )
    .unwrap_err()
    .to_string();
    assert_eq!(
        error,
        "the session is closed and no longer waits for Agy workspace trust, so the prompt was not pasted"
    );
    assert_eq!(polls, 2);
    assert_eq!(clock.slept, STARTUP_POLL_INTERVAL * 2);

    // An ended session is not pasted into even when its trust is evident: the
    // evidence is not even looked at.
    for state in ["closed", "failed", "exited"] {
        let ended = session_with_status(&root, &format!("session-{state}"), state);
        let mut clock = FakeClock::new(start);
        let mut looked = false;
        let error = wait_for_workspace_trust_evidence(
            &ended,
            start + wait,
            &mut clock,
            || Ok(()),
            &mut || {
                looked = true;
                Ok(None)
            },
        )
        .unwrap_err()
        .to_string();
        assert_eq!(
            error,
            format!(
                "the session is {state} and no longer waits for Agy workspace trust, so the prompt was not pasted"
            )
        );
        assert!(!looked, "{state}");
        assert_eq!(clock.slept, Duration::ZERO);
    }
}

#[test]
fn a_paste_is_withheld_until_the_store_and_this_sessions_log_show_trust() {
    use super::super::super::super::consent;
    use super::super::super::super::diagnostics::Availability;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let workspace = root.join("workspace");
    fs::create_dir(&workspace).unwrap();
    let directory = root.join("session-trust1");
    fs::create_dir(&directory).unwrap();
    let log_path = directory.join(AGY_LOG_FILE);
    let env = consent::Environment::at_home(&root);
    fs::create_dir_all(root.join(".gemini/antigravity-cli")).unwrap();
    let store = root.join(".gemini/antigravity-cli/settings.json");
    let trust_store = |entries: &[&Path]| {
        let keys: Vec<String> = entries
            .iter()
            .map(|path| consent::native_key(path).unwrap())
            .collect();
        crate::native::session::primitives::write_json_atomic(
            &store,
            &serde_json::json!({ "trustedWorkspaces": keys }),
        )
        .unwrap();
    };
    let start = Instant::now();
    let wait = Duration::from_secs(30);
    let refused = |expected: &str, availability: Availability, reason_code: &str| {
        let mut clock = FakeClock::new(start);
        let error = wait_for_workspace_trust_evidence(
            &directory,
            start + wait,
            &mut clock,
            || Ok(()),
            &mut || workspace_trust_missing(&workspace, &env, &directory),
        )
        .unwrap_err()
        .to_string();
        assert_eq!(clock.slept, wait, "the wait ends only at the deadline");
        assert_eq!(
            error,
            format!(
                "Agy workspace trust was not verified before the deadline, so the prompt was not pasted: {expected}. {TRUST_RECOVERY}"
            )
        );
        let check = workspace_trust_check(&workspace, &env, &directory);
        assert_eq!(check.availability, availability);
        assert_eq!(check.reason_code, reason_code);
        let next_action = serde_json::to_value(&check).unwrap()["next_action"].to_string();
        assert!(next_action.contains(TRUST_RECOVERY), "{next_action}");
    };
    let untrusted = || {
        refused(
            TRUST_STORE_MISSING,
            Availability::Unavailable,
            "agy_workspace_untrusted",
        )
    };
    let unverified = || {
        refused(
            TRUST_SESSION_UNVERIFIED,
            Availability::Unknown,
            "agy_session_trust_unverified",
        )
    };
    let passes = |what: &str| {
        let mut clock = FakeClock::new(start);
        wait_for_workspace_trust_evidence(
            &directory,
            start + wait,
            &mut clock,
            || Ok(()),
            &mut || workspace_trust_missing(&workspace, &env, &directory),
        )
        .unwrap();
        assert_eq!(clock.slept, Duration::ZERO, "{what}");
        let check = workspace_trust_check(&workspace, &env, &directory);
        assert_eq!(check.availability, Availability::Available, "{what}");
        assert_eq!(check.reason_code, "agy_workspace_trusted", "{what}");
    };

    // The workspace is not in the store: issue #48. Neither no store nor a
    // parent entry is an approval, whatever the log says.
    fs::write(&log_path, REAL_FAILURE_STARTUP).unwrap();
    untrusted();
    trust_store(&[&root]);
    untrusted();
    fs::write(&log_path, REAL_SUCCESS_STARTUP).unwrap();
    untrusted();

    // The store lists the workspace because another session approved it, and
    // this session's log shows no load: its own dialog may still be open. The
    // same holds for a log that is gone or was cut before the load line, in a
    // session that has no dialog, so the report claims neither state.
    trust_store(&[&root, &workspace]);
    fs::write(&log_path, REAL_FAILURE_STARTUP).unwrap();
    unverified();
    fs::remove_file(&log_path).unwrap();
    unverified();
    let cut = REAL_SUCCESS_STARTUP
        .find("I0924 16:42:24.081497")
        .expect("the load line of session-udT6uY");
    fs::write(&log_path, &REAL_SUCCESS_STARTUP[..cut]).unwrap();
    assert!(REAL_SUCCESS_STARTUP[..cut].contains(STARTUP_COMPLETED_MARKER));
    unverified();

    // Approved in this session, or trusted before it started.
    fs::write(&log_path, settled_startup_log()).unwrap();
    passes("the dialog was approved in this session");
    fs::write(&log_path, REAL_SUCCESS_STARTUP).unwrap();
    passes("the workspace was trusted before launch");

    // An approval during the wait releases the paste at the next poll.
    let mut answers = [
        Ok(Some(TRUST_STORE_MISSING)),
        Err(anyhow::anyhow!("store busy")),
        Ok(Some(TRUST_SESSION_UNVERIFIED)),
        Ok(None),
    ]
    .into_iter();
    let mut clock = FakeClock::new(start);
    wait_for_workspace_trust_evidence(&directory, start + wait, &mut clock, || Ok(()), &mut || {
        answers.next().unwrap()
    })
    .unwrap();
    assert_eq!(clock.slept, STARTUP_POLL_INTERVAL * 3);

    // A later poll's reason replaces an earlier one: the deadline reports the
    // missing evidence of its own poll, not the error of the poll before it.
    let mut answers = [
        Err(anyhow::anyhow!("store busy")),
        Ok(Some(TRUST_STORE_MISSING)),
    ]
    .into_iter();
    let mut clock = FakeClock::new(start);
    let error = wait_for_workspace_trust_evidence(
        &directory,
        start + STARTUP_POLL_INTERVAL,
        &mut clock,
        || Ok(()),
        &mut || answers.next().unwrap(),
    )
    .unwrap_err()
    .to_string();
    assert_eq!(
        error,
        format!(
            "Agy workspace trust was not verified before the deadline, so the prompt was not pasted: {TRUST_STORE_MISSING}. {TRUST_RECOVERY}"
        )
    );
    assert_eq!(clock.slept, STARTUP_POLL_INTERVAL);

    // An unreadable store is not an approval, and the report says why.
    fs::write(&store, b"{\"trustedWorkspaces\":true}").unwrap();
    let mut clock = FakeClock::new(start);
    let error = wait_for_workspace_trust_evidence(
        &directory,
        start + wait,
        &mut clock,
        || Ok(()),
        &mut || workspace_trust_missing(&workspace, &env, &directory),
    )
    .unwrap_err()
    .to_string();
    let read_error = format!(
        "{:#}",
        workspace_trust_missing(&workspace, &env, &directory).unwrap_err()
    );
    assert!(read_error.contains("trustedWorkspaces"), "{read_error}");
    assert_eq!(
        error,
        format!(
            "Agy workspace trust was not verified before the deadline, so the prompt was not pasted: Agy's trust evidence could not be read ({read_error}). {TRUST_RECOVERY}"
        )
    );
    assert_eq!(clock.slept, wait);
    assert_eq!(
        workspace_trust_check(&workspace, &env, &directory).availability,
        Availability::Unknown
    );
}

// A launching session in `root` (its state root and its user home) whose workspace Codex
// trusts exactly, with its consent recorded as `ask` records it.
fn consented_session(root: &Path) -> (std::path::PathBuf, std::path::PathBuf) {
    use crate::native::session::primitives::{write_json_atomic, write_private};
    use crate::native::session::schema::{SESSION_SCHEMA, SessionManifest};
    let workspace = root.join("workspace");
    fs::create_dir(&workspace).unwrap();
    let key = super::super::super::super::consent::native_key(&workspace).unwrap();
    let key = if cfg!(windows) {
        key.to_lowercase()
    } else {
        key
    };
    fs::create_dir_all(root.join(".codex")).unwrap();
    write_private(
        &root.join(".codex/config.toml"),
        format!(
            "[projects.{}]\ntrust_level = \"trusted\"\n",
            serde_json::to_string(&key).unwrap()
        )
        .as_bytes(),
    )
    .unwrap();
    let directory = session_with_status(root, "session-trust2", "running");
    write_json_atomic(
        &directory.join("manifest.json"),
        &SessionManifest {
            schema: SESSION_SCHEMA,
            id: "session-trust2".to_owned(),
            provider: "agy".to_owned(),
            provider_path: "agy".into(),
            provider_version: "1.5.17".to_owned(),
            workspace: workspace.clone(),
            title: "Agy trust".to_owned(),
            model: None,
            effort: None,
            yolo: false,
            created_unix_ms: 1,
        },
    )
    .unwrap();
    crate::native::consent::prepare_at_home(&directory, &workspace, root).unwrap();
    (workspace, directory)
}

// A session whose launch configured Agy's session-only setting needs no entry in Agy's store,
// and it still needs its own log line: the setting is TAB's configuration, the line is Agy's
// evidence that this process took it. The marker grants nothing by itself: consent's authority
// decides at every paste, and only this session's own record of the Agy
// setting counts.
#[test]
fn the_session_only_setting_stands_for_the_store_entry_but_not_for_the_log_line() {
    use super::super::super::super::consent;
    use super::super::super::super::diagnostics::Availability;
    use super::super::APPLIED_MARKER;
    use crate::native::session::primitives::write_json_atomic;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let (workspace, directory) = consented_session(&root);
    let log_path = directory.join(AGY_LOG_FILE);
    let env = consent::Environment::at_home(&root);
    let consent_record = directory.join("workspace-consent.json");
    let start = Instant::now();
    let wait = Duration::from_secs(30);
    let gate = || {
        let mut clock = FakeClock::new(start);
        let outcome = wait_for_workspace_trust_evidence(
            &directory,
            start + wait,
            &mut clock,
            || Ok(()),
            &mut || workspace_trust_missing(&workspace, &env, &directory),
        )
        .map_err(|error| error.to_string());
        (outcome, workspace_trust_check(&workspace, &env, &directory))
    };
    let refused = |reason: &str| {
        Err(format!(
            "Agy workspace trust was not verified before the deadline, so the prompt was not pasted: {reason}. {TRUST_RECOVERY}"
        ))
    };
    let evidence_keys = |check: &crate::native::diagnostics::Check| {
        let row = serde_json::to_value(check).unwrap();
        let mut keys: Vec<_> = row["evidence"]
            .as_object()
            .unwrap()
            .keys()
            .cloned()
            .collect();
        keys.sort();
        keys
    };

    // No marker: the store rule as before, here an absent entry.
    fs::write(&log_path, REAL_SUCCESS_STARTUP).unwrap();
    let (outcome, check) = gate();
    assert_eq!(outcome, refused(TRUST_STORE_MISSING));
    assert_eq!(evidence_keys(&check), ["log", "store", "workspace"]);

    // The setting with current consent and this process's load line opens the gate, with no
    // Agy store at all. The row names the settings file the launch wrote.
    let settings = directory.join("agy-session-trust-fixture.json");
    crate::native::session::primitives::write_private(&settings, b"{}").unwrap();
    consent::applied(&directory, APPLIED_MARKER).unwrap();
    let (outcome, check) = gate();
    assert_eq!(outcome, Ok(()));
    assert_eq!(check.availability, Availability::Available);
    assert_eq!(check.reason_code, "agy_workspace_trusted");
    let row = serde_json::to_value(&check).unwrap();
    assert!(
        row["detail"]
            .as_str()
            .unwrap()
            .contains("launch configured Agy's session-only setting"),
        "{row}"
    );
    assert_eq!(
        row["evidence"]["session_settings"],
        serde_json::json!({"complete": true, "files": [settings]})
    );
    // Agy's own store must still be readable: the authority asks the target whether it
    // declines the workspace. A read failure withholds the paste and is reported as unreadable
    // evidence, never as an absent entry.
    fs::create_dir_all(root.join(".gemini/antigravity-cli")).unwrap();
    let store = root.join(".gemini/antigravity-cli/settings.json");
    // Created as Agy's own store is, private to the user, so that the reader refuses its
    // contents rather than its access list (Windows CI, 2026-11-26).
    crate::native::session::primitives::write_private(&store, b"{\"trustedWorkspaces\":true}")
        .unwrap();
    let (outcome, check) = gate();
    let outcome = outcome.unwrap_err();
    assert!(
        outcome.contains("Agy's trust evidence could not be read")
            && outcome.contains("trustedWorkspaces"),
        "{outcome}"
    );
    assert_eq!(check.reason_code, "agy_trust_evidence_unreadable");
    fs::remove_file(&store).unwrap();
    write_json_atomic(&store, &serde_json::json!({"trustedWorkspaces": []})).unwrap();
    assert_eq!(gate().0, Ok(()));

    // Without the load line Agy may not have taken the setting: no paste.
    fs::write(&log_path, REAL_FAILURE_STARTUP).unwrap();
    let (outcome, check) = gate();
    assert_eq!(outcome, refused(TRUST_SETTING_UNVERIFIED));
    assert_eq!(check.availability, Availability::Unknown);
    assert_eq!(check.reason_code, "agy_session_trust_unverified");
    fs::remove_file(&log_path).unwrap();
    assert_eq!(gate().0, refused(TRUST_SETTING_UNVERIFIED));
    fs::write(&log_path, REAL_SUCCESS_STARTUP).unwrap();
    assert_eq!(gate().0, Ok(()));

    // Consent withdrawn after launch: the marker and the load line remain, and nothing is
    // pasted. First the source's own trust, then a revoke.
    let codex = root.join(".codex/config.toml");
    let saved = fs::read(&codex).unwrap();
    fs::remove_file(&codex).unwrap();
    let (outcome, check) = gate();
    assert_eq!(outcome, refused(TRUST_SETTING_WITHOUT_CONSENT));
    assert_eq!(check.availability, Availability::Unavailable);
    assert_eq!(check.reason_code, "agy_workspace_untrusted");
    crate::native::session::primitives::write_private(&codex, &saved).unwrap();
    assert_eq!(gate().0, Ok(()));
    let shared = fs::read_dir(root.join("workspace-consent"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| {
            path.extension()
                .is_some_and(|extension| extension == "json")
        })
        .unwrap();
    let mut record: serde_json::Value =
        serde_json::from_slice(&fs::read(&shared).unwrap()).unwrap();
    record["revoked"] = serde_json::json!(true);
    write_json_atomic(&shared, &record).unwrap();
    assert_eq!(gate().0, refused(TRUST_SETTING_WITHOUT_CONSENT));
    record["revoked"] = serde_json::json!(false);
    write_json_atomic(&shared, &record).unwrap();
    assert_eq!(gate().0, Ok(()));

    // Another adapter's marker and the dialog's own markers are not this setting: the store
    // rule applies, here an absent entry.
    fs::remove_file(&store).unwrap();
    write_json_atomic(&store, &serde_json::json!({"trustedWorkspaces": []})).unwrap();
    let assessment: serde_json::Value =
        serde_json::from_slice(&fs::read(&consent_record).unwrap()).unwrap();
    for marker in [
        serde_json::json!("codex-config-override"),
        serde_json::json!("pi-approve-once"),
        serde_json::json!("provider-workspace-dialog"),
        serde_json::json!("workspace-dialog-response-pending"),
        serde_json::Value::Null,
    ] {
        let mut changed = assessment.clone();
        changed["applied"] = marker.clone();
        write_json_atomic(&consent_record, &changed).unwrap();
        let (outcome, check) = gate();
        assert_eq!(outcome, refused(TRUST_STORE_MISSING), "{marker}");
        assert_eq!(check.reason_code, "agy_workspace_untrusted", "{marker}");
        assert_eq!(
            evidence_keys(&check),
            ["log", "store", "workspace"],
            "{marker}"
        );
    }
    // A present record is decoded as the typed assessment. Valid JSON of
    // another shape (a marker that is not a string, a record that is not an object) is
    // unreadable evidence, never an absent marker; Agy's own store entry still stands alone.
    for record in [
        {
            let mut changed = assessment.clone();
            changed["applied"] = serde_json::json!(true);
            changed
        },
        serde_json::json!([]),
        serde_json::json!({"applied": APPLIED_MARKER}),
    ] {
        write_json_atomic(&consent_record, &record).unwrap();
        let (outcome, check) = gate();
        let outcome = outcome.unwrap_err();
        assert!(
            outcome.contains("workspace consent record could not be read"),
            "{record}: {outcome}"
        );
        assert_eq!(
            check.reason_code, "agy_trust_evidence_unreadable",
            "{record}"
        );
    }
    fs::remove_file(&store).unwrap();
    write_json_atomic(
        &store,
        &serde_json::json!({"trustedWorkspaces": [consent::native_key(&workspace).unwrap()]}),
    )
    .unwrap();
    assert_eq!(gate().0, Ok(()));
    fs::remove_file(&store).unwrap();
    write_json_atomic(&store, &serde_json::json!({"trustedWorkspaces": []})).unwrap();
    // A record that carries the marker but is not a whole assessment cannot be read: the
    // paste waits and reports why, and is never sent.
    write_json_atomic(
        &consent_record,
        &serde_json::json!({"state": "verified", "applied": APPLIED_MARKER}),
    )
    .unwrap();
    let mut clock = FakeClock::new(start);
    let outcome = wait_for_workspace_trust_evidence(
        &directory,
        start + wait,
        &mut clock,
        || Ok(()),
        &mut || workspace_trust_missing(&workspace, &env, &directory),
    )
    .unwrap_err()
    .to_string();
    assert_eq!(clock.slept, wait);
    assert!(
        outcome.contains("Agy's trust evidence could not be read"),
        "{outcome}"
    );
    // A session record that cannot be read at all is unreadable evidence too, not a missing
    // marker, even with Agy's store readable and without the workspace.
    fs::write(&consent_record, b"{").unwrap();
    let (outcome, check) = gate();
    let outcome = outcome.unwrap_err();
    assert!(
        outcome.contains("workspace consent record could not be read"),
        "{outcome}"
    );
    assert_eq!(check.reason_code, "agy_trust_evidence_unreadable");
    assert!(
        serde_json::to_value(&check).unwrap()["next_action"]
            .as_str()
            .unwrap()
            .contains("Repair or restore"),
    );
}

#[test]
fn a_replaced_session_setting_withholds_the_agy_paste_even_with_current_consent() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let (workspace, directory) = consented_session(&root);
    let env = consent::Environment::at_home(&root);
    consent::applied(&directory, super::super::APPLIED_MARKER).unwrap();

    let route = told_to_trust_with(&workspace, &env, || {
        let checked = consent::check_recorded_launch_option_with(
            &directory,
            FirstPartyCli::Agy,
            LaunchOptionRead::Assessment,
            || {
                consent::applied(&directory, "pi-approve-once")?;
                let found = consent::authority(&directory, FirstPartyCli::Agy, &env)?;
                assert!(found.verdict.is_ok());
                Ok(found)
            },
        )?;
        assert_eq!(checked, LaunchOptionCheck::Changed);
        Ok(checked)
    })
    .unwrap();
    assert_eq!(route, Err(TRUST_SETTING_WITHOUT_CONSENT));
}

// The doctor row of a session whose launch configured the setting lists
// every settings file the session holds, regular files only: one per granted plan, and the
// single `agy-session-trust.json` that this change's earlier build wrote. A listing that cannot
// be completed says so; it is never shown as an observed empty list.
#[test]
fn the_doctor_row_lists_the_sessions_settings_files_or_says_the_listing_failed() {
    use super::super::super::super::consent;
    use super::super::APPLIED_MARKER;
    use crate::native::session::primitives::write_private;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let (workspace, directory) = consented_session(&root);
    let env = consent::Environment::at_home(&root);
    consent::applied(&directory, APPLIED_MARKER).unwrap();
    let row = || {
        serde_json::to_value(workspace_trust_check(&workspace, &env, &directory)).unwrap()
            ["evidence"]["session_settings"]
            .clone()
    };
    let former = directory.join("agy-session-trust.json");
    let plan = directory.join("agy-session-trust-abc.json");
    write_private(&former, b"{}").unwrap();
    write_private(&plan, b"{}").unwrap();
    fs::create_dir(directory.join("agy-session-trust-dir.json")).unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(&plan, directory.join("agy-session-trust-link.json")).unwrap();
    assert_eq!(
        row(),
        serde_json::json!({"complete": true, "files": [plan, former]})
    );
    fs::remove_file(&former).unwrap();
    fs::remove_file(&plan).unwrap();
    assert_eq!(row(), serde_json::json!({"complete": true, "files": []}));

    // The directory's entries cannot be listed, while each file can still be opened by name.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&directory, fs::Permissions::from_mode(0o300)).unwrap();
        let listed = fs::read_dir(&directory).is_ok();
        let observed = row();
        fs::set_permissions(&directory, fs::Permissions::from_mode(0o700)).unwrap();
        // A user that may read anything (root) lists the directory anyway.
        if !listed {
            assert_eq!(observed["complete"], false, "{observed}");
            assert!(observed["error"].is_string(), "{observed}");
            assert!(observed.get("files").is_none(), "{observed}");
        }
    }
}

// Agy's settings file is evidence the doctor row names; under a home whose path is not Unicode
// text the row carries a null `store` instead of a panic.
#[test]
fn the_doctor_row_carries_no_store_path_under_a_non_unicode_home() {
    use super::super::super::super::consent;
    #[cfg(unix)]
    let home = {
        use std::os::unix::ffi::OsStringExt;
        std::ffi::OsString::from_vec(b"/home/agy-\xff".to_vec())
    };
    #[cfg(windows)]
    let home = {
        use std::os::windows::ffi::OsStringExt;
        std::ffi::OsString::from_wide(&[0xD800])
    };
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let (workspace, directory) = consented_session(&root);
    let env = consent::Environment::at_home(Path::new(&home));
    let row = serde_json::to_value(workspace_trust_check(&workspace, &env, &directory)).unwrap();
    assert_eq!(row["evidence"]["store"], serde_json::Value::Null, "{row}");
    assert_eq!(row["evidence"]["workspace"], serde_json::json!(workspace));
}

// A session directory whose path is not Unicode text (its state root was moved there) lists its
// settings files, current and former name alike, with null paths instead of a panic.
#[cfg(any(target_os = "linux", windows))]
#[test]
fn the_doctor_row_lists_settings_files_whose_paths_are_not_unicode_text() {
    use super::super::super::super::consent;
    use super::super::APPLIED_MARKER;
    use crate::native::session::primitives::write_private;
    #[cfg(unix)]
    let name = {
        use std::os::unix::ffi::OsStringExt;
        std::ffi::OsString::from_vec(b"moved-\xff".to_vec())
    };
    #[cfg(windows)]
    let name = {
        use std::os::windows::ffi::OsStringExt;
        std::ffi::OsString::from_wide(&[0x6d, 0xD800])
    };
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let (workspace, session) = consented_session(&root);
    let env = consent::Environment::at_home(&root);
    consent::applied(&session, APPLIED_MARKER).unwrap();
    write_private(&session.join("agy-session-trust.json"), b"{}").unwrap();
    write_private(&session.join("agy-session-trust-abc.json"), b"{}").unwrap();
    let directory = root.join(name);
    fs::rename(&session, &directory).unwrap();
    let row = serde_json::to_value(workspace_trust_check(&workspace, &env, &directory)).unwrap();
    assert_eq!(
        row["evidence"]["session_settings"],
        serde_json::json!({"complete": true, "files": [null, null]}),
        "{row}"
    );
}
