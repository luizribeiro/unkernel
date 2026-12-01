// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (c) 2026 Luiz Ribeiro
use anyhow::{Result, ensure};
use std::net::TcpListener;
use std::time::Duration;
use unkernel_component_host::{Command, ExecOptions, Runtime};

fn main() -> Result<()> {
    let artifact = std::env::args().nth(1).expect("component path");
    let runtime = Runtime::load(artifact)?;
    let mut vm = runtime.instantiate()?;
    vm.enable_wasi_programs()?;
    let address = vm.forward_tcp(0, 8080)?;
    vm.boot()?;
    let options = ExecOptions {
        timeout: Duration::from_secs(60),
        ..Default::default()
    };
    ensure!(
        vm.exec(&Command::new(["/bin/busybox", "true"]), &[], &options)?
            .status
            .success(),
        "guest did not boot"
    );
    let directory = tempfile::tempdir()?;
    ensure!(
        vm.save_snapshot(directory.path().join("must-refuse.snapshot"))
            .is_err(),
        "snapshot accepted configured services"
    );
    vm.disable_wasi_programs()?;
    ensure!(
        vm.remove_forward(address.port())?,
        "forward was not removed"
    );
    ensure!(
        !vm.remove_forward(address.port())?,
        "forward removal was not idempotent"
    );
    let rebound = TcpListener::bind(address)?;
    drop(rebound);
    // Both listeners can be acquired again; neither leaves a hidden owner.
    vm.enable_wasi_programs()?;
    vm.disable_wasi_programs()?;
    let second = vm.forward_tcp(address.port(), 8080)?;
    ensure!(
        vm.remove_forward(second.port())?,
        "rebound forward was not removed"
    );
    for _ in 0..8 {
        vm.step()?;
    }
    vm.save_snapshot(directory.path().join("quiescent.snapshot"))?;
    ensure!(
        vm.exec(&Command::new(["/bin/busybox", "true"]), &[], &options)?
            .status
            .success(),
        "guest did not resume after snapshot"
    );
    vm.shutdown()?;
    println!("quiesce: forward/WASI listener removal, rebinding, snapshot and resume passed");
    Ok(())
}
