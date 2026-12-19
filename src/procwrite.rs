//! Write another process's memory, for the `actions` feature only.
//!
//! # Footprint
//!
//! The handle is opened with `PROCESS_VM_WRITE | PROCESS_VM_OPERATION` only:
//! the two rights `WriteProcessMemory` needs (`PROCESS_VM_OPERATION` lets
//! Windows lift a page's protection for the write when it has to). It
//! cannot read memory, query the process, create threads or allocate memory,
//! so the read-only `procmem::Process` stays the only way to read. Data
//! writes only: no code changes and no calls into the game.
//!
//! Each action opens a [`Writer`], writes, and drops it at once; nothing
//! keeps a write handle open between actions or in the monitor.

use anyhow::{Context, Result, bail};
use std::ffi::c_void;
use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::System::Diagnostics::Debug::WriteProcessMemory;
use windows::Win32::System::Threading::{OpenProcess, PROCESS_VM_OPERATION, PROCESS_VM_WRITE};

/// A write-only handle to a process. Closed when dropped.
pub struct Writer {
    handle: HANDLE,
}

impl Writer {
    /// Open `pid` for writing (the rights in the module doc, nothing more).
    pub fn open(pid: u32) -> Result<Self> {
        // SAFETY: plain FFI call; the handle is closed in `Drop`.
        let handle = unsafe { OpenProcess(PROCESS_VM_WRITE | PROCESS_VM_OPERATION, false, pid) }
            .with_context(|| format!("opening process {pid} for writing"))?;
        Ok(Self { handle })
    }

    /// Write `bytes` at `addr`. An error unless every byte was written;
    /// address 0 and an empty write are refused without calling Windows.
    pub fn write(&self, addr: u64, bytes: &[u8]) -> Result<()> {
        if addr == 0 {
            bail!("refusing to write at address 0");
        }
        if bytes.is_empty() {
            bail!("refusing an empty write at {addr:#x}");
        }
        let mut done = 0usize;
        // SAFETY: `bytes` is valid for `bytes.len()` bytes and only read;
        // Windows reports how many bytes it copied in `done`.
        unsafe {
            WriteProcessMemory(
                self.handle,
                addr as *const c_void,
                bytes.as_ptr().cast(),
                bytes.len(),
                Some(&mut done),
            )
        }
        .with_context(|| format!("writing {} byte(s) at {addr:#x}", bytes.len()))?;
        if done != bytes.len() {
            bail!("wrote {done} of {} byte(s) at {addr:#x}", bytes.len());
        }
        Ok(())
    }
}

impl Drop for Writer {
    fn drop(&mut self) {
        // SAFETY: the handle came from `OpenProcess` and is closed once.
        unsafe {
            let _ = CloseHandle(self.handle);
        }
    }
}
