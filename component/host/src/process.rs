// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (c) 2026 Luiz Ribeiro
//! kwtty version 1 on pipes, over the component's bounded vsock streams.
use crate::{StepResult, Vm};
use anyhow::{Result, bail, ensure};
use std::collections::VecDeque;
use std::time::{Duration, Instant};

pub const MAX_FILE_BYTES: usize = 4 * 1024 * 1024;
pub const MAX_OUTPUT_BYTES: usize = 8 * 1024 * 1024;
const MAX_PENDING_INPUT: usize = 65536;
const MAX_FRAME: usize = 65535;
const DATA_SIZE: usize = 4096;
const EAGAIN: u32 = 11;

#[derive(Clone, Debug)]
pub struct Command {
    pub argv: Vec<String>,
    /// None selects the image's default account, matching the JS SDK.
    pub user: Option<String>,
    /// Overrides guest account defaults; this is not an empty environment.
    pub env: Vec<(String, String)>,
    pub cwd: Option<String>,
}
impl Command {
    pub fn new(argv: impl IntoIterator<Item = impl Into<String>>) -> Self {
        Self {
            argv: argv.into_iter().map(Into::into).collect(),
            user: None,
            env: Vec::new(),
            cwd: None,
        }
    }
    pub fn shell(script: impl Into<String>) -> Self {
        Self::new([
            "/bin/busybox".to_owned(),
            "sh".to_owned(),
            "-c".to_owned(),
            script.into(),
        ])
    }
    fn open_frame(&self) -> Result<Vec<u8>> {
        ensure!(
            !self.argv.is_empty() && !self.argv[0].is_empty(),
            "command argv must name a program"
        );
        let mut payload = vec![1, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        option(&mut payload, 0x85, &[])?; // PIPES, critical.
        let user = self.user.as_deref().unwrap_or("");
        ensure!(user.len() <= 64, "user is longer than 64 bytes");
        let user_tag = if matches!(user, "" | "root" | "0") {
            7
        } else {
            0x87
        };
        option(&mut payload, user_tag, user.as_bytes())?;
        for arg in &self.argv {
            option(&mut payload, 0x83, arg.as_bytes())?;
        }
        for (key, value) in &self.env {
            ensure!(
                !key.is_empty() && !key.contains('='),
                "invalid environment key"
            );
            option(&mut payload, 2, format!("{key}={value}").as_bytes())?;
        }
        if let Some(cwd) = &self.cwd {
            ensure!(!cwd.is_empty(), "cwd must not be empty");
            option(&mut payload, 0x84, cwd.as_bytes())?;
        }
        frame(1, &payload)
    }
}

fn option(output: &mut Vec<u8>, tag: u8, value: &[u8]) -> Result<()> {
    ensure!(
        !value.contains(&0),
        "kwtty arguments cannot contain NUL bytes"
    );
    ensure!(
        value.len() <= MAX_FRAME && output.len() + value.len() + 3 <= MAX_FRAME,
        "kwtty OPEN exceeds 65535 bytes"
    );
    output.push(tag);
    output.extend((value.len() as u16).to_le_bytes());
    output.extend(value);
    Ok(())
}

fn frame(kind: u8, payload: &[u8]) -> Result<Vec<u8>> {
    ensure!(
        payload.len() <= MAX_FRAME,
        "kwtty frame exceeds 65535 bytes"
    );
    let mut bytes = Vec::with_capacity(payload.len() + 4);
    bytes.extend([kind, 1]);
    bytes.extend((payload.len() as u16).to_le_bytes());
    bytes.extend(payload);
    Ok(bytes)
}

fn group_command(command: &Command) -> Command {
    // kwtty calls setsid before exec. Keep the supervisor alive until it sends
    // the group signal itself; an unrelated process can never reuse that pgid.
    const SUPERVISOR: &str = "read -r p comm state parent group rest < /proc/$$/stat; [ \"$p\" = \"$$\" ] && [ \"$group\" = \"$$\" ] || exit 125; trap '/bin/busybox kill -KILL -- -$$' USR1; \"$@\" <&0 & child=$!; wait \"$child\"; exit $?";
    let mut argv = vec![
        "/bin/busybox".into(),
        "sh".into(),
        "-c".into(),
        SUPERVISOR.into(),
        "kwtty-supervisor".into(),
    ];
    argv.extend(command.argv.iter().cloned());
    Command {
        argv,
        user: command.user.clone(),
        env: command.env.clone(),
        cwd: command.cwd.clone(),
    }
}

#[derive(Clone, Debug)]
pub struct ExecOptions {
    pub timeout: Duration,
    /// Combined stdout and stderr cap; exceeding it closes the session.
    pub output_limit: usize,
    /// Optional cancellation deadline, after the process has opened.
    pub cancel_after: Option<Duration>,
    /// A shell supervisor checks its session's pid/pgid and kills its own
    /// process group on cancellation. Natural child signals then use the
    /// shell's conventional 128+signal exit code. Also enabled by cancel_after.
    pub group_cancellation: bool,
    /// Upper bound per socket call. Small values also exercise split frames.
    pub io_chunk_bytes: usize,
}
impl Default for ExecOptions {
    fn default() -> Self {
        Self {
            timeout: Duration::from_secs(180),
            output_limit: MAX_OUTPUT_BYTES,
            cancel_after: None,
            group_cancellation: false,
            io_chunk_bytes: 65536,
        }
    }
}
impl ExecOptions {
    fn validate(&self) -> Result<()> {
        ensure!(
            (1..=MAX_OUTPUT_BYTES).contains(&self.output_limit),
            "output limit must be 1..={MAX_OUTPUT_BYTES}"
        );
        ensure!(
            (1..=65536).contains(&self.io_chunk_bytes),
            "I/O chunk must be 1..=65536"
        );
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExitStatus {
    Exited(u8),
    Signaled { signal: u8, core_dumped: bool },
}
impl ExitStatus {
    pub fn code(self) -> i32 {
        match self {
            Self::Exited(code) => code as i32,
            Self::Signaled { signal, .. } => 128 + signal as i32,
        }
    }
    pub fn success(self) -> bool {
        self == Self::Exited(0)
    }
}

#[derive(Debug)]
pub struct ProcessOutput {
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub status: ExitStatus,
    pub cancelled: bool,
}

/// A failed collection retains bounded binary output for callers to inspect.
#[derive(Debug)]
pub struct ProcessFailure {
    pub cause: anyhow::Error,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub status: Option<ExitStatus>,
    pub cancelled: bool,
}
impl std::fmt::Display for ProcessFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} (captured {} stdout bytes, {} stderr bytes)",
            self.cause,
            self.stdout.len(),
            self.stderr.len()
        )
    }
}
impl std::error::Error for ProcessFailure {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.cause.as_ref())
    }
}

struct Pending {
    bytes: Vec<u8>,
    offset: usize,
}

/// One process session. Poll it while driving `Vm::step`; finish or close every
/// session before discarding its handle. `Vm::exec` handles cleanup automatically.
pub struct Process {
    socket: Option<u32>,
    pending: VecDeque<Pending>,
    incoming: Vec<u8>,
    pub pid: Option<u32>,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    status: Option<ExitStatus>,
    stdin_closed: bool,
    cancelled: bool,
    output_limit: usize,
    io_chunk: usize,
    group_cancellation: bool,
}
impl Process {
    fn new(socket: u32, open: Vec<u8>, options: &ExecOptions) -> Self {
        Self {
            socket: Some(socket),
            pending: VecDeque::from([Pending {
                bytes: open,
                offset: 0,
            }]),
            incoming: Vec::new(),
            pid: None,
            stdout: Vec::new(),
            stderr: Vec::new(),
            status: None,
            stdin_closed: false,
            cancelled: false,
            output_limit: options.output_limit,
            io_chunk: options.io_chunk_bytes,
            group_cancellation: options.group_cancellation || options.cancel_after.is_some(),
        }
    }
    fn queue(&mut self, kind: u8, data: &[u8]) -> Result<()> {
        self.pending.push_back(Pending {
            bytes: frame(kind, data)?,
            offset: 0,
        });
        Ok(())
    }
    /// Accepts only bytes that fit the bounded frame queue. Retry after polling.
    pub fn write_stdin(&mut self, bytes: &[u8]) -> Result<usize> {
        ensure!(
            !self.stdin_closed && self.status.is_none(),
            "process stdin is closed"
        );
        let queued: usize = self.pending.iter().map(|p| p.bytes.len() - p.offset).sum();
        let count = bytes
            .len()
            .min(DATA_SIZE)
            .min(MAX_PENDING_INPUT.saturating_sub(queued + 4));
        if count > 0 {
            self.queue(2, &bytes[..count])?;
        }
        Ok(count)
    }
    pub fn close_stdin(&mut self) -> Result<()> {
        if !self.stdin_closed && self.status.is_none() {
            self.queue(7, &[])?;
            self.stdin_closed = true;
        }
        Ok(())
    }
    /// Kills through kwtty, retaining EXIT status and output. With
    /// group_cancellation, the guarded supervisor kills its complete group.
    pub fn cancel(&mut self) -> Result<()> {
        if self.cancelled || self.status.is_some() {
            return Ok(());
        }
        self.cancelled = true;
        self.stdin_closed = true;
        // Complete a partially written frame, but discard other queued stdin so
        // cancellation is not hidden behind megabytes of unsent input.
        let partial = self
            .pending
            .pop_front()
            .filter(|pending| pending.offset > 0);
        self.pending.clear();
        if let Some(partial) = partial {
            self.pending.push_back(partial);
        }
        self.queue(
            6,
            if self.group_cancellation {
                b"USR1"
            } else {
                b"KILL"
            },
        )
    }
    pub fn stdout(&self) -> &[u8] {
        &self.stdout
    }
    pub fn stderr(&self) -> &[u8] {
        &self.stderr
    }
    pub fn status(&self) -> Option<ExitStatus> {
        self.status
    }
    pub fn take_stdout(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.stdout)
    }
    pub fn take_stderr(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.stderr)
    }
    pub fn close(&mut self, vm: &mut Vm) -> Result<()> {
        if let Some(socket) = self.socket.take() {
            vm.socket_close(socket)?;
        }
        Ok(())
    }
    pub fn poll(&mut self, vm: &mut Vm) -> Result<Option<ExitStatus>> {
        let result = self.pump(vm);
        if result.is_err() || self.status.is_some() {
            let close = self.close(vm);
            if result.is_ok() {
                close?;
            }
        }
        result?;
        Ok(self.status)
    }
    fn pump(&mut self, io: &mut impl Transport) -> Result<()> {
        let Some(socket) = self.socket else {
            return Ok(());
        };
        for _ in 0..32 {
            let Some(pending) = self.pending.front_mut() else {
                break;
            };
            let end = pending.bytes.len().min(pending.offset + self.io_chunk);
            match io.write(socket, &pending.bytes[pending.offset..end])? {
                Ok(0) | Err(EAGAIN) => break,
                Ok(n) => {
                    ensure!(
                        n as usize <= end - pending.offset,
                        "invalid socket write count"
                    );
                    pending.offset += n as usize;
                    if pending.offset == pending.bytes.len() {
                        self.pending.pop_front();
                    }
                }
                Err(32 | 104) => {
                    // The child may finish before consuming its stdin. Its
                    // EXIT frame can still be queued on the receive side.
                    self.pending.clear();
                    self.stdin_closed = true;
                    break;
                }
                Err(errno) if self.status.is_some() => {
                    let _ = errno;
                    break;
                }
                Err(errno) => bail!("kwtty socket write errno {errno}"),
            }
        }
        for _ in 0..32 {
            match io.read(socket, self.io_chunk as u32)? {
                Ok(bytes) if bytes.is_empty() => {
                    ensure!(
                        self.incoming.is_empty() && self.status.is_some(),
                        "kwtty EOF before complete EXIT frame"
                    );
                    break;
                }
                Ok(bytes) => self.feed(&bytes)?,
                Err(EAGAIN) => break,
                Err(errno) if self.status.is_some() => {
                    let _ = errno;
                    break;
                }
                Err(errno) => bail!("kwtty socket read errno {errno}"),
            }
            if self.status.is_some() {
                break;
            }
        }
        Ok(())
    }
    fn feed(&mut self, bytes: &[u8]) -> Result<()> {
        ensure!(
            self.incoming.len() + bytes.len() <= 2 * (MAX_FRAME + 4),
            "kwtty frame buffer limit"
        );
        self.incoming.extend(bytes);
        let mut offset = 0;
        while self.incoming.len() - offset >= 4 {
            let header = &self.incoming[offset..offset + 4];
            let size = u16::from_le_bytes([header[2], header[3]]) as usize;
            if self.incoming.len() - offset < size + 4 {
                break;
            }
            let (kind, flags) = (header[0], header[1]);
            let data = &self.incoming[offset + 4..offset + 4 + size];
            ensure!(self.status.is_none(), "kwtty frame after EXIT");
            match kind {
                1 => {
                    ensure!(
                        self.pid.is_none() && size == 14,
                        "invalid or duplicate OPENED"
                    );
                    ensure!(
                        u16::from_le_bytes([data[0], data[1]]) == 1,
                        "unsupported kwtty version"
                    );
                    ensure!(
                        u32::from_le_bytes(data[2..6].try_into()?) & 1 != 0,
                        "kwtty lacks pipes support"
                    );
                    self.pid = Some(u32::from_le_bytes(data[6..10].try_into()?));
                }
                2 | 8 => {
                    ensure!(self.pid.is_some(), "kwtty output before OPENED");
                    let available = self.output_limit - self.stdout.len() - self.stderr.len();
                    let accepted = size.min(available);
                    if kind == 2 {
                        self.stdout.extend(&data[..accepted]);
                    } else {
                        self.stderr.extend(&data[..accepted]);
                    }
                    ensure!(
                        accepted == size,
                        "process output limit exceeded ({})",
                        self.output_limit
                    );
                }
                4 => {
                    ensure!(
                        self.pid.is_some() && size == 3 && data[0] <= 1,
                        "invalid kwtty EXIT"
                    );
                    self.status = Some(if data[0] == 0 {
                        ExitStatus::Exited(data[1])
                    } else {
                        ExitStatus::Signaled {
                            signal: data[1],
                            core_dumped: data[2] != 0,
                        }
                    });
                    self.pending.clear();
                }
                5 => bail!("kwtty guest error: {}", String::from_utf8_lossy(data)),
                _ => ensure!(flags & 1 == 0, "unknown critical kwtty frame {kind}"),
            }
            offset += size + 4;
        }
        self.incoming.drain(..offset);
        Ok(())
    }
    fn into_output(self) -> Result<ProcessOutput> {
        Ok(ProcessOutput {
            stdout: self.stdout,
            stderr: self.stderr,
            status: self
                .status
                .ok_or_else(|| anyhow::anyhow!("process has no exit status"))?,
            cancelled: self.cancelled,
        })
    }
    fn failure(self, cause: anyhow::Error) -> anyhow::Error {
        ProcessFailure {
            cause,
            stdout: self.stdout,
            stderr: self.stderr,
            status: self.status,
            cancelled: self.cancelled,
        }
        .into()
    }
}

trait Transport {
    fn write(&mut self, socket: u32, bytes: &[u8]) -> Result<Result<u32, u32>>;
    fn read(&mut self, socket: u32, max: u32) -> Result<Result<Vec<u8>, u32>>;
}
impl Transport for Vm {
    fn write(&mut self, socket: u32, bytes: &[u8]) -> Result<Result<u32, u32>> {
        self.socket_write(socket, bytes)
    }
    fn read(&mut self, socket: u32, max: u32) -> Result<Result<Vec<u8>, u32>> {
        self.socket_read(socket, max)
    }
}

impl Vm {
    /// Power off through guest init, driving device writes and flushes until exit.
    pub fn poweroff(&mut self, timeout: Duration) -> Result<u32> {
        let mut poweroff = Command::new(["/bin/busybox", "poweroff"]);
        poweroff.user = Some("root".into());
        let command = self.exec(
            &poweroff,
            &[],
            &ExecOptions {
                timeout,
                ..Default::default()
            },
        );
        if let Ok(output) = &command {
            ensure!(
                output.status.success(),
                "guest refused poweroff: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        match self.wait_for_exit(timeout) {
            Ok(code) => {
                ensure!(code == 0, "guest poweroff exited with {code}");
                Ok(code)
            }
            Err(error) => {
                if let Err(command) = command {
                    return Err(error.context(format!("poweroff command: {command:#}")));
                }
                Err(error)
            }
        }
    }

    /// Writable disks require guest init's shutdown so ext4 data is flushed.
    pub fn shutdown_clean(&mut self, timeout: Duration) -> Result<()> {
        if self.disks.iter().any(|disk| !disk.read_only)
            || self.mounts.as_ref().is_some_and(|mounts| mounts.writable())
        {
            self.poweroff(timeout)?;
            Ok(())
        } else {
            self.shutdown()
        }
    }

    pub fn socket_open(&mut self, port: u32) -> Result<Result<u32, u32>> {
        self.budget()?;
        Ok(self
            .guest
            .unkernel_vm_vm()
            .call_socket_open(&mut self.store, port)?)
    }
    pub fn socket_status(
        &mut self,
        socket: u32,
    ) -> Result<Result<crate::exports::unkernel::vm::vm::SocketInfo, u32>> {
        self.budget()?;
        Ok(self
            .guest
            .unkernel_vm_vm()
            .call_socket_status(&mut self.store, socket)?)
    }
    pub fn socket_read(&mut self, socket: u32, max: u32) -> Result<Result<Vec<u8>, u32>> {
        self.budget()?;
        Ok(self
            .guest
            .unkernel_vm_vm()
            .call_socket_read(&mut self.store, socket, max.min(65536))?)
    }
    pub fn socket_write(&mut self, socket: u32, bytes: &[u8]) -> Result<Result<u32, u32>> {
        self.budget()?;
        Ok(self.guest.unkernel_vm_vm().call_socket_write(
            &mut self.store,
            socket,
            &bytes[..bytes.len().min(65536)],
        )?)
    }
    pub fn socket_close(&mut self, socket: u32) -> Result<()> {
        self.budget()?;
        self.guest
            .unkernel_vm_vm()
            .call_socket_close(&mut self.store, socket)?
            .map_err(|errno| anyhow::anyhow!("socket close errno {errno}"))
    }
    pub fn socket_shutdown(&mut self, socket: u32, flags: u32) -> Result<Result<(), u32>> {
        self.budget()?;
        Ok(self
            .guest
            .unkernel_vm_vm()
            .call_socket_shutdown(&mut self.store, socket, flags)?)
    }
    /// Waits for the real kwtty listener; it needs no console prompt.
    pub fn spawn(&mut self, command: &Command, options: &ExecOptions) -> Result<Process> {
        options.validate()?;
        // Validate the original request before adding the fixed supervisor.
        command.open_frame()?;
        let wrapped;
        let command = if options.group_cancellation || options.cancel_after.is_some() {
            wrapped = group_command(command);
            &wrapped
        } else {
            command
        };
        let open = command.open_frame()?;
        let deadline = Instant::now() + options.timeout;
        let socket = loop {
            ensure!(Instant::now() < deadline, "timed out connecting to kwtty");
            match self.socket_open(1022)? {
                Ok(socket) => {
                    let connected = (|| -> Result<bool> {
                        loop {
                            match self.socket_status(socket)? {
                                Ok(info) => match info.phase {
                                    crate::exports::unkernel::vm::vm::SocketPhase::Open => {
                                        return Ok(true);
                                    }
                                    crate::exports::unkernel::vm::vm::SocketPhase::Connecting => {
                                        ensure!(Instant::now() < deadline, "kwtty connect timeout");
                                        self.process_step()?;
                                    }
                                    _ => return Ok(false),
                                },
                                Err(errno) => bail!("socket status errno {errno}"),
                            }
                        }
                    })();
                    match connected {
                        Ok(true) => break socket,
                        Ok(false) => {
                            let _ = self.socket_close(socket);
                        }
                        Err(error) => {
                            let _ = self.socket_close(socket);
                            return Err(error);
                        }
                    }
                }
                Err(11 | 19 | 104 | 111) => {}
                Err(errno) => bail!("kwtty socket open errno {errno}"),
            }
            self.process_step()?;
        };
        let mut process = Process::new(socket, open, options);
        let opened = (|| -> Result<()> {
            loop {
                process.poll(self)?;
                if process.pid.is_some() {
                    return Ok(());
                }
                ensure!(Instant::now() < deadline, "kwtty OPENED timeout");
                self.process_step()?;
            }
        })();
        if let Err(error) = opened {
            let _ = process.close(self);
            return Err(process.failure(error));
        }
        Ok(process)
    }
    fn process_step(&mut self) -> Result<()> {
        let state = self.step()?;
        if let StepResult::Exited(code) = state {
            bail!("VM exited during process session: {code}");
        }
        self.pause(&state);
        Ok(())
    }
    pub fn exec(
        &mut self,
        command: &Command,
        input: &[u8],
        options: &ExecOptions,
    ) -> Result<ProcessOutput> {
        ensure!(
            input.len() <= MAX_FILE_BYTES,
            "stdin exceeds {MAX_FILE_BYTES} bytes"
        );
        let mut process = self.spawn(command, options)?;
        let started = Instant::now();
        let result = (|| -> Result<()> {
            let mut sent = 0;
            loop {
                if process.status.is_some() {
                    return Ok(());
                }
                if options
                    .cancel_after
                    .is_some_and(|duration| started.elapsed() >= duration)
                {
                    process.cancel()?;
                }
                if !process.stdin_closed {
                    if sent < input.len() {
                        sent += process.write_stdin(&input[sent..])?;
                    }
                    if sent == input.len() {
                        process.close_stdin()?;
                    }
                }
                if process.poll(self)?.is_some() {
                    return Ok(());
                }
                ensure!(started.elapsed() < options.timeout, "process timeout");
                self.process_step()?;
            }
        })();
        let close = process.close(self);
        if let Err(cause) = result.and(close) {
            return Err(process.failure(cause));
        }
        process.into_output()
    }
    pub fn read_file(&mut self, path: &str, max: usize, timeout: Duration) -> Result<Vec<u8>> {
        ensure!(
            max <= MAX_FILE_BYTES,
            "file read limit exceeds {MAX_FILE_BYTES}"
        );
        let output = self.exec(
            &Command::new([
                "/bin/busybox",
                "head",
                "-c",
                &(max + 1).to_string(),
                "--",
                path,
            ]),
            &[],
            &ExecOptions {
                timeout,
                output_limit: (max + 1).max(4096),
                ..Default::default()
            },
        )?;
        ensure!(
            output.status.success(),
            "guest file read: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        ensure!(output.stdout.len() <= max, "guest file exceeds {max} bytes");
        Ok(output.stdout)
    }
    pub fn write_file(&mut self, path: &str, data: &[u8], timeout: Duration) -> Result<()> {
        ensure!(
            data.len() <= MAX_FILE_BYTES,
            "file write exceeds {MAX_FILE_BYTES} bytes"
        );
        let command = Command::new([
            "/bin/busybox",
            "sh",
            "-c",
            "umask 077; /bin/busybox cat > \"$1\"",
            "write-file",
            path,
        ]);
        let output = self.exec(
            &command,
            data,
            &ExecOptions {
                timeout,
                ..Default::default()
            },
        )?;
        ensure!(
            output.status.success(),
            "guest file write: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(())
    }
}

/// Structured protocol checks, kept separate from the existing console verifier.
pub fn verify_processes(runtime: &crate::Runtime, timeout: Duration) -> Result<()> {
    let mut vm = runtime.instantiate()?;
    vm.boot()?;
    let options = ExecOptions {
        timeout,
        ..Default::default()
    };
    let mut command = Command::new([
        "/bin/busybox",
        "sh",
        "-c",
        "printf '%s|%s|%s' \"$1\" \"$CHECK_ENV\" \"$PWD\"; printf ERR >&2; exit 23",
        "arg0",
        "spaces ' \" ; $ remain literal",
    ]);
    command
        .env
        .push(("CHECK_ENV".into(), "value = preserved".into()));
    command.cwd = Some("/tmp".into());
    let output = vm.exec(
        &command,
        &[],
        &ExecOptions {
            io_chunk_bytes: 3,
            ..options.clone()
        },
    )?;
    ensure!(
        output.stdout == b"spaces ' \" ; $ remain literal|value = preserved|/tmp",
        "structured argv/env/cwd mismatch: {:?}",
        output.stdout
    );
    ensure!(
        output.stderr == b"ERR" && output.status == ExitStatus::Exited(23),
        "stderr/exit status mismatch"
    );
    let binary: Vec<u8> = (0..196_731).map(|i| ((i * 31) % 256) as u8).collect();
    let output = vm.exec(&Command::new(["/bin/busybox", "cat"]), &binary, &options)?;
    ensure!(
        output.stdout == binary && output.stderr.is_empty() && output.status.success(),
        "binary stdin/stdout mismatch"
    );
    vm.write_file("/tmp/structured binary ' file", &binary, timeout)?;
    ensure!(
        vm.read_file("/tmp/structured binary ' file", binary.len(), timeout)? == binary,
        "binary file roundtrip mismatch"
    );
    ensure!(
        vm.read_file("/tmp/structured binary ' file", binary.len() - 1, timeout)
            .is_err(),
        "oversized file read accepted"
    );
    ensure!(
        vm.read_file("/tmp/structured binary ' file", MAX_FILE_BYTES + 1, timeout)
            .is_err(),
        "excessive read limit accepted"
    );
    ensure!(
        vm.write_file("/tmp/must-not-write", &vec![0; MAX_FILE_BYTES + 1], timeout)
            .is_err(),
        "oversized write accepted"
    );
    let cancel = vm.exec(
        &Command::new(["/bin/busybox", "sleep", "60"]),
        &[],
        &ExecOptions {
            cancel_after: Some(Duration::from_millis(50)),
            ..options.clone()
        },
    )?;
    ensure!(
        cancel.cancelled
            && cancel.status
                == ExitStatus::Signaled {
                    signal: 9,
                    core_dumped: false
                },
        "cancel status mismatch: {:?}",
        cancel.status
    );
    let mut tree = vm.spawn(
        &Command::shell(
            "/bin/busybox sleep 60 & child=$!; printf 'CHILD=%s\\n' \"$child\"; wait \"$child\"",
        ),
        &ExecOptions {
            group_cancellation: true,
            ..options.clone()
        },
    )?;
    tree.close_stdin()?;
    let deadline = Instant::now() + timeout;
    loop {
        ensure!(Instant::now() < deadline, "child process did not start");
        tree.poll(&mut vm)?;
        if tree.stdout().contains(&b'\n') {
            break;
        }
        vm.process_step()?;
    }
    let child: u32 = std::str::from_utf8(tree.stdout())?
        .trim()
        .strip_prefix("CHILD=")
        .ok_or_else(|| anyhow::anyhow!("missing child pid"))?
        .parse()?;
    tree.cancel()?;
    loop {
        ensure!(
            Instant::now() < deadline,
            "process group cancellation timeout"
        );
        if tree.poll(&mut vm)?.is_some() {
            break;
        }
        vm.process_step()?;
    }
    ensure!(
        tree.status()
            == Some(ExitStatus::Signaled {
                signal: 9,
                core_dumped: false
            }),
        "supervisor did not kill its own group"
    );
    let check = Command::shell(format!(
        "i=0; while [ -e /proc/{child} ]; do i=$((i+1)); [ $i -lt 100 ] || exit 1; /bin/busybox sleep 0.01; done"
    ));
    ensure!(
        vm.exec(&check, &[], &options)?.status.success(),
        "cancelled command child {child} survived"
    );
    let too_much = vm.exec(
        &Command::new(["/bin/busybox", "head", "-c", "65536", "/dev/zero"]),
        &[],
        &ExecOptions {
            output_limit: 4096,
            ..options.clone()
        },
    );
    let failure = too_much.expect_err("output size bound was not enforced");
    let partial = failure
        .downcast_ref::<ProcessFailure>()
        .ok_or_else(|| anyhow::anyhow!("lost bounded partial output: {failure:#}"))?;
    ensure!(
        partial.stdout.len() == 4096 && partial.stdout.iter().all(|byte| *byte == 0),
        "bounded partial binary output was lost"
    );
    let recovered = vm.exec(
        &Command::new(["/bin/busybox", "printf", "REUSED"]),
        &[],
        &options,
    )?;
    ensure!(
        recovered.stdout == b"REUSED" && recovered.status.success(),
        "VM was not reusable after cancellation/overflow"
    );
    vm.shutdown()?;
    ensure!(
        matches!(vm.step()?, StepResult::Exited(0)),
        "VM did not shut down"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn opened() -> Vec<u8> {
        let mut data = vec![1, 0, 1, 0, 0, 0];
        data.extend(42u32.to_le_bytes());
        data.extend(u32::MAX.to_le_bytes());
        frame(1, &data).unwrap()
    }
    struct SplitIo {
        sent: Vec<u8>,
        received: VecDeque<u8>,
        chunk: usize,
        blocked: bool,
    }
    impl Transport for SplitIo {
        fn write(&mut self, _: u32, bytes: &[u8]) -> Result<Result<u32, u32>> {
            self.blocked = !self.blocked;
            if self.blocked {
                return Ok(Err(11));
            }
            let n = bytes.len().min(self.chunk);
            self.sent.extend(&bytes[..n]);
            Ok(Ok(n as u32))
        }
        fn read(&mut self, _: u32, max: u32) -> Result<Result<Vec<u8>, u32>> {
            if self.received.is_empty() {
                return Ok(Err(11));
            }
            let n = self.received.len().min(self.chunk).min(max as usize);
            Ok(Ok(self.received.drain(..n).collect()))
        }
    }
    #[test]
    fn fragmented_frames_and_partial_backpressured_writes() -> Result<()> {
        for chunk in 1..8 {
            let command = Command::new(["/bin/echo", "one two"]);
            let open = command.open_frame()?;
            let mut process = Process::new(1, open.clone(), &ExecOptions::default());
            let mut io = SplitIo {
                sent: Vec::new(),
                received: opened().into(),
                chunk,
                blocked: false,
            };
            for _ in 0..1000 {
                process.pump(&mut io)?;
                if process.pid.is_some() && process.pending.is_empty() {
                    break;
                }
            }
            assert_eq!(io.sent, open);
            assert_eq!(process.pid, Some(42));
            assert_eq!(process.write_stdin(b"\0binary\xff")?, 8);
            process.close_stdin()?;
            let expected = [open, frame(2, b"\0binary\xff")?, frame(7, &[])?].concat();
            for _ in 0..1000 {
                process.pump(&mut io)?;
                if process.pending.is_empty() {
                    break;
                }
            }
            assert_eq!(io.sent, expected);
            io.received.extend(
                [
                    frame(2, b"\0OUT\xff")?,
                    frame(8, b"ERR")?,
                    frame(4, &[1, 9, 0])?,
                ]
                .concat(),
            );
            for _ in 0..1000 {
                process.pump(&mut io)?;
                if process.status.is_some() {
                    break;
                }
            }
            assert_eq!(process.stdout(), b"\0OUT\xff");
            assert_eq!(process.stderr(), b"ERR");
            assert_eq!(
                process.status(),
                Some(ExitStatus::Signaled {
                    signal: 9,
                    core_dumped: false
                })
            );
        }
        Ok(())
    }
    #[test]
    fn invalid_metadata_and_bounded_frames() -> Result<()> {
        assert!(Command::new(["bad\0arg"]).open_frame().is_err());
        assert!(Command::new(["x".repeat(65536)]).open_frame().is_err());
        let mut process = Process::new(
            1,
            vec![],
            &ExecOptions {
                output_limit: 3,
                ..Default::default()
            },
        );
        process.feed(&opened())?;
        assert!(process.feed(&frame(2, b"four")?).is_err());
        let mut process = Process::new(1, vec![], &ExecOptions::default());
        assert!(process.feed(&frame(99, b"critical")?).is_err());
        Ok(())
    }
    #[test]
    fn cancel_preserves_partial_frame_boundary() -> Result<()> {
        let mut process = Process::new(1, frame(2, b"partly sent")?, &ExecOptions::default());
        process.pending.front_mut().unwrap().offset = 2;
        process.queue(2, b"discard")?;
        process.cancel()?;
        assert_eq!(process.pending.len(), 2);
        assert_eq!(process.pending[0].offset, 2);
        assert_eq!(process.pending[1].bytes, frame(6, b"KILL")?);
        Ok(())
    }
}
