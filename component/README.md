<!-- SPDX-License-Identifier: GPL-2.0-or-later -->
<!-- Copyright (C) 2026 Luiz Ribeiro -->

# Run Unkernel in Wasmtime

From the repository root, build the upstream UP bundle, then package it and run a guest command.

```sh
component/build.sh vendor/build/bundle/unkernel.wasm
cargo build --release --locked --manifest-path component/host/Cargo.toml
host=component/host/target/release/unkernel-component-host
vm=vendor/build/component/unkernel.component.wasm
"$host" run "$vm" -- /bin/busybox uname -m
```

The packager needs Cargo, wasm-tools, Binaryen 133, and clang and wasm-ld with WebAssembly support. Set `WASI_SDK_PATH` to a WASI SDK installation or supply `CLANG` and `WASM_LD`. The output is a single component. It packages kwemu, the Linux kernel, an Asyncify task scheduler, the base initramfs and the device adapters. Compiling once with `Runtime::load` and calling `instantiate` for each VM shares compiled code across independent Wasmtime stores.

The component imports WASI clocks and random. Its [WIT world](wit/vm.wit) exports the console, devices and scheduler. The Rust caller supplies disk contents, network frames and workspace services through these exports. This lets each caller grant individual resources while using the same artifact.

For an embedding application, add `component/host` as a Cargo path dependency. Keep the runtime for the lifetime of the application and the VM for the lifetime of the workspace.

```rust
use anyhow::Result;
use unkernel_component_host::{Command, ExecOptions, Runtime};

fn guest_architecture(runtime: &Runtime) -> Result<Vec<u8>> {
    let mut vm = runtime.instantiate()?;
    vm.boot()?;
    let command = Command::new(["/bin/busybox", "uname", "-m"]);
    let output = vm.exec(&command, &[], &ExecOptions::default())?;
    vm.shutdown()?;
    anyhow::ensure!(output.status.success(), "guest uname failed");
    Ok(output.stdout)
}
```

## Guest commands and workspaces

```sh
"$host" run "$vm" --cwd /tmp --env BUILD_MODE=test -- /bin/sh -c 'pwd; echo "$BUILD_MODE"'
printf 'a\000b' | "$host" run "$vm" -- /bin/busybox cat
"$host" --disk-ro vendor/build/distro/alpine.erofs run "$vm" -- /bin/cat /etc/alpine-release
"$host" --mount project="$PWD" run "$vm" -- /bin/ls /mnt/project
"$host" snapshot "$vm" /tmp/work.snapshot 'echo saved >/tmp/note'
"$host" restore "$vm" /tmp/work.snapshot 'cat /tmp/note'
```

For a console session, run `"$host" boot "$vm"` and type into stdin. To execute a guest's wasm32-wasi binaries through its existing binfmt interpreter, pass `--wasi-programs` before the mode. The nested Wasmtime worker handles Preview 1 and legacy Preview 0 calls. File operations run in the Linux guest through kwwasi.

Commands use kwtty's binary pipe protocol, including separate stdout, stderr and exit status. The Rust API also provides process cancellation and bounded binary file reads and writes. Distro boots select the guest's configured default user. Supply `--user root` to run an administrative command.

Attach a distro as the first disk and an ext4 data image created from the bundle's data-disk template as the second. Pass `--disk-rw data.ext4` before the mode to persist the guest overlay. The host locks writable disks exclusively and powers the guest off after a command to flush the filesystem. `--mount NAME=PATH` exposes an existing host directory at `/mnt/NAME` through 9P. `--mount-rw` enables writes.

Networking requires an explicit grant. For example, `--net-endpoint repo.test:443=127.0.0.1:8443` assigns the name and guest port to that fixed TCP destination. The Rust API can also forward an explicitly bound host loopback port to a TCP service on the guest’s loopback. TLS is end-to-end with the guest program. A grant supplies neither certificates nor credentials.

A snapshot parks Linux tasks via the kernel’s snapshot IRQ. Restore enters the upstream `kw_resume` path, which resets the wall clock, reseeds the kernel RNG and restarts parked tasks. Restore takes a trusted snapshot, the exact component artifact, and independently supplied disks matching the saved content hashes and access modes. Quiesce host services before capture. Detach the idle network backend, unmount host directories and close listeners and live vsock streams. A VM captured with a NIC can receive fresh TCP grants on restore through `--net-endpoint`. A restored VM starts without host routes by default. Memory-backed kwshm exports survive with their pinned pages.

## Checks

```sh
component/check.sh
"$host" verify "$vm"
"$host" verify-task-limit "$vm"
"$host" verify-snapshot "$vm"
"$host" verify-mounts "$vm"
cargo run --release --locked --manifest-path component/host/Cargo.toml --example check-network -- "$vm"
wasm-tools parse component/kernel/guest-wasi-test.wat -o vendor/build/component/guest-wasi-test.wasm
"$host" verify-guest-wasi "$vm" vendor/build/component/guest-wasi-test.wasm
cargo run --release --locked --manifest-path component/host/Cargo.toml --example check-shm -- "$vm"
cargo run --release --locked --manifest-path component/host/Cargo.toml --example check-profile -- "$vm"
node component/check-workspace.mjs "$host" "$vm" vendor/build/bundle/unkernel.wasm vendor/build/distro/alpine.erofs
component/check-kwtest.sh
"$host" bench "$vm"
```

The workspace check creates and removes a private disk. Pass a static AArch64 TinyCC executable as its last argument to compile a program in the guest and run it after restarting the host. The benchmark accepts the same optional compiler and reports cold compilation separately from boot and guest execution. The kernel check uses the upstream test initramfs and requires `kwtest: 0 failure(s)`.

The artifact uses one virtual CPU, a fixed 512 MiB linear memory and the kwemu interpreter. Linux defaults to at most 448 threads, leaving room in the scheduler for kernel work. Forks that exceed this limit return EAGAIN. Wasmtime compiles the kernel's Wasm to native code. The optional kwemu JIT in the JavaScript host separately compiles newly generated guest code and inserts it into the running kernel's function table. That operation would need an embedding extension. The UP build supports instruction profiling through the kernel's sampling ring.

## Native SMP experiment

Run `./component/smp-host/alpine.sh` for an interactive two-vCPU Alpine shell.
It uses `vendor/build/distro/alpine.erofs` with a temporary writable overlay.
Type `poweroff` to return to the host.

On AArch64, `smp-host` boots the upstream SMP kernel as a core Wasm module.
It extends Pi's Rust stack-switching host with one OS thread and one Wasmtime
store per vCPU. They share guest RAM. Each CPU owns its Linux task stacks,
and a migrating task restarts on the destination CPU at the kernel's restart
point. Guest poweroff ends the host process. The portable component above
continues to use its single-vCPU scheduler.

The native host requires Pi's Wasmtime checkout with the AArch64 continuation
port and the `stack_switching_raw` API. To set up a fresh workspace, link that
checkout under the ignored vendor directory. The check uses Node 24 to apply
the bundle's verified SMP delta and boots the full upstream kwtest initramfs.

```sh
mkdir -p vendor/src
ln -s "$HOME/projects/wasmtime" vendor/src/wasmtime
CARGO_TARGET_DIR="$PWD/vendor/build/smp-host-target" component/smp-host/check.sh \
  vendor/build/bundle/unkernel.wasm vendor/build/initramfs/base-test.cpio
```

The check requires two active CPUs, cross-CPU atomics, task migration, zero
kwtest failures and clean poweroff. Its optional third argument selects an
already-built host executable.
