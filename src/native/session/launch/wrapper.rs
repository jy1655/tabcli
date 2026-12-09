//! The wrapper operation of the launch protocol: the native session command as the bootstrap
//! runs it in the surface. Admission, the fd handoff, the owner record, the version gate,
//! the provider plan, the spawn with its durable identity and the exit settlement.
use super::{RegisteredWrapper, WrapperRefusal};
use crate::native::provider_installation::check_provider_version_until;
#[cfg(windows)]
use crate::native::provider_process::ProviderJob;
use crate::native::reopen::{ReopenGate, read_resumed_from, record_reopen_refusal};
use crate::native::session::primitives::{SESSION_DIR_ENV, unix_ms};
use crate::native::session::schema::ProviderProcessRecord;
use crate::native::session::state::{SessionState, update_status};
use crate::native::session::{self, CoreRecord, Reader, Store};
use crate::native::terminal::ownership::NativeSessionOwner;
use crate::native::{process_env, provider, terminal};
use agent_bridge::FirstPartyCli;
use anyhow::{Context, Result, bail};
#[cfg(unix)]
use std::fs::File;
use std::{io::IsTerminal, path::Path, process::Command, str::FromStr, time::Instant};

pub(in crate::native) const STDERR_ENV: &str = "AGENT_BRIDGE_LAUNCH_STDERR_FD";
pub(in crate::native) const STDOUT_ENV: &str = "AGENT_BRIDGE_LAUNCH_STDOUT_FD";

// Records the spawned provider process before the session leaves its launch state. The
// caller still holds the child handle, so on Windows the pid cannot have been reused
// between the spawn and the identity query. The record names the process TAB spawned:
// for a native executable that is the provider itself; for a `.ps1` or `.cmd` shim it is
// the shim, which waits on the provider and whose own survival is what the record can
// verify.
pub(in crate::native) fn record_provider_process(
    directory: &Path,
    managed_session_id: &str,
    child: &std::process::Child,
) -> Result<()> {
    let pid = child.id();
    #[cfg(windows)]
    let windows_process_identity = Some(
        terminal::windows_process_identity(pid)
            .with_context(|| format!("failed to record the identity of provider process {pid}"))?,
    );
    #[cfg(not(windows))]
    let windows_process_identity = None;
    Store::open_unchecked(directory)
        .write_provider_process(&ProviderProcessRecord {
            schema: 1,
            managed_session_id: managed_session_id.to_owned(),
            pid,
            windows_process_identity,
            spawned_unix_ms: unix_ms(),
        })
        .context("failed to record the spawned provider process")
}

pub(in crate::native) fn run(id: &str) -> Result<()> {
    let result = run_in_surface(id);
    #[cfg(unix)]
    if result.as_ref().is_err_and(|e| e.is::<WrapperRefusal>())
        && std::env::var(STDERR_ENV).as_deref() == Ok("3")
    {
        // The Unix bootstrap redirects stderr to the launch log and saves the
        // terminal on fd 3. A refused wrapper reports there without adding its error to the log.
        if unsafe { libc::dup2(3, libc::STDERR_FILENO) } < 0 {
            return result.context("failed to restore launch terminal stderr");
        }
    }
    result
}

fn run_in_surface(id: &str) -> Result<()> {
    let directory = Reader::session_directory(id)?;
    let store = Store::open_unchecked(&directory);
    super::log(&store, "wrapper_started");
    run_registered(
        &store,
        || {
            restore_stdout()?;
            if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
                bail!("native-session must run in a visible interactive terminal");
            }
            terminal::ownership::current_surface_owner(&directory, id)
        },
        check_provider_version_until,
    )
}

pub(in crate::native) fn run_registered(
    store: &Store,
    identify: impl FnOnce() -> Result<NativeSessionOwner>,
    check: impl FnOnce(FirstPartyCli, &Path, Option<Instant>) -> Result<String>,
) -> Result<()> {
    let wrapper = super::register_wrapper(store, identify)?;
    let result = provision_for_wrapper(store.directory(), Some(&wrapper), check);
    if result
        .as_ref()
        .is_err_and(|error| error.is::<WrapperRefusal>())
    {
        return result;
    }
    match super::finalize_wrapper(store, &wrapper.owner, &result) {
        Ok(true) => result,
        Ok(false) => result.map_err(|error| WrapperRefusal(error).into()),
        Err(finalization_error) => match result {
            Ok(()) => Err(finalization_error),
            Err(run_error) => Err(anyhow::anyhow!(
                "{run_error:#}; native session finalization also failed: {finalization_error:#}"
            )),
        },
    }
}

#[cfg(test)]
pub(in crate::native) fn provision(directory: &Path) -> Result<()> {
    provision_with(directory, check_provider_version_until)
}

// `provision` with its version gate supplied, so a test can observe the bound the gate gets.
#[cfg(test)]
pub(in crate::native) fn provision_with(
    directory: &Path,
    check: impl FnOnce(FirstPartyCli, &Path, Option<Instant>) -> Result<String>,
) -> Result<()> {
    provision_for_wrapper(directory, None, check)
}

fn provision_for_wrapper(
    directory: &Path,
    wrapper: Option<&RegisteredWrapper>,
    check: impl FnOnce(FirstPartyCli, &Path, Option<Instant>) -> Result<String>,
) -> Result<()> {
    let manifest = Reader::open_unchecked(directory).manifest()?;
    let provider = FirstPartyCli::from_str(&manifest.provider).map_err(anyhow::Error::msg)?;
    // The launch record's deadline, which the launcher waits on, plus a grace bounds the
    // re-check through the preflight's executor. At that bound the executor ends only its
    // direct child: a descendant, such as a runtime under a shim script, can outlive it. A
    // session without a launch record keeps the unbounded check, and so does one whose record
    // cannot be read here. For a registered wrapper the check before plan preparation reads
    // it again under the lifecycle lock. In tests without a wrapper the spawn fence does so.
    let deadline = super::read(&Reader::open_unchecked(directory))
        .ok()
        .flatten()
        .and_then(|record| record.recheck_bound(Instant::now));
    let provider_version = check(provider, &manifest.provider_path, deadline)?;
    let store = Store::open_unchecked(directory);
    if let Some(wrapper) = wrapper {
        let _lock = store.lock()?;
        anyhow::ensure!(
            super::admit_wrapper(&store)? == wrapper.claim_token,
            super::not_pending()
        );
    }
    let owner = wrapper.map(|wrapper| &wrapper.owner);
    let prompt_path = Reader::open_unchecked(directory)
        .record(CoreRecord::InitialPrompt)
        .path()
        .to_owned();
    let prompt = Reader::open_unchecked(directory)
        .initial_prompt()
        .context("failed to read initial prompt")?;
    let executable = std::env::current_exe().context("failed to locate the current executable")?;
    // The adapter produces the complete provider command: the policy flags of the manifest,
    // its own arguments and the prompt's place. A reopened session launches through the
    // adapter's resume plan with the new request's policy; the plan carries no prompt, and
    // the reopened process receives it through the same transport a fresh launch uses.
    let resumed_from = read_resumed_from(directory)?;
    let (arguments, initial_prompt, watcher, environment_removals, trust_grant) =
        match &resumed_from {
            Some(resumed_from) => {
                let provider::ResumePlan {
                    arguments,
                    initial_prompt,
                    watcher,
                    environment_removals,
                } = provider::reopen(provider)?.prepare(provider::ResumeContext {
                    bridge_executable: &executable,
                    directory,
                    workspace: &manifest.workspace,
                    provider_session_id: &resumed_from.provider_session_id,
                    yolo: manifest.yolo,
                    model: manifest.model.as_deref(),
                    effort: manifest.effort.as_deref(),
                })?;
                // A resume plan carries no trust-bearing option.
                (
                    arguments,
                    initial_prompt,
                    watcher,
                    environment_removals,
                    None,
                )
            }
            None => {
                let provider::LaunchPlan {
                    arguments,
                    initial_prompt,
                    watcher,
                    environment_removals,
                    trust_grant,
                } = provider::prepare_launch(
                    provider,
                    provider::LaunchContext {
                        bridge_executable: &executable,
                        directory,
                        workspace: &manifest.workspace,
                        title: &manifest.title,
                        prompt: &prompt,
                        yolo: manifest.yolo,
                        model: manifest.model.as_deref(),
                        effort: manifest.effort.as_deref(),
                        provider_version: &provider_version,
                    },
                )?;
                (
                    arguments,
                    initial_prompt,
                    watcher,
                    environment_removals,
                    trust_grant,
                )
            }
        };

    let mut provider_command = process_env::provider_command(
        &manifest.provider_path,
        directory,
        arguments,
        environment_removals,
    )?;
    // The reopen ownership gate ran read-only before the source was claimed; the provider
    // grants no exclusive hold on the conversation, so it runs again here, after every other
    // preparation and immediately before the process exists. A holder that appeared in
    // between refuses under the same gate; the record carries the gate to the reopen command.
    if let Some(resumed_from) = &resumed_from
        && let Err(error) = provider::reopen(provider)
            .and_then(|support| support.verify_available(&resumed_from.provider_session_id))
    {
        return Err(reopen_refusal(&store, owner, error)?);
    }
    configure_provider_launch(
        &mut provider_command,
        &manifest.workspace,
        directory,
        &manifest.id,
        &executable,
    );
    // Windows has no process group: the provider and every process it starts run in a job
    // that this wrapper holds, so that its end, in any way, ends them (`ProviderJob`).
    #[cfg(windows)]
    ProviderJob::prepare(&mut provider_command);
    #[cfg(windows)]
    let mut provider_job = None;
    // Spawn and its durable identity are fenced against cancellation by the lifecycle
    // lock. Failed identity recording ends the child but stays delivery-uncertain: an
    // argument-delivered prompt could already have been consumed before cleanup.
    let mut active_watcher = None;
    let child = super::spawn_for_wrapper(
        &Store::open_unchecked(directory),
        &mut provider_command,
        trust_grant.as_ref(),
        owner,
        |error| {
            error.context(format!(
                "failed to start {} at {}",
                provider.as_str(),
                manifest.provider_path.display()
            ))
        },
        || {
            active_watcher = Some(watcher.start(directory)?);
            Ok(())
        },
        |child| {
            #[cfg(windows)]
            {
                provider_job = Some(ProviderJob::hold(child)?);
            }
            record_provider_process(directory, &manifest.id, child)?;
            match initial_prompt {
                provider::InitialPromptDisposition::AcceptedAtSpawn => {
                    session::RecordStore::at(&prompt_path)
                        .remove_raw()
                        .context("failed to remove the accepted initial prompt")?;
                    update_status(directory, SessionState::Running, None, None)?;
                }
                provider::InitialPromptDisposition::AwaitingDelivery => {
                    update_status(directory, SessionState::AwaitingInitialInput, None, None)?;
                }
            }
            Ok(())
        },
    );
    let (mut child, watcher) = match child {
        Ok(child) => (
            child,
            active_watcher.expect("watcher started before provider spawn"),
        ),
        Err(error) => {
            if let Some(watcher) = active_watcher {
                let _ = watcher.stop();
            }
            return Err(error);
        }
    };
    let status = child.wait();
    // The provider has ended; closing its job ends what it left running.
    #[cfg(windows)]
    drop(provider_job);
    if let Ok(status) = &status {
        super::log(
            &Store::open_unchecked(directory),
            &format!("provider_exit_code={:?}", status.code()),
        );
    }
    watcher.stop()?;
    let status = status.with_context(|| {
        format!(
            "failed to start {} at {}",
            provider.as_str(),
            manifest.provider_path.display()
        )
    })?;
    if !status.success() {
        bail!("{} exited with {status}", provider.as_str());
    }
    Ok(())
}

pub(super) fn reopen_refusal(
    store: &Store,
    owner: Option<&NativeSessionOwner>,
    error: anyhow::Error,
) -> Result<anyhow::Error> {
    let _lock = store.lock()?;
    if let Some(owner) = owner
        && !super::recorded_owner_matches(store, owner)?
    {
        return Ok(WrapperRefusal(error).into());
    }
    Ok(record_reopen_refusal(
        store.directory(),
        ReopenGate::ProviderUnsupported,
        format!("{error:#}"),
    ))
}

pub(in crate::native) fn configure_provider_launch(
    command: &mut Command,
    workspace: &Path,
    directory: &Path,
    id: &str,
    executable: &Path,
) {
    command
        .current_dir(workspace)
        .env(SESSION_DIR_ENV, directory)
        .env("AGENT_BRIDGE_NATIVE_SESSION_ID", id)
        .env("AGENT_BRIDGE_EXECUTABLE", executable);
    provider_stderr(command);
}

/// The shell redirects only TAB's stderr. The provider keeps the original terminal
/// stderr, so logging does not turn its interactive surface into a pipe or a file.
pub(in crate::native) fn provider_stderr(command: &mut Command) {
    command.env_remove(STDERR_ENV);
    command.env_remove(STDOUT_ENV);
    #[cfg(unix)]
    if std::env::var(STDERR_ENV).as_deref() == Ok("3") {
        use std::os::fd::FromRawFd;
        // SAFETY: dup produces a new owned fd; a failed dup is not adopted.
        let fd = unsafe { libc::fcntl(3, libc::F_DUPFD_CLOEXEC, 4) };
        if fd >= 0 {
            command.stderr(unsafe { File::from_raw_fd(fd) });
        }
    }
}

pub(in crate::native) fn restore_stdout() -> Result<()> {
    #[cfg(unix)]
    if std::env::var(STDOUT_ENV).as_deref() == Ok("4") {
        // SAFETY: the launch shell supplies fd 4 as its original stdout. This runs at
        // entry, before monitors/threads exist; provider stdout must remain the real TTY.
        if unsafe { libc::dup2(4, libc::STDOUT_FILENO) } < 0 {
            return Err(std::io::Error::last_os_error())
                .context("failed to restore launch terminal stdout");
        }
    }
    Ok(())
}

#[cfg(all(test, windows))]
mod provider_job_tests;
