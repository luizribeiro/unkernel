// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (c) 2026 Luiz Ribeiro

use super::{Message, Metadata, take, take_u32};
use anyhow::{Context, Result, bail, ensure};
use std::collections::HashSet;
use std::sync::mpsc::{SyncSender, sync_channel};
use std::time::{Instant, SystemTime, UNIX_EPOCH};
use wasmtime::{
    Caller, Engine, Extern, ExternType, Linker, Memory, Module, Store, StoreLimits,
    StoreLimitsBuilder, Val, ValType,
};

const NAMESPACE: &str = "wasi_snapshot_preview1";
const IO_MAX: usize = 65536;
const RIGHTS: u64 = (1 << 30) - 1;
const BADF: u32 = 8;
const INVAL: u32 = 28;
const NOSYS: u32 = 52;
const NOTSUP: u32 = 58;

struct Program {
    metadata: Metadata,
    messages: SyncSender<Message>,
    limits: StoreLimits,
    deadline: Instant,
    origin: Instant,
    exit: Option<u32>,
    preopen: Option<u32>,
}

pub(super) fn run(
    engine: &Engine,
    binary: &[u8],
    metadata: Metadata,
    messages: &SyncSender<Message>,
    deadline: Instant,
) -> (u32, String) {
    let setup = || -> Result<_> {
        let module = Module::new(engine, binary)?;
        ensure!(
            Instant::now() < deadline,
            "WASI compilation deadline exceeded"
        );
        let mut linker = Linker::<Program>::new(engine);
        let mut names = HashSet::new();
        for import in module.imports() {
            ensure!(
                matches!(import.module(), NAMESPACE | "wasi_unstable"),
                "unsupported WASI import namespace {}",
                import.module()
            );
            let ExternType::Func(ty) = import.ty() else {
                bail!("WASI commands must import functions only");
            };
            let name = import.name();
            let signature = signature(name)
                .with_context(|| format!("unsupported WASI Preview 1 call {name}"))?;
            let expected = signature.bytes().map(|ty| {
                if ty == b'i' {
                    ValType::I32
                } else {
                    ValType::I64
                }
            });
            ensure!(
                ty.params().map(type_number).eq(expected.map(type_number))
                    && ty
                        .results()
                        .map(type_number)
                        .eq((name != "proc_exit").then_some(0)),
                "invalid WASI Preview 1 signature for {name}"
            );
            let namespace = import.module().to_owned();
            let preview0 = namespace == "wasi_unstable";
            if names.insert((namespace.clone(), name.to_owned())) {
                let name = name.to_owned();
                let call = name.clone();
                linker.func_new(&namespace, &name, ty, move |mut caller, input, output| {
                    let errno = invoke(&mut caller, &call, input, preview0)
                        .map_err(|error| wasmtime::Error::msg(format!("{error:#}")))?;
                    output[0] = Val::I32(errno as i32);
                    Ok(())
                })?;
            }
        }
        ensure!(
            module.get_export("memory").is_some(),
            "WASI command exports no memory"
        );
        ensure!(
            module.get_export("_start").is_some(),
            "WASI command exports no _start"
        );
        let mut store = Store::new(
            engine,
            Program {
                metadata,
                messages: messages.clone(),
                deadline,
                origin: Instant::now(),
                exit: None,
                preopen: Some(3),
                limits: StoreLimitsBuilder::new()
                    .memory_size(64 * 1024 * 1024)
                    .table_elements(8192)
                    .instances(1)
                    .memories(1)
                    .tables(1)
                    .build(),
            },
        );
        store.limiter(|program| &mut program.limits);
        store.set_fuel(500_000_000)?;
        Ok((module, linker, store))
    };
    let (module, linker, mut store) = match setup() {
        Ok(parts) => parts,
        Err(error) => return (126, format!("kwwasi: {error}\n")),
    };
    let result = (|| -> Result<()> {
        let instance = linker.instantiate(&mut store, &module)?;
        let start = instance.get_typed_func::<(), ()>(&mut store, "_start")?;
        start.call(&mut store, ())?;
        Ok(())
    })();
    match (store.data().exit, result) {
        (Some(status), _) => (status.min(255), String::new()),
        (_, Ok(())) => (0, String::new()),
        (_, Err(error)) => (134, format!("kwwasi: {error:#}\n")),
    }
}

fn type_number(ty: ValType) -> u8 {
    match ty {
        ValType::I32 => 0,
        ValType::I64 => 1,
        _ => 2,
    }
}

fn signature(name: &str) -> Option<&'static str> {
    Some(match name {
        "args_get"
        | "args_sizes_get"
        | "environ_get"
        | "environ_sizes_get"
        | "fd_fdstat_get"
        | "fd_fdstat_set_flags"
        | "fd_filestat_get"
        | "fd_tell"
        | "fd_prestat_get"
        | "fd_renumber"
        | "clock_res_get"
        | "random_get"
        | "sock_shutdown" => "ii",
        "fd_read" | "fd_write" | "poll_oneoff" => "iiii",
        "path_create_directory" => "iii",
        "fd_pread" | "fd_pwrite" => "iiiIi",
        "fd_seek" => "iIii",
        "fd_readdir" => "iiiIi",
        "fd_prestat_dir_name" | "path_unlink_file" | "path_remove_directory" | "sock_accept" => {
            "iii"
        }
        "fd_close" | "fd_sync" | "fd_datasync" | "proc_exit" | "proc_raise" => "i",
        "fd_filestat_set_size" => "iI",
        "fd_filestat_set_times" => "iIIi",
        "fd_allocate" | "fd_fdstat_set_rights" => "iII",
        "fd_advise" => "iIIi",
        "path_open" => "iiiiiIIii",
        "path_filestat_get" | "path_symlink" => "iiiii",
        "path_filestat_set_times" => "iiiiIIi",
        "path_rename" | "path_readlink" | "sock_recv" => "iiiiii",
        "path_link" => "iiiiiii",
        "sock_send" => "iiiii",
        "clock_time_get" => "iIi",
        "sched_yield" => "",
        _ => return None,
    })
}

fn memory(caller: &mut Caller<'_, Program>) -> Result<Memory> {
    match caller.get_export("memory") {
        Some(Extern::Memory(memory)) => Ok(memory),
        _ => bail!("WASI command has no accessible linear memory"),
    }
}

fn load(caller: &mut Caller<'_, Program>, address: u32, len: usize) -> Result<Vec<u8>> {
    ensure!(
        len <= IO_MAX,
        "WASI transfer exceeds the 64 KiB buffer limit"
    );
    let mut bytes = vec![0; len];
    memory(caller)?.read(&*caller, address as usize, &mut bytes)?;
    Ok(bytes)
}

fn store(caller: &mut Caller<'_, Program>, address: u32, data: &[u8]) -> Result<()> {
    memory(caller)?.write(caller, address as usize, data)?;
    Ok(())
}

fn rpc(caller: &Caller<'_, Program>, op: u32, bytes: Vec<u8>) -> Result<(u32, Vec<u8>)> {
    let program = caller.data();
    ensure!(
        Instant::now() < program.deadline,
        "WASI execution deadline exceeded"
    );
    let (tx, rx) = sync_channel(1);
    program.messages.send(Message::Request {
        op,
        bytes,
        reply: tx,
    })?;
    let bytes = rx.recv_timeout(program.deadline.saturating_duration_since(Instant::now()))?;
    let errno = u32::from_le_bytes(bytes[..4].try_into()?);
    Ok((linux_errno(errno), bytes[4..].to_vec()))
}

fn params(values: &[u32]) -> Vec<u8> {
    values
        .iter()
        .flat_map(|value| value.to_le_bytes())
        .collect()
}

fn string_param(bytes: &mut Vec<u8>, value: &[u8]) {
    bytes.extend((value.len() as u32).to_le_bytes());
    bytes.extend(value);
}

fn scalar(
    caller: &mut Caller<'_, Program>,
    op: u32,
    request: Vec<u8>,
    out: u32,
    size: usize,
) -> Result<u32> {
    let (errno, result) = rpc(caller, op, request)?;
    if errno == 0 {
        store(caller, out, take(&mut result.as_slice(), size)?)?;
    }
    Ok(errno)
}

fn filetype(mode: u32) -> u8 {
    match mode & 0o170000 {
        0o060000 => 1,
        0o020000 => 2,
        0o040000 => 3,
        0o100000 => 4,
        0o140000 => 6,
        0o120000 => 7,
        _ => 0,
    }
}

fn stat(
    caller: &mut Caller<'_, Program>,
    op: u32,
    request: Vec<u8>,
    out: u32,
    preview0: bool,
) -> Result<u32> {
    let (errno, result) = rpc(caller, op, request)?;
    if errno == 0 {
        ensure!(result.len() == 60, "invalid kwwasi stat reply");
        let mut output = [0; 64];
        output[..16].copy_from_slice(&result[..16]);
        output[16] = filetype(take_u32(&mut &result[56..])?);
        if preview0 {
            let nlink = u64::from_le_bytes(result[16..24].try_into()?);
            output[20..24].copy_from_slice(&(nlink.min(u32::MAX as u64) as u32).to_le_bytes());
            output[24..56].copy_from_slice(&result[24..56]);
            store(caller, out, &output[..56])?;
        } else {
            output[24..].copy_from_slice(&result[16..56]);
            store(caller, out, &output)?;
        }
    }
    Ok(errno)
}

fn io(
    caller: &mut Caller<'_, Program>,
    name: &str,
    fd: u32,
    iov: u32,
    n: u32,
    offset: Option<u64>,
    used: u32,
) -> Result<u32> {
    ensure!(n <= 1024, "too many WASI iovecs");
    let descriptors = load(caller, iov, n as usize * 8)?;
    let mut vecs = Vec::with_capacity(n as usize);
    let mut total = 0;
    let mut descriptors = descriptors.as_slice();
    while !descriptors.is_empty() && total < IO_MAX {
        let addr = take_u32(&mut descriptors)?;
        let len = (take_u32(&mut descriptors)? as usize).min(IO_MAX - total);
        total += len;
        vecs.push((addr, len));
    }
    let mut request = params(&[fd]);
    if name == "fd_read" || name == "fd_pread" {
        request.extend((total as u32).to_le_bytes());
        if let Some(offset) = offset {
            request.extend(offset.to_le_bytes());
        }
        let (errno, data) = rpc(caller, if offset.is_some() { 17 } else { 16 }, request)?;
        if errno == 0 {
            ensure!(data.len() <= total, "oversized kwwasi read reply");
            let mut data = data.as_slice();
            let used_bytes = data.len() as u32;
            for (addr, len) in vecs {
                if data.is_empty() {
                    break;
                }
                let remaining = data.len();
                let bytes = take(&mut data, len.min(remaining))?;
                store(caller, addr, bytes)?;
            }
            store(caller, used, &used_bytes.to_le_bytes())?;
        }
        Ok(errno)
    } else {
        if let Some(offset) = offset {
            request.extend(offset.to_le_bytes());
        }
        for (addr, len) in vecs {
            request.extend(load(caller, addr, len)?);
        }
        scalar(
            caller,
            if offset.is_some() { 19 } else { 18 },
            request,
            used,
            4,
        )
    }
}

fn into(
    caller: &mut Caller<'_, Program>,
    op: u32,
    request: Vec<u8>,
    buffer: u32,
    max: u32,
    used: u32,
) -> Result<u32> {
    let (errno, bytes) = rpc(caller, op, request)?;
    if errno == 0 {
        let bytes = &bytes[..bytes.len().min(max as usize)];
        store(caller, buffer, bytes)?;
        store(caller, used, &(bytes.len() as u32).to_le_bytes())?;
    }
    Ok(errno)
}

fn args(caller: &mut Caller<'_, Program>, name: &str, a: u32, b: u32) -> Result<u32> {
    let list = if name.starts_with("args") {
        &caller.data().metadata.args
    } else {
        &caller.data().metadata.env
    };
    let size = list.iter().map(|value| value.len() + 1).sum::<usize>();
    if name.ends_with("sizes_get") {
        let count = list.len() as u32;
        store(caller, a, &count.to_le_bytes())?;
        store(caller, b, &(size as u32).to_le_bytes())?;
    } else {
        let mut bytes = Vec::with_capacity(size);
        let mut pointers = Vec::with_capacity(list.len() * 4);
        for value in list {
            pointers.extend(
                b.checked_add(bytes.len() as u32)
                    .context("WASI string pointers overflowed")?
                    .to_le_bytes(),
            );
            bytes.extend(value);
            bytes.push(0);
        }
        store(caller, a, &pointers)?;
        store(caller, b, &bytes)?;
    }
    Ok(0)
}

// The kernel guest performs the poll, so fd readiness, interrupts and the
// request lifetime follow the calling Linux process even for clock-only waits.
fn poll(
    caller: &mut Caller<'_, Program>,
    input: u32,
    out: u32,
    count: u32,
    used: u32,
    preview0: bool,
) -> Result<u32> {
    let stride = if preview0 { 56 } else { 48 };
    let clock = if preview0 { 24 } else { 16 };
    if count == 0 || count as usize > IO_MAX / stride {
        return Ok(INVAL);
    }
    let bytes = load(caller, input, count as usize * stride)?;
    let mut wait = None;
    let mut timers = Vec::new();
    let mut fds = Vec::new();
    for sub in bytes.chunks_exact(stride) {
        let tag = sub[8];
        let userdata: [u8; 8] = sub[..8].try_into()?;
        match tag {
            0 => {
                let clock_id = u32::from_le_bytes(sub[clock..clock + 4].try_into()?);
                let mut ns = u64::from_le_bytes(sub[clock + 8..clock + 16].try_into()?);
                let flags = u16::from_le_bytes(sub[clock + 24..clock + 26].try_into()?);
                if clock_id > 1 || flags > 1 {
                    return Ok(INVAL);
                }
                if flags == 1 {
                    let now = if clock_id == 0 {
                        SystemTime::now().duration_since(UNIX_EPOCH)?
                    } else {
                        caller.data().origin.elapsed()
                    };
                    ns = ns.saturating_sub(now.as_nanos().min(u64::MAX as u128) as u64);
                }
                timers.push((userdata, ns));
                wait = Some(ns.min(wait.unwrap_or(u64::MAX)));
            }
            1 | 2 => fds.push((userdata, tag, u32::from_le_bytes(sub[16..20].try_into()?))),
            _ => return Ok(INVAL),
        }
    }
    let ms = wait.map_or(u32::MAX, |n| {
        n.div_ceil(1_000_000).min(i32::MAX as u64) as u32
    });
    let mut request = params(&[ms, fds.len() as u32]);
    for &(_, tag, fd) in &fds {
        request.extend(params(&[fd, if tag == 1 { 1 } else { 4 }]));
    }
    let (errno, result) = rpc(caller, 37, request)?;
    if errno != 0 {
        return Ok(errno);
    }
    ensure!(result.len() == fds.len() * 4, "invalid kwwasi poll reply");
    let mut events = Vec::new();
    let event = |events: &mut Vec<u8>, userdata: [u8; 8], tag: u8, errno: u16, flags: u16| {
        let mut e = [0; 32];
        e[..8].copy_from_slice(&userdata);
        e[8..10].copy_from_slice(&errno.to_le_bytes());
        e[10] = tag;
        e[24..26].copy_from_slice(&flags.to_le_bytes());
        events.extend(e);
    };
    for ((userdata, tag, _), revents) in fds.into_iter().zip(result.chunks_exact(4)) {
        let revents = u32::from_le_bytes(revents.try_into()?);
        if revents != 0 {
            let error = if revents & 8 != 0 {
                29
            } else if revents & 32 != 0 {
                BADF as u16
            } else {
                0
            };
            event(
                &mut events,
                userdata,
                tag,
                error,
                u16::from(revents & 16 != 0),
            );
        }
    }
    if events.is_empty() {
        for (userdata, ns) in timers {
            if Some(ns) == wait {
                event(&mut events, userdata, 0, 0, 0);
            }
        }
    }
    store(caller, out, &events)?;
    store(caller, used, &((events.len() / 32) as u32).to_le_bytes())?;
    Ok(0)
}

fn invoke(
    caller: &mut Caller<'_, Program>,
    name: &str,
    input: &[Val],
    preview0: bool,
) -> Result<u32> {
    let i = |n: usize| input[n].unwrap_i32() as u32;
    let w = |n: usize| input[n].unwrap_i64() as u64;
    let path = |caller: &mut Caller<'_, Program>, p, len| load(caller, p, len as usize);
    match name {
        "args_get" | "args_sizes_get" | "environ_get" | "environ_sizes_get" => {
            args(caller, name, i(0), i(1))
        }
        "fd_read" | "fd_write" => io(caller, name, i(0), i(1), i(2), None, i(3)),
        "fd_pread" | "fd_pwrite" => io(caller, name, i(0), i(1), i(2), Some(w(3)), i(4)),
        "fd_seek" | "fd_tell" => {
            let (whence, offset, out) = if name == "fd_seek" {
                (
                    if preview0 {
                        [1, 2, 0].get(i(2) as usize).copied().unwrap_or(3)
                    } else {
                        i(2)
                    },
                    w(1),
                    i(3),
                )
            } else {
                (1, 0, i(1))
            };
            if whence > 2 {
                return Ok(INVAL);
            }
            let mut request = params(&[i(0), whence]);
            request.extend(offset.to_le_bytes());
            scalar(caller, 20, request, out, 8)
        }
        "fd_prestat_get" | "fd_prestat_dir_name" => {
            if caller.data().preopen != Some(i(0)) {
                return Ok(BADF);
            }
            if name == "fd_prestat_get" {
                store(caller, i(1), &params(&[0, 1]))?;
            } else if i(2) != 0 {
                store(caller, i(1), b"/")?;
            }
            Ok(0)
        }
        "fd_close" => {
            let (errno, _) = rpc(caller, 21, params(&[i(0)]))?;
            if errno == 0 && caller.data().preopen == Some(i(0)) {
                caller.data_mut().preopen = None;
            }
            Ok(errno)
        }
        "fd_renumber" => {
            let (errno, _) = rpc(caller, 38, params(&[i(0), i(1)]))?;
            if errno == 0 {
                let p = &mut caller.data_mut().preopen;
                if *p == Some(i(0)) {
                    *p = Some(i(1));
                } else if *p == Some(i(1)) {
                    *p = None;
                }
            }
            Ok(errno)
        }
        "fd_fdstat_get" => {
            let (errno, bytes) = rpc(caller, 23, params(&[i(0)]))?;
            if errno == 0 {
                let mut bytes = bytes.as_slice();
                let mut output = [0; 24];
                output[0] = filetype(take_u32(&mut bytes)?);
                let linux = take_u32(&mut bytes)?;
                let tty = take_u32(&mut bytes)?;
                let flags = (u16::from(linux & 0x400 != 0))
                    | (u16::from(linux & 0x1000 != 0) << 1)
                    | (u16::from(linux & 0x800 != 0) << 2)
                    | (u16::from(linux & 0x101000 == 0x101000) << 4);
                let base = if tty != 0 {
                    RIGHTS & !((1 << 2) | (1 << 5))
                } else {
                    RIGHTS
                };
                output[2..4].copy_from_slice(&flags.to_le_bytes());
                output[8..16].copy_from_slice(&base.to_le_bytes());
                output[16..].copy_from_slice(&RIGHTS.to_le_bytes());
                store(caller, i(1), &output)?;
            }
            Ok(errno)
        }
        "fd_fdstat_set_flags" => {
            let flags = ((i(1) & 1) << 10) | ((i(1) & 4) << 9);
            Ok(rpc(caller, 24, params(&[i(0), flags]))?.0)
        }
        "fd_filestat_get" => stat(caller, 22, params(&[i(0)]), i(1), preview0),
        "path_open" => {
            let oflags = i(4);
            let fdflags = i(7);
            let rights = w(5);
            let mut flags = if oflags & 2 != 0 {
                0x10000
            } else if rights & 64 != 0 {
                if rights & 2 != 0 { 2 } else { 1 }
            } else {
                0
            };
            for (from, to) in [(1, 0x40), (4, 0x80), (8, 0x200)] {
                if oflags & from != 0 {
                    flags |= to;
                }
            }
            for (from, to) in [(1, 0x400), (2, 0x1000), (4, 0x800), (24, 0x101000)] {
                if fdflags & from != 0 {
                    flags |= to;
                }
            }
            if i(1) & 1 == 0 {
                flags |= 0x20000;
            }
            let mut request = params(&[i(0), flags]);
            request.extend(path(caller, i(2), i(3))?);
            scalar(caller, 25, request, i(8), 4)
        }
        "path_filestat_get" => {
            let mut request = params(&[i(0), if i(1) & 1 == 0 { 0x100 } else { 0 }]);
            request.extend(path(caller, i(2), i(3))?);
            stat(caller, 26, request, i(4), preview0)
        }
        "fd_readdir" => {
            let max = i(2).min(IO_MAX as u32);
            let mut request = params(&[i(0), max]);
            request.extend(w(3).to_le_bytes());
            into(caller, 27, request, i(1), max, i(4))
        }
        "path_create_directory" | "path_unlink_file" | "path_remove_directory" => {
            let mut request = params(&[i(0)]);
            let op = if name == "path_create_directory" {
                28
            } else {
                request.extend(
                    (if name == "path_remove_directory" {
                        0x200u32
                    } else {
                        0
                    })
                    .to_le_bytes(),
                );
                29
            };
            request.extend(path(caller, i(1), i(2))?);
            Ok(rpc(caller, op, request)?.0)
        }
        "path_rename" | "path_link" => {
            let (a, b, offset) = if name == "path_link" {
                (0, 4, 1)
            } else {
                (0, 3, 0)
            };
            let mut request = params(&[i(a), i(b)]);
            if offset != 0 {
                request.extend((if i(1) & 1 != 0 { 0x400u32 } else { 0 }).to_le_bytes());
            }
            string_param(
                &mut request,
                &path(caller, i(a + 1 + offset), i(a + 2 + offset))?,
            );
            string_param(&mut request, &path(caller, i(b + 1), i(b + 2))?);
            Ok(rpc(caller, if offset != 0 { 36 } else { 30 }, request)?.0)
        }
        "path_readlink" => {
            let mut request = params(&[i(0)]);
            request.extend(path(caller, i(1), i(2))?);
            into(caller, 31, request, i(3), i(4), i(5))
        }
        "path_symlink" => {
            let mut request = params(&[i(2)]);
            string_param(&mut request, &path(caller, i(0), i(1))?);
            string_param(&mut request, &path(caller, i(3), i(4))?);
            Ok(rpc(caller, 32, request)?.0)
        }
        "poll_oneoff" => poll(caller, i(0), i(1), i(2), i(3), preview0),
        "fd_filestat_set_times" | "path_filestat_set_times" => {
            let by_path = name.starts_with("path");
            let time = if by_path { 4 } else { 1 };
            let flags = i(time + 2);
            if flags & !15 != 0 || flags & 3 == 3 || flags & 12 == 12 {
                return Ok(INVAL);
            }
            let timestamp = |value: u64, bits| match bits {
                1 => value,
                2 => u64::MAX,
                _ => u64::MAX - 1,
            };
            let at_flags = if by_path && i(1) & 1 == 0 { 0x100 } else { 0 };
            let mut request = params(&[i(0), at_flags]);
            request.extend(timestamp(w(time), flags & 3).to_le_bytes());
            request.extend(timestamp(w(time + 1), (flags >> 2) & 3).to_le_bytes());
            if by_path {
                if i(3) == 0 {
                    return Ok(44);
                } // ENOENT, distinct from updating an fd.
                request.extend(path(caller, i(2), i(3))?);
            }
            Ok(rpc(caller, 35, request)?.0)
        }
        "fd_filestat_set_size" => {
            let mut request = params(&[i(0)]);
            request.extend(w(1).to_le_bytes());
            Ok(rpc(caller, 33, request)?.0)
        }
        "fd_datasync" | "fd_sync" => Ok(rpc(
            caller,
            34,
            params(&[i(0), u32::from(name == "fd_datasync")]),
        )?
        .0),
        "clock_time_get" | "clock_res_get" => {
            if i(0) > 1 {
                return Ok(INVAL);
            }
            if name == "clock_res_get" {
                store(caller, i(1), &1u64.to_le_bytes())?;
            } else {
                let ns = if i(0) == 0 {
                    SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos()
                } else {
                    caller.data().origin.elapsed().as_nanos()
                };
                store(caller, i(2), &(ns as u64).to_le_bytes())?;
            }
            Ok(0)
        }
        "random_get" => {
            let len = i(1) as usize;
            ensure!(len <= IO_MAX, "WASI random request exceeds limit");
            let mut bytes = vec![0; len];
            getrandom::fill(&mut bytes)
                .map_err(|error| anyhow::anyhow!("WASI entropy: {error}"))?;
            store(caller, i(0), &bytes)?;
            Ok(0)
        }
        "proc_exit" => {
            caller.data_mut().exit = Some(i(0));
            bail!("WASI proc_exit");
        }
        "fd_advise" | "fd_fdstat_set_rights" | "sched_yield" => Ok(0),
        "fd_allocate" | "sock_accept" | "sock_recv" | "sock_send" | "sock_shutdown" => Ok(NOTSUP),
        _ => Ok(NOSYS),
    }
}

fn linux_errno(errno: u32) -> u32 {
    // Linux asm-generic errno to Preview 1's portable enumeration.
    const LOW: [u32; 41] = [
        0, 63, 44, 71, 27, 29, 60, 1, 45, 8, 12, 6, 48, 2, 21, 29, 10, 20, 75, 43, 54, 31, 28, 41,
        33, 59, 74, 22, 51, 70, 69, 34, 64, 18, 68, 16, 37, 46, 52, 55, 32,
    ];
    LOW.get(errno as usize).copied().unwrap_or(match errno {
        71 => 65,
        75 => 61,
        84 => 25,
        88 => 57,
        95 => 58,
        104 => 15,
        107 => 53,
        110 => 73,
        111 => 14,
        116 => 72,
        122 => 19,
        125 => 11,
        _ => 29,
    })
}
