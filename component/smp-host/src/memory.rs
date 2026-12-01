// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (C) 2026 Luiz Ribeiro
use std::cell::UnsafeCell;
use std::sync::atomic::{AtomicU32, AtomicU8, Ordering};

use wasmtime::{AsContext, Extern, Linker, Memory, MemoryType, SharedMemory, Store};

use crate::Host;

#[derive(Clone)]
pub(crate) enum GuestMemory {
    Local(Memory),
    Shared(SharedMemory),
}

impl GuestMemory {
    pub(crate) fn new(store: &mut Store<Host>, ty: MemoryType) -> wasmtime::Result<Self> {
        if ty.is_shared() {
            SharedMemory::new(store.engine(), ty).map(Self::Shared)
        } else {
            Memory::new(store, ty).map(Self::Local)
        }
    }

    pub(crate) fn define(
        &self,
        linker: &mut Linker<Host>,
        store: &Store<Host>,
    ) -> wasmtime::Result<()> {
        let import = match self {
            Self::Local(memory) => Extern::from(*memory),
            Self::Shared(memory) => Extern::from(memory.clone()),
        };
        linker.define(store, "env", "memory", import)?;
        Ok(())
    }

    pub(crate) fn shared(&self) -> Option<&SharedMemory> {
        match self {
            Self::Local(_) => None,
            Self::Shared(memory) => Some(memory),
        }
    }

    pub(crate) fn read(
        &self,
        store: impl AsContext,
        addr: u64,
        out: &mut [u8],
    ) -> wasmtime::Result<()> {
        let start = usize::try_from(addr).map_err(|_| bounds_error())?;
        match self {
            Self::Local(memory) => memory.read(store, start, out)?,
            Self::Shared(memory) => {
                let source = shared_range(memory, start, out.len())?;
                for (dest, src) in out.iter_mut().zip(source) {
                    // Wasmtime exposes shared bytes as UnsafeCell; AtomicU8
                    // has the same alignment as u8 and can access them concurrently.
                    *dest = unsafe { AtomicU8::from_ptr(src.get()) }.load(Ordering::Relaxed);
                }
            }
        }
        Ok(())
    }

    pub(crate) fn write_shared(
        memory: &SharedMemory,
        start: usize,
        data: &[u8],
    ) -> wasmtime::Result<()> {
        for (dest, &src) in shared_range(memory, start, data.len())?.iter().zip(data) {
            // The host and guest may access this memory concurrently.
            unsafe { AtomicU8::from_ptr(dest.get()) }.store(src, Ordering::Relaxed);
        }
        Ok(())
    }
}

fn shared_range(
    memory: &SharedMemory,
    start: usize,
    len: usize,
) -> wasmtime::Result<&[UnsafeCell<u8>]> {
    let end = start.checked_add(len).ok_or_else(bounds_error)?;
    memory.data().get(start..end).ok_or_else(bounds_error)
}

pub(crate) fn bounds_error() -> wasmtime::Error {
    wasmtime::Error::msg("out of bounds memory access")
}

/// Access a guest IRQ word with the same width as the guest's atomic accesses.
pub(crate) fn irq_word(memory: &SharedMemory, addr: u64) -> Option<&AtomicU32> {
    let start = usize::try_from(addr).ok()?;
    let bytes = shared_range(memory, start, size_of::<u32>()).ok()?;
    let ptr = bytes.as_ptr().cast::<u32>().cast_mut();
    if !ptr.cast::<AtomicU32>().is_aligned() {
        return None;
    }
    // The range is in bounds, the pointer is aligned, and all accesses
    // to this word are atomic 32-bit operations on shared memory.
    Some(unsafe { AtomicU32::from_ptr(ptr) })
}
