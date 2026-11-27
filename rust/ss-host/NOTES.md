# ss-host: the unkernel kernel on wasmtime's stack-switching runtime

**Status (2026-11-27): working.** One-shot kernels boot and run:
`rdinit=/bin/busybox echo hello` prints the line and the process exits
with the kernel's code (253: the UP kernel panics when its init exits,
as on any host); `rdinit=/bin/busybox id` prints the uid. Switches
between forked tasks (fork, schedule, switch-back with the resumer's
pointer) all verified under `SS_HOST_TRACE=1`.

Rust host that boots the published unkernel wasm bundle with **real task
switching**: every kernel task runs on its own native stack, and the
kernel's suspending `wasm_switch_to` import performs a genuine context
switch between them. The batch-mode twin (`rust/wasmtime-host/`) only runs
workloads where the sole task never switches; this host lifts that limit.

## Build

```sh
export PATH="/Users/luiz/.rust-1.98.1-sysroot/bin:/nix/store/2bvbffv07mba44q4fmyx51pscmf8skwb-cargo-1.98.1-aarch64-apple-darwin/bin:$PATH"
export CC=/usr/bin/clang CXX=/usr/bin/clang++
cargo build --release
./target/release/ss-host bundles/unkernel.wasm \
    --cmdline "console=hvc0 rdinit=/bin/busybox echo hello-from-wasmtime"
```

(`bundles/` is gitignored: drop a kernel bundle in it, e.g. the one
from the published npm package.)

`wasmtime` is a path dependency on the main checkout
(`~/projects/wasmtime`, branch `main`), which carries the AArch64
stack-switching port and the two additive raw-API commits
(`crates/wasmtime/src/runtime/stack_switching_raw.rs`, behind the
`stack-switching` feature).

## The kernel contract (verified against the patches)

The kernel is the spec. From `kernel/patches/linux/` (0016 adds `arch/wasm`,
0027 adds parking/snapshots, 0049 the arm64 user ABI):

- `wasm_switch_to(prev, next, isNew, prevDead) -> i64` is the suspending
  import (module `unkernel`). `prev`/`next` are **`task_struct` pointers**
  (wasm32 addresses). It suspends `prev`'s stack, runs `next` (resuming its
  parked stack, or starting a fresh one through the `ret_from_fork` export),
  and — when some task later switches back to `prev` — returns **the task
  that switched back to `prev`** (`asm/wasm.h`). `prevDead` marks a stack
  that will never run again (SMP path; the UP bundle imports no
  `wasm_stack_drop` and the JS host treats it as "park for good").
- `ret_from_fork(prev, next) -> ()` is the "promising" export: entry point
  of every new task, called by the host on a fresh stack. It sets
  `current = next`, `__stack_pointer = next->stack + THREAD_STACK_START`,
  then `__ret_from_fork(prev)` (real kernel-side restore; never returns —
  it ends in `proc_exit` or the user-mode loop).
- `current` and `__stack_pointer` are wasm globals. In `wasm_arch_switch`
  (entry.S) the kernel sets `current = next` **before** the import and
  `current = prev` **after** it, saving `__stack_pointer` in a local
  across the call.
- The JS reference implementation (`js/core/kernel.ts:1090`) resolves a
  parked task's promise with the *resumer's* `prev` argument — i.e. the
  import return value is the resuming task's pointer, exactly as above.

### Corrections to the proposed design (source-verified)

1. **There is no 24-byte control context in kernel memory.** The proposal
   assumed the kernel writes fork-restore values into a slot that `prev`/
   `next` point at. The kernel has no such slot: `prev`/`next` are task
   pointers (ret_from_fork dereferences `next` as a `task_struct`), and no
   patch defines a `{sp, fp, pc}` struct in guest memory. The JS host uses
   them only as map keys. So the control contexts live entirely host-side,
   one per task, keyed by task pointer — matching how JSPI keeps
   continuations in the engine, invisible to the kernel.
2. **The switch-back value comes from the switch primitive's payload, not
   from the `current` global.** At the moment a parked import completes,
   entry.S has not yet overwritten `current` (that happens *after* the
   call), so `current` holds the *resumed* task itself, not the resumer.
   The primitive instead carries the switcher's `prev` in its payload
   register; a parked frame resumed by that switch sees it as the call's
   return value. That is exactly the contract (and what the JS host does).

## The native switch primitive

`stack_switch` has no wasm-level encoding in this wasmtime (it is a
CRIF-only synthetic instruction, lowered from the proposal's
cont.new/resume/switch). `src/switch.rs` therefore embeds the AArch64
`stack_switch_basic` sequence directly (the exact instruction stream of
`cranelift/filetests/filetests/isa/aarch64/stack_switch.clif`, first
function, with a `bti c` landing pad at the resume point):

```
fn ss_switch(store_ctx: u64, load_ctx: u64, payload: u64) -> u64
    ; store_ctx/load_ctx point at 24-byte contexts {sp:0, fp:8, pc:16}
    ldr x16, [load]            mov x17, sp      str x17, [store]
    mov sp, x16                ldr x17, [load+8]
    str x29, [store+8]        mov x29, x17
    ldr x16, [load+16]        adr x17, <resume>
    str x17, [store+16]       br x16
  <resume>: bti c             ret
```

The parked frame resumes at `<resume>`: `ret` returns to the caller of the
primitive with `x0` = the *resumer's* payload (the primitive never touches
`x0` on the load side, and the resumer passed its own in `x0`).
Callee-saved state lives in per-stack frames, so a pure SP/FP/PC swap is
sufficient — the filetests' clobber tests prove the shape. It is called
only from Rust import code, so the resume point lands in the import's own
frame and the import completes normally.

The 24-byte layout is byte-identical to wasmtime's own control context
(`crates/wasmtime/src/runtime/vm/stack_switching/stack/unix.rs`), so
wasetime's `VMContinuationStack` fiber bootstrap (`initialize` +
`wasmtime_continuation_start`) composes with it: the first switch to a new
task lands in the bootstrap, which pops the 4-word launch record and runs
`ret_from_fork` through the usual `array_call` entry.

## Runtime model

One OS thread. No async/waker machinery: the kernel drives all switches
itself, and the host only steps in for (a) the initial `_start` call, (b)
timer parking, (c) `proc_exit`, (d) fatal traps.

- **Task record** (keyed by task pointer): a fiber (a
  `VMContinuationStack`-style mmap for forked tasks; the main OS stack for
  the boot task), a 24-byte parked-context buffer (the fiber's TOS-24 is
  reserved for the bootstrap/parent slot), per-task copies of the
  `VMStoreContext` fields that travel with a stack, and a timer deadline.
- **The fields that travel with a stack** mirror what wasmtime's async
  machinery swaps on fiber suspend/resume (`CallThreadState::swap` plus the
  fiber activation's `stack_limit`): `stack_limit`, `last_wasm_exit_pc`,
  `last_wasm_exit_trampoline_fp`, `last_wasm_entry_fp`,
  `last_wasm_entry_sp`, `last_wasm_entry_trap_handler`, `stack_chain`.
  Every compiled wasm function's prologue reads `stack_limit` from the
  store context, and the trap/unwind path reads the `last_wasm_entry_*`
  fields, so a switch must move the outgoing task's values into its record
  and restore the incoming task's before any of the incoming task's wasm
  runs. The worktree's additive API exposes get/set of exactly this bundle.
- **`wasm_switch_to`** (the import): save my store-context bundle; for a
  new target, allocate its fiber, install the `ret_from_fork(prev, next)`
  launch record, seed its store-context bundle (limit computed as in
  `cont_new`), and write the switcher's context into the fiber's parent
  slot so a trap in the new task lands back at the switcher (the bootstrap
  encodes it in the payload, high bits set); then call the primitive. On
  resume, restore my bundle and return the payload (the resumer's task
  pointer, or the trap encoding, handled by the host).
- **Timer parking**: `poll_oneoff` with a future clock deadline parks the
  calling task at a host-side parking context: the host records the
  deadline, sleeps the OS thread until the earliest parked deadline, sets
  the timer bit in `wasm_host_irqs` (the kernel polls it in idle and at
  slice ends), and switches to the due task — the same semantics as the JS
  host's suspending `poll_oneoff`. Zero-timeout polls never park.
- **Everything else** is the batch host's surface, copied unchanged:
  synchronous WASI preview1 (clocks, `random_get`, console fds 0-2,
  `args_get` = `["vmlinux", cmdline]`, initrd as read-only file `"initrd"`
  in a preopened `/`), the `unkernel` device stubs, the shared fixed-size
  `env.memory` (initial == maximum, from the module's own import), and
  `proc_exit` — here a direct host exit with the kernel's code (0 power
  off, 1 halt, 2 restart, 253 panic), the process is going away anyway.

## How it was built up (and the traps that bit)

- The park primitive is a *naked* function: the resume pad's `ret`
  returns the parked call to its caller with the resumer's payload. A
  caller that parks from its own frame and expects the code below the
  park call never to run is wrong: the call *returns* — that return is
  the completion.
- The fiber's top-24 context serves two purposes at two times:
  `initialize` fills it with the bootstrap entry triple (sp, fp, pc),
  and it doubles as the "parent slot" the bootstrap jumps to on a trap
  or a normal return. The entry triple must be read *before* the parent
  slot is overwritten; reading it after lands the first switch on the
  switcher's own (slightly different) frame and crashes.
- A raw fiber's store-context `stack_chain` must not be `Absent` while
  its `last_wasm_exit_pc` is set: the trap-handler backtrace asserts
  otherwise (a hard assert, not a debug one). Every raw fiber therefore
  carries the *initial-stack* chain (copied from the resumer's store
  context at creation): a raw fiber has no wasmtime-managed parent
  continuation, which is exactly what `InitialStack` says to the
  backtracer.
- `proc_exit` is a machine-level exit (the process goes with the
  kernel's code, whatever task called it) and a control value coming
  back through a switch (a trap on the target's stack) ends the machine
  with 254, as the JS host does. Raising either as an error into the
  kernel re-enters the kernel's panic path and corrupts the run.
- A kernel that restarts a parked task on a fresh stack (park.c) passes
  `isNew` for a task that already has a parked one: the old fiber is
  dropped, matching the JS host's `dropStack`.

## Open

- Timer parking (`poll_oneoff` with a future deadline) answers like the
  batch twin (synchronously); parking the calling task on a host timer
  and switching to the earliest due one is the follow-up.
- Trap containment: a trap on a *resumed* (non-bootstrap) parked stack
  unwinds through that stack's own machinery, not a parent slot; how far
  that reaches before it lands somewhere the host can see has not been
  exercised (the one-shot workloads trap only in the bootstrap's
  array-call path and through `proc_exit`).
- SMP (the second kernel build) imports `wasm_cpu_start` and
  `wasm_stack_drop`; this host is one CPU.
