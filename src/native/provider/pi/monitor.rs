use super::hook::record_correlated_failure;
use super::turn::read_pending_turn;
use super::usage::reported_usage;
use crate::native::session::{Reader, Store, turn};
use agent_bridge::FirstPartyCli;
use anyhow::{Context, Result};
use std::{
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::Duration,
};

pub(super) const HOOK_FAILURE_FILE: &str = "pi-hook-failure.json";

pub(in crate::native::provider) struct PiFailureMonitor {
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<Result<()>>>,
}

impl PiFailureMonitor {
    pub(in crate::native::provider) fn start(directory: &Path) -> Result<Self> {
        let directory = directory.to_owned();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_for_thread = Arc::clone(&stop);
        let error_directory = directory.clone();
        let handle = thread::Builder::new()
            .name("agent-bridge-pi-failure-monitor".to_owned())
            .spawn(move || {
                let result = monitor_hook_failures(&directory, &stop_for_thread);
                if let Err(error) = &result {
                    let _ = turn::Report::monitor_failure(
                        &Store::open_unchecked(&error_directory),
                        FirstPartyCli::Pi,
                        &format!("Pi result recovery monitor failed: {error:#}"),
                    );
                }
                result
            })
            .context("failed to start Pi result recovery monitor")?;
        Ok(Self {
            stop,
            handle: Some(handle),
        })
    }

    pub(in crate::native::provider) fn stop(mut self) -> Result<()> {
        self.stop.store(true, Ordering::Release);
        self.handle
            .take()
            .context("Pi result recovery monitor handle was already consumed")?
            .join()
            .map_err(|_| anyhow::anyhow!("Pi result recovery monitor panicked"))??;
        Ok(())
    }
}

impl Drop for PiFailureMonitor {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn monitor_hook_failures(directory: &Path, stop: &AtomicBool) -> Result<()> {
    loop {
        consume_hook_failure(directory)?;
        if stop.load(Ordering::Acquire) {
            return Ok(());
        }
        thread::sleep(Duration::from_millis(100));
    }
}

#[cfg(test)]
pub(super) fn consume_hook_failure_for_test(directory: &Path) -> Result<bool> {
    consume_hook_failure(directory)
}

fn consume_hook_failure(directory: &Path) -> Result<bool> {
    let Some(text) = Reader::open_unchecked(directory)
        .private(HOOK_FAILURE_FILE)
        .text()?
    else {
        return Ok(false);
    };
    let signal = super::turn::decode_failure_signal(&text)?;
    let error = signal.error.trim();
    Store::open_unchecked(directory)
        .private(HOOK_FAILURE_FILE)
        .remove()
        .context("failed to consume Pi hook failure recovery signal")?;
    // A release retires the pending turn under the lifecycle lock. Read it under that lock:
    // a record that disappears during an unlocked read is a read error, and an error here
    // is reported as a failure of the whole session.
    let pending = {
        let _lock = Store::open_unchecked(directory).lock()?;
        read_pending_turn(directory)?
    };
    let Some(pending) = pending else {
        return Ok(true);
    };
    if signal.claim_token.as_deref() != Some(pending.claim_token.as_str()) {
        return Ok(true);
    }
    let mut reported = serde_json::Map::new();
    if let Some(usage) = signal.usage {
        reported.insert("usage".to_owned(), usage);
    }
    if let Some(error) = signal.usage_error {
        reported.insert("usage_error".to_owned(), error);
    }
    let usage = reported_usage(&serde_json::Value::Object(reported));
    record_correlated_failure(
        directory,
        error,
        signal.provider_session_id,
        signal.turn_id,
        &pending,
        usage,
    )?;
    Ok(true)
}

#[cfg(test)]
mod tests;
