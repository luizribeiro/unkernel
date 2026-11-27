# ss-host

Boot the unkernel wasm kernel on the wasmtime crate with **real task
switching**: every kernel task runs on its own native stack, and the
kernel's suspending `wasm_switch_to` import performs a genuine context
switch between them. The batch-mode twin (`rust/wasmtime-host/`) answers
the suspending imports synchronously and only runs workloads where the
sole task never switches; this host lifts that limit.

```sh
cargo build --release
./target/release/ss-host <kernel.wasm> \
    --cmdline "console=hvc0 rdinit=/bin/busybox echo hello"
```

`wasmtime` is a path dependency on the local checkout
(`~/projects/wasmtime`, branch `main`); it needs the two raw
stack-switching API commits on top of the AArch64 stack-switching port
(`crates/wasmtime/src/runtime/stack_switching_raw.rs`). Run
`SS_HOST_TRACE=1` to see each switch. The exit code is the kernel's
(0 power off, 1 halt, 2 restart, 253 panic), 254 for a trap on a task's
stack, or 1 for a host-side failure.

## How it works

`stack_switch` has no wasm-level encoding in wasmtime (it is a
CRanelift-only synthetic instruction), so the switch primitive
(`src/switch.rs`) is a small native function that re-emits the AArch64
`stack_switch_basic` sequence with a full callee-saved spill (160 bytes)
and a resume pad. A parked task's `wasm_switch_to` call suspends in that
primitive; when a later switch lands on it, the pad pops the spill and
the call "returns" to the kernel with the resumer's task pointer as its
result — the same contract the JS host's JSPI implementation has
(`js/core/kernel.ts`, `wasm_switch_to`).

A forked task gets a wasmtime continuation fiber
(`stack_switching_raw::new_raw_stack`): its first switch lands in the
continuation bootstrap, which enters the kernel's `ret_from_fork`
export through the normal array-call entry. The 24-byte control context
at the top of every fiber is byte-identical to the primitive's
`{sp, fp, pc}`, which is what makes the two compose. The wasmtime
store-context fields that a stack switch must carry (`stack_limit`, the
wasm entry/exit bookkeeping, the stack chain) are captured on each park
and restored before each resume (`stack_switching_raw::capture` /
`restore`); a fresh task is seeded with the fiber's stack limit and the
initial-stack chain (a raw fiber has no wasmtime-managed parent).

The kernel contract (verified against `kernel/patches/linux/` and the
JS host) is documented in NOTES.md, together with the open risks
(trap containment on the parked side, timer parking).
