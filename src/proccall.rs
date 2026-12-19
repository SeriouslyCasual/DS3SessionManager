//! Call one function in another process once, for the `actions` feature
//! only.
//!
//! # How
//!
//! A Windows thread start routine has the signature `DWORD f(LPVOID)`: one
//! argument in `rcx`, a 16-byte aligned stack with shadow space, the result
//! in `eax`. A game function that takes one pointer argument and follows the
//! Win64 convention can therefore be the start routine itself:
//! `CreateRemoteThread` with the function as the start address and the
//! argument as the thread parameter. The thread's exit code is the
//! function's `eax`. No code stub is needed, so nothing is allocated,
//! written or freed in the other process.
//!
//! # Footprint
//!
//! The process handle is opened with the rights Microsoft documents for
//! `CreateRemoteThread`: `PROCESS_CREATE_THREAD | PROCESS_QUERY_INFORMATION
//! | PROCESS_VM_OPERATION | PROCESS_VM_WRITE | PROCESS_VM_READ`, plus
//! `SYNCHRONIZE`, which only lets ds3sm see whether the process has ended.
//! Windows demands the memory rights for thread creation (it sets up the new
//! thread's stack and environment block); this module itself never reads,
//! writes or allocates memory in the process. A one-off call of a game
//! function: no code is injected, no memory is changed by ds3sm, and
//! nothing stays behind once the function returns.
//!
//! The handle is opened by process ID before the caller's last checks
//! ([`Target::open`]), so the caller can compare [`Target::created`] with
//! the start time of the process it read and refuse a reused ID.
//!
//! The thread is waited for up to a limit and never terminated: killing a
//! thread inside the game's code could leave its locks or state half done.
//! When the process itself has ended once the wait is over, the thread's
//! exit code is the process's exit or exception code, not the function's
//! result: that is [`CallResult::ProcessExited`]. Every handle is closed on
//! every path.

use anyhow::{Context, Result, bail};
use std::ffi::c_void;
use std::time::Duration;
use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0, WAIT_TIMEOUT};
use windows::Win32::System::Threading::{
    CreateRemoteThread, GetExitCodeThread, OpenProcess, PROCESS_CREATE_THREAD,
    PROCESS_QUERY_INFORMATION, PROCESS_SYNCHRONIZE, PROCESS_VM_OPERATION, PROCESS_VM_READ,
    PROCESS_VM_WRITE, WaitForSingleObject,
};

/// How a call ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CallResult {
    /// The function returned; the thread's exit code (the function's
    /// `eax`).
    Returned(u32),
    /// The wait timed out. The thread was left running, not terminated.
    StillRunning,
    /// The process had ended when the wait was over: the thread's exit code
    /// is not the function's, and the call may have caused the end.
    ProcessExited,
}

/// A handle closed when dropped.
struct Owned(HANDLE);

impl Drop for Owned {
    fn drop(&mut self) {
        // SAFETY: the handle came from a successful Windows call and is
        // closed once, here.
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

/// A process opened for one call (the rights in the module doc).
pub struct Target {
    process: Owned,
}

impl Target {
    /// Open process `pid` for a call.
    pub fn open(pid: u32) -> Result<Self> {
        let rights = PROCESS_CREATE_THREAD
            | PROCESS_QUERY_INFORMATION
            | PROCESS_VM_OPERATION
            | PROCESS_VM_WRITE
            | PROCESS_VM_READ
            | PROCESS_SYNCHRONIZE;
        // SAFETY: plain FFI call; the handle is owned and closed by `Owned`.
        let process = Owned(
            unsafe { OpenProcess(rights, false, pid) }
                .with_context(|| format!("opening process {pid} to create a thread"))?,
        );
        Ok(Self { process })
    }

    /// When the process behind this handle started
    /// (`procmem::creation_time`), to compare with the process the caller
    /// read; `None` if Windows does not say.
    pub fn created(&self) -> Option<u64> {
        crate::procmem::creation_time(self.process.0)
    }

    /// Run `func(arg)` once on a new thread in the process and wait up to
    /// `wait` for it to return. `func` must be the address, in that
    /// process, of a function taking one pointer-sized argument in `rcx`
    /// under the Win64 convention; address 0 is refused without calling
    /// Windows.
    pub fn call_once(&self, func: u64, arg: u64, wait: Duration) -> Result<CallResult> {
        if func == 0 {
            bail!("refusing to call address 0");
        }
        // SAFETY: `func` is non-zero, so the transmuted function pointer is
        // non-null. It is an address in the other process and is never
        // called in this one; Windows only passes it on as the new thread's
        // start.
        let start = unsafe {
            std::mem::transmute::<usize, unsafe extern "system" fn(*mut c_void) -> u32>(
                func as usize,
            )
        };
        // SAFETY: valid process handle; default security and stack size;
        // the parameter is passed through as a value, not dereferenced here.
        let thread = Owned(
            unsafe {
                CreateRemoteThread(
                    self.process.0,
                    None,
                    0,
                    Some(start),
                    Some(arg as *const c_void),
                    0,
                    None,
                )
            }
            .with_context(|| format!("creating a thread at {func:#x}"))?,
        );
        // At most `u32::MAX - 1`: `u32::MAX` is `INFINITE`, a wait with no
        // end.
        let ms = u32::try_from(wait.as_millis())
            .unwrap_or(u32::MAX)
            .min(u32::MAX - 1);
        // SAFETY: valid thread handle.
        let waited = unsafe { WaitForSingleObject(thread.0, ms) };
        if waited == WAIT_TIMEOUT {
            return Ok(CallResult::StillRunning);
        }
        if waited != WAIT_OBJECT_0 {
            bail!("waiting for the thread failed ({:#x})", waited.0);
        }
        // A process that ends ends its threads too: the thread's exit code
        // is then the process's, so the process is checked first. Not
        // waited for: a process still running times out at once.
        // SAFETY: valid process handle with `SYNCHRONIZE`.
        let process_wait = unsafe { WaitForSingleObject(self.process.0, 0) };
        if process_wait != WAIT_TIMEOUT {
            return Ok(CallResult::ProcessExited);
        }
        let mut code = 0u32;
        // SAFETY: valid thread handle; `code` is a writable u32.
        unsafe { GetExitCodeThread(thread.0, &mut code) }
            .context("reading the thread's exit code")?;
        Ok(CallResult::Returned(code))
    }
}
