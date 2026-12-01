// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (C) 2026 Luiz Ribeiro
use crate::Vm;
use anyhow::{Context, Result, ensure};
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

pub(crate) struct Disk {
    pub(crate) file: File,
    pub(crate) path: PathBuf,
    pub(crate) read_only: bool,
}

impl Vm {
    /// Attach an existing whole-device image before boot; index zero is /dev/wda.
    pub fn attach_disk(&mut self, path: impl AsRef<Path>, read_only: bool) -> Result<()> {
        let path = path.as_ref().canonicalize()?;
        let file = OpenOptions::new()
            .read(true)
            .write(!read_only)
            .open(&path)
            .with_context(|| format!("open disk {}", path.display()))?;
        ensure!(file.metadata()?.is_file(), "disk must be a regular file");
        if read_only {
            file.try_lock_shared()
        } else {
            file.try_lock()
        }
        .with_context(|| format!("disk is in use: {}", path.display()))?;
        self.budget()?;
        let size = file.metadata()?.len();
        ensure!(
            self.guest
                .unkernel_vm_block()
                .call_attach(&mut self.store, size, read_only)?,
            "disk must be sector-aligned, nonempty, and attached before kernel probe"
        );
        self.disks.push(Disk {
            file,
            path,
            read_only,
        });
        Ok(())
    }

    pub(crate) fn service_disks(&mut self) -> Result<()> {
        if self.disks.is_empty() {
            return Ok(());
        }
        loop {
            self.budget()?;
            let device = self.guest.unkernel_vm_block();
            let Some(req) = device.call_next(&mut self.store)? else {
                return Ok(());
            };
            let disk = self
                .disks
                .get_mut(req.disk as usize)
                .context("unknown disk index")?;
            let mut data = Vec::new();
            let io = (|| -> Result<()> {
                let len = req.size as usize;
                ensure!(len <= 512 * 1024, "request exceeds kwblk limit");
                if req.op != 2 {
                    let disk_size = disk.file.metadata()?.len();
                    ensure!(
                        req.offset
                            .checked_add(len as u64)
                            .is_some_and(|n| n <= disk_size),
                        "request exceeds disk size"
                    );
                    disk.file.seek(SeekFrom::Start(req.offset))?;
                }
                match req.op {
                    0 => {
                        data.resize(len, 0);
                        disk.file.read_exact(&mut data)?;
                    }
                    1 => {
                        ensure!(
                            !disk.read_only && req.data.len() == len,
                            "invalid disk write"
                        );
                        disk.file.write_all(&req.data)?;
                    }
                    2 => {
                        if !disk.read_only {
                            disk.file.sync_data()?;
                        }
                    }
                    _ => anyhow::bail!("unsupported block operation"),
                }
                Ok(())
            })();
            if let Err(ref error) = io {
                eprintln!("{} at byte {}: {error}", disk.path.display(), req.offset);
                data.clear();
            }
            let success = io.is_ok();
            self.budget()?;
            ensure!(
                self.guest
                    .unkernel_vm_block()
                    .call_complete(&mut self.store, success, &data)?,
                "component rejected block completion"
            );
        }
    }
}

impl Vm {
    // Order, geometry, access mode and bytes identify each explicitly supplied
    // medium. Do not deserialize paths or reopen files named by a snapshot.
    pub(crate) fn snapshot_disks(&self) -> Result<Vec<u8>> {
        use sha2::{Digest, Sha256};
        use std::os::unix::fs::FileExt;
        let mut manifest = vec![u8::try_from(self.disks.len())?];
        let mut buf = vec![0; 1024 * 1024];
        for disk in &self.disks {
            if !disk.read_only {
                disk.file.sync_all()?;
            }
            let initial = disk.file.metadata()?;
            let len = initial.len();
            let mut hash = Sha256::new();
            let mut off = 0;
            while off < len {
                let n = (len - off).min(buf.len() as u64) as usize;
                disk.file.read_exact_at(&mut buf[..n], off)?;
                hash.update(&buf[..n]);
                off += n as u64;
            }
            let after = disk.file.metadata()?;
            ensure!(
                len == after.len() && initial.modified()? == after.modified()?,
                "disk changed while capturing its identity: {}",
                disk.path.display()
            );
            manifest.push(u8::from(disk.read_only));
            manifest.extend_from_slice(&len.to_le_bytes());
            manifest.extend_from_slice(&hash.finalize());
        }
        Ok(manifest)
    }

    pub(crate) fn validate_snapshot_disks(&self, expected: &[u8]) -> Result<()> {
        ensure!(
            self.snapshot_disks()? == expected,
            "attached disks differ from snapshot (order, access mode, length or contents)"
        );
        Ok(())
    }
}
