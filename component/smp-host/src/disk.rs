// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (C) 2026 Luiz Ribeiro
//! Synchronous read-only kwblk requests. The kernel forwards submissions to CPU 0.

use super::Mem;

pub(super) fn read(disk: &[u8], mem: &mut Mem<'_, '_>, request: u64) -> wasmtime::Result<i64> {
    let mut header = [0u8; 32];
    mem.read(request, &mut header)?;
    let word = |at| u32::from_le_bytes(header[at..at + 4].try_into().unwrap());
    let long = |at| u64::from_le_bytes(header[at..at + 8].try_into().unwrap());
    if word(0) != 0 {
        return Ok(-19);
    }
    match word(4) {
        0 => {}
        1 | 3 | 4 => return Ok(-30),
        2 => return Ok(0),
        _ => return Ok(-95),
    }
    let length = long(16);
    let segments = word(24);
    let Some(offset) = long(8).checked_mul(512) else {
        return Ok(-5);
    };
    if segments > 128 || offset > disk.len() as u64 || length > disk.len() as u64 - offset {
        return Ok(-5);
    }
    let mut data = &disk[offset as usize..(offset + length) as usize];
    for index in 0..segments {
        let mut desc = [0u8; 16];
        mem.read(
            request
                .checked_add(32 + u64::from(index) * 16)
                .ok_or_else(super::memory::bounds_error)?,
            &mut desc,
        )?;
        let dest = u64::from_le_bytes(desc[..8].try_into().unwrap());
        let len = u64::from_le_bytes(desc[8..].try_into().unwrap());
        if len > data.len() as u64 {
            return Ok(-5);
        }
        let (part, rest) = data.split_at(len as usize);
        mem.write(dest, part)?;
        data = rest;
    }
    Ok(if data.is_empty() { 0 } else { -5 })
}
