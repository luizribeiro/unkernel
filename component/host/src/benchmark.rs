// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (c) 2026 Luiz Ribeiro
use crate::{Command, ExecOptions, Runtime};
use anyhow::{Result, ensure};
use std::path::Path;
use std::time::{Duration, Instant};

/// Repeatable headless workloads. Compilation uses a fresh engine each time.
pub fn benchmark(
    component: &Path,
    tcc: Option<&Path>,
    iterations: usize,
    timeout: Duration,
    disks: &[(String, bool)],
) -> Result<()> {
    ensure!(
        (3..=15).contains(&iterations),
        "benchmark iterations must be 3..=15"
    );
    let tcc = tcc.map(std::fs::read).transpose()?;
    let options = ExecOptions {
        timeout,
        ..Default::default()
    };
    let binary: Vec<u8> = (0..131072).map(|i| (i * 31 % 256) as u8).collect();
    let mut compile = Vec::new();
    let mut boot = Vec::new();
    let mut forks = Vec::new();
    let mut cpu = Vec::new();
    let mut files = Vec::new();
    let mut builds = Vec::new();
    for iteration in 0..iterations {
        eprintln!("benchmark iteration {}/{}", iteration + 1, iterations);
        let started = Instant::now();
        let runtime = Runtime::load(component)?;
        compile.push(started.elapsed());
        let mut vm = runtime.instantiate()?;
        for (path, read_only) in disks {
            vm.attach_disk(path, *read_only)?;
        }
        let started = Instant::now();
        vm.boot()?;
        ensure!(
            vm.exec(&Command::new(["/bin/busybox", "true"]), &[], &options)?
                .status
                .success(),
            "first command failed"
        );
        boot.push(started.elapsed());
        let started = Instant::now();
        let output = vm.exec(
            &Command::shell(
                "i=0; while [ $i -lt 20 ]; do /bin/busybox true || exit; i=$((i+1)); done",
            ),
            &[],
            &options,
        )?;
        ensure!(output.status.success(), "fork/exec workload failed");
        forks.push(started.elapsed());
        let started = Instant::now();
        vm.write_file("/tmp/bench.bin", &binary, timeout)?;
        ensure!(
            vm.read_file("/tmp/bench.bin", binary.len(), timeout)? == binary,
            "benchmark binary roundtrip mismatch"
        );
        files.push(started.elapsed());
        let started = Instant::now();
        let output = vm.exec(&Command::shell("i=0; while [ $i -lt 8 ]; do /bin/busybox sha256sum /tmp/bench.bin >/dev/null || exit; i=$((i+1)); done"), &[], &options)?;
        ensure!(output.status.success(), "CPU SHA-256 workload failed");
        cpu.push(started.elapsed());
        if let Some(tcc) = &tcc {
            vm.write_file("/tmp/tcc", tcc, timeout)?;
            ensure!(
                vm.exec(
                    &Command::new(["/bin/busybox", "chmod", "700", "/tmp/tcc"]),
                    &[],
                    &options
                )?
                .status
                .success(),
                "chmod TCC failed"
            );
            let started = Instant::now();
            for expected in [17, 29] {
                let source = format!(
                    "void _start(void) {{ __asm__ volatile(\"mov x0, #{expected}\\nmov x8, #93\\n.long 0xd4000001\"); for (;;) {{}} }}\n"
                );
                vm.write_file("/tmp/edited.c", source.as_bytes(), timeout)?;
                let built = vm.exec(
                    &Command::new([
                        "/tmp/tcc",
                        "-nostdlib",
                        "-static",
                        "-o",
                        "/tmp/edited",
                        "/tmp/edited.c",
                    ]),
                    &[],
                    &options,
                )?;
                ensure!(
                    built.status.success(),
                    "guest-native TCC build: {}",
                    String::from_utf8_lossy(&built.stderr)
                );
                let ran = vm.exec(&Command::new(["/tmp/edited"]), &[], &options)?;
                ensure!(
                    ran.status.code() == expected,
                    "edited program returned {}, expected {expected}",
                    ran.status.code()
                );
            }
            builds.push(started.elapsed());
        }
        vm.shutdown_clean(timeout)?;
    }
    println!(
        "host={} arch={} iterations={} statistic=median",
        std::env::consts::OS,
        std::env::consts::ARCH,
        iterations
    );
    report("wasmtime_compile", &mut compile);
    report("boot_to_first_structured_command", &mut boot);
    report("fork_exec_20", &mut forks);
    report("binary_file_roundtrip_128kib", &mut files);
    report("cpu_sha256_1mib", &mut cpu);
    if !builds.is_empty() {
        report("guest_tcc_edit_build_run_twice", &mut builds);
    }
    Ok(())
}

fn report(name: &str, samples: &mut [Duration]) {
    samples.sort_unstable();
    let middle = samples.len() / 2;
    let median = if samples.len() % 2 == 0 {
        (samples[middle - 1] + samples[middle]) / 2
    } else {
        samples[middle]
    };
    println!("{name}_ms={:.3}", median.as_secs_f64() * 1000.0);
}
