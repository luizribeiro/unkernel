// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (C) 2026 Pooya Parsa <pooya@pi0.io>
//! Boot the unkernel wasm kernel on wasmtime with real task switching:
//! every kernel task runs on its own native stack, and the kernel's
//! suspending `wasm_switch_to` import performs a genuine context switch
//! between them (the batch-mode twin, `rust/wasmtime-host/`, answers the
//! suspending imports synchronously and only runs workloads where the
//! sole task never switches). See NOTES.md for the design and the
//! kernel contract.
//!
//! The WASI surface, the device stubs and the memory handling follow
//! the batch-mode twin; the suspending imports are made real:
//!
//! * `wasm_switch_to` parks the outgoing task's native stack (the
//!   primitive in `switch.rs`), restores or seeds the incoming task's
//!   wasmtime store-context bundle (wasmtime::runtime::stack_switching_raw)
//!   and switches. A forked task gets a wasmtime continuation stack
//!   whose bootstrap enters the kernel's `ret_from_fork` export.
//! * `poll_oneoff` with a future deadline behaves as it does in the
//!   batch twin (a synchronous no-event answer); parking on a host
//!   timer is the follow-up (NOTES.md).
//! * `proc_exit` exits the process with the kernel's code.
// Boot the unkernel kernel (a wasm module) on the wasmtime crate, in batch
// mode: wasmtime has no JSPI, so every suspending import of the kernel
// (poll_oneoff, sched_yield, proc_exit, wasm_switch_to) behaves
// synchronously. The kernel then only runs workloads where the sole task
// never blocks and no second task ever becomes runnable (a one-shot
// program to completion); a kernel that would block or switch busy-spins
// at 100% of one core until it exits or is killed. This is the wasmtime
// reference for the host contract, the way test/wasi-node.ts (Node's
// node:wasi) is the reference for the JS side:
//
//   - wasi_snapshot_preview1: the exact subset js/core/wasi.ts answers
//     (clocks, the console on fds 0-2, idle, yield, exit, the command
//     line, the initrd as the file "initrd" in a preopened "/"), with
//     synchronous semantics: poll_oneoff never waits (a clock deadline
//     with nothing else ready returns the clock event at once, like the
//     timer the JS host sets), and a zero-timeout poll returns only what
//     is ready (the clock-only answer uvwasi gives).
//   - unkernel: task switching, snapshots and the CPU threads are traps
//     naming what they need; the device imports are the stubs of
//     test/wasi-node.ts (-1 for no device, 0 where the kernel reads a
//     size or a decision); kwemu's JIT tier is not offered (caps 0).
//   - env.memory: the imported memory, fixed size (initial == maximum),
//     created from the module's own memory import (32- or 64-bit, shared
//     or not). The kernel sizes its RAM from it at boot.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::fs;
use std::io::{self, IsTerminal, Read, Write};
use std::path::PathBuf;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use std::collections::HashMap;

pub mod switch;

use wasmtime::{
    stack_switching_raw, Caller, Config, Engine, ExternType, Global, GlobalType, HeapType, Linker,
    Memory, MemoryAccessError, MemoryType, Module, Ref, Store, Table, Tag, Val, ValType,
};

use crate::switch::{ss_capture, ss_switch, CtxBuf};

// The WASI preview 1 errno values this host returns (js/core/wasi.ts).
pub const E_SUCCESS: u32 = 0;
pub const E_AGAIN: u32 = 6;
pub const E_BADF: u32 = 8;
pub const E_INVAL: u32 = 28;
pub const E_NOENT: u32 = 44;
pub const E_NOTDIR: u32 = 54;
pub const E_NOTSUP: u32 = 58;
pub const E_ROFS: u32 = 69;

const WASI: &str = "wasi_snapshot_preview1";
const UNKERNEL: &str = "unkernel";

const CLOCK_REALTIME: u32 = 0;
const CLOCK_THREAD_CPUTIME: u32 = 3; // 1 monotonic, 2 process: all monotonic here
const EVENT_CLOCK: u8 = 0;
const EVENT_FD_READ: u8 = 1;
const EVENT_FD_WRITE: u8 = 2;
const CLOCK_ABSTIME: u64 = 1;

const FT_CHARDEV: u8 = 2;
const FT_DIR: u8 = 3;
const FT_REG: u8 = 4;

const OFLAGS_CREAT: u64 = 1;
const OFLAGS_DIRECTORY: u64 = 2;
const OFLAGS_TRUNC: u64 = 8;

/// proc_exit(253): the kernel panicked.
pub const EXIT_PANIC: u32 = 253;

/// The kernel's exit, as the controlled trap proc_exit raises. The runner
/// downcasts a trap to this to read the code; every other trap is fatal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KernelExit {
    pub code: u32,
}

impl std::fmt::Display for KernelExit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "the kernel exited with code {}", self.code)
    }
}
impl std::error::Error for KernelExit {}

/// What `run` boots.
#[derive(Clone, Debug)]
pub struct RunOptions {
    /// The kernel module (the bundle, or a bare vmlinux / vmlinux32.wasm).
    pub kernel: PathBuf,
    /// The initramfs; default: the bundle's unkernel.initrd section.
    pub initrd: Option<PathBuf>,
    /// The command line; default: the bundle's unkernel.cmdline section.
    pub cmdline: Option<String>,
    /// The size of the imported memory, in MiB of 64 KiB pages.
    pub memory_mib: u64,
}

// ---------------------------------------------------------------------------
// wasm section parsing (the bundle's custom sections and target_features)
// ---------------------------------------------------------------------------

fn uleb(bytes: &[u8], p: &mut usize) -> Option<u64> {
    let mut v = 0u64;
    let mut s = 0;
    while let Some(&c) = bytes.get(*p) {
        *p += 1;
        v |= ((c & 0x7f) as u64) << s;
        if c & 0x80 == 0 {
            return Some(v);
        }
        s += 7;
        if s > 63 {
            return None;
        }
    }
    None
}

/// The custom sections (id 0) of a wasm module, as (name, payload range)
/// pairs. The bundle (kernel/tools/bundle.mjs) carries unkernel.initrd,
/// unkernel.cmdline, unkernel.datadisk and unkernel.kernel.smp.kwpatch.
pub fn custom_sections(bytes: &[u8]) -> Result<Vec<(String, std::ops::Range<usize>)>, String> {
    if bytes.len() < 8 || &bytes[0..4] != b"\0asm" || &bytes[4..8] != [1, 0, 0, 0] {
        return Err("not a wasm module (bad magic or version)".to_string());
    }
    let mut out = Vec::new();
    let mut p = 8;
    while p < bytes.len() {
        let start = p;
        p += 1;
        let Some(size) = uleb(bytes, &mut p) else {
            return Err("truncated section size".to_string());
        };
        let end = (p as u64 + size) as usize;
        if end > bytes.len() {
            return Err("truncated section".to_string());
        }
        if bytes[start] == 0 {
            let mut q = p;
            let Some(n) = uleb(bytes, &mut q) else {
                return Err("truncated section name".to_string());
            };
            if q + n as usize > end {
                return Err("truncated section name".to_string());
            }
            let name = String::from_utf8_lossy(&bytes[q..q + n as usize]).into_owned();
            out.push((name, (q + n as usize)..end));
        }
        p = end;
    }
    Ok(out)
}

/// The module's target_features section (a linker/binaryen annotation):
/// feature name -> whether it is on. Engines like V8 read it to enable the
/// features the module needs; wasmtime enables features globally, so the
/// host uses it to configure its Engine (memory64, threads).
pub fn target_features(bytes: &[u8]) -> BTreeMap<String, bool> {
    let mut out = BTreeMap::new();
    let Some(secs) = custom_sections(bytes).ok() else {
        return out;
    };
    for (name, r) in secs {
        if name != "target_features" {
            continue;
        }
        let body = &bytes[r];
        let mut p = 0;
        let Some(n) = uleb(body, &mut p) else {
            return out;
        };
        for _ in 0..n {
            let Some(&prefix) = body.get(p) else {
                break;
            };
            p += 1;
            let Some(len) = uleb(body, &mut p) else {
                break;
            };
            let end = p + len as usize;
            if end > body.len() {
                break;
            }
            let feat = String::from_utf8_lossy(&body[p..end]).into_owned();
            out.insert(feat, prefix != b'-');
            p = end;
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Host state
// ---------------------------------------------------------------------------

#[derive(Copy, Clone, PartialEq)]
enum FdKind {
    Stdin,
    Stdout,
    Stderr,
    Dir,
    File,
}

struct Fd {
    kind: FdKind,
    /// A File's content; a Dir's name; a File's read offset is pos.
    data: Vec<u8>,
    pos: usize,
}

/// Everything a host import needs; the Store's data. The kernel is
/// single-threaded, so no synchronization (one instance on one thread).
/// One kernel task's host-side state (NOTES.md, Runtime model).
pub struct Task {
    /// The 24-byte park context: what the switch primitive writes when
    /// this task parks and reads when it is resumed; a fresh task's
    /// holds its bootstrap entry triple until its first park.
    pub park: CtxBuf,
    /// The wasmtime store-context bundle captured when the task parked
    /// (the resuming task restores it before switching to it).
    pub sctx: stack_switching_raw::StackSwitchContext,
    /// A forked task's continuation fiber (the boot task runs on the
    /// main thread's stack and has none).
    pub fiber: Option<stack_switching_raw::RawStack>,
    pub dead: bool,
}

/// The host's task table: one entry per kernel task, keyed by the
/// task_struct pointer the kernel passes to `wasm_switch_to`. A task is
/// created on first sight: the boot task (no fiber) and the tasks the
/// kernel reports as new (a fiber each).
pub struct Switcher {
    pub tasks: HashMap<u64, Task>,
}

impl Switcher {
    pub fn new() -> Self {
        Self {
            tasks: HashMap::new(),
        }
    }

    /// The record of `ptr`, created as a boot-style task (no fiber) if
    /// it is unseen.
    pub fn task(&mut self, ptr: u64) -> &mut Task {
        self.tasks.entry(ptr).or_insert_with(|| Task {
            park: CtxBuf::new(),
            sctx: stack_switching_raw::StackSwitchContext::default(),
            fiber: None,
            dead: false,
        })
    }
}

/// The task switch: park `prev`, run `next` (NOTES.md). Returns the
/// value `prev`'s call gets when it is switched back to: the pointer of
/// the task that switched back (or a non-task control value, reported
/// as a trap).
fn switch_to(
    mut caller: Caller<'_, Host>,
    prev: u64,
    next: u64,
    is_new: bool,
    prev_dead: bool,
) -> wasmtime::Result<i64> {
    let func = caller
        .get_export("ret_from_fork")
        .and_then(|e| e.into_func())
        .ok_or_else(|| wasmtime::Error::msg("the kernel has no ret_from_fork export"))?;

    // I (prev) am running: my bookkeeping is in the store context; take
    // it, and record where I will park (the primitive re-writes the
    // same triple when it does).
    let sctx = stack_switching_raw::capture(&mut caller, &func);
    let me = caller.data_mut().switcher.task(prev);
    me.sctx = sctx;
    if prev_dead {
        me.dead = true;
    }
    unsafe { ss_capture(me.park.ptr()) };
    let my_park = me.park.ptr();

    // The target.
    let (target_ptr, target_sctx) = if is_new {
        // A new task: a continuation fiber whose bootstrap enters
        // ret_from_fork(prev, next). The task's park buffer carries the
        // bootstrap's entry triple until the task's first park.
        let mut fiber =
            stack_switching_raw::new_raw_stack(&mut caller, &func, &[prev, next], 1 << 20)?;
        // The entry triple first (initialize wrote it at the top of the
        // fiber); the parent slot it doubles as (where the bootstrap
        // lands on a trap or a normal return) is then overwritten with
        // this task's park triple.
        let entry = fiber.bootstrap_entry();
        let limit = fiber.stack_limit();
        let mine = caller.data_mut().switcher.task(prev).park.read();
        fiber.set_control_context(mine[0], mine[1], mine[2]);
        let t = caller
            .data_mut()
            .switcher
            .tasks
            .entry(next)
            .or_insert_with(|| Task {
                park: CtxBuf::new(),
                sctx: stack_switching_raw::StackSwitchContext::default(),
                fiber: None,
                dead: false,
            });
        // A parked task may be re-started on a fresh stack (park.c): its
        // old stack never runs again, so drop it.
        t.fiber = Some(fiber);
        t.park = CtxBuf::new();
        t.park.set(entry);
        t.dead = false;
        let t = caller.data_mut().switcher.tasks.get_mut(&next).unwrap();
        t.sctx = stack_switching_raw::StackSwitchContext {
            stack_limit: limit,
            // The chain travels with the stack (all raw stacks carry the
            // initial-stack chain: they have no wasmtime-managed parent
            // continuation).
            stack_chain: sctx.stack_chain,
            ..Default::default()
        };
        (t.park.ptr(), t.sctx)
    } else {
        let t = caller.data_mut().switcher.task(next);
        (t.park.ptr(), t.sctx)
    };
    // The target's bookkeeping goes into the store context before the
    // switch (its first wasm after the switch runs under it); mine
    // travels in my record.
    stack_switching_raw::restore(&mut caller, &func, &target_sctx);

    // The switch. `prev` rides in the payload: when this stack is
    // switched back to, the parked call "returns" to the caller with
    // the resumer's payload, which is what the kernel expects as the
    // import's result.
    if std::env::var_os("SS_HOST_TRACE").is_some() {
        eprintln!("ss-host: [switch] {prev:#x} -> {next:#x} (new={is_new}, dead={prev_dead})");
    }
    let ret = unsafe { ss_switch(my_park, target_ptr, prev) };
    if std::env::var_os("SS_HOST_TRACE").is_some() {
        eprintln!("ss-host: [switch] {prev:#x} resumed with {ret:#x}");
    }

    if ret >> 32 != 0 {
        // A control value, not a task pointer (a task pointer is a
        // 32-bit wasm address): the target's stack trapped (its
        // bootstrap reported it through the parent slot). Like the JS
        // host, that ends the machine.
        eprintln!("ss-host: fatal: a trap came back from task {next:#x} ({ret:#x})");
        eprintln!("ss-host: exit: trap (code 254)");
        std::process::exit(254);
    }
    Ok(ret as i64)
}

pub struct Host {
    /// The program arguments, each null-terminated (["vmlinux", cmdline]).
    args: Vec<Vec<u8>>,
    /// The file system: the one file of the preopened "/", "initrd".
    files: Vec<u8>,
    /// The file descriptor table: 0 stdin, 1 stdout, 2 stderr, 3 dir "/".
    fds: BTreeMap<u32, Fd>,
    next_fd: u32,
    /// Console input: what a redirected stdin handed over before boot. A
    /// TTY stdin is never readable (batch mode does not type).
    stdin_buf: Vec<u8>,
    stdin_pos: usize,
    stdin_eof: bool,
    /// The kernel's memory (env.memory), set once it is created.
    memory: Option<Memory>,
    /// The guest's monotonic clock starts here, like the JS host's
    /// performance.now() (0 at process start).
    mono_start: Instant,
    /// The last 4 KiB written to stderr: the panic message (wasi.ts).
    stderr_tail: Vec<u8>,
    stdout: RefCell<io::StdoutLock<'static>>,
    /// The exit, once proc_exit ran.
    pub exit: Option<KernelExit>,
    /// The kernel's tasks and their stacks (NOTES.md, Runtime model).
    pub switcher: Switcher,
}

impl Host {
    /// The next free file descriptor (an opened "initrd" file; the content
    /// is the initrd, the kernel's one readable file).
    fn add_file_fd(&mut self) -> u32 {
        let fd = self.next_fd;
        self.next_fd += 1;
        self.fds.insert(
            fd,
            Fd {
                kind: FdKind::File,
                data: self.files.clone(),
                pos: 0,
            },
        );
        fd
    }

    fn remove_file_fd(&mut self, fd: u32) {
        if let Some(f) = self.fds.get(&fd) {
            if f.kind == FdKind::File {
                self.fds.remove(&fd);
            }
        }
    }

    /// Boot state: the arguments and the initramfs. Stdin is drained up
    /// front (a pipe read to EOF; a TTY left alone), so the kernel's reads
    /// of fd 0 never block the host.
    pub fn new(args: Vec<Vec<u8>>, initrd: Vec<u8>) -> Host {
        let stdin = io::stdin();
        let tty = stdin.is_terminal();
        let mut buf = Vec::new();
        let mut eof = !tty;
        if !tty {
            if let Err(e) = stdin.lock().read_to_end(&mut buf) {
                eprintln!("ss-host: warning: reading stdin failed: {e}");
                eof = true;
            }
        }
        let mut fds = BTreeMap::new();
        fds.insert(
            0,
            Fd {
                kind: FdKind::Stdin,
                data: Vec::new(),
                pos: 0,
            },
        );
        fds.insert(
            1,
            Fd {
                kind: FdKind::Stdout,
                data: Vec::new(),
                pos: 0,
            },
        );
        fds.insert(
            2,
            Fd {
                kind: FdKind::Stderr,
                data: Vec::new(),
                pos: 0,
            },
        );
        fds.insert(
            3,
            Fd {
                kind: FdKind::Dir,
                data: b"/".to_vec(),
                pos: 0,
            },
        );
        Host {
            args,
            files: initrd,
            fds,
            next_fd: 4,
            stdin_buf: buf,
            stdin_pos: 0,
            stdin_eof: eof,
            memory: None,
            mono_start: Instant::now(),
            stderr_tail: Vec::new(),
            stdout: RefCell::new(io::stdout().lock()),
            exit: None,
            switcher: Switcher::new(),
        }
    }

    /// Bytes of console input waiting for the kernel.
    fn stdin_queued(&self) -> usize {
        self.stdin_buf.len() - self.stdin_pos
    }

    fn mem(&self) -> &Memory {
        self.memory
            .as_ref()
            .expect("the kernel's memory is set before any import runs")
    }

    /// The guest's monotonic clock, in ns from boot (the kernel's
    /// clocksource: no vDSO, every clock_gettime is a syscall).
    fn monotonic_ns(&self) -> u64 {
        self.mono_start.elapsed().as_nanos() as u64
    }

    fn realtime_ns() -> u64 {
        match SystemTime::now().duration_since(UNIX_EPOCH) {
            Ok(d) => d.as_nanos() as u64,
            Err(_) => 0,
        }
    }
}

/// The memory phase of a host call. The caller and the Host are two views
/// of one store, so a call never holds them at once: it alternates
/// short blocks of "read memory", "look at the host state", "write
/// memory". Each block owns its own `Mem` (or `&mut Host`) and drops it
/// before the next phase.
struct Mem<'a, 's> {
    mem: Memory,
    ctx: &'a mut Caller<'s, Host>,
}

impl Mem<'_, '_> {
    fn new<'a, 's>(mem: Memory, ctx: &'a mut Caller<'s, Host>) -> Mem<'a, 's> {
        Mem { mem, ctx }
    }

    fn read(&self, addr: u64, out: &mut [u8]) -> Result<(), MemoryAccessError> {
        self.mem.read(&*self.ctx, addr as usize, out)
    }

    fn write(&mut self, addr: u64, data: &[u8]) -> Result<(), MemoryAccessError> {
        self.mem.write(&mut *self.ctx, addr as usize, data)
    }

    fn u8(&self, addr: u64) -> u8 {
        let mut b = [0u8; 1];
        self.read(addr, &mut b)
            .expect("the kernel's pointer is in memory");
        b[0]
    }

    fn u32(&self, addr: u64) -> u32 {
        let mut b = [0u8; 4];
        self.read(addr, &mut b)
            .expect("the kernel's pointer is in memory");
        u32::from_le_bytes(b)
    }

    fn set_u32(&mut self, addr: u64, v: u32) {
        self.write(addr, &v.to_le_bytes())
            .expect("the kernel's pointer is in memory");
    }

    fn u64(&self, addr: u64) -> u64 {
        let mut b = [0u8; 8];
        self.read(addr, &mut b)
            .expect("the kernel's pointer is in memory");
        u64::from_le_bytes(b)
    }

    fn set_u64(&mut self, addr: u64, v: u64) {
        self.write(addr, &v.to_le_bytes())
            .expect("the kernel's pointer is in memory");
    }

    /// The [ptr, len] pairs of an iovec array (the WASI p1 ABI: two u32s
    /// per vector, little-endian).
    fn iovecs(&self, iovs: u64, n: u32) -> Vec<(u64, u32)> {
        let mut out = Vec::with_capacity(n as usize);
        for i in 0..n {
            let b = iovs + 8 * i as u64;
            out.push((self.u32(b) as u64, self.u32(b + 4) as u32));
        }
        out
    }
}

// ---------------------------------------------------------------------------
// wasi_snapshot_preview1 (the subset js/core/wasi.ts answers; batch mode:
// every call returns synchronously)
// ---------------------------------------------------------------------------

fn arg32(args: &[Val], i: usize) -> u32 {
    match args.get(i).copied() {
        Some(Val::I32(x)) => x as u32,
        Some(Val::I64(x)) => x as u32,
        _ => 0,
    }
}

fn arg64(args: &[Val], i: usize) -> u64 {
    match args.get(i).copied() {
        Some(Val::I32(x)) => x as u64,
        Some(Val::I64(x)) => x as u64,
        _ => 0,
    }
}

/// The wasi_snapshot_preview1 imports. The kernel (arch/wasm/kernel/wasi.c)
/// only calls the ones this dispatch answers; anything else traps naming
/// itself, as the JS host does for an unresolved import.
pub fn wasi_import(
    name: &str,
    mut caller: Caller<'_, Host>,
    args: &[Val],
    results: &mut [Val],
) -> wasmtime::Result<()> {
    let mut ok = |e: u32| {
        if let Some(r) = results.first_mut() {
            *r = Val::I32(e as i32);
        }
        wasmtime::Result::Ok(())
    };
    match name {
        "args_sizes_get" => {
            let (argc, size) = (arg64(args, 0), arg64(args, 1));
            let (count, total) = {
                let host = caller.data();
                (
                    host.args.len() as u32,
                    host.args.iter().map(|a| a.len() as u32).sum::<u32>(),
                )
            };
            {
                let mut m = Mem::new(*caller.data().mem(), &mut caller);
                m.set_u32(argc, count);
                m.set_u32(size, total);
            }
            ok(E_SUCCESS)
        }
        "args_get" => {
            let (argv, mut buf) = (arg64(args, 0), arg64(args, 1));
            // The arguments are small (the command line); take a copy,
            // then write.
            let args = caller.data().args.clone();
            {
                let mut m = Mem::new(*caller.data().mem(), &mut caller);
                for (i, a) in args.iter().enumerate() {
                    // The kernel keeps 32-bit pointers in the argv array in
                    // both builds (js/core/wasi.ts, the kernel's u32
                    // wasi_argv[]).
                    m.set_u32(argv + 4 * i as u64, buf as u32);
                    m.write(buf, a)?;
                    buf += a.len() as u64;
                }
            }
            ok(E_SUCCESS)
        }
        // Hot: the kernel's clocksource (every guest clock_gettime);
        // realtime is for the boot wall clock only.
        "clock_time_get" => {
            let (id, time) = (arg32(args, 0), arg64(args, 2));
            let ns = match id {
                CLOCK_REALTIME => Host::realtime_ns(),
                0..=CLOCK_THREAD_CPUTIME => caller.data().monotonic_ns(),
                _ => return ok(E_INVAL),
            };
            let mut m = Mem::new(*caller.data().mem(), &mut caller);
            m.set_u64(time, ns);
            ok(E_SUCCESS)
        }
        "random_get" => {
            let (buf, len) = (arg64(args, 0), arg64(args, 1));
            let mut m = Mem::new(*caller.data().mem(), &mut caller);
            for off in (0..len).step_by(65536) {
                let n = (len - off).min(65536) as usize;
                let mut tmp = vec![0u8; n];
                getrandom::fill(&mut tmp)
                    .map_err(|e| wasmtime::Error::msg(format!("host randomness failed: {e}")))?;
                m.write(buf + off, &tmp)?;
            }
            ok(E_SUCCESS)
        }
        "fd_write" => {
            let (fd, iovs, n, nwritten) = (
                arg32(args, 0),
                arg64(args, 1),
                arg32(args, 2),
                arg64(args, 3),
            );
            // The bytes are copied out first, then written to the host.
            let mut chunks = Vec::new();
            {
                let m = Mem::new(*caller.data().mem(), &mut caller);
                for (p, len) in m.iovecs(iovs, n) {
                    if len == 0 {
                        continue;
                    }
                    let mut v = vec![0u8; len as usize];
                    m.read(p, &mut v)
                        .map_err(|e| wasmtime::Error::msg(e.to_string()))?;
                    chunks.push(v);
                }
            }
            let total = {
                let host = caller.data_mut();
                let Some(f) = host.fds.get(&fd) else {
                    return ok(E_BADF);
                };
                match f.kind {
                    FdKind::Stdout => {
                        let mut out = host.stdout.borrow_mut();
                        for v in &chunks {
                            out.write_all(v)?;
                        }
                    }
                    FdKind::Stderr => {
                        let mut err = io::stderr();
                        for v in &chunks {
                            err.write_all(v)?;
                            host.stderr_tail.extend_from_slice(v);
                        }
                        if host.stderr_tail.len() > 4096 {
                            host.stderr_tail.drain(..host.stderr_tail.len() - 4096);
                        }
                    }
                    _ => return ok(E_BADF),
                }
                chunks.iter().map(|c| c.len() as u32).sum::<u32>()
            };
            let mut m = Mem::new(*caller.data().mem(), &mut caller);
            m.set_u32(nwritten, total);
            ok(E_SUCCESS)
        }
        "fd_read" => {
            let (fd, iovs, n, nread) = (
                arg32(args, 0),
                arg64(args, 1),
                arg32(args, 2),
                arg64(args, 3),
            );
            let iovs = {
                let m = Mem::new(*caller.data().mem(), &mut caller);
                m.iovecs(iovs, n)
            };
            // Which source fills the iovecs (a copy, so the host borrow
            // ends before the memory writes).
            let src: Option<Vec<u8>> = {
                let host = caller.data();
                let Some(f) = host.fds.get(&fd) else {
                    return ok(E_BADF);
                };
                match f.kind {
                    FdKind::Stdin => {
                        let avail = host.stdin_queued();
                        if avail == 0 && n > 0 && !host.stdin_eof {
                            return ok(E_AGAIN);
                        }
                        Some(host.stdin_buf[host.stdin_pos..].to_vec())
                    }
                    FdKind::File => Some(f.data[f.pos..].to_vec()),
                    _ => return ok(E_BADF),
                }
            };
            let mut off = 0usize;
            let mut total = 0u32;
            let src = src;
            {
                let mut m = Mem::new(*caller.data().mem(), &mut caller);
                for (p, len) in iovs {
                    let take = (len as usize).min(src.as_ref().map_or(0, |s| s.len() - off));
                    if take > 0 {
                        m.write(p, &src.as_ref().unwrap()[off..off + take])?;
                        off += take;
                    }
                    total += take as u32;
                    if take < len as usize {
                        break;
                    }
                }
            }
            if total > 0 {
                let host = caller.data_mut();
                let Some(f) = host.fds.get_mut(&fd) else {
                    return ok(E_BADF);
                };
                match f.kind {
                    FdKind::Stdin => {
                        host.stdin_pos += total as usize;
                        if host.stdin_pos >= host.stdin_buf.len() && host.stdin_eof {
                            // Stay at EOF (already true in batch mode).
                        }
                    }
                    FdKind::File => f.pos += total as usize,
                    _ => return ok(E_BADF),
                }
            }
            let mut m = Mem::new(*caller.data().mem(), &mut caller);
            m.set_u32(nread, total);
            ok(E_SUCCESS)
        }
        "fd_close" => {
            let fd = arg32(args, 0);
            let is_file = {
                let host = caller.data();
                host.fds.get(&fd).map(|f| f.kind) == Some(FdKind::File)
            };
            if !is_file {
                return ok(E_BADF);
            }
            caller.data_mut().remove_file_fd(fd);
            ok(E_SUCCESS)
        }
        "fd_filestat_get" => {
            let (fd, buf) = (arg32(args, 0), arg64(args, 1));
            let (kind, size) = {
                let host = caller.data();
                let Some(f) = host.fds.get(&fd) else {
                    return ok(E_BADF);
                };
                (
                    f.kind,
                    if f.kind == FdKind::File {
                        f.data.len() as u64
                    } else {
                        0
                    },
                )
            };
            let type_byte = match kind {
                FdKind::File => FT_REG,
                FdKind::Dir => FT_DIR,
                _ => FT_CHARDEV,
            };
            let mut m = Mem::new(*caller.data().mem(), &mut caller);
            m.write(buf, &0u64.to_le_bytes().repeat(8))?;
            m.write(buf + 16, &[type_byte])?;
            // mode: the kernel reads the type and the size, nothing else.
            m.set_u64(buf + 24, 1);
            if kind == FdKind::File {
                m.set_u64(buf + 32, size);
            }
            ok(E_SUCCESS)
        }
        "fd_prestat_get" => {
            let (fd, buf) = (arg32(args, 0), arg64(args, 1));
            let Some(len) = ({
                let host = caller.data();
                host.fds
                    .get(&fd)
                    .filter(|f| f.kind == FdKind::Dir)
                    .map(|f| f.data.len() as u32)
            }) else {
                return ok(E_BADF);
            };
            let mut m = Mem::new(*caller.data().mem(), &mut caller);
            m.set_u32(buf, 0); // tag 0: directory
            m.set_u32(buf + 4, len);
            ok(E_SUCCESS)
        }
        "fd_prestat_dir_name" => {
            let (fd, path, len) = (arg32(args, 0), arg64(args, 1), arg64(args, 2));
            let Some(name) = ({
                let host = caller.data();
                host.fds
                    .get(&fd)
                    .filter(|f| f.kind == FdKind::Dir)
                    .map(|f| f.data.clone())
            }) else {
                return ok(E_BADF);
            };
            let mut m = Mem::new(*caller.data().mem(), &mut caller);
            m.write(path, &name[..name.len().min(len as usize)])?;
            ok(E_SUCCESS)
        }
        // The initrd: the file "initrd" in the preopened "/" (the kernel
        // reads it into memblock memory below 4 GiB, in 1 GiB chunks).
        "path_open" => {
            let (dirfd, path, path_len, oflags, opened) = (
                arg32(args, 0),
                arg64(args, 2),
                arg64(args, 3),
                arg64(args, 4),
                arg64(args, 8),
            );
            let raw = {
                let mut v = vec![0u8; path_len.min(256) as usize];
                let m = Mem::new(*caller.data().mem(), &mut caller);
                m.read(path, &mut v)?;
                v
            };
            // js/core/wasi.ts strips a leading run of "." and "/".
            let raw_str = String::from_utf8_lossy(&raw).into_owned();
            let name = raw_str
                .trim_start_matches(|c| c == '.' || c == '/')
                .to_string();
            let is_dir = {
                let host = caller.data();
                host.fds.get(&dirfd).map(|d| d.kind) == Some(FdKind::Dir)
            };
            if !is_dir {
                return ok(if caller.data().fds.contains_key(&dirfd) {
                    E_NOTDIR
                } else {
                    E_BADF
                });
            }
            if oflags & (OFLAGS_CREAT | OFLAGS_TRUNC) != 0 {
                return ok(E_ROFS);
            }
            if name != "initrd" {
                return ok(E_NOENT);
            }
            if oflags & OFLAGS_DIRECTORY != 0 {
                return ok(E_NOTDIR);
            }
            let fd = caller.data_mut().add_file_fd();
            let mut m = Mem::new(*caller.data().mem(), &mut caller);
            m.set_u32(opened, fd);
            ok(E_SUCCESS)
        }
        // Batch mode: this never suspends. With nothing ready, a clock
        // deadline answers itself at once (the guest then busy-spins,
        // which is expected here); a zero-timeout poll returns only what
        // is ready (the clock-only answer uvwasi gives; the kernel copes).
        "poll_oneoff" => {
            let (inp, out, nsubs, nevents) = (
                arg64(args, 0),
                arg64(args, 1),
                arg32(args, 2),
                arg64(args, 3),
            );
            if nsubs == 0 {
                return ok(E_INVAL);
            }
            // The subscriptions are copied out first: (userdata, tag,
            // a, timeout, flags).
            let subs: Vec<(u64, u8, u64, u64, u64)> = {
                let m = Mem::new(*caller.data().mem(), &mut caller);
                (0..nsubs)
                    .map(|i| {
                        let b = inp + 48 * i as u64;
                        (
                            m.u64(b),
                            m.u8(b + 8),
                            m.u32(b + 16) as u64,
                            m.u64(b + 24),
                            m.u32(b + 40) as u64,
                        )
                    })
                    .collect()
            };
            // Which of them is ready now, from the host state; and whether
            // this is a zero-timeout poll (a relative timeout of 0: the
            // JS host returns only what is ready then).
            let (events, pending_clocks, zero) = {
                let host = caller.data();
                let now_mono = host.monotonic_ns();
                let now_rt = Host::realtime_ns();
                let mut events: Vec<(u64, u16, u8, u64)> = Vec::new();
                let mut pending_clocks: Vec<u64> = Vec::new();
                let mut zero = false;
                for (userdata, tag, a, timeout, flags) in subs {
                    let mut ev = (userdata, 0u16, tag, 0u64);
                    match tag {
                        EVENT_CLOCK => {
                            let id = a as u32;
                            let now = if id == CLOCK_REALTIME {
                                now_rt
                            } else {
                                now_mono
                            };
                            if id > CLOCK_THREAD_CPUTIME {
                                ev.1 = E_INVAL as u16;
                                events.push(ev);
                                continue;
                            }
                            if flags & CLOCK_ABSTIME == 0 && timeout == 0 {
                                zero = true;
                            }
                            let deadline = if flags & CLOCK_ABSTIME != 0 {
                                timeout
                            } else {
                                now + timeout
                            };
                            if now >= deadline {
                                events.push(ev);
                            } else {
                                pending_clocks.push(userdata);
                            }
                        }
                        EVENT_FD_READ | EVENT_FD_WRITE => {
                            let fd = a as u32;
                            let Some(f) = host.fds.get(&fd) else {
                                ev.1 = E_BADF as u16;
                                events.push(ev);
                                continue;
                            };
                            match (f.kind, tag) {
                                (FdKind::Dir, _) | (FdKind::Stdin, EVENT_FD_WRITE) => {
                                    ev.1 = E_BADF as u16;
                                }
                                (FdKind::Stdout | FdKind::Stderr, EVENT_FD_READ) => {
                                    ev.1 = E_BADF as u16;
                                }
                                (FdKind::Stdin, EVENT_FD_READ) => {
                                    let q = host.stdin_queued();
                                    if q == 0 {
                                        continue; // nothing ready
                                    }
                                    ev.3 = q as u64;
                                }
                                (FdKind::File, EVENT_FD_READ) => {
                                    // Ready even at EOF, with 0 bytes
                                    // (js/core/wasi.ts: the file's read
                                    // event always fires).
                                    ev.3 = (f.data.len() - f.pos) as u64;
                                }
                                (
                                    FdKind::File | FdKind::Stdout | FdKind::Stderr,
                                    EVENT_FD_WRITE,
                                ) => {} // ready (a write to stdout/stderr always is)
                                // The other (kind, tag) pairs are impossible
                                // here (tag is EVENT_FD_READ or _WRITE).
                                _ => {}
                            }
                            events.push(ev);
                        }
                        _ => {
                            ev.1 = E_NOTSUP as u16;
                            events.push(ev);
                        }
                    }
                }
                (events, pending_clocks, zero)
            };
            // Nothing ready and not a zero-timeout poll: wake on the
            // clock at once (batch mode: the kernel re-checks the real
            // deadline and re-sleeps).
            let mut events = events;
            if events.is_empty() && !zero {
                for u in pending_clocks {
                    events.push((u, 0, EVENT_CLOCK, 0));
                }
            }
            {
                let mut m = Mem::new(*caller.data().mem(), &mut caller);
                for (i, ev) in events.iter().enumerate() {
                    let b = out + 32 * i as u64;
                    m.write(b, &0u64.to_le_bytes().repeat(4))?;
                    m.set_u64(b, ev.0);
                    m.write(b + 8, &ev.1.to_le_bytes())?;
                    m.write(b + 10, &[ev.2, 0, 0, 0])?;
                    m.set_u64(b + 16, ev.3);
                }
                m.set_u32(nevents, events.len() as u32);
            }
            ok(E_SUCCESS)
        }
        // Batch mode: no event loop to let run; just return.
        "sched_yield" => ok(E_SUCCESS),
        // The kernel's exit: 0 power off, 1 halt, 2 restart, 253 panic.
        // Nothing may run after it, so this is a controlled trap the
        // runner turns into the process exit code.
        "proc_exit" => {
            // A machine-level exit, like the JS host: the process goes
            // with the kernel's code, whatever task called it.
            let code = arg32(args, 0);
            let msg = {
                let host = caller.data_mut();
                host.exit = Some(KernelExit { code });
                if code == EXIT_PANIC && !host.stderr_tail.is_empty() {
                    Some(
                        String::from_utf8_lossy(&host.stderr_tail)
                            .trim()
                            .to_string(),
                    )
                } else {
                    None
                }
            };
            if let Some(m) = msg {
                eprintln!("[host] kernel panic: {m}");
            }
            eprintln!(
                "ss-host: exit: code {code} ({reason}) after kernel request",
                reason = reason(code)
            );
            std::process::exit(code as i32)
        }
        other => Err(wasmtime::Error::msg(format!(
            "wasi_snapshot_preview1.{other} is not provided by this host"
        ))),
    }
}

// ---------------------------------------------------------------------------
// unkernel (task switching, snapshots and the CPU threads are traps: this
// host is single-threaded and has no JSPI; the device imports are the
// stubs of test/wasi-node.ts)
// ---------------------------------------------------------------------------

/// The console size the page uses (cols 80, rows 24), encoded as the JS
/// host encodes it (rows << 16 | cols).
const CONSOLE_SIZE: i64 = (24 << 16) | 80;

/// The no-device answers, by name (test/wasi-node.ts): -ENODEV where the
/// kernel tests for a device, 0 where it reads a size or a decision.
fn device_stub_value(name: &str) -> Option<i64> {
    match name {
        "wasm_driver_block_info"
        | "wasm_driver_block_submit"
        | "wasm_driver_net_init"
        | "wasm_driver_fb_init"
        | "wasm_driver_input_init"
        | "wasm_driver_sound_init"
        | "wasm_driver_vsock_init"
        | "wasm_driver_shm_init"
        | "wasm_driver_vsock_send"
        | "wasm_driver_virtio_set_features"
        | "wasm_driver_virtio_queue_set" => Some(-19), // -ENODEV
        "wasm_driver_block_reap"
        | "wasm_driver_net_rx_len"
        | "wasm_driver_net_recv"
        | "wasm_driver_net_send"
        | "wasm_driver_input_read"
        | "wasm_driver_sound_write"
        | "wasm_driver_vsock_rx_len"
        | "wasm_driver_vsock_recv"
        | "wasm_driver_vsock_keep"
        | "wasm_driver_shm_request"
        | "wasm_driver_virtio_init"
        | "wasm_driver_virtio_features"
        | "wasm_driver_virtio_queue_max"
        | "wasm_driver_virtio_interrupt"
        | "wasm_driver_fb_attach"
        | "wasm_driver_fb_mode" => Some(0),
        _ => None,
    }
}

/// The unkernel imports. `ret64` says the import's single result (if it
/// has one) is i64: the kernel is built wasm64 and lowered, so its
/// pointers and longs stay 64-bit even in the 32-bit module
/// (js/core/kernel.ts, Two builds).
pub fn unkernel_import(
    name: &str,
    ret64: bool,
    mut caller: Caller<'_, Host>,
    args: &[Val],
    results: &mut [Val],
) -> wasmtime::Result<()> {
    let mut set = |v: i64| {
        set_result(results, ret64, v);
        wasmtime::Result::Ok(())
    };
    let trap = |msg: &str| Err(wasmtime::Error::msg(msg.to_string()));
    match name {
        // The host's stack trace: none to give; a marker, like the JS
        // host gives its own (its Error().stack).
        "wasm_dump_stacktrace" => {
            let (buf, max) = (arg64(args, 0), arg64(args, 1));
            if max >= 2 {
                let marker = b"wasmtime host: no stack trace\0";
                let n = marker.len().min(max as usize - 1);
                let mut m = Mem::new(*caller.data().mem(), &mut caller);
                if m.write(buf, &marker[..n]).is_ok() {
                    let _ = m.write(buf + n as u64, b"\0");
                }
            }
            Ok(())
        }
        "wasm_driver_console_size" => set(CONSOLE_SIZE),
        "wasm_init_flag" => set(0),
        "wasm_cpu_count" => set(1),
        // SMP: this host is one CPU; a kernel that asks for more traps.
        "wasm_cpu_start" | "wasm_stack_drop" => trap("SMP is not supported by this host"),
        "wasm_snapshot_point" => trap("snapshots are not supported by this host"),
        // The task switch: park this task, run the next one
        // (NOTES.md, Runtime model). The value the call gets back (the
        // resuming task's pointer) is the import's result.
        "wasm_switch_to" => {
            let prev = arg64(args, 0);
            let next = arg64(args, 1);
            let is_new = arg64(args, 2) != 0;
            let prev_dead = arg64(args, 3) != 0;
            let v = switch_to(caller, prev, next, is_new, prev_dead)?;
            set(v)
        }
        // kwemu's JIT tier: not offered, so kwemu only interprets and
        // never calls the other two (js/core/jit.ts, test/wasi-node.ts).
        "kw_host_jit_caps" => set(0),
        "kw_host_jit_compile" | "kw_host_jit_free" => {
            trap("kw_host_jit_compile/free is not called with kw_host_jit_caps = 0")
        }
        // The device imports: no block, net, fb, input, sound, vsock, shm
        // or virtio device (test/wasi-node.ts).
        _ => {
            if let Some(v) = device_stub_value(name) {
                set(v)
            } else if name.starts_with("wasm_driver_") {
                // The void device calls (the kernel does not call them
                // without a device), answered like test/wasi-node.ts.
                Ok(())
            } else {
                trap(&format!("unkernel.{name} is not provided by this host"))
            }
        }
    }
}

fn set_result(results: &mut [Val], ret64: bool, v: i64) {
    if let Some(r) = results.first_mut() {
        *r = if ret64 {
            Val::I64(v)
        } else {
            Val::I32(v as i32)
        };
    }
}

// ---------------------------------------------------------------------------
// Registration and boot
// ---------------------------------------------------------------------------

fn default_value(gt: &GlobalType) -> Val {
    match gt.content() {
        ValType::I32 => Val::I32(0),
        ValType::I64 => Val::I64(0),
        ValType::F32 => Val::F32(0),
        ValType::F64 => Val::F64(0),
        ValType::Ref(rt) => match rt.heap_type() {
            HeapType::Func => Val::FuncRef(None),
            _ => Val::ExternRef(None),
        },
        _ => Val::I32(0),
    }
}

/// Register every import of the module: the WASI subset and the unkernel
/// namespace answered above, env.memory (defined by the caller) and, for
/// anything else, a trap naming itself (the JS host does the same for an
/// unresolved import).
fn register_imports(
    linker: &mut Linker<Host>,
    store: &mut Store<Host>,
    module: &Module,
) -> wasmtime::Result<()> {
    for imp in module.imports() {
        let (modname, name) = (imp.module().to_owned(), imp.name().to_owned());
        match imp.ty() {
            ExternType::Func(ft) => {
                let ret64 = matches!(ft.results().next(), Some(ValType::I64));
                match modname.as_str() {
                    WASI => {
                        let n_arg = name.clone();
                        linker.func_new(&modname, &n_arg, ft, move |c, a, r| {
                            wasi_import(&name, c, a, r)
                        })?;
                    }
                    UNKERNEL => {
                        let n_arg = name.clone();
                        linker.func_new(&modname, &n_arg, ft, move |c, a, r| {
                            unkernel_import(&name, ret64, c, a, r)
                        })?;
                    }
                    _ => {
                        let msg = format!("import {modname}.{name} is not provided by this host");
                        linker.func_new(&modname, &name, ft, move |_, _, _| {
                            Err(wasmtime::Error::msg(msg.clone()))
                        })?;
                    }
                }
            }
            ExternType::Memory(_) => {
                // env.memory is defined by the caller from the import.
            }
            ExternType::Table(tt) => {
                // The SMP kernel imports its table (the shared-memory
                // build); a null-initialized one of the imported type
                // suffices for a host that never uses it.
                let init = match tt.element().heap_type() {
                    HeapType::Func => Ref::Func(None),
                    _ => Ref::Extern(None),
                };
                let table = Table::new(&mut *store, tt.clone(), init)?;
                linker.define(&mut *store, &modname, &name, table)?;
            }
            ExternType::Global(gt) => {
                let mutability = gt.mutability();
                let global = Global::new(
                    &mut *store,
                    GlobalType::new(gt.content().clone(), mutability),
                    default_value(&gt),
                )?;
                linker.define(&mut *store, &modname, &name, global)?;
            }
            ExternType::Tag(t) => {
                // Control tags of the stack-switching proposal: an
                // empty one of the imported type satisfies the import.
                let tag = Tag::new(&mut *store, &t)?;
                linker.define(&mut *store, &modname, &name, tag)?;
            }
        }
    }
    Ok(())
}

fn global_addr(store: &mut Store<Host>, instance: &wasmtime::Instance, name: &str) -> Option<u64> {
    let g = instance.get_global(&mut *store, name)?;
    match g.get(&mut *store) {
        Val::I32(x) => Some(x as u64),
        Val::I64(x) => Some(x as u64),
        _ => None,
    }
}

/// The C string at a global-exported address (the kernel's linux_banner).
fn cstr_at(mem: &Memory, store: &Store<Host>, addr: u64) -> Option<String> {
    let mut buf = vec![0u8; 512];
    mem.read(store, addr as usize, &mut buf).ok()?;
    let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    let s = String::from_utf8_lossy(&buf[..end]).trim().to_string();
    if s.is_empty() {
        None
    } else {
        Some(s)
    }
}

fn reason(code: u32) -> &'static str {
    match code {
        0 => "power off",
        1 => "halt",
        2 => "restart",
        EXIT_PANIC => "panic",
        _ => "exit",
    }
}

fn human(d: Duration) -> String {
    let s = d.as_secs_f64();
    if s >= 100.0 {
        format!("{:.0} s", s)
    } else {
        format!("{:.2} s", s)
    }
}

/// Boot the kernel described by `opts` and run it to its exit.
///
/// Returns the process exit code: the kernel's (proc_exit's code) on an
/// orderly exit, 1 for a host-side failure (file, module, memory), 255 for
/// a fatal one (a trap that is not the exit, _start returning).
pub fn run(opts: &RunOptions) -> i32 {
    // The kernel module.
    let bytes = match fs::read(&opts.kernel) {
        Ok(b) => b,
        Err(e) => {
            eprintln!(
                "ss-host: cannot read {} ({e}); build it first (kernel/build.sh all)",
                opts.kernel.display()
            );
            return 1;
        }
    };

    // The bundle's sections (or the --initrd / --cmdline overrides).
    let secs = custom_sections(&bytes).unwrap_or_default();
    let section = |name: &str| {
        secs.iter()
            .find(|(n, _)| n == name)
            .map(|(_, r)| bytes[r.clone()].to_vec())
            .unwrap_or_default()
    };
    let initrd = match &opts.initrd {
        Some(p) => match fs::read(p) {
            Ok(b) => b,
            Err(e) => {
                eprintln!("ss-host: cannot read {} ({e})", p.display());
                return 1;
            }
        },
        None => section("unkernel.initrd"),
    };
    let cmdline = match &opts.cmdline {
        Some(c) => c.clone(),
        None => String::from_utf8_lossy(&section("unkernel.cmdline")).into_owned(),
    };

    // The features the module declares (its target_features section), so
    // the engine accepts it: memory64 and the threads/atomics builds.
    let feats = target_features(&bytes);
    let mut config = Config::default();
    // Task switching (NOTES.md): continuations and the AArch64
    // stack_switch primitive; off, the raw stack API below is unavailable.
    config.wasm_stack_switching(true);
    if feats.get("memory64").copied().unwrap_or(false) {
        config.wasm_memory64(true);
    }
    if feats.get("threads").copied().unwrap_or(false)
        || feats.get("atomics").copied().unwrap_or(false)
    {
        config.wasm_threads(true);
    }
    let engine = match Engine::new(&config) {
        Ok(e) => e,
        Err(e) => {
            eprintln!("ss-host: cannot create the engine ({e})");
            return 1;
        }
    };
    let module = match Module::new(&engine, &bytes) {
        Ok(m) => m,
        Err(e) => {
            eprintln!("ss-host: cannot compile {} ({e})", opts.kernel.display());
            return 1;
        }
    };

    // The imported memory, from the module's own memory import (the kernel
    // sizes its RAM from it at boot; it never grows).
    let Some(imp) = module
        .imports()
        .find(|i| matches!(i.ty(), ExternType::Memory(_)))
    else {
        eprintln!("ss-host: the kernel must import its memory (env.memory)");
        return 1;
    };
    let mty = match imp.ty() {
        ExternType::Memory(t) => t,
        _ => unreachable!(),
    };
    const PAGE: u64 = 65536;
    let want_pages = opts.memory_mib * (1024 * 1024 / PAGE);
    let min = mty.minimum();
    let max = mty.maximum();
    if want_pages < min {
        eprintln!(
            "ss-host: {} needs at least {} MiB (the module's minimum); asked for {} MiB",
            opts.kernel.display(),
            min * PAGE / (1024 * 1024),
            opts.memory_mib
        );
        return 1;
    }
    if let Some(mx) = max {
        if want_pages > mx {
            eprintln!(
                "ss-host: the module caps memory at {} MiB; asked for {} MiB",
                mx * PAGE / (1024 * 1024),
                opts.memory_mib
            );
            return 1;
        }
    }
    let kind = format!(
        "{}-bit{}",
        if mty.is_64() { "64" } else { "32" },
        if mty.is_shared() { ", shared" } else { "" }
    );
    let ty = match MemoryType::builder()
        .memory64(mty.is_64())
        .shared(mty.is_shared())
        .min(want_pages)
        // Fixed size, like the JS host (initial == maximum): a module that
        // caps its memory keeps the cap (a shared memory must have one).
        .max(match max {
            Some(_) => Some(want_pages),
            None => None,
        })
        .build()
    {
        Ok(ty) => ty,
        Err(e) => {
            eprintln!("ss-host: cannot build the memory type ({e})");
            return 1;
        }
    };

    // The arguments are what the JS host passes: ["vmlinux", cmdline].
    let args = if cmdline.is_empty() {
        vec![b"vmlinux\0".to_vec()]
    } else {
        vec![b"vmlinux\0".to_vec(), format!("{cmdline}\0").into_bytes()]
    };
    let mut store = Store::new(&engine, Host::new(args, initrd.clone()));
    let memory = match Memory::new(&mut store, ty) {
        Ok(m) => m,
        Err(e) => {
            eprintln!(
                "ss-host: cannot allocate {} MiB of {} memory ({e})",
                opts.memory_mib, kind
            );
            return 1;
        }
    };
    store.data_mut().memory = Some(memory);
    let initrd_desc = if initrd.is_empty() {
        "no initrd".to_string()
    } else {
        format!("initrd {} KiB", initrd.len() / 1024)
    };
    eprintln!(
        "ss-host: {} ({kind}, {} MiB fixed, {initrd_desc})",
        opts.kernel.display(),
        opts.memory_mib
    );

    // The imports.
    let mut linker = Linker::new(&engine);
    if let Err(e) = linker.define(&mut store, "env", "memory", memory) {
        eprintln!("ss-host: cannot define env.memory ({e})");
        return 1;
    }
    if let Err(e) = register_imports(&mut linker, &mut store, &module) {
        eprintln!("ss-host: {e}");
        return 1;
    }

    // Instantiate (the module's start function, if it has one, runs here:
    // the shared-memory build's __wasm_init_memory).
    let instance = match linker.instantiate(&mut store, &module) {
        Ok(i) => i,
        Err(e) => {
            eprintln!("ss-host: instantiation failed ({e})");
            return 1;
        }
    };

    // The initrd is copied into memory top-down at boot: refuse early if it
    // could not leave the kernel 32 MiB (js/core/kernel.ts, boot()).
    if !initrd.is_empty() {
        let mem_bytes = want_pages * PAGE;
        if let Some(end) = global_addr(&mut store, &instance, "_end") {
            let start = ((mem_bytes - initrd.len() as u64) / 4096) * 4096;
            if start < end + 32 * 1024 * 1024 {
                eprintln!(
                    "ss-host: not enough memory for the {} KiB initrd (have {} MiB, need at least {} MiB)",
                    initrd.len() / 1024,
                    mem_bytes / (1024 * 1024),
                    (end + 32 * 1024 * 1024 + initrd.len() as u64 + (1024 * 1024 - 1)) / (1024 * 1024)
                );
                return 1;
            }
        }
    }

    let Some(start) = instance.get_func(&mut store, "_start") else {
        eprintln!("ss-host: the module has no _start export");
        return 1;
    };

    // The boot: _start runs the kernel until proc_exit (a trap here) or,
    // fatally, returns. The console is whatever fd_write sends to stdout.
    let t0 = Instant::now();
    let r = start.call(&mut store, &[], &mut []);
    let elapsed = t0.elapsed();

    match &r {
        Ok(()) => {
            eprintln!("ss-host: fatal: _start returned (the kernel ran past its exit)");
            eprintln!(
                "ss-host: exit: unexpected (code 255) after {} ({} MiB)",
                human(elapsed),
                opts.memory_mib
            );
            255
        }
        Err(e) => {
            if let Some(ke) = e.downcast_ref::<KernelExit>() {
                let banner = global_addr(&mut store, &instance, "linux_banner")
                    .and_then(|a| cstr_at(store.data().mem(), &store, a));
                if let Some(b) = banner {
                    eprintln!("ss-host: {b}");
                }
                eprintln!(
                    "ss-host: exit: code {} ({}) after {} ({} MiB)",
                    ke.code,
                    reason(ke.code),
                    human(elapsed),
                    opts.memory_mib
                );
                ke.code as i32
            } else {
                eprintln!("ss-host: fatal: wasm trap: {}", e.root_cause());
                eprintln!(
                    "ss-host: exit: trap (code 255) after {} ({} MiB)",
                    human(elapsed),
                    opts.memory_mib
                );
                255
            }
        }
    }
}
