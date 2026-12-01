// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (c) 2026 Luiz Ribeiro
use anyhow::{Result, bail, ensure};
use sha2::{Digest, Sha256};
use std::fs;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use wasmtime::component::{Component, Linker, ResourceTable};
use wasmtime::{Config, Engine, OptLevel, Store, StoreLimits, StoreLimitsBuilder};
use wasmtime_wasi::clocks::HostMonotonicClock;
use wasmtime_wasi::{WasiCtx, WasiCtxView, WasiView};

wasmtime::component::bindgen!({ path: "../wit", world: "guest" });
pub mod benchmark;
mod disk;
pub mod mount;
mod wasi_service;
pub use wasi_service::verify_guest_wasi;
mod forward;
pub mod network;
pub mod profile;
pub mod shm;
pub use network::{Endpoint, Network};
mod snapshot;
pub use exports::unkernel::vm::vm::StepResult;
pub use snapshot::verify_snapshot;
pub mod process;
pub use process::{
    Command, ExecOptions, ExitStatus, MAX_FILE_BYTES, Process, ProcessFailure, ProcessOutput,
    verify_processes,
};

const CALL_FUEL: u64 = 20_000_000_000;
const OUTPUT_LIMIT: usize = 16 * 1024 * 1024;

#[derive(Clone)]
struct Clock(Arc<Mutex<(Instant, u64)>>);

impl Clock {
    fn new() -> Self {
        Self(Arc::new(Mutex::new((Instant::now(), 0))))
    }

    fn rebase(&self, nanos: u64) {
        *self.0.lock().unwrap() = (Instant::now(), nanos);
    }
}

impl HostMonotonicClock for Clock {
    fn resolution(&self) -> u64 {
        1
    }
    fn now(&self) -> u64 {
        let (origin, base) = *self.0.lock().unwrap();
        base.saturating_add(origin.elapsed().as_nanos().min(u64::MAX as u128) as u64)
    }
}

struct State {
    ctx: WasiCtx,
    table: ResourceTable,
    limits: StoreLimits,
}
impl WasiView for State {
    fn ctx(&mut self) -> WasiCtxView<'_> {
        WasiCtxView {
            ctx: &mut self.ctx,
            table: &mut self.table,
        }
    }
}

/// A compiled artifact can be shared; every VM receives a separate Store and instance.
pub struct Runtime {
    engine: Engine,
    component: Component,
    imports: Vec<String>,
    component_hash: [u8; 32],
}
impl Runtime {
    pub fn load(path: impl AsRef<Path>) -> Result<Self> {
        let mut config = Config::new();
        config
            .wasm_component_model(true)
            .consume_fuel(true)
            .cranelift_opt_level(OptLevel::None);
        let engine = Engine::new(&config)?;
        let binary = fs::read(path)?;
        let component_hash = Sha256::digest(&binary).into();
        let component = Component::new(&engine, &binary)
            .map_err(|error| anyhow::anyhow!("compile VM component: {error:#}"))?;
        let imports: Vec<_> = component
            .component_type()
            .imports(&engine)
            .map(|(name, _)| name.to_owned())
            .collect();
        for name in &imports {
            ensure!(
                standard_wasi_import(name),
                "nonstandard component import: {name}"
            );
        }
        Ok(Self {
            engine,
            component,
            imports,
            component_hash,
        })
    }

    pub fn imports(&self) -> &[String] {
        &self.imports
    }

    pub fn instantiate(&self) -> Result<Vm> {
        let clock = Clock::new();
        let mut builder = WasiCtx::builder();
        // No inherited files, environment, stdin, network, or host preopens.
        builder.monotonic_clock(clock.clone());
        let mut store = Store::new(
            &self.engine,
            State {
                ctx: builder.build(),
                table: ResourceTable::new(),
                limits: StoreLimitsBuilder::new()
                    .memory_size(512 * 1024 * 1024)
                    .instances(64)
                    .memories(8)
                    .tables(16)
                    .trap_on_grow_failure(true)
                    .build(),
            },
        );
        store.limiter(|state| &mut state.limits);
        store.set_fuel(CALL_FUEL)?;
        let mut linker = Linker::new(&self.engine);
        wasmtime_wasi::p2::add_to_linker_sync(&mut linker)?;
        let guest = Guest::instantiate(&mut store, &self.component, &linker)?;
        Ok(Vm {
            store,
            guest,
            clock,
            component_hash: self.component_hash,
            disks: Vec::new(),
            network: None,
            forwards: Vec::new(),
            mounts: None,
            wasi_service: None,
            output: Vec::new(),
        })
    }
}

fn standard_wasi_import(name: &str) -> bool {
    [
        "wasi:clocks/monotonic-clock@0.2.0",
        "wasi:clocks/wall-clock@0.2.0",
        "wasi:random/random@0.2.0",
    ]
    .contains(&name)
}

pub struct Vm {
    disks: Vec<disk::Disk>,
    network: Option<Network>,
    forwards: Vec<forward::Forwarder>,
    mounts: Option<mount::Mounts>,
    wasi_service: Option<wasi_service::WasiService>,
    store: Store<State>,
    guest: Guest,
    clock: Clock,
    component_hash: [u8; 32],
    output: Vec<u8>,
}
impl Vm {
    fn budget(&mut self) -> Result<()> {
        Ok(self.store.set_fuel(CALL_FUEL)?)
    }

    pub fn boot(&mut self) -> Result<()> {
        self.budget()?;
        let result = self.guest.unkernel_vm_vm().call_boot(&mut self.store);
        match result {
            Ok(Ok(())) => Ok(()),
            Ok(Err(error)) => {
                let _ = self.drain();
                bail!(
                    "guest boot: {error}; console: {}",
                    String::from_utf8_lossy(&self.output)
                )
            }
            Err(error) => {
                let _ = self.drain();
                bail!(
                    "guest boot: {error:#}; console: {}",
                    String::from_utf8_lossy(&self.output)
                )
            }
        }
    }

    pub fn push_input(&mut self, input: &[u8]) -> Result<usize> {
        self.budget()?;
        let input = &input[..input.len().min(65536)];
        Ok(self
            .guest
            .unkernel_vm_vm()
            .call_push_input(&mut self.store, input)? as usize)
    }

    pub fn step(&mut self) -> Result<StepResult> {
        self.service_forwards()?;
        self.service_network()?;
        self.service_mounts()?;
        self.service_wasi()?;
        self.budget()?;
        let result = match self.guest.unkernel_vm_vm().call_step(&mut self.store) {
            Ok(result) => result,
            Err(error) => {
                let _ = self.drain();
                bail!(
                    "guest step: {error:#}; console: {}",
                    String::from_utf8_lossy(&self.output)
                );
            }
        };
        self.service_disks()?;
        self.service_forwards()?;
        self.service_network()?;
        self.service_mounts()?;
        self.service_wasi()?;
        self.drain()?;
        Ok(result)
    }

    /// Grant endpoints before boot, or reattach a previously detached NIC.
    pub fn enable_network(&mut self, endpoints: Vec<Endpoint>) -> Result<()> {
        ensure!(self.network.is_none(), "network already enabled");
        let network = Network::new(endpoints)?;
        self.budget()?;
        self.guest
            .unkernel_vm_vm()
            .call_net_enable(&mut self.store)?
            .map_err(|errno| anyhow::anyhow!("enable guest network errno {errno}"))?;
        self.network = Some(network);
        Ok(())
    }

    /// Revoke all routes once their connections and queued frames are drained.
    /// The registered NIC stays in the guest and may receive fresh grants later.
    pub fn detach_network(&mut self) -> Result<()> {
        self.service_network()?;
        let Some(network) = &self.network else {
            return Ok(());
        };
        ensure!(
            network.idle(),
            "network has active TCP connections or queued frames"
        );
        self.budget()?;
        self.guest
            .unkernel_vm_vm()
            .call_net_detach(&mut self.store)?
            .map_err(|errno| anyhow::anyhow!("detach guest network errno {errno}"))?;
        self.network = None;
        Ok(())
    }

    /// Apply local hosts entries once kwtty is ready. DHCP is serviced by step.
    pub fn configure_network(&mut self) -> Result<()> {
        let command = self
            .network
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("network is not enabled"))?
            .guest_command();
        let result = self.exec(&command, &[], &ExecOptions::default())?;
        ensure!(
            result.status.success(),
            "configure guest network failed: {result:?}"
        );
        Ok(())
    }

    fn service_network(&mut self) -> Result<()> {
        if let Some(mut network) = self.network.take() {
            let result = network.pump(self);
            self.network = Some(network);
            result?;
        }
        Ok(())
    }

    pub(crate) fn net_output(&mut self) -> Result<Vec<u8>> {
        self.budget()?;
        Ok(self
            .guest
            .unkernel_vm_vm()
            .call_net_output(&mut self.store)?)
    }
    pub(crate) fn net_input(&mut self, frame: &[u8]) -> Result<Result<(), u32>> {
        self.budget()?;
        Ok(self
            .guest
            .unkernel_vm_vm()
            .call_net_input(&mut self.store, frame)?)
    }

    pub fn drain(&mut self) -> Result<()> {
        loop {
            self.budget()?;
            let bytes = self
                .guest
                .unkernel_vm_vm()
                .call_read_output(&mut self.store, 65536)?;
            if bytes.is_empty() {
                return Ok(());
            }
            ensure!(
                self.output.len() + bytes.len() <= OUTPUT_LIMIT,
                "console output limit exceeded"
            );
            self.output.extend(bytes);
        }
    }

    pub fn output(&self) -> &[u8] {
        &self.output
    }
    pub fn take_output(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.output)
    }

    pub fn shutdown(&mut self) -> Result<()> {
        self.budget()?;
        Ok(self.guest.unkernel_vm_vm().call_shutdown(&mut self.store)?)
    }

    fn pause(&self, state: &StepResult) {
        let duration = match state {
            StepResult::Timer(ns) => Duration::from_nanos(ns.saturating_sub(self.clock.now())),
            StepResult::WaitForInput => Duration::from_millis(1),
            _ => Duration::ZERO,
        };
        std::thread::sleep(duration.min(Duration::from_millis(10)));
    }

    pub fn wait_for(&mut self, needle: &[u8], timeout: Duration) -> Result<()> {
        let deadline = Instant::now() + timeout;
        loop {
            self.drain()?;
            if contains(&self.output, needle) {
                return Ok(());
            }
            ensure!(
                Instant::now() < deadline,
                "console timeout waiting for {:?}; output: {}",
                String::from_utf8_lossy(needle),
                String::from_utf8_lossy(&self.output)
            );
            let state = self.step()?;
            if let StepResult::Exited(code) = state {
                bail!(
                    "guest exited with {code}; console: {}",
                    String::from_utf8_lossy(&self.output)
                );
            }
            self.pause(&state);
        }
    }

    pub fn send(&mut self, input: &[u8], timeout: Duration) -> Result<()> {
        let deadline = Instant::now() + timeout;
        let mut offset = 0;
        while offset < input.len() {
            offset += self.push_input(&input[offset..])?;
            if offset < input.len() {
                ensure!(Instant::now() < deadline, "console input queue stalled");
                let state = self.step()?;
                if let StepResult::Exited(code) = state {
                    bail!("guest exited with {code}");
                }
                self.pause(&state);
            }
        }
        Ok(())
    }

    pub fn wait_for_exit(&mut self, timeout: Duration) -> Result<u32> {
        let deadline = Instant::now() + timeout;
        loop {
            ensure!(
                Instant::now() < deadline,
                "guest exit timeout; console: {}",
                String::from_utf8_lossy(&self.output)
            );
            let state = self.step()?;
            if let StepResult::Exited(code) = state {
                return Ok(code);
            }
            self.pause(&state);
        }
    }
}

fn contains(bytes: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty() && bytes.windows(needle.len()).any(|window| window == needle)
}

/// Drives two VMs alternately, preserving each instance across export calls.
pub fn verify(runtime: &Runtime, timeout: Duration) -> Result<()> {
    let mut a = runtime.instantiate()?;
    let mut b = runtime.instantiate()?;
    a.boot()?;
    b.boot()?;
    a.wait_for(b"# ", timeout)?;
    b.wait_for(b"# ", timeout)?;
    a.take_output();
    b.take_output();
    // Split sentinels prevent terminal input echo from satisfying assertions.
    a.send(b"echo PRIVATE_A >/tmp/component-isolation; printf 'UK_%s\\n' A_READY; /bin/busybox true; printf 'UK_%s=%s\\n' EXTERNAL $?; /bin/busybox false; printf 'UK_%s=%s\\n' STATUS $?; (/bin/busybox sleep 1; printf 'PIPE_%s\\n' OK) | /bin/busybox cat; printf 'UK_%s\\n' PIPE; /bin/busybox sleep 1; printf 'UK_%s\\n' TIMER; i=0; while [ $i -lt 8 ]; do /bin/busybox true; i=$((i+1)); done; printf 'UK_%s=%s\\n' FORK $?; printf 'UK_%s\\n' A_DONE\n", timeout)?;
    a.wait_for(b"UK_A_READY", timeout)?;
    b.send(b"test ! -e /tmp/component-isolation; printf 'UK_%s=%s\\n' ISOLATED $?; printf 'UK_%s\\n' B_DONE\n", timeout)?;
    let deadline = Instant::now() + timeout;
    loop {
        let mut done = true;
        for (vm, marker) in [
            (&mut a, b"UK_A_DONE".as_slice()),
            (&mut b, b"UK_B_DONE".as_slice()),
        ] {
            if !contains(vm.output(), marker) {
                done = false;
                let state = vm.step()?;
                if let StepResult::Exited(code) = state {
                    bail!("guest exited early: {code}");
                }
            }
        }
        if done {
            break;
        }
        ensure!(
            Instant::now() < deadline,
            "verification timeout; A: {}; B: {}",
            String::from_utf8_lossy(a.output()),
            String::from_utf8_lossy(b.output())
        );
        std::thread::sleep(Duration::from_millis(1));
    }
    for expected in [
        "UK_EXTERNAL=0",
        "UK_STATUS=1",
        "PIPE_OK",
        "UK_PIPE",
        "UK_TIMER",
        "UK_FORK=0",
    ] {
        ensure!(
            contains(a.output(), expected.as_bytes()),
            "missing {expected}: {}",
            String::from_utf8_lossy(a.output())
        );
    }
    ensure!(
        contains(b.output(), b"UK_ISOLATED=0"),
        "guest filesystem isolation failed"
    );
    // Read the private file in a later export call to establish persistence.
    a.take_output();
    a.send(b"test \"$(/bin/busybox cat /tmp/component-isolation)\" = PRIVATE_A; printf 'UK_%s=%s\\n' PERSIST $?\n", timeout)?;
    a.wait_for(b"UK_PERSIST=0", timeout)?;
    // A single command exceeds the output queue capacity. NUL bytes let us
    // check the exact delivered size without terminal newline translation.
    a.take_output();
    a.send(b"printf 'UK_%s\\n' BULK_BEGIN; /bin/busybox head -c 1310720 /dev/zero; printf '\\nUK_%s\\n' BULK_DONE\n", timeout)?;
    a.wait_for(b"UK_BULK_DONE", timeout)?;
    ensure!(
        contains(a.output(), b"UK_BULK_BEGIN"),
        "missing bulk output start"
    );
    let zeros = a.output().iter().filter(|byte| **byte == 0).count();
    ensure!(
        zeros == 1_310_720,
        "console backpressure lost or duplicated bytes: expected 1310720, got {zeros}"
    );
    a.take_output();
    a.send(b"/bin/busybox poweroff -f\n", timeout)?;
    ensure!(a.wait_for_exit(timeout)? == 0, "guest poweroff failed");
    b.shutdown()?;
    ensure!(
        matches!(a.step()?, StepResult::Exited(0)),
        "A did not shut down"
    );
    ensure!(
        matches!(b.step()?, StepResult::Exited(0)),
        "B did not shut down"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::Context;
    #[test]
    fn import_policy() {
        assert!(standard_wasi_import("wasi:clocks/monotonic-clock@0.2.0"));
        assert!(standard_wasi_import("wasi:clocks/wall-clock@0.2.0"));
        assert!(standard_wasi_import("wasi:random/random@0.2.0"));
        assert!(!standard_wasi_import("wasi:clocks/monotonic-clock@0.2.6"));
        assert!(!standard_wasi_import("wasi:filesystem/types@0.2.0"));
        assert!(!standard_wasi_import("unkernel:host/scheduler"));
        assert!(!standard_wasi_import("wasi:made-up/service"));
    }
    #[test]
    #[ignore = "requires built Linux component; set UNKERNEL_COMPONENT"]
    fn busybox_two_instances() -> Result<()> {
        let path = std::env::var("UNKERNEL_COMPONENT").context("set UNKERNEL_COMPONENT")?;
        verify(&Runtime::load(path)?, Duration::from_secs(180))
    }
}
