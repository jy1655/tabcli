use std::fs::{File, OpenOptions};
use std::path::Path;
use std::thread;
use std::time::Duration;

use anyhow::{Context, Result};

#[cfg(test)]
use super::close_io_test;
use super::durable::set_private_file_permissions;
use crate::native::session::close;
use crate::native::session::names::{STATUS_LOCK_FILE, TURN_CLAIM_LOCK_FILE};

fn lock_for_close_or_block(file: &File, name: &'static str) -> Result<()> {
    #[cfg(test)]
    close_io_test::at(close_io_test::Point::BeforeLock(name));
    let Some(deadline) = close::budget::deadline() else {
        #[cfg(test)]
        close_io_test::at(close_io_test::Point::BlockingLock);
        return file
            .lock()
            .with_context(|| format!("failed to lock native {name}"));
    };
    let mut contended = false;
    loop {
        let remaining = crate::native::session::close::budget::close_remaining(deadline).map_err(|error| {
            if contended {
                error.context(format!(
                    "another close or turn holds the session's {name} lock; nothing was changed while waiting for this lock; earlier close work is not rolled back"
                ))
            } else {
                error
            }
        })?;
        match file.try_lock() {
            Ok(()) => return Ok(()),
            Err(std::fs::TryLockError::WouldBlock) => {
                contended = true;
                #[cfg(test)]
                close_io_test::at(close_io_test::Point::WouldBlock(name));
                thread::sleep(remaining.min(Duration::from_millis(5)));
            }
            Err(std::fs::TryLockError::Error(error)) => {
                return Err(error).with_context(|| format!("failed to lock native {name}"));
            }
        }
    }
}

pub(in crate::native) struct StatusLock {
    _file: File,
}

pub(in crate::native) fn lock_status(directory: &Path) -> Result<StatusLock> {
    let path = directory.join(STATUS_LOCK_FILE);
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&path)
        .with_context(|| format!("failed to open {}", path.display()))?;
    set_private_file_permissions(&file)?;
    lock_for_close_or_block(&file, "status")?;
    Ok(StatusLock { _file: file })
}

pub(in crate::native) struct TurnClaimLock {
    _file: File,
}

#[cfg(test)]
type ReleaseHook = Box<dyn FnOnce()>;

#[cfg(test)]
thread_local! {
    static AFTER_TURN_CLAIM_RELEASE: std::cell::RefCell<Option<ReleaseHook>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
pub(in crate::native) fn with_turn_claim_release_hook<T>(
    hook: impl FnOnce() + 'static,
    run: impl FnOnce() -> T,
) -> T {
    struct Reset(Option<ReleaseHook>);
    impl Drop for Reset {
        fn drop(&mut self) {
            AFTER_TURN_CLAIM_RELEASE.with(|slot| *slot.borrow_mut() = self.0.take());
        }
    }
    let _reset = Reset(AFTER_TURN_CLAIM_RELEASE.with(|slot| slot.replace(Some(Box::new(hook)))));
    run()
}

#[cfg(test)]
impl Drop for TurnClaimLock {
    fn drop(&mut self) {
        let hook = AFTER_TURN_CLAIM_RELEASE.with(|slot| slot.borrow_mut().take());
        if let Some(hook) = hook {
            self._file.unlock().expect("release the lifecycle lock");
            hook();
        }
    }
}

impl TurnClaimLock {
    pub(in crate::native) fn for_reopen(directory: &Path) -> Result<Self> {
        use crate::native::preparation_budget;
        if preparation_budget::deadline().is_none() {
            return lock_turn_claim(&directory.join(TURN_CLAIM_LOCK_FILE));
        }
        const STEP: &str = "claiming the reopen source lock";
        preparation_budget::before(STEP)?;
        let mut options = OpenOptions::new();
        options.read(true).write(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let path = directory.join(TURN_CLAIM_LOCK_FILE);
        let file = preparation_budget::open_lock(
            &path,
            &mut options,
            "the reopen source lock file was created",
        )
        .with_context(|| format!("failed to open {}", path.display()))?;
        preparation_budget::lock(&file, STEP).map_err(|error| {
            if error.is::<crate::native::failure_kind::TimedOut>() {
                error
            } else {
                error.context("failed to lock native turn claim lifecycle")
            }
        })?;
        preparation_budget::before(STEP)?;
        preparation_budget::set_permissions(
            &path,
            "reopen source lock permissions were set",
            || set_private_file_permissions(&file),
        )?;
        Ok(Self { _file: file })
    }
}

thread_local! {
    static WITHOUT_LIFECYCLE_WAIT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// A lifecycle lock that [`without_lifecycle_wait`] found held by another holder.
#[derive(Debug)]
pub(in crate::native) struct LifecycleBusy;

impl std::fmt::Display for LifecycleBusy {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("another process holds the session's turn claim lifecycle lock")
    }
}

impl std::error::Error for LifecycleBusy {}

/// Runs `run` with each lifecycle lock this thread takes tried once: a lock another holder
/// has fails at once, before the step it guards, instead of waiting for it. Only the
/// `sessions` listing uses it; it leaves a busy session to its holder.
pub(in crate::native) fn without_lifecycle_wait<T>(run: impl FnOnce() -> T) -> T {
    struct Reset(bool);
    impl Drop for Reset {
        fn drop(&mut self) {
            WITHOUT_LIFECYCLE_WAIT.with(|slot| slot.set(self.0));
        }
    }
    let _reset = Reset(WITHOUT_LIFECYCLE_WAIT.with(|slot| slot.replace(true)));
    run()
}

pub(in crate::native) fn lock_turn_claim(path: &Path) -> Result<TurnClaimLock> {
    let lock_path = path.with_file_name(TURN_CLAIM_LOCK_FILE);
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)
        .with_context(|| format!("failed to open {}", lock_path.display()))?;
    set_private_file_permissions(&file)?;
    if WITHOUT_LIFECYCLE_WAIT.with(std::cell::Cell::get) {
        #[cfg(test)]
        close_io_test::at(close_io_test::Point::BeforeLock("turn claim lifecycle"));
        match file.try_lock() {
            Ok(()) => return Ok(TurnClaimLock { _file: file }),
            Err(std::fs::TryLockError::WouldBlock) => return Err(LifecycleBusy.into()),
            Err(std::fs::TryLockError::Error(error)) => {
                return Err(error).context("failed to lock native turn claim lifecycle");
            }
        }
    }
    lock_for_close_or_block(&file, "turn claim lifecycle")?;
    Ok(TurnClaimLock { _file: file })
}
pub(in crate::native) fn try_lock(directory: &Path) -> Result<Option<TurnClaimLock>> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(directory.join(TURN_CLAIM_LOCK_FILE))?;
    set_private_file_permissions(&file)?;
    match file.try_lock() {
        Ok(()) => Ok(Some(TurnClaimLock { _file: file })),
        Err(std::fs::TryLockError::WouldBlock) => Ok(None),
        Err(std::fs::TryLockError::Error(error)) => Err(error.into()),
    }
}
