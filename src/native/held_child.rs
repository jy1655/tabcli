//! A Windows child process that a test holds by the handle it got when it created the process.
//! Windows gives a PID to another process once the last handle to the process that had it is
//! closed, so a test that opens a process by its PID to end it can end an unrelated process. A
//! test ends the process through this handle, or through one duplicated from it, and dropping
//! the fixture ends the process through it if it still runs.
//! `scripts/check_test_process_handles.py` rejects Rust code that opens a process by PID to end
//! it unless the line states a reason.

use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::process::{Child, Command};
use windows_sys::Win32::Foundation::{DuplicateHandle, HANDLE};
use windows_sys::Win32::System::Threading::GetCurrentProcess;

pub(in crate::native) struct HeldChild(Child);

impl HeldChild {
    pub(in crate::native) fn spawn(command: &mut Command) -> Self {
        Self(command.spawn().unwrap())
    }

    /// Another handle to this process with only `access`, duplicated from the creation handle.
    /// Like that handle, it names this process until it is closed, also after the process has
    /// ended.
    pub(in crate::native) fn handle(&self, access: u32) -> OwnedHandle {
        let mut handle: HANDLE = std::ptr::null_mut();
        let duplicated = unsafe {
            DuplicateHandle(
                GetCurrentProcess(),
                self.0.as_raw_handle(),
                GetCurrentProcess(),
                &mut handle,
                access,
                0,
                0,
            )
        };
        assert_ne!(duplicated, 0, "{}", std::io::Error::last_os_error());
        unsafe { OwnedHandle::from_raw_handle(handle) }
    }
}

impl std::ops::Deref for HeldChild {
    type Target = Child;
    fn deref(&self) -> &Child {
        &self.0
    }
}

impl std::ops::DerefMut for HeldChild {
    fn deref_mut(&mut self) -> &mut Child {
        &mut self.0
    }
}

// Ends the process through the creation handle if it still runs, and closes that handle only
// once the process has exited.
impl Drop for HeldChild {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}
