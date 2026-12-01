// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (C) 2026 Luiz Ribeiro
use crate::Vm;
pub use crate::exports::unkernel::vm::profile::Sample;
use anyhow::{Result, ensure};

impl Vm {
    /// Configure the UP kernel's instruction sampler. Zero stops collection.
    pub fn set_profile_period(&mut self, instructions: u64) -> Result<()> {
        self.budget()?;
        ensure!(
            self.guest
                .unkernel_vm_profile()
                .call_set_period(&mut self.store, instructions)?,
            "kernel instruction profiler is unavailable"
        );
        Ok(())
    }

    /// Drain the UP ring to its current head. The guest is paused between steps.
    pub fn profile_samples(&mut self) -> Result<Vec<Sample>> {
        let mut out = Vec::new();
        loop {
            self.budget()?;
            let batch = self
                .guest
                .unkernel_vm_profile()
                .call_drain(&mut self.store)?;
            if batch.is_empty() {
                return Ok(out);
            }
            out.extend(batch);
        }
    }

    pub fn profile_dropped(&mut self) -> Result<u32> {
        self.budget()?;
        Ok(self
            .guest
            .unkernel_vm_profile()
            .call_dropped(&mut self.store)?)
    }
}
