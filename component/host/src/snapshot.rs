// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (c) 2026 Luiz Ribeiro
use crate::exports::unkernel::vm::snapshot::{CaptureState, Image};
use crate::{Command, ExecOptions, OUTPUT_LIMIT, Runtime, StepResult, Vm};
use anyhow::{Context, Result, bail, ensure};
use sha2::{Digest, Sha256};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::time::{Duration, Instant};

const MAGIC: &[u8; 8] = b"KWVMIMG2";
const IMAGE_VERSION: u32 = 2;
const MEMORY_BYTES: u32 = 464 * 1024 * 1024;
const CHUNK_BYTES: u32 = 65536;
const DISK_MANIFEST_LIMIT: usize = 65536;
const HEADER_BYTES: usize = 64;
const SHA256_BYTES: usize = 32;
const PARK_TIMEOUT: Duration = Duration::from_secs(5);

struct Header {
    artifact: [u8; SHA256_BYTES],
    image: Image,
    manifest_len: u32,
    output_len: u32,
}

impl Header {
    fn encode(&self) -> [u8; HEADER_BYTES] {
        let mut header = [0; HEADER_BYTES];
        header[..8].copy_from_slice(MAGIC);
        header[8..40].copy_from_slice(&self.artifact);
        header[40..44].copy_from_slice(&self.image.version.to_le_bytes());
        header[44..48].copy_from_slice(&self.image.bytes.to_le_bytes());
        header[48..56].copy_from_slice(&self.image.monotonic_ns.to_le_bytes());
        header[56..60].copy_from_slice(&self.manifest_len.to_le_bytes());
        header[60..64].copy_from_slice(&self.output_len.to_le_bytes());
        header
    }

    fn decode(header: &[u8; HEADER_BYTES]) -> Result<Self> {
        ensure!(&header[..8] == MAGIC, "unknown VM snapshot file format");
        let read_u32 = |offset| u32::from_le_bytes(header[offset..offset + 4].try_into().unwrap());
        let read_u64 = |offset| u64::from_le_bytes(header[offset..offset + 8].try_into().unwrap());
        let image = Image {
            version: read_u32(40),
            bytes: read_u32(44),
            monotonic_ns: read_u64(48),
        };
        ensure!(
            image.version == IMAGE_VERSION && image.bytes == MEMORY_BYTES,
            "unsupported VM snapshot geometry"
        );
        let manifest_len = read_u32(56);
        let output_len = read_u32(60);
        ensure!(
            manifest_len as usize <= DISK_MANIFEST_LIMIT && output_len as usize <= OUTPUT_LIMIT,
            "VM snapshot metadata exceeds limits"
        );
        Ok(Self {
            artifact: header[8..40].try_into().unwrap(),
            image,
            manifest_len,
            output_len,
        })
    }
}

impl Vm {
    /// Save the paused guest, including unread console bytes, to a new file.
    pub fn save_snapshot(&mut self, path: impl AsRef<Path>) -> Result<()> {
        ensure!(
            self.mounts.is_none() && self.wasi_service.is_none() && self.forwards.is_empty(),
            "snapshot requires guest directory, forwarded port and kwwasi services to be detached"
        );
        let path = path.as_ref();
        let directory = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let mut file = tempfile::NamedTempFile::new_in(directory)?;
        self.service_disks()?;
        self.budget()?;
        ensure!(
            self.guest
                .unkernel_vm_snapshot()
                .call_request_capture(&mut self.store)?,
            "snapshot requires a running VM without host networking or live sockets"
        );

        let transfer = (|| -> Result<()> {
            let image = self.wait_until_parked()?;
            // Seal and hash disks at Linux's consistent point. Time spent
            // hashing does not change the saved monotonic clock epoch.
            let manifest = self.snapshot_disks()?;
            ensure!(
                manifest.len() <= DISK_MANIFEST_LIMIT,
                "snapshot disk manifest exceeds limit"
            );
            self.write_snapshot(file.as_file_mut(), image, &manifest)?;
            file.as_file().sync_all()?;
            Ok(())
        })();
        let release = self.budget().and_then(|()| {
            Ok(self
                .guest
                .unkernel_vm_snapshot()
                .call_end_capture(&mut self.store, transfer.is_ok())?)
        });
        transfer?;
        release?;
        file.persist_noclobber(path)
            .with_context(|| format!("save snapshot to {}", path.display()))?;
        Ok(())
    }

    fn wait_until_parked(&mut self) -> Result<Image> {
        let deadline = Instant::now() + PARK_TIMEOUT;
        loop {
            self.budget()?;
            match self
                .guest
                .unkernel_vm_snapshot()
                .call_capture_status(&mut self.store)?
            {
                CaptureState::Ready => {
                    self.budget()?;
                    return self
                        .guest
                        .unkernel_vm_snapshot()
                        .call_begin_capture(&mut self.store)?
                        .context("device requests are still outstanding at the snapshot point");
                }
                CaptureState::Failed => bail!("Linux could not park all guest tasks"),
                CaptureState::Idle => bail!("snapshot request stopped before Linux parked"),
                CaptureState::Pending => (),
            }
            ensure!(
                Instant::now() < deadline,
                "timed out waiting for Linux's snapshot point"
            );
            let state = self.step()?;
            if let StepResult::Exited(code) = state {
                bail!("guest exited with {code} while parking for a snapshot");
            }
            self.pause(&state);
        }
    }

    fn write_snapshot(&mut self, file: &mut File, image: Image, manifest: &[u8]) -> Result<()> {
        ensure!(
            image.version == IMAGE_VERSION && image.bytes == MEMORY_BYTES,
            "unsupported component snapshot geometry"
        );
        let header = Header {
            artifact: self.component_hash,
            image,
            manifest_len: manifest.len() as u32,
            output_len: self.output.len() as u32,
        }
        .encode();
        let mut digest = Sha256::new();
        for bytes in [&header[..], manifest, &self.output] {
            file.write_all(bytes)?;
            digest.update(bytes);
        }

        for offset in (0..MEMORY_BYTES).step_by(CHUNK_BYTES as usize) {
            self.budget()?;
            let chunk = self
                .guest
                .unkernel_vm_snapshot()
                .call_read_chunk(&mut self.store, offset)?;
            ensure!(
                chunk.len() == CHUNK_BYTES as usize,
                "invalid component snapshot chunk"
            );
            digest.update(&chunk);
            if chunk.iter().all(|&byte| byte == 0) {
                file.seek(SeekFrom::Current(i64::from(CHUNK_BYTES)))?;
            } else {
                file.write_all(&chunk)?;
            }
        }
        file.write_all(&digest.finalize())?;
        Ok(())
    }
}

impl Runtime {
    /// Restore a trusted snapshot into a fresh Store. The caller attaches the
    /// exact locked disk images before any snapshot state is accepted.
    pub fn restore_snapshot(
        &self,
        path: impl AsRef<Path>,
        attach: impl FnOnce(&mut Vm) -> Result<()>,
    ) -> Result<Vm> {
        let mut file = File::open(path)?;
        let mut encoded = [0; HEADER_BYTES];
        file.read_exact(&mut encoded)?;
        let header = Header::decode(&encoded)?;
        ensure!(
            header.artifact == self.component_hash,
            "snapshot was built from a different component artifact"
        );
        let expected = (HEADER_BYTES + SHA256_BYTES) as u64
            + u64::from(MEMORY_BYTES)
            + u64::from(header.manifest_len)
            + u64::from(header.output_len);
        ensure!(
            file.metadata()?.len() == expected,
            "snapshot file length does not match its header"
        );
        let mut manifest = vec![0; header.manifest_len as usize];
        file.read_exact(&mut manifest)?;
        let mut output = vec![0; header.output_len as usize];
        file.read_exact(&mut output)?;
        let mut digest = Sha256::new();
        digest.update(encoded);
        digest.update(&manifest);
        digest.update(&output);

        let mut vm = self.instantiate()?;
        attach(&mut vm)?;
        vm.validate_snapshot_disks(&manifest)?;
        vm.budget()?;
        ensure!(
            vm.guest
                .unkernel_vm_snapshot()
                .call_begin_restore(&mut vm.store, header.image)?,
            "component rejected snapshot metadata"
        );

        let mut chunk = vec![0; CHUNK_BYTES as usize];
        for offset in (0..MEMORY_BYTES).step_by(CHUNK_BYTES as usize) {
            file.read_exact(&mut chunk)?;
            digest.update(&chunk);
            vm.budget()?;
            ensure!(
                vm.guest
                    .unkernel_vm_snapshot()
                    .call_write_chunk(&mut vm.store, offset, &chunk)?,
                "component rejected snapshot chunk at offset {offset}"
            );
        }
        let mut checksum = [0; SHA256_BYTES];
        file.read_exact(&mut checksum)?;
        ensure!(
            <[u8; SHA256_BYTES]>::from(digest.finalize()) == checksum,
            "VM snapshot checksum does not match"
        );
        vm.clock.rebase(header.image.monotonic_ns);
        vm.budget()?;
        ensure!(
            vm.guest
                .unkernel_vm_snapshot()
                .call_finish_restore(&mut vm.store)?,
            "component rejected restored VM state"
        );
        vm.output = output;
        Ok(vm)
    }
}

pub fn verify_snapshot(runtime: &Runtime, timeout: Duration) -> Result<()> {
    let directory = tempfile::tempdir()?;
    let image = directory.path().join("sleeping-vm.snapshot");
    let mut source = runtime.instantiate()?;
    source.boot()?;
    source.wait_for(b"# ", timeout)?;
    source.take_output();
    source.send(b"/bin/busybox sleep 60 & victim=$!; (/bin/busybox sleep 2; kill -TERM \"$victim\"; printf 'SAVED_%s\n' A) & (/bin/busybox sleep 4; printf 'SAVED_%s\n' B) & printf 'SAVED_%s\n' START; wait \"$victim\"; printf 'SAVED_%s=%s\n' INTERRUPTED $?; wait; printf 'SAVED_%s\n' DONE\n", timeout)?;
    source.wait_for(b"SAVED_START", timeout)?;
    let deadline = Instant::now() + timeout;
    loop {
        match source.step()? {
            StepResult::Timer(_) => break,
            StepResult::Exited(code) => bail!("snapshot test guest exited before capture: {code}"),
            _ => ensure!(Instant::now() < deadline, "guest did not park on a timer"),
        }
    }
    source.save_snapshot(&image)?;
    source.wait_for(b"SAVED_DONE", timeout)?;
    source.shutdown()?;
    drop(source);

    let mut restored = runtime.restore_snapshot(&image, |_| Ok(()))?;
    ensure!(
        restored
            .output()
            .windows(11)
            .any(|bytes| bytes == b"SAVED_START"),
        "snapshot lost unread console output"
    );
    let before = Instant::now();
    restored.wait_for(b"SAVED_DONE", timeout)?;
    ensure!(
        before.elapsed() >= Duration::from_secs(1),
        "guest timers expired during snapshot transfer"
    );
    for marker in [b"SAVED_A".as_slice(), b"SAVED_B", b"SAVED_INTERRUPTED=143"] {
        ensure!(
            restored
                .output()
                .windows(marker.len())
                .any(|bytes| bytes == marker),
            "snapshot lost a sleeping task"
        );
    }
    let first = random_from_guest(&mut restored, timeout)?;
    restored.shutdown()?;
    drop(restored);
    let mut second_restore = runtime.restore_snapshot(&image, |_| Ok(()))?;
    second_restore.wait_for(b"SAVED_DONE", timeout)?;
    let second = random_from_guest(&mut second_restore, timeout)?;
    ensure!(
        first != second,
        "restored VMs produced identical first /dev/urandom bytes"
    );
    second_restore.shutdown()?;
    Ok(())
}

fn random_from_guest(vm: &mut Vm, timeout: Duration) -> Result<Vec<u8>> {
    let output = vm.exec(
        &Command::new(["/bin/busybox", "head", "-c", "32", "/dev/urandom"]),
        &[],
        &ExecOptions {
            timeout,
            ..Default::default()
        },
    )?;
    ensure!(
        output.status.success() && output.stdout.len() == 32,
        "could not read restored guest entropy"
    );
    Ok(output.stdout)
}
