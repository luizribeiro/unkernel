// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (c) 2026 Luiz Ribeiro
//! A bounded 9P2000.L server on guest-initiated vsock streams. Every host
//! operation is relative to a cap-std Dir opened from an explicit mount grant.
use crate::{Command, ExecOptions, Vm};
use anyhow::{Result, ensure};
use cap_std::fs::{
    Dir, DirBuilder, DirBuilderExt, File, Metadata, MetadataExt, OpenOptions, OpenOptionsExt,
    Permissions, PermissionsExt,
};
use std::collections::{HashMap, VecDeque};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

const MSIZE: usize = 131072;
const MAX_FIDS: usize = 256;
const MAX_EXPORTS: usize = 7; // Reserve at least one of eight streams for kwtty.
type PResult<T> = std::result::Result<T, u32>;

pub(crate) struct Export {
    name: String,
    dir: Dir,
    read_only: bool,
}
struct Fid {
    path: PathBuf,
    file: Option<File>,
    entries: Option<Vec<(String, Vec<u8>, u8)>>,
}
struct Session {
    socket: u32,
    export: Option<usize>,
    fids: HashMap<u32, Fid>,
    rx: Vec<u8>,
    tx: VecDeque<Vec<u8>>,
    sent: usize,
    msize: usize,
}
pub(crate) struct Mounts {
    exports: Vec<Export>,
    sessions: Vec<Session>,
}

impl Mounts {
    fn new() -> Self {
        Self {
            exports: Vec::new(),
            sessions: Vec::new(),
        }
    }
    pub(crate) fn writable(&self) -> bool {
        self.exports.iter().any(|e| !e.read_only)
    }
    fn add(&mut self, name: &str, path: &Path, read_only: bool) -> Result<()> {
        ensure!(
            !name.is_empty()
                && name.len() <= 64
                && name
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || c == b'_' || c == b'-'),
            "mount name must be 1..64 ASCII letters, digits, '_' or '-'"
        );
        ensure!(
            self.exports.len() < MAX_EXPORTS && !self.exports.iter().any(|e| e.name == name),
            "duplicate mount name or too many mounts"
        );
        let dir = Dir::open_ambient_dir(path, cap_std::ambient_authority())?;
        self.exports.push(Export {
            name: name.into(),
            dir,
            read_only,
        });
        Ok(())
    }
    pub(crate) fn pump(&mut self, vm: &mut Vm) -> Result<()> {
        while self.sessions.len() < MAX_EXPORTS {
            match vm.socket_accept(564)? {
                Ok(socket) => self.sessions.push(Session {
                    socket,
                    export: None,
                    fids: HashMap::new(),
                    rx: Vec::new(),
                    tx: VecDeque::new(),
                    sent: 0,
                    msize: MSIZE,
                }),
                Err(11) => break,
                Err(errno) => anyhow::bail!("9p accept errno {errno}"),
            }
        }
        let mut index = 0;
        while index < self.sessions.len() {
            let active = self.sessions[index].pump(vm, &self.exports);
            match active {
                Ok(true) => index += 1,
                Ok(false) => {
                    let session = self.sessions.remove(index);
                    let _ = vm.socket_close(session.socket);
                }
                Err(error) => {
                    let session = self.sessions.remove(index);
                    let _ = vm.socket_close(session.socket);
                    return Err(error);
                }
            }
        }
        Ok(())
    }
}

fn host<T>(result: io::Result<T>) -> PResult<T> {
    result.map_err(|e| match e.kind() {
        io::ErrorKind::NotFound => 2,
        io::ErrorKind::PermissionDenied => 13,
        io::ErrorKind::AlreadyExists => 17,
        io::ErrorKind::InvalidInput | io::ErrorKind::InvalidData => 22,
        io::ErrorKind::NotADirectory => 20,
        io::ErrorKind::IsADirectory => 21,
        io::ErrorKind::DirectoryNotEmpty => 39,
        io::ErrorKind::CrossesDevices => 18,
        io::ErrorKind::Unsupported => 95,
        _ => 5,
    })
}
fn path(path: &Path) -> &Path {
    if path.as_os_str().is_empty() {
        Path::new(".")
    } else {
        path
    }
}
fn name(value: &str) -> PResult<()> {
    if value.is_empty()
        || value == "."
        || value == ".."
        || value.contains('/')
        || value.contains('\0')
    {
        Err(22)
    } else {
        Ok(())
    }
}
fn qid(meta: &Metadata) -> Vec<u8> {
    let mut bytes = vec![if meta.is_dir() {
        0x80
    } else if meta.file_type().is_symlink() {
        2
    } else {
        0
    }];
    bytes.extend(0u32.to_le_bytes());
    bytes.extend(meta.ino().to_le_bytes());
    bytes
}
struct Reader<'a> {
    bytes: &'a [u8],
    offset: usize,
}
impl<'a> Reader<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, offset: 0 }
    }
    fn bytes(&mut self, n: usize) -> PResult<&'a [u8]> {
        let end = self.offset.checked_add(n).ok_or(22u32)?;
        let bytes = self.bytes.get(self.offset..end).ok_or(22u32)?;
        self.offset = end;
        Ok(bytes)
    }
    fn u8(&mut self) -> PResult<u8> {
        Ok(self.bytes(1)?[0])
    }
    fn u16(&mut self) -> PResult<u16> {
        Ok(u16::from_le_bytes(
            self.bytes(2)?.try_into().map_err(|_| 22u32)?,
        ))
    }
    fn u32(&mut self) -> PResult<u32> {
        Ok(u32::from_le_bytes(
            self.bytes(4)?.try_into().map_err(|_| 22u32)?,
        ))
    }
    fn u64(&mut self) -> PResult<u64> {
        Ok(u64::from_le_bytes(
            self.bytes(8)?.try_into().map_err(|_| 22u32)?,
        ))
    }
    fn string(&mut self) -> PResult<String> {
        let n = self.u16()? as usize;
        std::str::from_utf8(self.bytes(n)?)
            .map(str::to_owned)
            .map_err(|_| 84)
    }
}
fn string(out: &mut Vec<u8>, text: &str) -> PResult<()> {
    if text.len() > 65535 {
        return Err(36);
    };
    out.extend((text.len() as u16).to_le_bytes());
    out.extend(text.as_bytes());
    Ok(())
}

impl Session {
    fn pump(&mut self, vm: &mut Vm, exports: &[Export]) -> Result<bool> {
        for _ in 0..16 {
            if let Some(reply) = self.tx.front() {
                match vm.socket_write(self.socket, &reply[self.sent..])? {
                    Ok(n) => {
                        self.sent += n as usize;
                        if self.sent == reply.len() {
                            self.tx.pop_front();
                            self.sent = 0;
                        }
                        if n == 0 {
                            break;
                        }
                    }
                    Err(11) => break,
                    Err(32 | 104) => return Ok(false),
                    Err(errno) => anyhow::bail!("9p write errno {errno}"),
                }
                continue;
            }
            if self.rx.len() >= 7 {
                let size = u32::from_le_bytes(self.rx[..4].try_into()?) as usize;
                ensure!((7..=self.msize).contains(&size), "invalid 9p message size");
                if self.rx.len() >= size {
                    let kind = self.rx[4];
                    let tag = u16::from_le_bytes([self.rx[5], self.rx[6]]);
                    let message: Vec<_> = self.rx.drain(..size).collect();
                    let reply = self.request(kind, &message[7..], exports);
                    let (kind, body) = match reply {
                        Ok(body) => (kind + 1, body),
                        Err(errno) => (7, errno.to_le_bytes().to_vec()),
                    };
                    let mut bytes = Vec::with_capacity(7 + body.len());
                    bytes.extend((7 + body.len() as u32).to_le_bytes());
                    bytes.push(kind);
                    bytes.extend(tag.to_le_bytes());
                    bytes.extend(body);
                    ensure!(bytes.len() <= self.msize, "oversized 9p reply");
                    self.tx.push_back(bytes);
                    continue;
                }
            }
            match vm.socket_read(self.socket, 65536)? {
                Ok(bytes) if bytes.is_empty() => return Ok(false),
                Ok(bytes) => {
                    ensure!(
                        self.rx.len() + bytes.len() <= 2 * MSIZE,
                        "9p input bound exceeded"
                    );
                    self.rx.extend(bytes);
                }
                Err(11) => break,
                Err(104 | 32) => return Ok(false),
                Err(errno) => anyhow::bail!("9p read errno {errno}"),
            }
        }
        Ok(true)
    }
    fn fid(&self, id: u32) -> PResult<&Fid> {
        self.fids.get(&id).ok_or(9)
    }
    fn request(&mut self, kind: u8, data: &[u8], exports: &[Export]) -> PResult<Vec<u8>> {
        let mut r = Reader::new(data);
        let mut out = Vec::new();
        if kind == 100 {
            let size = r.u32()? as usize;
            let version = r.string()?;
            if size < 256 {
                return Err(22);
            };
            self.msize = size.min(MSIZE);
            self.fids.clear();
            self.export = None;
            out.extend((self.msize as u32).to_le_bytes());
            string(
                &mut out,
                if version == "9P2000.L" {
                    "9P2000.L"
                } else {
                    "unknown"
                },
            )?;
            return Ok(out);
        }
        if kind == 104 {
            let fid = r.u32()?;
            let _auth = r.u32()?;
            let _user = r.string()?;
            let aname = r.string()?;
            let export = exports.iter().position(|e| e.name == aname).ok_or(2u32)?;
            if self.export.is_some_and(|current| current != export)
                || self.fids.contains_key(&fid)
                || self.fids.len() >= MAX_FIDS
            {
                return Err(16);
            };
            let meta = host(exports[export].dir.symlink_metadata("."))?;
            self.export = Some(export);
            self.fids.insert(
                fid,
                Fid {
                    path: PathBuf::new(),
                    file: None,
                    entries: None,
                },
            );
            return Ok(qid(&meta));
        }
        if kind == 108 {
            r.u16()?;
            return Ok(out);
        }
        if kind == 102 {
            return Err(95);
        }
        let export = &exports[self.export.ok_or(9u32)?];
        let dir = &export.dir;
        if export.read_only
            && matches!(
                kind,
                14 | 16 | 18 | 20 | 26 | 32 | 70 | 72 | 74 | 76 | 118 | 122
            )
        {
            return Err(30);
        }
        match kind {
            110 => {
                let fid = r.u32()?;
                let new = r.u32()?;
                let count = r.u16()? as usize;
                if count > 16 || (fid != new && self.fids.contains_key(&new)) {
                    return Err(22);
                }
                if fid != new && self.fids.len() >= MAX_FIDS {
                    return Err(24);
                }
                let mut current = self.fid(fid)?.path.clone();
                let mut qids = Vec::new();
                for i in 0..count {
                    let component = r.string()?;
                    if component == ".." {
                        current.pop();
                    } else if component != "." {
                        name(&component)?;
                        current.push(component);
                    }
                    match dir.symlink_metadata(path(&current)) {
                        Ok(meta) => qids.push(qid(&meta)),
                        Err(error) => {
                            if i == 0 {
                                return host::<Vec<u8>>(Err(error));
                            };
                            out.extend((qids.len() as u16).to_le_bytes());
                            for q in qids {
                                out.extend(q)
                            }
                            return Ok(out);
                        }
                    }
                }
                self.fids.insert(
                    new,
                    Fid {
                        path: current,
                        file: None,
                        entries: None,
                    },
                );
                out.extend((qids.len() as u16).to_le_bytes());
                for q in qids {
                    out.extend(q)
                }
            }
            120 => {
                let fid = r.u32()?;
                self.fids.remove(&fid).ok_or(9u32)?;
            }
            8 => {
                self.fid(r.u32()?)?;
                out.extend(0x01021997u32.to_le_bytes());
                out.extend(4096u32.to_le_bytes());
                for _ in 0..6 {
                    out.extend(0u64.to_le_bytes())
                }
                out.extend(255u32.to_le_bytes());
            }
            12 | 14 => {
                let fid = r.u32()?;
                let mut file_path = self.fid(fid)?.path.clone();
                if kind == 14 {
                    let n = r.string()?;
                    name(&n)?;
                    file_path.push(n);
                }
                let flags = r.u32()?;
                let mode = if kind == 14 { r.u32()? & 0o7777 } else { 0 };
                if export.read_only && (flags & 3 != 0 || flags & 0o1000 != 0) {
                    return Err(30);
                }
                let mut options = OpenOptions::new();
                options
                    .custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY)
                    .read(flags & 3 != 1)
                    .write(flags & 3 != 0)
                    .append(flags & 0o2000 != 0)
                    .truncate(flags & 0o1000 != 0);
                if kind == 14 {
                    options
                        .create(true)
                        .create_new(flags & 0o200 != 0)
                        .mode(mode);
                }
                let meta = if kind == 12 {
                    Some(host(dir.symlink_metadata(path(&file_path)))?)
                } else {
                    None
                };
                let file = if meta.as_ref().is_some_and(Metadata::is_dir) {
                    None
                } else {
                    Some(host(dir.open_with(path(&file_path), &options))?)
                };
                let meta = match &file {
                    Some(file) => host(file.metadata())?,
                    None => meta.ok_or(5u32)?,
                };
                if !meta.is_dir() && !meta.is_file() {
                    return Err(95);
                }
                self.fids.insert(
                    fid,
                    Fid {
                        path: file_path,
                        file,
                        entries: None,
                    },
                );
                out.extend(qid(&meta));
                out.extend(0u32.to_le_bytes());
            }
            24 => {
                let fid = self.fid(r.u32()?)?;
                r.u64()?;
                let meta = if let Some(file) = &fid.file {
                    host(file.metadata())?
                } else {
                    host(dir.symlink_metadata(path(&fid.path)))?
                };
                out.extend(0x7ffu64.to_le_bytes());
                out.extend(qid(&meta));
                out.extend(meta.mode().to_le_bytes());
                // Exported files belong to the guest's standard account; host
                // access still uses the capability and native host permissions.
                out.extend(1000u32.to_le_bytes());
                out.extend(1000u32.to_le_bytes());
                out.extend(meta.nlink().to_le_bytes());
                out.extend(0u64.to_le_bytes());
                out.extend(meta.len().to_le_bytes());
                out.extend(4096u64.to_le_bytes());
                out.extend(meta.blocks().to_le_bytes());
                for (s, n) in [
                    (meta.atime(), meta.atime_nsec()),
                    (meta.mtime(), meta.mtime_nsec()),
                    (meta.ctime(), meta.ctime_nsec()),
                    (0, 0),
                ] {
                    out.extend((s.max(0) as u64).to_le_bytes());
                    out.extend((n.max(0) as u64).to_le_bytes());
                }
                out.extend(0u64.to_le_bytes());
                out.extend(0u64.to_le_bytes());
            }
            116 | 118 => {
                let id = r.u32()?;
                let offset = r.u64()?;
                let count = r.u32()? as usize;
                if count > self.msize - 11 {
                    return Err(22);
                }
                let fid = self.fids.get_mut(&id).ok_or(9u32)?;
                let file = fid.file.as_mut().ok_or(9u32)?;
                host(file.seek(SeekFrom::Start(offset)))?;
                if kind == 116 {
                    let mut bytes = vec![0; count];
                    let n = host(file.read(&mut bytes))?;
                    out.extend((n as u32).to_le_bytes());
                    out.extend(&bytes[..n]);
                } else {
                    let bytes = r.bytes(count)?;
                    let n = host(file.write(bytes))?;
                    out.extend((n as u32).to_le_bytes());
                }
            }
            40 => {
                let id = r.u32()?;
                let offset = r.u64()? as usize;
                let count = (r.u32()? as usize).min(self.msize - 11);
                let existing_bytes: usize = self
                    .fids
                    .iter()
                    .filter(|(other, _)| **other != id)
                    .filter_map(|(_, fid)| fid.entries.as_ref())
                    .flat_map(|entries| entries.iter())
                    .map(|(name, _, _)| name.len() + 64)
                    .sum();
                let fid = self.fids.get_mut(&id).ok_or(9u32)?;
                if offset == 0 || fid.entries.is_none() {
                    let directory = host(dir.open_dir(path(&fid.path)))?;
                    let mut entries = Vec::new();
                    let mut entry_bytes = 0;
                    for entry in host(directory.entries())? {
                        let entry = host(entry)?;
                        let n = entry.file_name().into_string().map_err(|_| 84u32)?;
                        entry_bytes += n.len() + 64;
                        let meta = host(entry.metadata())?;
                        entries.push((
                            n,
                            qid(&meta),
                            if meta.is_dir() {
                                4
                            } else if meta.file_type().is_symlink() {
                                10
                            } else {
                                8
                            },
                        ));
                        if entries.len() > 16384
                            || entry_bytes > 1024 * 1024
                            || entry_bytes + existing_bytes > 4 * 1024 * 1024
                        {
                            return Err(27);
                        }
                    }
                    entries.sort_by(|a, b| a.0.cmp(&b.0));
                    fid.entries = Some(entries);
                }
                let mut bytes = Vec::new();
                for (i, (n, q, t)) in fid
                    .entries
                    .as_ref()
                    .ok_or(5u32)?
                    .iter()
                    .enumerate()
                    .skip(offset)
                {
                    let size = 24 + n.len();
                    if bytes.len() + size > count {
                        break;
                    }
                    bytes.extend(q);
                    bytes.extend(((i + 1) as u64).to_le_bytes());
                    bytes.push(*t);
                    string(&mut bytes, n)?;
                }
                out.extend((bytes.len() as u32).to_le_bytes());
                out.extend(bytes);
            }
            70 => {
                let directory = self.fid(r.u32()?)?.path.clone();
                let source = self.fid(r.u32()?)?.path.clone();
                let target = r.string()?;
                name(&target)?;
                let target = directory.join(target);
                let before = host(dir.symlink_metadata(path(&source)))?;
                if !before.is_file() {
                    return Err(95);
                }
                host(dir.hard_link(path(&source), dir, &target))?;
                let after = host(dir.symlink_metadata(&target))?;
                if !after.is_file() || after.ino() != before.ino() || after.dev() != before.dev() {
                    let _ = dir.remove_file(&target);
                    return Err(116);
                }
            }
            72 | 16 => {
                let fid = self.fid(r.u32()?)?;
                let n = r.string()?;
                name(&n)?;
                let file_path = fid.path.join(n);
                if kind == 72 {
                    let mode = r.u32()?;
                    let mut builder = DirBuilder::new();
                    builder.mode(mode & 0o7777);
                    host(dir.create_dir_with(&file_path, &builder))?;
                } else {
                    let target = r.string()?;
                    if target.contains('\0') {
                        return Err(22);
                    }
                    host(dir.symlink_contents(target, &file_path))?;
                }
                out.extend(qid(&host(dir.symlink_metadata(&file_path))?));
            }
            22 => {
                let fid = self.fid(r.u32()?)?;
                let link = host(dir.read_link_contents(path(&fid.path)))?;
                string(&mut out, link.to_str().ok_or(84u32)?)?;
            }
            74 | 20 => {
                let first = r.u32()?;
                let from;
                if kind == 74 {
                    let n = r.string()?;
                    name(&n)?;
                    from = self.fid(first)?.path.join(n);
                } else {
                    from = self.fid(first)?.path.clone();
                }
                let next = r.u32()?;
                let n = r.string()?;
                name(&n)?;
                let to = self.fid(next)?.path.join(n);
                if from.as_os_str().is_empty() {
                    return Err(16);
                }
                host(dir.rename(&from, dir, &to))?;
                for fid in self.fids.values_mut() {
                    if let Ok(suffix) = fid.path.strip_prefix(&from) {
                        fid.path = to.join(suffix);
                    }
                }
            }
            76 | 122 => {
                let id = r.u32()?;
                let fid = self.fid(id)?;
                let file_path;
                if kind == 76 {
                    let n = r.string()?;
                    name(&n)?;
                    file_path = fid.path.join(n);
                } else {
                    file_path = fid.path.clone();
                }
                if file_path.as_os_str().is_empty() {
                    return Err(16);
                }
                let is_dir = if kind == 76 {
                    r.u32()? & 0x200 != 0
                } else {
                    host(dir.symlink_metadata(&file_path))?.is_dir()
                };
                if is_dir {
                    host(dir.remove_dir(&file_path))?;
                } else {
                    host(dir.remove_file(&file_path))?;
                }
                if kind == 122 {
                    self.fids.remove(&id);
                }
            }
            26 => {
                let id = r.u32()?;
                let valid = r.u32()?;
                let mode = r.u32()?;
                let uid = r.u32()?;
                let gid = r.u32()?;
                let size = r.u64()?;
                if valid & 2 != 0 && uid != 1000 || valid & 4 != 0 && gid != 1000 {
                    return Err(1);
                }
                let fid = self.fid(id)?;
                if valid & 1 != 0 {
                    let permissions = Permissions::from_mode(mode & 0o7777);
                    if let Some(file) = &fid.file {
                        host(file.set_permissions(permissions))?;
                    } else {
                        host(dir.set_permissions(path(&fid.path), permissions))?;
                    }
                }
                if valid & 8 != 0 {
                    if let Some(file) = &fid.file {
                        host(file.set_len(size))?;
                    } else {
                        let mut opt = OpenOptions::new();
                        opt.write(true)
                            .custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY);
                        host(host(dir.open_with(path(&fid.path), &opt))?.set_len(size))?;
                    }
                }
                // Timestamp-only updates are supported by the host's file
                // handle; no ambient path reopen can race outside the grant.
                let atime_s = r.u64()?;
                let atime_n = r.u64()?;
                let mtime_s = r.u64()?;
                let mtime_n = r.u64()?;
                if valid & (16 | 32) != 0 {
                    let mut times = std::fs::FileTimes::new();
                    let now = std::time::SystemTime::now();
                    if valid & 16 != 0 {
                        let value = if valid & 128 != 0 {
                            std::time::UNIX_EPOCH
                                .checked_add(Duration::new(atime_s, atime_n.min(999999999) as u32))
                                .ok_or(22u32)?
                        } else {
                            now
                        };
                        times = times.set_accessed(value);
                    }
                    if valid & 32 != 0 {
                        let value = if valid & 256 != 0 {
                            std::time::UNIX_EPOCH
                                .checked_add(Duration::new(mtime_s, mtime_n.min(999999999) as u32))
                                .ok_or(22u32)?
                        } else {
                            now
                        };
                        times = times.set_modified(value);
                    }
                    let mut opt = OpenOptions::new();
                    opt.read(true)
                        .custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY);
                    let file = host(dir.open_with(path(&fid.path), &opt))?;
                    let meta = host(file.metadata())?;
                    if !meta.is_dir() && !meta.is_file() {
                        return Err(95);
                    }
                    host(file.into_std().set_times(times))?;
                }
            }
            50 => {
                let fid = self.fid(r.u32()?)?;
                if let Some(file) = &fid.file {
                    host(file.sync_all())?;
                }
            }
            52 => {
                self.fid(r.u32()?)?;
                out.push(0);
            }
            54 => {
                self.fid(r.u32()?)?;
                r.u8()?;
                let start = r.u64()?;
                let len = r.u64()?;
                let pid = r.u32()?;
                let client = r.string()?;
                out.push(2);
                out.extend(start.to_le_bytes());
                out.extend(len.to_le_bytes());
                out.extend(pid.to_le_bytes());
                string(&mut out, &client)?;
            }
            _ => return Err(95),
        }
        Ok(out)
    }
}

impl Vm {
    pub fn add_mount(
        &mut self,
        name: &str,
        host_path: impl AsRef<Path>,
        read_only: bool,
    ) -> Result<()> {
        ensure!(
            self.mounts.as_ref().is_none_or(|m| m.sessions.is_empty()),
            "add all mount grants before mounting"
        );
        let first = self.mounts.is_none();
        let mut mounts = self.mounts.take().unwrap_or_else(Mounts::new);
        let result = mounts.add(name, host_path.as_ref(), read_only);
        self.mounts = if result.is_err() && first {
            None
        } else {
            Some(mounts)
        };
        result?;
        if first {
            if let Err(errno) = self.socket_listen(564)? {
                self.mounts = None;
                anyhow::bail!("listen9p errno {errno}");
            }
        }
        Ok(())
    }
    pub fn mount_directories(&mut self, timeout: Duration) -> Result<()> {
        let exports = self
            .mounts
            .as_ref()
            .map(|m| {
                m.exports
                    .iter()
                    .map(|e| (e.name.clone(), e.read_only))
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        for (name, read_only) in exports {
            let guest_path = format!("/mnt/{name}");
            let mut argv = vec!["/usr/bin/kwbox".to_owned(), "9p".into(), name, guest_path];
            if read_only {
                argv.push("ro".into());
            }
            let mut command = Command::new(argv);
            command.user = Some("root".into());
            let output = self.exec(
                &command,
                &[],
                &ExecOptions {
                    timeout,
                    ..Default::default()
                },
            )?;
            ensure!(
                output.status.success(),
                "guest mount failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        Ok(())
    }
    pub fn unmount_directories(&mut self, timeout: Duration) -> Result<()> {
        let names = self
            .mounts
            .as_ref()
            .map(|m| m.exports.iter().map(|e| e.name.clone()).collect::<Vec<_>>())
            .unwrap_or_default();
        for name in names.iter().rev() {
            let mut command = Command::new([
                "/bin/busybox".to_owned(),
                "umount".into(),
                format!("/mnt/{name}"),
            ]);
            command.user = Some("root".into());
            let output = self.exec(
                &command,
                &[],
                &ExecOptions {
                    timeout,
                    ..Default::default()
                },
            )?;
            ensure!(
                output.status.success(),
                "unmount failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        if let Some(mounts) = self.mounts.take() {
            for session in mounts.sessions {
                let _ = self.socket_close(session.socket);
            }
        }
        self.socket_unlisten(564)?
            .map_err(|errno| anyhow::anyhow!("unlisten9p errno {errno}"))?;
        Ok(())
    }
    pub(crate) fn service_mounts(&mut self) -> Result<()> {
        if let Some(mut mounts) = self.mounts.take() {
            let result = mounts.pump(self);
            self.mounts = Some(mounts);
            result?;
        }
        Ok(())
    }
    pub fn socket_listen(&mut self, port: u32) -> Result<std::result::Result<(), u32>> {
        self.budget()?;
        Ok(self
            .guest
            .unkernel_vm_vm()
            .call_socket_listen(&mut self.store, port)?)
    }
    pub fn socket_accept(&mut self, port: u32) -> Result<std::result::Result<u32, u32>> {
        self.budget()?;
        Ok(self
            .guest
            .unkernel_vm_vm()
            .call_socket_accept(&mut self.store, port)?)
    }
    pub fn socket_unlisten(&mut self, port: u32) -> Result<std::result::Result<(), u32>> {
        self.budget()?;
        Ok(self
            .guest
            .unkernel_vm_vm()
            .call_socket_unlisten(&mut self.store, port)?)
    }
}

/// Host-backed repository operations, including confinement and read-only grants.
pub fn verify_mounts(runtime: &crate::Runtime, timeout: Duration) -> Result<()> {
    let temporary = tempfile::tempdir()?;
    let root = temporary.path().join("root");
    std::fs::create_dir(&root)?;
    let secret = temporary.path().join("secret");
    std::fs::write(&secret, b"OUTSIDE_SECRET")?;
    std::fs::write(root.join("original"), b"FROM_HOST")?;
    std::os::unix::fs::symlink(&secret, root.join("external"))?;
    let binary: Vec<u8> = (0..150_011).map(|i| (i * 17 % 256) as u8).collect();
    let mut vm = runtime.instantiate()?;
    vm.add_mount("repo", &root, false)?;
    vm.add_mount("readonly", &root, true)?;
    vm.boot()?;
    vm.mount_directories(timeout)?;
    let options = ExecOptions {
        timeout,
        ..Default::default()
    };
    ensure!(
        vm.read_file("/mnt/repo/original", 100, timeout)? == b"FROM_HOST",
        "9p host read mismatch"
    );
    vm.write_file("/mnt/repo/binary", &binary, timeout)?;
    ensure!(
        std::fs::read(root.join("binary"))? == binary,
        "9p guest write mismatch"
    );
    ensure!(
        vm.read_file("/mnt/repo/binary", binary.len(), timeout)? == binary,
        "9p binary roundtrip mismatch"
    );
    let output=vm.exec(&Command::shell("set -e; cd /mnt/repo; mkdir dir; mv binary dir/moved; chmod 600 dir/moved; printf EDITED > original; ls -a dir | grep moved; ln -s original local-link; test \"$(cat local-link)\" = EDITED; rm local-link; rm dir/moved; rmdir dir"),&[],&options)?;
    ensure!(
        output.status.success(),
        "9p repository operations failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    ensure!(
        std::fs::read(root.join("original"))? == b"EDITED" && !root.join("dir").exists(),
        "host did not observe repository edits"
    );
    let linked=vm.exec(&Command::shell("ln /mnt/repo/original /mnt/repo/hardlink; printf SHARED >/mnt/repo/hardlink; test \"$(cat /mnt/repo/original)\" = SHARED"),&[],&options)?;
    ensure!(
        linked.status.success(),
        "9p regular-file hardlink failed: {}",
        String::from_utf8_lossy(&linked.stderr)
    );
    use std::os::unix::fs::MetadataExt as HostMetadataExt;
    ensure!(
        std::fs::metadata(root.join("original"))?.ino()
            == std::fs::metadata(root.join("hardlink"))?.ino()
            && std::fs::read(root.join("original"))? == b"SHARED",
        "hardlink inode/edit visibility mismatch"
    );
    let denied_link = vm.exec(
        &Command::shell("ln /mnt/readonly/original /mnt/readonly/must-not-link"),
        &[],
        &options,
    )?;
    ensure!(
        !denied_link.status.success() && !root.join("must-not-link").exists(),
        "read-only mount accepted hardlink"
    );
    let ro = vm.exec(
        &Command::shell("printf BAD >/mnt/readonly/original"),
        &[],
        &options,
    )?;
    ensure!(
        !ro.status.success() && std::fs::read(root.join("original"))? == b"SHARED",
        "read-only mount accepted write"
    );
    let escape = vm.exec(&Command::shell("cat /mnt/repo/external"), &[], &options)?;
    ensure!(
        !escape.status.success()
            && !escape
                .stdout
                .windows(b"OUTSIDE_SECRET".len())
                .any(|w| w == b"OUTSIDE_SECRET"),
        "host symlink escaped grant"
    );
    // A mounted stream cannot be silently restored without its directory grant.
    ensure!(
        vm.save_snapshot(temporary.path().join("must-refuse.snapshot"))
            .is_err(),
        "snapshot accepted a live host mount"
    );
    vm.unmount_directories(timeout)?;
    vm.shutdown()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn session() -> Session {
        Session {
            socket: 1,
            export: Some(0),
            fids: HashMap::from([(
                1,
                Fid {
                    path: PathBuf::new(),
                    file: None,
                    entries: None,
                },
            )]),
            rx: Vec::new(),
            tx: VecDeque::new(),
            sent: 0,
            msize: MSIZE,
        }
    }
    #[test]
    fn directory_capability_and_read_only_policy() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().join("root");
        std::fs::create_dir(&root)?;
        std::fs::write(temp.path().join("outside"), b"secret")?;
        std::os::unix::fs::symlink(temp.path(), root.join("escape"))?;
        let mut mounts = Mounts::new();
        mounts.add("repo", &root, false)?;
        let mut s = session();
        let mut walk = Vec::new();
        walk.extend(1u32.to_le_bytes());
        walk.extend(2u32.to_le_bytes());
        walk.extend(2u16.to_le_bytes());
        string(&mut walk, "escape").unwrap();
        string(&mut walk, "outside").unwrap();
        // A partial walk may reveal the symlink's qid but never the outside file.
        let result = s.request(110, &walk, &mounts.exports);
        assert!(result.is_err() || !s.fids.contains_key(&2));
        mounts.exports[0].read_only = true;
        let mut create = 1u32.to_le_bytes().to_vec();
        string(&mut create, "file").unwrap();
        create.extend(1u32.to_le_bytes());
        create.extend(0o600u32.to_le_bytes());
        create.extend(1000u32.to_le_bytes());
        assert_eq!(s.request(14, &create, &mounts.exports), Err(30));
        assert!(!root.join("file").exists());
        assert!(mounts.add("../bad", &root, false).is_err());
        Ok(())
    }
    #[test]
    fn fifo_open_cannot_block_pump() -> Result<()> {
        use std::os::unix::ffi::OsStrExt;
        let temporary = tempfile::tempdir()?;
        let fifo = temporary.path().join("pipe");
        let cpath = std::ffi::CString::new(fifo.as_os_str().as_bytes())?;
        // The path belongs to this test's private directory and outlives the call.
        ensure!(
            unsafe { libc::mkfifo(cpath.as_ptr(), 0o600) } == 0,
            "mkfifo failed"
        );
        let mut mounts = Mounts::new();
        mounts.add("repo", temporary.path(), false)?;
        let mut s = session();
        s.fids.insert(
            2,
            Fid {
                path: PathBuf::from("pipe"),
                file: None,
                entries: None,
            },
        );
        let request = [2u32.to_le_bytes(), 0u32.to_le_bytes()].concat();
        let started = std::time::Instant::now();
        assert_eq!(s.request(12, &request, &mounts.exports), Err(95));
        assert!(started.elapsed() < Duration::from_secs(1));
        let mut link = [1u32.to_le_bytes(), 2u32.to_le_bytes()].concat();
        string(&mut link, "must-not-link-fifo").unwrap();
        assert_eq!(s.request(70, &link, &mounts.exports), Err(95));
        assert!(!temporary.path().join("must-not-link-fifo").exists());
        std::fs::write(temporary.path().join("regular"), b"shared")?;
        s.fids.get_mut(&2).unwrap().path = PathBuf::from("regular");
        let mut link = [1u32.to_le_bytes(), 2u32.to_le_bytes()].concat();
        string(&mut link, "linked").unwrap();
        assert_eq!(s.request(70, &link, &mounts.exports), Ok(Vec::new()));
        use std::os::unix::fs::MetadataExt as HostMetadataExt;
        assert_eq!(
            std::fs::metadata(temporary.path().join("regular"))?.ino(),
            std::fs::metadata(temporary.path().join("linked"))?.ino()
        );
        mounts.exports[0].read_only = true;
        let mut link = [1u32.to_le_bytes(), 2u32.to_le_bytes()].concat();
        string(&mut link, "readonly").unwrap();
        assert_eq!(s.request(70, &link, &mounts.exports), Err(30));
        Ok(())
    }
}
