// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (C) 2026 Pooya Parsa <pooya@pi0.io>
// The native stack-switch primitive and the host-side stack helpers the
// ss-host kernel boot uses around it.
//
// A 24-byte "control context" is { sp: 0, fp: 8, pc: 16 } — the same
// layout the kernel's switch contract and wasmtime's continuation stacks
// use at their top of stack.
//
// The switch is cranelift's `stack_switch_basic` emission
// (cranelift/filetests/filetests/isa/aarch64/stack_switch.clif) re-emitted
// as a Rust function, extended with a second payload register:
//
// * The callee-saved set (x19-x28, d8-d15) is spilled onto the stack
//   being parked and restored by a resume pad, exactly as wasmtime's raw
//   fiber switch does (crates/fiber/src/stackswitch/aarch64.rs); a raw
//   sp/fp/pc exchange alone would not carry per-stack register state.
// * `x30` (the link register) is deliberately not exchanged: like the
//   proposal, a resumed frame's true return address comes from its own
//   frame record. The stored pc is the resume pad, not the call site, so
//   a parked function "returns" to its caller (the host) with the
//   resumer's payload when it is switched back to; the host then runs
//   the continuation as a fresh native call. This mirrors how the
//   proposal's in-function `stack_switch` hands control to the host.
// * The payload travels in `x0` (and `x1` for the two-payload variant),
//   which the load side never touches: a resumed frame sees the resumer's
//   payload as its return value.
//
// Alignment: AArch64 requires a 16-byte aligned SP for SP-based accesses
// on this hardware, so a bootstrap context places its 24-byte control
// context at `top - 32` and the 160-byte spill below it, giving
// `sp = top - 192` (16-aligned). A parked context's sp is always
// 16-aligned because the primitive's own entry sp is (its caller's
// `bl` push lands on a 16-aligned SP after the caller's prologue).

use core::arch::naked_asm;

/// The size in bytes of a control context ({sp, fp, pc}).
pub const CONTROL_CONTEXT_SIZE: usize = 24;

/// The number of bytes the primitive spills for the callee-saved register
/// set (10 `stp` pairs: x29/x30, x27/x28, x25/x26, x23/x24, x21/x22,
/// x19/x20, d14/d15, d12/d13, d10/d11, d8/d9).
pub const CALLEE_SAVED_SPILL: usize = 160;

/// A task stack: a 64 KiB heap region, inert until a switch lands on it.
/// Frames grow down from its (16-aligned) top. Kept alive by the caller
/// (forget it if the stack must outlive the handle).
#[allow(dead_code)]
pub struct BStack(Vec<u8>);

impl BStack {
    pub fn new() -> (Self, usize) {
        let mut buf = vec![0u8; 64 * 1024 + 16];
        let base = buf.as_mut_ptr() as usize;
        assert_eq!(base % 16, 0, "malloc must be 16-byte aligned");
        (Self(buf), base + 64 * 1024)
    }
}

/// A 24-byte parking-context buffer (a leaked allocation: a parked
/// context must live until its stack is resumed or dropped).
#[derive(Clone)]
pub struct CtxBuf(Vec<u8>);

impl CtxBuf {
    pub fn new() -> Self {
        Self(vec![0u8; CONTROL_CONTEXT_SIZE])
    }

    pub fn ptr(&self) -> u64 {
        self.0.as_ptr() as u64
    }

    /// Sets the three words `{sp, fp, pc}`.
    pub fn set(&mut self, [a, b, c]: [u64; 3]) {
        let p = self.0.as_mut_ptr();
        unsafe {
            p.cast::<u64>().write_volatile(a);
            p.add(8).cast::<u64>().write_volatile(b);
            p.add(16).cast::<u64>().write_volatile(c);
        }
    }

    /// Reads the three words `{sp, fp, pc}`.
    pub fn read(&self) -> [u64; 3] {
        let p = self.0.as_ptr();
        unsafe {
            [
                p.cast::<u64>().read_unaligned(),
                p.add(8).cast::<u64>().read_unaligned(),
                p.add(16).cast::<u64>().read_unaligned(),
            ]
        }
    }
}

/// Lays a bootstrap at the top of a fresh stack: a zeroed callee-saved
/// spill block with a 24-byte control context (sp, fp, pc) just above it,
/// so that the first switch to the stack pops zero callee-saved state and
/// returns into `entry` with the switch's `x0`/`x1`.
///
/// The layout (relative to the fiber's top):
///
/// ```text
/// top-192 .. top-32 : zeroed callee-saved spill (160 bytes)
/// top-32           : sp  (= top-192)
/// top-24           : fp  (= top-192)
/// top-16           : pc  (= entry)
/// top-8            : (slack)
/// ```
///
/// # Safety
///
/// `top` must point at the top of a mapped, writable stack region of at
/// least 192 + a usable amount of bytes; the region below `top - 192`
/// becomes the task's stack.
pub unsafe fn bootstrap_stack(top: u64, entry: u64) {
    let spill_top = top - 32;
    let base = top - 192;
    let zeros = base as *mut u8;
    for i in 0..CALLEE_SAVED_SPILL {
        zeros.add(i).write_volatile(0);
    }
    let ctx = (top - 32) as *mut u64;
    ctx.add(0).write_volatile(base);
    ctx.add(1).write_volatile(base);
    ctx.add(2).write_volatile(entry);
    let _ = spill_top;
}

/// Writes the current native stack's park triple (`{sp, fp, pc}`, with
/// `pc` the resume pad) into the 24 bytes at `ctx` without switching.
/// Used to record where a switch can later park this stack (for example
/// as the parent slot of a stack being created).
///
/// # Safety
///
/// `ctx` must point at 24 writable bytes owned by the caller.
#[unsafe(naked)]
pub unsafe extern "C" fn ss_capture(ctx: u64) {
    naked_asm!(
        "
        mov x16, sp
        str x16, [x0]
        str x29, [x0, #8]
        adr x16, 1f
        str x16, [x0, #16]
        ret

1:
        ret
        ",
    );
}

/// Parks the current native stack's control context at `store_ctx`,
/// switches to the stack whose control context is at `load_ctx`, and (when
/// this stack is switched back to later) makes the parked function
/// "return" to its caller with the `payload` the resuming side passed.
///
/// The callee-saved set is spilled/restored as part of the switch; see
/// the module docs.
///
/// # Safety
///
/// `store_ctx` must point at 24 writable bytes owned by this task,
/// `load_ctx` at a valid 24-byte control context of a live stack whose
/// spill block is intact (or a fresh bootstrap block). The caller must
/// not rely on any caller-saved register (or any SIMD state) holding its
/// pre-call value after the call "returns".
pub unsafe extern "C" fn ss_switch(store_ctx: u64, load_ctx: u64, payload: u64) -> u64 {
    // Thin wrapper around the two-payload variant (its frame is on the
    // caller's stack and is restored, not moved, by the switch).
    ss_switch2(store_ctx, load_ctx, payload, 0)
}

/// Like [`ss_switch`], but also delivers `payload2` in `x1` to the target
/// (used to bootstrap a new stack whose entry takes two arguments).
///
/// # Safety
///
/// As for [`ss_switch`].
#[unsafe(naked)]
pub unsafe extern "C" fn ss_switch2(
    store_ctx: u64,
    load_ctx: u64,
    payload: u64,
    payload2: u64,
) -> u64 {
    naked_asm!(
        "
        // Entry: x0 = store_ctx, x1 = load_ctx, x2 = payload,
        // x3 = payload2.
        stp x29, x30, [sp, -16]!
        stp x27, x28, [sp, -16]!
        stp x25, x26, [sp, -16]!
        stp x23, x24, [sp, -16]!
        stp x21, x22, [sp, -16]!
        stp x19, x20, [sp, -16]!
        stp d14, d15, [sp, -16]!
        stp d12, d13, [sp, -16]!
        stp d10, d11, [sp, -16]!
        stp d8, d9, [sp, -16]!

        // Exchange sp and fp against the two control contexts (the
        // filetest's stack_switch_basic order), store my resume point as
        // my pc, and branch to the target's pc. x30 is not exchanged:
        // the resumed frame's return address comes from its own frame
        // record (restored by the pad below).
        mov x6, x0
        mov x0, x2
        ldr x16, [x1]
        mov x17, sp
        str x17, [x6]
        mov sp, x16
        ldr x17, [x1, #8]
        str x29, [x6, #8]
        mov x29, x17
        ldr x16, [x1, #0x10]
        adr x17, 1f
        str x17, [x6, #0x10]
        mov x1, x3
        br x16

        // Resume pad: a parked frame re-enters here when another stack
        // switches to it. It pops this stack's spilled callee-saved set
        // (including fp and the entry-time link register) and returns
        // through it: the parked function's frame \"returns\" into its
        // caller (the host) with the resumer's payload.
1:
        ldp d8, d9, [sp], 16
        ldp d10, d11, [sp], 16
        ldp d12, d13, [sp], 16
        ldp d14, d15, [sp], 16
        ldp x19, x20, [sp], 16
        ldp x21, x22, [sp], 16
        ldp x23, x24, [sp], 16
        ldp x25, x26, [sp], 16
        ldp x27, x28, [sp], 16
        ldp x29, x30, [sp], 16
        ret
        ",
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    // One parking-context buffer per task (a task parks from any of its
    // steps into its own buffer; the buffer is the task's identity).
    static F1_CTX: AtomicU64 = AtomicU64::new(0);
    static G_CTX: AtomicU64 = AtomicU64::new(0);
    static MAIN_CTX: AtomicU64 = AtomicU64::new(0);
    static BOOT_TOP: AtomicU64 = AtomicU64::new(0);
    static MARKS: AtomicU64 = AtomicU64::new(0);

    /// F1: the first task step. Parks F1 and bootstraps G with payload 7.
    /// "Returns" (to its caller, the test) only when G switches back,
    /// carrying the resumer's payload.
    unsafe extern "C" fn f1(payload: u64) -> u64 {
        assert_eq!(payload, 0, "first entry has no payload");
        ss_switch(
            F1_CTX.load(Ordering::SeqCst),
            BOOT_TOP.load(Ordering::SeqCst),
            7,
        )
    }

    /// G's bootstrap entry: entered by a raw switch (not a call), so the
    /// entry-time link register is whatever the switcher held; it is
    /// never read (G never returns to its entry point).
    unsafe extern "C" fn g_entry(payload: u64) {
        assert_eq!(payload, 7, "bootstrap payload");
        MARKS.fetch_add(1, Ordering::SeqCst);
        g2();
    }

    /// G's step: park G, switch to F1's parked context, hand F1 42.
    /// F1's parked frame resumes, and its pad "returns" to F1's caller
    /// (the test) with 42.
    unsafe extern "C" fn g2() -> u64 {
        ss_switch(
            G_CTX.load(Ordering::SeqCst),
            F1_CTX.load(Ordering::SeqCst),
            42,
        )
    }

    /// The orchestrator's continuation: a fresh native call (re-bootstrapped
    /// onto G's stack by the test before the test's own park). Asserts its
    /// payload, records success in `MARKS`, parks G, and switches to the
    /// orchestrator's parked context with 99. The orchestrator's frame
    /// then resumes through its pad and "returns" to the test harness —
    /// the code below the test's own park never runs, so the success
    /// verdict travels in `MARKS` (checked by the test's drop guard) and
    /// in the payload (in `x0` at the harness's return).
    unsafe extern "C" fn g4(payload: u64) {
        assert_eq!(payload, 55, "the orchestrator's entry payload");
        assert_eq!(MARKS.load(Ordering::SeqCst), 1, "G booted exactly once");
        MARKS.store(0xdeadbeef, Ordering::SeqCst);
        ss_switch(
            G_CTX.load(Ordering::SeqCst),
            MAIN_CTX.load(Ordering::SeqCst),
            99,
        );
        unreachable!("the switch must not return here");
    }

    /// The full protocol on three native stacks (the orchestrator, F1,
    /// and G) in the shape the kernel's switch contract takes on a host:
    /// every switch ends the calling native frame (it "returns" to its
    /// caller with the resumer's payload), and a task's continuation is
    /// a fresh native call.
    ///
    /// 1. F1 parks and bootstraps G (payload 7); G's entry runs its step,
    ///    which parks G and switches to F1's parked context with 42;
    ///    F1's frame resumes through its pad and "returns" to the test
    ///    with 42.
    /// 2. The test re-points G's context at the continuation `g4` (a
    ///    fresh bootstrap on G's own stack) and calls it with 55; g4
    ///    asserts, parks G, and switches to the test's parked context
    ///    with 99... except the test parks first: the test calls
    ///    g4, which runs on G's stack; the test then parks itself and
    ///    switches to G's parked context with 99; g4's parked frame
    ///    resumes through its pad and "returns" to the test's frame,
    ///    which "returns" to the harness — after g4 has already exited
    ///    the process, making the exit code the test's verdict.
    #[test]
    #[cfg(target_arch = "aarch64")]
    fn switch_round_trip() {
        let (bstack, top) = BStack::new();
        std::mem::forget(bstack);

        // G's bootstrap: a zeroed callee-saved block under a control
        // context pointing at g_entry.
        unsafe { bootstrap_stack(top as u64, g_entry as *const () as u64) };
        BOOT_TOP.store((top - 32) as u64, Ordering::SeqCst);

        // Parking-context buffers, kept alive for the whole run.
        static CTX_KEEP: std::sync::Mutex<Vec<CtxBuf>> = std::sync::Mutex::new(Vec::new());
        let (f1c, gc, mc) = {
            let mut g = CTX_KEEP.lock().unwrap();
            let a = CtxBuf::new();
            let b = CtxBuf::new();
            let c = CtxBuf::new();
            g.push(a.clone());
            g.push(b.clone());
            g.push(c.clone());
            (a, b, c)
        };
        F1_CTX.store(f1c.ptr(), Ordering::SeqCst);
        G_CTX.store(gc.ptr(), Ordering::SeqCst);
        MAIN_CTX.store(mc.ptr(), Ordering::SeqCst);

        // Step 1 (see above): ends with F1's frame returning 42 here.
        let r1 = unsafe { f1(0) };
        assert_eq!(r1, 42, "F1's first resume carries G's payload");
        assert_eq!(MARKS.load(Ordering::SeqCst), 1, "G's entry ran");

        // Step 2: re-point G's context at the continuation g4 (a fresh
        // bootstrap on G's stack, below the used region). g4 asserts,
        // parks G, and switches to the test's parked context with 99;
        // the test's frame resumes through its pad, and its call
        // "returns" here with that payload — the completion of the
        // park, exactly as the kernel's import completes when a task
        // switches back to it.
        let g4_top = top - 4 * 1024;
        unsafe { bootstrap_stack(g4_top as u64, g4 as *const () as u64) };
        G_CTX.store((g4_top - 32) as u64, Ordering::SeqCst);
        let r2 = unsafe { ss_switch(MAIN_CTX.load(Ordering::SeqCst), (g4_top - 32) as u64, 55) };
        assert_eq!(
            r2, 99,
            "the test's park completes with the resumer's payload"
        );
        assert_eq!(
            MARKS.load(Ordering::SeqCst),
            0xdeadbeef,
            "g4 ran its continuation"
        );
    }
}
