use std::fs::{File, OpenOptions};
use std::path::Path;
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};

#[cfg(test)]
use super::close_io_test;
use super::durable::set_private_file_permissions;
use crate::native::session::close;
use crate::native::session::names::{STATUS_LOCK_FILE, TURN_CLAIM_LOCK_FILE};

/// A lifecycle or status lock that another holder kept past what the scope in force
/// ([`waiting_until`], [`trying_lifecycle_once`]) allows.
pub(in crate::native) struct Contended(&'static str);

impl std::fmt::Display for Contended {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "another process holds the session's {} lock",
            self.0
        )
    }
}

impl std::fmt::Debug for Contended {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Debug::fmt(&self.to_string(), formatter)
    }
}

impl std::error::Error for Contended {}

/// Whether `error` is a [`Contended`] lock.
pub(in crate::native) fn contended(error: &anyhow::Error) -> bool {
    // As `failure_kind` marks: a context at any depth, or a leaf below a foreign source.
    error.downcast_ref::<Contended>().is_some()
        || error.chain().any(|cause| cause.is::<Contended>())
}

const LIFECYCLE: &str = "turn claim lifecycle";

/// How long a lock this thread takes may wait for another holder; blocking when none is set.
#[derive(Clone, Copy)]
enum Wait {
    /// Lifecycle and status locks, outside a close budget: until the deadline, after one try.
    Until(Instant),
    /// Lifecycle locks, a close budget included: one try. Status locks keep their default.
    LifecycleOnce,
}

thread_local! {
    static WAIT: std::cell::Cell<Option<Wait>> = const { std::cell::Cell::new(None) };
}

fn with_wait<T>(wait: Wait, run: impl FnOnce() -> T) -> T {
    struct Restore(Option<Wait>);
    impl Drop for Restore {
        fn drop(&mut self) {
            WAIT.with(|slot| slot.set(self.0));
        }
    }
    let _restore = Restore(WAIT.with(|slot| slot.replace(Some(wait))));
    run()
}

/// Runs `run` with each lifecycle and status lock that this thread takes outside a close
/// budget waited for only until `deadline`: a lock still held then is [`Contended`]. Each
/// lock is tried once even after the deadline. Only an attached result wait uses it.
pub(in crate::native) fn waiting_until<T>(deadline: Instant, run: impl FnOnce() -> T) -> T {
    with_wait(Wait::Until(deadline), run)
}

/// Runs `run` with each lifecycle lock this thread takes tried once, inside a close budget
/// too: a lock another holder has is [`Contended`] at once, before the step it guards. Only
/// the `sessions` listing uses it; it leaves a busy session to its holder.
pub(in crate::native) fn trying_lifecycle_once<T>(run: impl FnOnce() -> T) -> T {
    with_wait(Wait::LifecycleOnce, run)
}

fn lock_for_close_or_block(file: &File, name: &'static str) -> Result<()> {
    #[cfg(test)]
    close_io_test::at(close_io_test::Point::BeforeLock(name));
    let wait = WAIT.with(std::cell::Cell::get);
    if matches!(wait, Some(Wait::LifecycleOnce)) && name == LIFECYCLE {
        return match file.try_lock() {
            Ok(()) => Ok(()),
            Err(std::fs::TryLockError::WouldBlock) => Err(Contended(name).into()),
            Err(std::fs::TryLockError::Error(error)) => {
                Err(error).with_context(|| format!("failed to lock native {name}"))
            }
        };
    }
    let Some(deadline) = close::budget::deadline() else {
        if let Some(Wait::Until(deadline)) = wait {
            return lock_until(file, name, deadline);
        }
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

fn lock_until(file: &File, name: &'static str, deadline: Instant) -> Result<()> {
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(()),
            Err(std::fs::TryLockError::WouldBlock) => {
                #[cfg(test)]
                close_io_test::at(close_io_test::Point::WouldBlock(name));
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    return Err(Contended(name).into());
                }
                let step = remaining.min(Duration::from_millis(5));
                #[cfg(test)]
                close_io_test::at(close_io_test::Point::LockRetryIn(step));
                thread::sleep(step);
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
    lock_for_close_or_block(&file, LIFECYCLE)?;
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
