// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (C) 2026 Luiz Ribeiro
use anyhow::{Result, ensure};
use std::time::Duration;
use unkernel_component_host::{Command, ExecOptions, Runtime, shm::Operation};
fn main() -> Result<()> {
    let runtime = Runtime::load(std::env::args().nth(1).expect("component path"))?;
    let mut vm = runtime.instantiate()?;
    vm.enable_shm()?;
    vm.boot()?;
    let timeout = Duration::from_secs(120);
    vm.wait_for(b"# ", timeout)?;
    let id = vm.shm_request(Operation::Create, 0, 0o666, 12288, "kw-component", timeout)?;
    let info = vm.shm_info(id)?.expect("new export");
    ensure!(
        info.writable && !info.guest_owned && info.size == 12288,
        "incorrect region metadata"
    );
    let bytes: Vec<_> = (0..8192).map(|i| (i % 251) as u8).collect();
    vm.shm_write(id, 1, &bytes)?;
    let result = vm.exec(
        &Command::new(["/bin/busybox", "cat", "/dev/shm/kw-component"]),
        &[],
        &ExecOptions::default(),
    )?;
    ensure!(
        result.status.success() && result.stdout.get(1..8193) == Some(&bytes),
        "guest read"
    );
    ensure!(vm.shm_read(id, 1, 8192)? == bytes, "host read");
    let result = vm.exec(
        &Command::shell("printf abc > /dev/shm/kw-component"),
        &[],
        &ExecOptions::default(),
    )?;
    ensure!(result.status.success(), "guest truncate");
    ensure!(
        vm.shm_request(Operation::Check, id, 0, 0, "", timeout)? == 1,
        "stale region"
    );
    vm.shm_request(Operation::Refresh, id, 0, 0, "", timeout)?;
    ensure!(
        vm.shm_read(id, 0, 3)? == b"abc" && vm.shm_read(id, 0, 4).is_err(),
        "refreshed region"
    );
    let directory = tempfile::tempdir()?;
    let image = directory.path().join("shmem.snapshot");
    vm.save_snapshot(&image)?;
    drop(vm);
    let mut vm = runtime.restore_snapshot(&image, |_| Ok(()))?;
    ensure!(
        vm.shm_read(id, 0, 3)? == b"abc",
        "snapshot lost pinned pages"
    );
    vm.shm_request(Operation::Close, id, 0, 0, "", timeout)?;
    ensure!(vm.shm_info(id)?.is_none(), "closed export");
    vm.shutdown()?;
    println!("PASS: cross-page shmem, guest writes, stale mapping, refresh, restore and release");
    Ok(())
}
