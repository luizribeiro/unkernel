// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (c) 2026 Luiz Ribeiro
//! Guest kwwasi v2 service. All filesystem requests go back to the guest
//! process that connected to port 1021; the worker receives no host preopens.

use crate::{Command, ExecOptions, Runtime, Vm};
use anyhow::{Context, Result, bail, ensure};
use std::sync::mpsc::{Receiver, SyncSender, TryRecvError, sync_channel};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use wasmtime::{Config, Engine, OptLevel};

mod wasi_program;

const PORT: u32 = 1021;
const START: u32 = 1;
const REPLY: u32 = 2;
const EXIT: u32 = 3;
const MODULE: u32 = 4;
const DATA: u32 = 5;
const END: u32 = 6;
const MAX_MODULE: usize = 8 * 1024 * 1024;
const MAX_FRAME: usize = 256 * 1024;
const IO_CHUNK: u32 = 65536;
const MAX_SESSIONS: usize = 2;
const AGAIN: u32 = 11;
const RUN_TIMEOUT: Duration = Duration::from_secs(30);

struct Metadata {
    args: Vec<Vec<u8>>,
    env: Vec<Vec<u8>>,
    module_bytes: usize,
}

impl Metadata {
    fn parse(mut bytes: &[u8]) -> Result<Self> {
        let version = take_u32(&mut bytes)?;
        let argc = take_u32(&mut bytes)?;
        let envc = take_u32(&mut bytes)?;
        let preopens = take_u32(&mut bytes)?;
        ensure!(
            version == 2,
            "unsupported kwwasi protocol version {version}"
        );
        ensure!(
            argc <= 4096 && envc <= 4096 && preopens == 1,
            "unsupported kwwasi argument, environment or preopen count"
        );
        let identity = take(&mut bytes, 48)?;
        let module_bytes = usize::try_from(u64::from_le_bytes(identity[..8].try_into()?))?;
        ensure!(
            (8..=MAX_MODULE).contains(&module_bytes),
            "kwwasi module size is outside the host limit"
        );
        let args = parse_strings(&mut bytes, argc)?;
        let env = parse_strings(&mut bytes, envc)?;
        ensure!(
            take_u32(&mut bytes)? == 3 && take_string(&mut bytes)? == b"/" && bytes.is_empty(),
            "kwwasi must preopen guest root at descriptor 3"
        );
        Ok(Self {
            args,
            env,
            module_bytes,
        })
    }
}

fn take<'a>(bytes: &mut &'a [u8], n: usize) -> Result<&'a [u8]> {
    let (head, tail) = bytes
        .split_at_checked(n)
        .context("truncated kwwasi frame")?;
    *bytes = tail;
    Ok(head)
}

fn take_u32(bytes: &mut &[u8]) -> Result<u32> {
    Ok(u32::from_le_bytes(take(bytes, 4)?.try_into()?))
}

fn take_string<'a>(bytes: &mut &'a [u8]) -> Result<&'a [u8]> {
    let n = take_u32(bytes)? as usize;
    take(bytes, n)
}

fn parse_strings(bytes: &mut &[u8], n: u32) -> Result<Vec<Vec<u8>>> {
    (0..n)
        .map(|_| {
            let string = take_string(bytes)?;
            ensure!(!string.contains(&0), "embedded NUL in kwwasi metadata");
            Ok(string.to_vec())
        })
        .collect()
}

enum Message {
    Request {
        op: u32,
        bytes: Vec<u8>,
        reply: SyncSender<Vec<u8>>,
    },
    Exit {
        code: u32,
        message: String,
    },
}

enum Phase {
    Start,
    Upload {
        metadata: Metadata,
        binary: Vec<u8>,
    },
    Run {
        messages: Receiver<Message>,
        expecting: Option<SyncSender<Vec<u8>>>,
    },
    Closing,
}

struct Session {
    socket: u32,
    phase: Phase,
    deadline: Instant,
    incoming: Vec<u8>,
    outgoing: Vec<u8>,
    sent: usize,
}

impl Session {
    fn new(socket: u32) -> Self {
        Self {
            socket,
            phase: Phase::Start,
            deadline: Instant::now() + RUN_TIMEOUT,
            incoming: Vec::new(),
            outgoing: Vec::new(),
            sent: 0,
        }
    }

    fn send(&mut self, op: u32, bytes: &[u8]) {
        self.outgoing.clear();
        self.outgoing.extend(op.to_le_bytes());
        self.outgoing.extend((bytes.len() as u32).to_le_bytes());
        self.outgoing.extend(bytes);
        self.sent = 0;
    }

    fn exit(&mut self, code: u32, message: &str) {
        let mut payload = code.to_le_bytes().to_vec();
        let message = message.as_bytes();
        payload.extend(&message[..message.len().min(1024)]);
        self.send(EXIT, &payload);
        self.phase = Phase::Closing;
        self.deadline = Instant::now() + Duration::from_secs(1);
    }

    fn frame(&mut self) -> Result<Option<(u32, Vec<u8>)>> {
        if self.incoming.len() < 8 {
            return Ok(None);
        }
        let mut bytes = self.incoming.as_slice();
        let op = take_u32(&mut bytes)?;
        let len = take_u32(&mut bytes)? as usize;
        ensure!(len <= MAX_FRAME, "oversized kwwasi frame");
        if bytes.len() < len {
            return Ok(None);
        }
        let payload = bytes[..len].to_vec();
        self.incoming.drain(..8 + len);
        Ok(Some((op, payload)))
    }

    fn handle(
        &mut self,
        op: u32,
        bytes: Vec<u8>,
        engine: &Engine,
        workers: &mut Vec<JoinHandle<()>>,
    ) -> Result<()> {
        match &mut self.phase {
            Phase::Start if op == START => {
                let metadata = Metadata::parse(&bytes)?;
                let binary = Vec::with_capacity(metadata.module_bytes);
                self.phase = Phase::Upload { metadata, binary };
                self.send(MODULE, &1u32.to_le_bytes());
            }
            Phase::Upload { metadata, binary } if op == DATA => {
                ensure!(
                    !bytes.is_empty() && binary.len() + bytes.len() <= metadata.module_bytes,
                    "kwwasi module transfer exceeds its declared size"
                );
                binary.extend(bytes);
            }
            Phase::Upload { metadata, binary } if op == END => {
                ensure!(
                    bytes.len() == 48
                        && binary.len() == metadata.module_bytes
                        && binary.starts_with(b"\0asm\x01\0\0\0"),
                    "incomplete or invalid kwwasi module"
                );
                ensure!(workers.len() < MAX_SESSIONS, "kwwasi worker limit reached");
                let Phase::Upload { metadata, binary } =
                    std::mem::replace(&mut self.phase, Phase::Closing)
                else {
                    unreachable!();
                };
                let (send, receive) = sync_channel(1);
                let engine = engine.clone();
                let deadline = self.deadline;
                let worker = thread::Builder::new()
                    .name("unkernel-kwwasi".into())
                    .spawn(move || {
                        let (code, message) =
                            wasi_program::run(&engine, &binary, metadata, &send, deadline);
                        let _ = send.send(Message::Exit { code, message });
                    })?;
                workers.push(worker);
                self.phase = Phase::Run {
                    messages: receive,
                    expecting: None,
                };
            }
            Phase::Run { expecting, .. } if op == REPLY && bytes.len() >= 4 => {
                let reply = expecting.take().context("unexpected kwwasi reply")?;
                reply
                    .send(bytes)
                    .context("kwwasi worker ended before its reply")?;
            }
            _ => bail!("unexpected kwwasi operation {op}"),
        }
        Ok(())
    }

    // Drive at most one transport read/write per pass, preserving partial
    // frames and leaving the main guest able to service concurrent programs.
    fn pump(
        &mut self,
        vm: &mut Vm,
        engine: &Engine,
        workers: &mut Vec<JoinHandle<()>>,
    ) -> Result<bool> {
        if Instant::now() >= self.deadline {
            if matches!(self.phase, Phase::Closing)
                || (self.sent != 0 && self.sent < self.outgoing.len())
            {
                return Ok(false);
            }
            self.exit(134, "kwwasi: execution deadline exceeded\n");
        }
        if self.sent < self.outgoing.len() {
            return match vm.socket_write(self.socket, &self.outgoing[self.sent..])? {
                Ok(n) => {
                    self.sent += n as usize;
                    Ok(true)
                }
                Err(AGAIN) => Ok(true),
                Err(_) => Ok(false),
            };
        }
        if matches!(self.phase, Phase::Closing) {
            return Ok(false);
        }
        if let Phase::Run {
            messages,
            expecting,
        } = &mut self.phase
        {
            match messages.try_recv() {
                Ok(Message::Request { op, bytes, reply }) => {
                    ensure!(expecting.is_none(), "duplicate kwwasi worker request");
                    *expecting = Some(reply);
                    self.send(op, &bytes);
                    return Ok(true);
                }
                Ok(Message::Exit { code, message }) => {
                    self.exit(code, &message);
                    return Ok(true);
                }
                Err(TryRecvError::Disconnected) => {
                    self.exit(134, "kwwasi: worker ended\n");
                    return Ok(true);
                }
                Err(TryRecvError::Empty) => (),
            }
        }
        let frame = match self.frame()? {
            Some(frame) => Some(frame),
            None => match vm.socket_read(self.socket, IO_CHUNK)? {
                Ok(bytes) if !bytes.is_empty() => {
                    self.incoming.extend(bytes);
                    self.frame()?
                }
                Err(AGAIN) => None,
                _ => return Ok(false),
            },
        };
        if let Some((op, bytes)) = frame {
            self.handle(op, bytes, engine, workers)?;
        }
        Ok(true)
    }
}

pub(crate) struct WasiService {
    engine: Engine,
    sessions: Vec<Session>,
    workers: Vec<JoinHandle<()>>,
}

impl WasiService {
    fn reap_workers(&mut self) {
        let mut index = 0;
        while index < self.workers.len() {
            if self.workers[index].is_finished() {
                // A finished handle must be joined instead of detached. A
                // worker panic is already reported by its disconnected session.
                let _ = self.workers.swap_remove(index).join();
            } else {
                index += 1;
            }
        }
    }

    fn pump(&mut self, vm: &mut Vm) -> Result<()> {
        self.reap_workers();
        if self.sessions.len() < MAX_SESSIONS {
            match vm.socket_accept(PORT)? {
                Ok(socket) => self.sessions.push(Session::new(socket)),
                Err(AGAIN) => (),
                Err(errno) => bail!("accept kwwasi connection: socket errno {errno}"),
            }
        }
        self.sessions.retain_mut(|session| {
            match session.pump(vm, &self.engine, &mut self.workers) {
                Ok(true) => true,
                Ok(false) => {
                    // A full vsock queue can temporarily backpressure the final close.
                    session.phase = Phase::Closing;
                    session.outgoing.clear();
                    session.sent = 0;
                    matches!(vm.close_wasi_socket(session.socket), Ok(Err(AGAIN)))
                }
                Err(error) => {
                    session.exit(126, &format!("kwwasi: {error}\n"));
                    true
                }
            }
        });
        Ok(())
    }
}

impl Vm {
    /// Stop an idle kwwasi listener and join its finished execution workers.
    /// Active sessions are preserved and return an error; drive step() until
    /// they finish, then retry. The VM can re-enable the service or snapshot.
    pub fn disable_wasi_programs(&mut self) -> Result<()> {
        if self.wasi_service.is_none() {
            return Ok(());
        }
        // Accept queued guest connections before testing idleness, so an
        // incoming request is never silently discarded as part of shutdown.
        self.service_wasi()?;
        let service = self.wasi_service.as_mut().unwrap();
        service.reap_workers();
        ensure!(
            service.sessions.is_empty() && service.workers.is_empty(),
            "kwwasi service has active sessions or workers; drive step() until idle"
        );
        match self.socket_accept(PORT)? {
            Ok(socket) => {
                self.wasi_service
                    .as_mut()
                    .unwrap()
                    .sessions
                    .push(Session::new(socket));
                bail!("kwwasi service has a queued guest connection; drive step() until idle");
            }
            Err(AGAIN | 9) => (),
            Err(errno) => bail!("inspect idle kwwasi listener: errno {errno}"),
        }
        match self.socket_unlisten(PORT)? {
            Ok(()) | Err(9) => (),
            Err(errno) => bail!("stop kwwasi listener: errno {errno}"),
        }
        self.wasi_service = None;
        Ok(())
    }

    /// Offer the guest kwwasi interpreter an isolated WASI Preview 1 engine.
    pub fn enable_wasi_programs(&mut self) -> Result<()> {
        ensure!(
            self.wasi_service.is_none(),
            "kwwasi service is already enabled"
        );
        let mut config = Config::new();
        config
            .consume_fuel(true)
            .cranelift_opt_level(OptLevel::None);
        let engine = Engine::new(&config)?;
        self.socket_listen(PORT)?
            .map_err(|errno| anyhow::anyhow!("listen on kwwasi port: errno {errno}"))?;
        self.wasi_service = Some(WasiService {
            engine,
            sessions: Vec::new(),
            workers: Vec::new(),
        });
        Ok(())
    }

    pub(crate) fn service_wasi(&mut self) -> Result<()> {
        if let Some(mut service) = self.wasi_service.take() {
            let result = service.pump(self);
            self.wasi_service = Some(service);
            result?;
        }
        Ok(())
    }

    fn close_wasi_socket(&mut self, socket: u32) -> Result<Result<(), u32>> {
        self.budget()?;
        Ok(self
            .guest
            .unkernel_vm_vm()
            .call_socket_close(&mut self.store, socket)?)
    }
}

pub fn verify_guest_wasi(runtime: &Runtime, binary: &[u8], timeout: Duration) -> Result<()> {
    let mut vm = runtime.instantiate()?;
    vm.enable_wasi_programs()?;
    vm.boot()?;
    vm.write_file("/tmp/guest-test.wasm", binary, timeout)?;
    let options = ExecOptions {
        timeout,
        ..Default::default()
    };
    let output = vm.exec(
        &Command::shell("chmod +x /tmp/guest-test.wasm && /tmp/guest-test.wasm"),
        b"guest input\n",
        &options,
    )?;
    ensure!(
        output.status.code() == 7 && output.stdout == b"guest input\n" && output.stderr.is_empty(),
        "WASI command did not forward inherited descriptors: {:?}",
        output
    );
    let saved = vm.read_file("/tmp/guest-wasi-result", 128, timeout)?;
    ensure!(
        saved == b"guest input\n",
        "WASI command did not write through the guest filesystem"
    );
    let mut waiting = vm.spawn(&Command::new(["/tmp/guest-test.wasm"]), &options)?;
    let active_deadline = Instant::now() + timeout;
    loop {
        ensure!(
            Instant::now() < active_deadline,
            "WASI worker did not start"
        );
        if vm
            .wasi_service
            .as_ref()
            .is_some_and(|service| !service.workers.is_empty())
        {
            break;
        }
        vm.step()?;
        thread::sleep(Duration::from_millis(1));
    }
    ensure!(
        vm.disable_wasi_programs().is_err() && vm.wasi_service.is_some(),
        "stopping an active WASI listener discarded its worker"
    );
    ensure!(
        waiting.write_stdin(b"guest input\n")? == 12,
        "WASI input queue stalled"
    );
    waiting.close_stdin()?;
    loop {
        ensure!(
            Instant::now() < active_deadline,
            "WASI worker did not finish after stdin"
        );
        if waiting.poll(&mut vm)?.is_some() {
            break;
        }
        vm.step()?;
        thread::sleep(Duration::from_millis(1));
    }
    ensure!(
        waiting.status().is_some_and(|status| status.code() == 7)
            && waiting.stdout() == b"guest input\n"
            && waiting.stderr().is_empty(),
        "active-listener stop disturbed the running WASI command"
    );
    let deadline = Instant::now() + timeout;
    loop {
        match vm.disable_wasi_programs() {
            Ok(()) => break,
            Err(error) if Instant::now() >= deadline => return Err(error),
            Err(_) => {
                vm.step()?;
                thread::sleep(Duration::from_millis(1));
            }
        }
    }
    ensure!(vm.wasi_service.is_none(), "kwwasi service was not released");
    // Rebinding checks that listener ownership was released, and stopping an
    // already disabled service remains harmless.
    vm.disable_wasi_programs()?;
    vm.enable_wasi_programs()?;
    vm.disable_wasi_programs()?;
    for _ in 0..8 {
        vm.step()?;
    }
    let directory = tempfile::tempdir()?;
    vm.save_snapshot(directory.path().join("quiescent.snapshot"))?;
    vm.shutdown()?;
    Ok(())
}
