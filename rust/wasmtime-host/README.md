# wasmtime-host

Boot an unkernel VM from the [wasmtime](https://github.com/bytecodealliance/wasmtime)
crate: this is a Rust host for the kernel's wasm module, the Rust-side twin of
the JS SDK (`js/`) and of `test/wasi-node.ts` on the WASI side.

## Batch mode

wasmtime has no JSPI, so every one of the kernel's suspending imports
(`poll_oneoff`, `sched_yield`, `proc_exit`, `wasm_switch_to`) behaves
synchronously. The kernel therefore only runs workloads where the **sole
task never blocks and no second task ever becomes runnable** — a one-shot
program run to completion (`rdinit=/path/to/program`). Anything that would
block in a wait or switch to another task (a shell forking a command, a
`sleep`, a network handshake, SMP) busy-spins at 100% of one core instead:
that is the limit of this host, and it is inherent to running the module on
an engine without stack switching, not a bug in the host.

An engine with the wasm stack-switching proposal (V8 has it behind a flag;
wasmtime is porting it) would lift that limit without any change to this
host's import surface.

## Usage

```sh
cargo run -- vendor/build/bundle/unkernel.wasm   # the bundle (default)
cargo run -- --kernel vendor/build/kernel/vmlinux32.wasm \
             --initrd vendor/build/initramfs/base.cpio \
             --cmdline "console=hvc0 rdinit=/bin/busybox echo hello"
```

- `--kernel PATH`: the module (the bundle or a bare `vmlinux32.wasm` /
  `vmlinux`). For the bundle, the initramfs and command line come from its
  `unkernel.initrd` / `unkernel.cmdline` custom sections unless overridden.
- `--initrd FILE`, `--cmdline STRING`: overrides for the above.
- `--memory-mib N`: the imported memory size (default 1024; the kernel
  sizes its RAM from it).
- The console streams to stdout as the kernel writes it (fd 1; fd 2, the
  panic text, goes to stderr). The process exit code is the kernel's
  (`proc_exit`: 0 power off, 1 halt, 2 restart, 253 panic); 1 is a
  host-side failure, 255 a wasm trap.

## What it implements

- `wasi_snapshot_preview1`: the exact subset `js/core/wasi.ts` answers —
  clocks, `random_get`, the console on fds 0-2, `poll_oneoff` (synchronous:
  a clock deadline with nothing else ready returns the clock event at once),
  `sched_yield`, `proc_exit` (a controlled trap the host recognises as "the
  kernel exited with code N"), the command line, and the initramfs as the
  file `initrd` in the one preopened directory `/`.
- `unkernel`: `wasm_switch_to`, `wasm_snapshot_point`, `wasm_cpu_start` and
  `wasm_stack_drop` trap, naming what they need; the device imports are the
  stubs `test/wasi-node.ts` uses (`_init` -1, `wasm_driver_virtio_init` 0,
  `wasm_driver_vsock_keep` 0); kwemu's JIT tier is not offered
  (`kw_host_jit_caps` 0), so the guest runs on the interpreter.
- `env.memory`: the imported memory at a fixed size (initial == maximum),
  created from the module's own memory import, so both the 32-bit lowered
  and the wasm64 kernel work.

## Build

Plain `cargo build` (the `wasmtime` dependency is fetched from crates.io;
no nightly, no system dependencies beyond a linker).
