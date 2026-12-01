// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (C) 2026 Luiz Ribeiro <luizribeiro@gmail.com>
//! One Wasmtime store and one native thread per guest CPU.

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use wasmtime::{Error, Module, Result, SharedMemory};

use crate::{instantiate_cpu, memory::irq_word};

/// State shared by CPU stores. Each store owns its own instance and task stacks.
pub(crate) struct CpuGroup {
    pub(crate) module: Module,
    pub(crate) memory: SharedMemory,
    pub(crate) count: u32,
    pub(crate) boot: Instant,
    pub(crate) init_flag: u64,
    irq: u64,
    started: AtomicU32,
}

impl CpuGroup {
    pub(crate) fn new(
        module: Module,
        memory: SharedMemory,
        count: u32,
        boot: Instant,
        init_flag: u64,
        irq: u64,
    ) -> Result<Arc<Self>> {
        irq_word(&memory, irq)
            .ok_or_else(|| Error::msg(format!("invalid wasm_host_irqs address {irq:#x}")))?;
        let group = Arc::new(Self {
            module,
            memory,
            count,
            boot,
            init_flag,
            irq,
            started: AtomicU32::new(0),
        });
        group.check_init_flag()?;
        Ok(group)
    }

    fn check_init_flag(&self) -> Result<()> {
        let addr = self.init_flag;
        if addr != 0
            && irq_word(&self.memory, addr).is_some_and(|word| word.load(Ordering::SeqCst) == 2)
        {
            return Ok(());
        }
        Err(Error::msg(format!(
            "__wasm_init_memory_flag at {addr:#x} must contain 2"
        )))
    }

    /// Start the secondary on its own thread. The kernel waits for it to
    /// mark itself online after this host call returns.
    pub(crate) fn start(self: &Arc<Self>, cpu: u32, idle: i64) -> Result<()> {
        if cpu == 0 || cpu >= self.count || cpu >= u32::BITS {
            return Err(Error::msg(format!("invalid secondary CPU {cpu}")));
        }
        let bit = 1 << cpu;
        if self.started.fetch_or(bit, Ordering::Relaxed) & bit != 0 {
            return Err(Error::msg(format!("CPU {cpu} already started")));
        }
        let group = Arc::clone(self);
        match thread::Builder::new()
            .name(format!("unkernel-cpu-{cpu}"))
            .spawn(move || {
                // proc_exit acts on the entire process. A failed CPU must
                // also end the machine since other CPUs may be waiting on it.
                let failure = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    group.run_secondary(cpu, idle)
                }));
                match failure {
                    Ok(Err(error)) => eprintln!("smp-host: CPU {cpu}: {error:#}"),
                    Ok(Ok(())) => eprintln!("smp-host: CPU {cpu}: kw_secondary_entry returned"),
                    Err(_) => eprintln!("smp-host: CPU {cpu}: worker panicked"),
                }
                std::process::exit(255);
            }) {
            Ok(_) => Ok(()),
            Err(error) => {
                self.started.fetch_and(!bit, Ordering::Relaxed);
                Err(Error::msg(format!("cannot spawn CPU {cpu}: {error}")))
            }
        }
    }

    fn run_secondary(self: &Arc<Self>, cpu: u32, idle: i64) -> Result<()> {
        // The module's start section must skip initialization of shared
        // passive data segments on this instance.
        self.check_init_flag()?;
        let (mut store, instance) = instantiate_cpu(self, cpu)?;
        let entry = instance.get_typed_func::<i64, ()>(&mut store, "kw_secondary_entry")?;
        entry.call(&mut store, idle)
    }

    pub(crate) fn console_irq(&self) {
        let word = irq_word(&self.memory, self.irq).expect("validated CPU 0 IRQ word");
        word.fetch_or(1 << 1, Ordering::SeqCst);
        self.memory
            .atomic_notify(self.irq, 1)
            .expect("validated CPU 0 IRQ word");
    }

    /// Idle CPU 0 on the same wait queue that guest IPIs notify. Testing
    /// for zero and registering the wait are one atomic operation.
    pub(crate) fn wait_irq(&self, timeout: Option<Duration>) -> Result<()> {
        self.memory.atomic_wait32(self.irq, 0, timeout)?;
        Ok(())
    }
}
