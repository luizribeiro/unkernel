// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (C) 2026 Luiz Ribeiro
//! Copy bounded ranges of guest shmem files through the kernel's kwshm driver.
pub use crate::exports::unkernel::vm::shm::{Operation, Region};
use crate::{StepResult, Vm};
use anyhow::{Result, bail, ensure};
use std::time::{Duration, Instant};

fn check<T>(reply: Result<T, u32>) -> Result<T> {
    reply.map_err(|errno| anyhow::anyhow!("kwshm errno {errno}"))
}

impl Vm {
    /// Enable before boot. The guest can also export a memfd via /dev/kwshm.
    pub fn enable_shm(&mut self) -> Result<()> {
        self.budget()?;
        check(self.guest.unkernel_vm_shm().call_enable(&mut self.store)?)
    }

    /// Open/create return an export ID. A check returns 1 for a stale mapping.
    pub fn shm_request(
        &mut self,
        op: Operation,
        id: u32,
        flags: u32,
        size: u64,
        name: &str,
        timeout: Duration,
    ) -> Result<u32> {
        ensure!(name.len() <= 255, "kwshm name exceeds 255 bytes");
        self.budget()?;
        check(self.guest.unkernel_vm_shm().call_submit(
            &mut self.store,
            op,
            id,
            flags,
            size,
            name,
        )?)?;
        self.shm_wait(timeout)
    }

    /// Can be retried after a timeout, retaining the result and any created ID.
    pub fn shm_wait(&mut self, timeout: Duration) -> Result<u32> {
        let deadline = Instant::now() + timeout;
        loop {
            self.budget()?;
            if let Some(value) = self.guest.unkernel_vm_shm().call_reply(&mut self.store)? {
                ensure!(value >= 0, "kwshm errno {}", value.unsigned_abs());
                return Ok(value as u32);
            }
            ensure!(Instant::now() < deadline, "timed out waiting for kwshm");
            let state = self.step()?;
            if let StepResult::Exited(code) = state {
                bail!("guest exited with {code} during kwshm request");
            }
            self.pause(&state);
        }
    }

    pub fn shm_info(&mut self, id: u32) -> Result<Option<Region>> {
        self.budget()?;
        Ok(self
            .guest
            .unkernel_vm_shm()
            .call_info(&mut self.store, id)?)
    }

    pub fn shm_read(&mut self, id: u32, offset: u64, len: u32) -> Result<Vec<u8>> {
        self.budget()?;
        check(
            self.guest
                .unkernel_vm_shm()
                .call_read(&mut self.store, id, offset, len)?,
        )
    }

    pub fn shm_write(&mut self, id: u32, offset: u64, data: &[u8]) -> Result<()> {
        ensure!(data.len() <= 65536, "kwshm writes are limited to 64 KiB");
        self.budget()?;
        check(
            self.guest
                .unkernel_vm_shm()
                .call_write(&mut self.store, id, offset, data)?,
        )
    }
}
