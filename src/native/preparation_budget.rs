//! The request deadline during synchronous start preparation.
use std::{
    cell::RefCell,
    fs, io,
    path::Path,
    time::{Duration, Instant},
};

use super::clock::{Clock, SystemClock};

struct Budget {
    end: Instant,
    clock: Box<dyn Clock>,
    writes: Vec<&'static str>,
}

thread_local! {
    static BUDGET: RefCell<Option<Budget>> = const { RefCell::new(None) };
}

pub(in crate::native) fn deadline() -> Option<Instant> {
    BUDGET.with_borrow(|budget| budget.as_ref().map(|budget| budget.end))
}

pub(in crate::native) fn during<T>(end: Instant, prepare: impl FnOnce() -> T) -> T {
    with_clock(end, SystemClock, prepare)
}

#[cfg(test)]
pub(in crate::native) fn during_with_clock<T>(
    end: Instant,
    clock: impl Clock + 'static,
    prepare: impl FnOnce() -> T,
) -> T {
    with_clock(end, clock, prepare)
}

fn with_clock<T>(end: Instant, clock: impl Clock + 'static, prepare: impl FnOnce() -> T) -> T {
    struct Restore(Option<Budget>);
    impl Drop for Restore {
        fn drop(&mut self) {
            BUDGET.replace(self.0.take());
        }
    }

    let _restore = Restore(BUDGET.replace(Some(Budget {
        end,
        clock: Box::new(clock),
        writes: Vec::new(),
    })));
    prepare()
}

pub(in crate::native) fn wrote(fact: &'static str) {
    BUDGET.with_borrow_mut(|budget| {
        if let Some(budget) = budget
            && !budget.writes.contains(&fact)
        {
            budget.writes.push(fact);
        }
    });
}

/// Record creation only for the caller that won the exclusive create.
pub(in crate::native) fn open_lock(
    path: &Path,
    options: &mut fs::OpenOptions,
    fact: &'static str,
) -> io::Result<fs::File> {
    if deadline().is_none() {
        return options.create(true).open(path);
    }
    match options.create_new(true).open(path) {
        Ok(file) => {
            wrote(fact);
            Ok(file)
        }
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            options.create_new(false).open(path)
        }
        Err(error) => Err(error),
    }
}

/// Permission evidence is diagnostic only. Its absence must never prevent hardening.
/// The root preparer verifies its own metadata and reports an actual repair directly.
pub(in crate::native) fn set_permissions(
    path: &Path,
    fact: &'static str,
    apply: impl FnOnce() -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    let previous = deadline().and_then(|_| permissions(path));
    apply()?;
    if let Some(previous) = previous
        && permissions(path).is_some_and(|after| previous != after)
    {
        wrote(fact);
    }
    Ok(())
}

#[cfg(unix)]
fn permissions(path: &Path) -> Option<u32> {
    use std::os::unix::fs::PermissionsExt;
    Some(path.metadata().ok()?.permissions().mode())
}

// The Windows setters replace a protected DACL. Compare the self-relative descriptors
// for that information alone, including their protection and inheritance flags.
#[cfg(windows)]
fn permissions(path: &Path) -> Option<Vec<u32>> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Security::{DACL_SECURITY_INFORMATION, GetFileSecurityW};
    let name: Vec<_> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    let mut bytes = 0;
    unsafe {
        GetFileSecurityW(
            name.as_ptr(),
            DACL_SECURITY_INFORMATION,
            std::ptr::null_mut(),
            0,
            &mut bytes,
        )
    };
    if bytes == 0 {
        return None;
    }
    let mut descriptor = vec![0u32; (bytes as usize).div_ceil(size_of::<u32>())];
    let ok = unsafe {
        GetFileSecurityW(
            name.as_ptr(),
            DACL_SECURITY_INFORMATION,
            descriptor.as_mut_ptr().cast(),
            bytes,
            &mut bytes,
        )
    };
    (ok != 0).then_some(descriptor)
}

pub(in crate::native) fn before(step: &'static str) -> anyhow::Result<()> {
    BUDGET.with_borrow_mut(|budget| {
        let Some(budget) = budget else {
            return Ok(());
        };
        if budget.clock.now() < budget.end {
            return Ok(());
        }
        let mut message =
            format!("the request's deadline passed before {step}; no Session was created");
        for fact in &budget.writes {
            message.push_str("; ");
            message.push_str(fact);
        }
        Err(crate::native::failure_kind::TimedOut::new(message).into())
    })
}

pub(in crate::native) fn lock(file: &fs::File, step: &'static str) -> anyhow::Result<()> {
    if deadline().is_none() {
        #[cfg(test)]
        before_unscoped_lock();
        return Ok(file.lock()?);
    }
    loop {
        before(step)?;
        match file.try_lock() {
            Ok(()) => return Ok(()),
            Err(fs::TryLockError::WouldBlock) => {
                BUDGET.with_borrow_mut(|budget| {
                    let budget = budget.as_mut().expect("active preparation budget");
                    let remaining = budget.end.saturating_duration_since(budget.clock.now());
                    budget.clock.sleep(remaining.min(Duration::from_millis(5)));
                });
            }
            Err(fs::TryLockError::Error(error)) => return Err(error.into()),
        }
    }
}

// Test builds only: a hook that `lock` runs on its unscoped branch, right before the blocking
// lock, so that a test can tell that branch was taken. It is per thread, runs at most once and
// is removed when its guard drops.
#[cfg(test)]
thread_local! {
    static BEFORE_UNSCOPED_LOCK: RefCell<Option<Box<dyn FnOnce()>>> = const { RefCell::new(None) };
}

#[cfg(test)]
fn before_unscoped_lock() {
    if let Some(hook) = BEFORE_UNSCOPED_LOCK.take() {
        hook();
    }
}

#[cfg(test)]
#[must_use = "the hook is removed when the guard drops"]
pub(in crate::native) struct UnscopedLockHook;

#[cfg(test)]
impl UnscopedLockHook {
    pub(in crate::native) fn install(hook: impl FnOnce() + 'static) -> Self {
        assert!(BEFORE_UNSCOPED_LOCK.replace(Some(Box::new(hook))).is_none());
        Self
    }
}

#[cfg(test)]
impl Drop for UnscopedLockHook {
    fn drop(&mut self) {
        BEFORE_UNSCOPED_LOCK.take();
    }
}

// Run an uncontended fixture once to count its clock reads, then replay from
// fresh state with expiry at each observed read.
#[cfg(test)]
pub(in crate::native) fn sweep_expiry<T, Evidence>(
    mut run: impl FnMut(super::clock::ExpiresAtRead, Instant) -> (anyhow::Result<T>, Evidence),
) -> Vec<(anyhow::Error, Evidence)> {
    use super::clock::ExpiresAtRead;

    let start = Instant::now();
    let end = start + Duration::from_secs(1);
    let clock = ExpiresAtRead::new(start, end, usize::MAX);
    let reads = clock.reads();
    let (success, _) = run(clock, end);
    assert!(
        success.is_ok(),
        "unexpired fixture failed: {:?}",
        success.err()
    );
    (0..reads.get())
        .map(|before_expiry| {
            let (result, evidence) = run(ExpiresAtRead::new(start, end, before_expiry), end);
            (
                result.err().expect("fixture succeeded after expiry"),
                evidence,
            )
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::native::clock::FakeClock;

    #[test]
    fn request_deadline_checks_before_trying_an_available_lock() {
        let temp = tempfile::tempfile().unwrap();
        let end = Instant::now();
        let error =
            during_with_clock(end, FakeClock::new(end), || lock(&temp, "test lock")).unwrap_err();
        assert_eq!(
            error.to_string(),
            "the request's deadline passed before test lock; no Session was created"
        );
        temp.try_lock().unwrap();
    }

    // Outside any scope the lock is taken, not only tried: another handle meets it.
    #[test]
    fn unscoped_lock_holds_the_file() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("lock");
        let file = fs::File::create(&path).unwrap();
        lock(&file, "test lock").unwrap();
        let other = fs::OpenOptions::new().write(true).open(&path).unwrap();
        assert!(matches!(
            other.try_lock(),
            Err(fs::TryLockError::WouldBlock)
        ));
    }

    #[test]
    fn request_deadline_restores_the_clock_and_write_facts_with_its_scope() {
        let start = Instant::now();
        let end = start + Duration::from_secs(1);
        let clock = FakeClock::new(start);
        let now = clock.shared();
        wrote("unscoped fact");
        during_with_clock(end, clock, || {
            wrote("outer first");
            wrote("outer second");
            wrote("outer first");
            assert_eq!(deadline(), Some(end));

            let later = end + Duration::from_secs(1);
            let inner_error = during_with_clock(later, FakeClock::new(later), || {
                assert_eq!(deadline(), Some(later));
                wrote("inner fact");
                before("inner step")
            })
            .unwrap_err();
            assert_eq!(
                inner_error.to_string(),
                "the request's deadline passed before inner step; no Session was created; inner fact"
            );
            let unwind = std::panic::catch_unwind(|| {
                during_with_clock(later, FakeClock::new(later), || {
                    wrote("unwound fact");
                    panic!("fixture unwinds");
                });
            });
            assert!(unwind.is_err());

            assert_eq!(deadline(), Some(end));
            before("outer step").unwrap();
            std::thread::spawn(|| {
                assert_eq!(deadline(), None);
                wrote("worker fact");
                before("worker step").unwrap();
            })
            .join()
            .unwrap();

            now.set(end);
            let outer_error = before("outer step").unwrap_err();
            assert_eq!(
                outer_error.to_string(),
                "the request's deadline passed before outer step; no Session was created; outer first; outer second"
            );
        });
        assert_eq!(deadline(), None);
        before("outside").unwrap();

        let next_error =
            during_with_clock(end, FakeClock::new(end), || before("next step")).unwrap_err();
        assert_eq!(
            next_error.to_string(),
            "the request's deadline passed before next step; no Session was created"
        );
        assert_eq!(deadline(), None);
    }
}
