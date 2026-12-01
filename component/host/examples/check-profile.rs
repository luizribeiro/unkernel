// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (C) 2026 Luiz Ribeiro
use anyhow::{Result, ensure};
use std::time::Duration;
use unkernel_component_host::{Command, ExecOptions, Runtime};

fn main() -> Result<()> {
    let runtime = Runtime::load(std::env::args().nth(1).expect("component path"))?;
    let mut vm = runtime.instantiate()?;
    vm.boot()?;
    vm.wait_for(b"# ", Duration::from_secs(120))?;
    vm.set_profile_period(250_000)?;
    let output = vm.exec(
        &Command::shell("dd if=/dev/zero bs=1024 count=128 2>/dev/null | sha256sum"),
        &[],
        &ExecOptions::default(),
    )?;
    ensure!(output.status.success());
    vm.set_profile_period(0)?;
    let samples = vm.profile_samples()?;
    let hits = samples
        .iter()
        .filter(|s| s.pc != 0 && s.process > 0 && s.file.ends_with(b"busybox"))
        .count();
    ensure!(
        hits > 0,
        "missing BusyBox samples across {} records",
        samples.len()
    );
    println!(
        "PASS: {hits} instruction samples in BusyBox, {} dropped",
        vm.profile_dropped()?
    );
    vm.shutdown()?;
    Ok(())
}
