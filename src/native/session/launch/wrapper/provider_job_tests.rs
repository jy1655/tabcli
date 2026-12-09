//! The wrapper holds its provider in a job (`ProviderJob`) and closes it once the provider
//! has ended. The teardown of a live wrapper is tested with the Herdr close
//! (`terminal/herdr/tests/owner_gone/windows_live.rs`).
use crate::native::session::launch;
use crate::native::session::primitives::{unix_ms, write_json_atomic, write_private};
use crate::native::session::schema::{SESSION_SCHEMA, SessionManifest};
use crate::native::session::{SessionState, Store, turn, update_status};
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::time::{Duration, Instant};
use windows_sys::Win32::{
    Foundation::WAIT_OBJECT_0,
    Storage::FileSystem::SYNCHRONIZE,
    System::Threading::{
        OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_TERMINATE, TerminateProcess,
        WaitForSingleObject,
    },
};

// A fake Claude that starts a program in the background, reports its PID, and exits once the
// test has opened that program: it leaves the program running.
const PROVIDER: &str = r#"$directory = $env:AGENT_BRIDGE_NATIVE_SESSION_DIR
$info = [System.Diagnostics.ProcessStartInfo]::new($env:ComSpec, '/d /c ping -n 60 127.0.0.1 >nul')
$info.UseShellExecute = $false
$background = [System.Diagnostics.Process]::Start($info)
[System.IO.File]::WriteAllText((Join-Path $directory 'background-pid.txt'), [string]$background.Id)
while (-not (Test-Path -LiteralPath (Join-Path $directory 'release'))) { Start-Sleep -Milliseconds 20 }
exit 0
"#;

#[test]
fn what_the_provider_leaves_running_ends_when_the_provider_has_ended() {
    let root = tempfile::tempdir().unwrap();
    let provider = root.path().join("claude.ps1");
    write_private(&provider, PROVIDER.as_bytes()).unwrap();
    let id = "session-providerjob";
    let directory = root.path().join(id);
    std::fs::create_dir_all(directory.join("events")).unwrap();
    let workspace = root.path().join("workspace");
    std::fs::create_dir(&workspace).unwrap();
    write_json_atomic(
        &directory.join("manifest.json"),
        &SessionManifest {
            schema: SESSION_SCHEMA,
            id: id.to_owned(),
            provider: "claude".to_owned(),
            provider_path: provider,
            provider_version: "2.1.302 (Claude Code)".to_owned(),
            workspace,
            title: "provider job".to_owned(),
            model: None,
            effort: None,
            yolo: false,
            created_unix_ms: unix_ms(),
        },
    )
    .unwrap();
    write_private(&directory.join("initial-prompt.txt"), b"prompt").unwrap();
    update_status(&directory, SessionState::Launching, None, None).unwrap();
    turn::claim(&Store::open_unchecked(&directory), &[])
        .unwrap()
        .retain();

    let session = directory.clone();
    let wrapper = std::thread::spawn(move || {
        let result =
            super::provision_with(&session, |_, _, _| Ok("2.1.302 (Claude Code)".to_owned()));
        launch::finalize(&Store::open_unchecked(&session), &result).unwrap();
        result
    });
    let deadline = Instant::now() + Duration::from_secs(60);
    let pid = loop {
        if let Some(pid) = std::fs::read_to_string(directory.join("background-pid.txt"))
            .ok()
            .and_then(|text| text.trim().parse::<u32>().ok())
        {
            break pid;
        }
        assert!(
            Instant::now() < deadline && !wrapper.is_finished(),
            "the provider reported no background program"
        );
        std::thread::sleep(Duration::from_millis(20));
    };
    // Opened while the provider waits, so the PID is still the background program's.
    let background = unsafe {
        OpenProcess(
            SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_TERMINATE,
            0,
            pid,
        )
    };
    assert!(!background.is_null(), "{}", std::io::Error::last_os_error());
    let background = unsafe { OwnedHandle::from_raw_handle(background) };
    std::fs::write(directory.join("release"), b"").unwrap();
    wrapper.join().unwrap().unwrap();

    let ended = unsafe { WaitForSingleObject(background.as_raw_handle(), 5_000) } == WAIT_OBJECT_0;
    if !ended {
        unsafe { TerminateProcess(background.as_raw_handle(), 1) };
    }
    assert!(ended, "the background program outlived its provider");
}

// A provider that `hold` cannot start does not outlive the call: the job it was put in ends
// it. Here the resume fails because the process was not created suspended.
#[test]
fn a_provider_that_could_not_be_started_in_its_job_is_ended() {
    let mut provider = std::process::Command::new("ping.exe")
        .args(["-n", "60", "127.0.0.1"])
        .stdout(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let error = crate::native::provider_process::ProviderJob::hold(&provider)
        .err()
        .expect("a provider that was not created suspended cannot be started in its job");
    assert!(
        format!("{error:#}").contains("unexpected suspension count 0"),
        "{error:#}"
    );
    let ended = unsafe { WaitForSingleObject(provider.as_raw_handle(), 5_000) } == WAIT_OBJECT_0;
    if !ended {
        let _ = provider.kill();
    }
    provider.wait().unwrap();
    assert!(ended, "the provider outlived the failed hold");
}
