//! Read another process's memory (read-only), for the game reader.
//!
//! # Footprint
//!
//! The handle is opened with `PROCESS_VM_READ | PROCESS_QUERY_LIMITED_INFORMATION`
//! only, so Windows itself refuses any write, thread creation or code
//! injection through it. Nothing in the game is changed.
//!
//! # Pointer chains
//!
//! Game objects are reached through chains of pointers, written
//! as `[[[Base]+40]+38]+1FA0`: read the pointer stored at `Base`, add
//! 0x40, read the pointer stored there, and so on. [`Process::chain`]
//! follows such a chain and stops with `None` at the first null or
//! unreadable pointer (normal while the game is loading or a slot is empty).

use anyhow::{Context, Result, bail};
use std::ffi::c_void;
use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::System::Diagnostics::Debug::ReadProcessMemory;
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, MODULEENTRY32W, Module32FirstW, Module32NextW, TH32CS_SNAPMODULE,
};
use windows::Win32::System::Threading::{
    OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_VM_READ,
};

/// When the process behind `handle` started, in 100 ns units since
/// 1601-01-01 (`GetProcessTimes`, which the limited query right allows).
/// With the pid it names one process: a pid used again by a later process
/// has a later start. For the leave's process check (`actions`).
#[cfg(feature = "actions")]
pub fn creation_time(handle: HANDLE) -> Option<u64> {
    use windows::Win32::Foundation::FILETIME;
    use windows::Win32::System::Threading::GetProcessTimes;
    let (mut c, mut e, mut k, mut u) = (
        FILETIME::default(),
        FILETIME::default(),
        FILETIME::default(),
        FILETIME::default(),
    );
    // SAFETY: the four out-pointers point to live FILETIME locals; a
    // handle Windows rejects gives an error, not undefined behaviour.
    unsafe { GetProcessTimes(handle, &mut c, &mut e, &mut k, &mut u).ok()? };
    Some((u64::from(c.dwHighDateTime) << 32) | u64::from(c.dwLowDateTime))
}

/// A read-only handle to a process, plus its main module's location.
pub struct Process {
    handle: HANDLE,
    /// Where the main executable is loaded, and its size in bytes.
    pub base: u64,
    pub size: usize,
}

impl Process {
    /// Open `pid` read-only and locate the module named `exe`. This is the
    /// handle the monitor and the `game` command use.
    pub fn open(pid: u32, exe: &str) -> Result<Self> {
        let rights = PROCESS_VM_READ | PROCESS_QUERY_LIMITED_INFORMATION;
        // SAFETY: plain FFI call; the handle is closed in `Drop`.
        let handle = unsafe { OpenProcess(rights, false, pid) }
            .with_context(|| format!("opening process {pid} for reading"))?;
        let (base, size) = match module(pid, exe) {
            Some(m) => m,
            None => {
                // SAFETY: the handle was just opened.
                unsafe {
                    let _ = CloseHandle(handle);
                }
                bail!("module {exe} not found in process {pid}");
            }
        };
        Ok(Self { handle, base, size })
    }

    /// Read `buf.len()` bytes at `addr`. False if any byte is unreadable.
    pub fn read(&self, addr: u64, buf: &mut [u8]) -> bool {
        if addr == 0 || buf.is_empty() {
            return false;
        }
        let mut got = 0usize;
        // SAFETY: `buf` is valid and writable for `buf.len()` bytes; Windows
        // reports how many bytes it copied in `got`.
        let ok = unsafe {
            ReadProcessMemory(
                self.handle,
                addr as *const c_void,
                buf.as_mut_ptr().cast(),
                buf.len(),
                Some(&mut got),
            )
        };
        ok.is_ok() && got == buf.len()
    }

    pub fn u8(&self, addr: u64) -> Option<u8> {
        let mut b = [0u8; 1];
        self.read(addr, &mut b).then_some(b[0])
    }

    pub fn u32(&self, addr: u64) -> Option<u32> {
        let mut b = [0u8; 4];
        self.read(addr, &mut b).then(|| u32::from_le_bytes(b))
    }

    pub fn u64(&self, addr: u64) -> Option<u64> {
        let mut b = [0u8; 8];
        self.read(addr, &mut b).then(|| u64::from_le_bytes(b))
    }

    /// A pointer: like `u64`, but null counts as missing.
    pub fn ptr(&self, addr: u64) -> Option<u64> {
        self.u64(addr).filter(|&p| p != 0)
    }

    /// Follow a pointer chain: read the pointer at `start`, then for each
    /// offset add it and read the next pointer. Returns the last pointer
    /// read (the object's address); field offsets are added by the caller.
    pub fn chain(&self, start: u64, offsets: &[u64]) -> Option<u64> {
        offsets
            .iter()
            // A torn read can yield a garbage pointer; `checked_add` turns
            // an overflow into "missing" instead of a debug-build panic.
            .try_fold(self.ptr(start)?, |p, off| self.ptr(p.checked_add(*off)?))
    }

    /// Copy the whole main module into memory, for AOB scanning (kept as one
    /// buffer: the leave function's checks in the `actions` build read the
    /// call target anywhere in it). Pages that can't be read stay zero (they
    /// hold no code to match anyway).
    pub fn module_image(&self) -> Vec<u8> {
        const CHUNK: usize = 1 << 20;
        let mut img = vec![0u8; self.size];
        for (i, chunk) in img.chunks_mut(CHUNK).enumerate() {
            let addr = self.base + (i * CHUNK) as u64;
            if !self.read(addr, chunk) {
                // Retry page by page so one bad page doesn't blank a megabyte.
                for (j, page) in chunk.chunks_mut(4096).enumerate() {
                    let _ = self.read(addr + (j * 4096) as u64, page);
                }
            }
        }
        img
    }

    /// When the process started, exactly ([`creation_time`]).
    #[cfg(feature = "actions")]
    pub fn created(&self) -> Option<u64> {
        creation_time(self.handle)
    }
}

/// A loaded module: name, base address and size.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Module {
    name: String,
    base: u64,
    size: u64,
}

/// Every module loaded in `pid` (Toolhelp snapshot, no handle needed).
fn modules(pid: u32) -> Vec<Module> {
    let mut out = Vec::new();
    // SAFETY: snapshot APIs with a correctly sized entry; handle closed below.
    unsafe {
        let Ok(snap) = CreateToolhelp32Snapshot(TH32CS_SNAPMODULE, pid) else {
            return out;
        };
        let mut e = MODULEENTRY32W {
            dwSize: std::mem::size_of::<MODULEENTRY32W>() as u32,
            ..Default::default()
        };
        if Module32FirstW(snap, &mut e).is_ok() {
            loop {
                let len = e.szModule.iter().position(|&c| c == 0).unwrap_or(0);
                out.push(Module {
                    name: String::from_utf16_lossy(&e.szModule[..len]),
                    base: e.modBaseAddr as u64,
                    size: u64::from(e.modBaseSize),
                });
                if Module32NextW(snap, &mut e).is_err() {
                    break;
                }
            }
        }
        let _ = CloseHandle(snap);
    }
    out
}

impl Drop for Process {
    fn drop(&mut self) {
        // SAFETY: the handle came from `OpenProcess` and is closed once.
        unsafe {
            let _ = CloseHandle(self.handle);
        }
    }
}

/// Base address and size of module `exe` in process `pid` (Toolhelp
/// snapshot, the same API `win::find_process` uses for processes).
pub fn module(pid: u32, exe: &str) -> Option<(u64, usize)> {
    modules(pid)
        .into_iter()
        .find(|m| m.name.eq_ignore_ascii_case(exe))
        .map(|m| (m.base, m.size as usize))
}
