// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (C) 2026 Pooya Parsa <pooya@pi0.io>
// Boot the unkernel kernel (a wasm module) on the wasmtime crate, in batch
// mode: without JSPI, the kernel only runs workloads where the sole task
// never blocks and no second task ever becomes runnable (a one-shot
// program to completion). See the crate docs (lib.rs) and README.md.
//
//   wasmtime-host [--kernel PATH] [--initrd FILE] [--cmdline STRING]
//                 [--memory-mib N]
//
// Defaults: --kernel vendor/build/bundle/unkernel.wasm (the bundle's
// initramfs and command line, if it has them), --memory-mib 1024. The
// process exit code is the kernel's (proc_exit's code: 0 power off, 1
// halt, 2 restart, 253 panic), or 1 for a host-side failure, or 255 for
// a trap.
//
//   cargo run -- vendor/build/bundle/unkernel.wasm   # one positional arg
//   cargo run -- --kernel vendor/build/kernel/vmlinux32.wasm \
//                --initrd vendor/build/initramfs/base-test.cpio \
//                --cmdline "console=hvc0 rdinit=/usr/bin/kwtest"

use std::env;
use std::path::PathBuf;

use unkernel_wasmtime_host::{run, RunOptions};

const DEFAULT_KERNEL: &str = "vendor/build/bundle/unkernel.wasm";
const DEFAULT_MEMORY_MIB: u64 = 1024;

fn main() {
    let mut opts = RunOptions {
        kernel: PathBuf::from(DEFAULT_KERNEL),
        initrd: None,
        cmdline: None,
        memory_mib: DEFAULT_MEMORY_MIB,
    };

    let args: Vec<String> = env::args().skip(1).collect();
    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        let mut next = || {
            i += 1;
            args.get(i).cloned().unwrap_or_else(|| {
                eprintln!("wasmtime-host: {a} needs a value");
                std::process::exit(1);
            })
        };
        match a.as_str() {
            "--help" | "-h" => {
                println!("usage: wasmtime-host [--kernel PATH] [--initrd FILE] [--cmdline STRING] [--memory-mib N]");
                return;
            }
            "--kernel" => opts.kernel = PathBuf::from(next()),
            "--initrd" => opts.initrd = Some(PathBuf::from(next())),
            "--cmdline" => opts.cmdline = Some(next()),
            "--memory-mib" => {
                opts.memory_mib = next().parse().unwrap_or_else(|_| {
                    eprintln!("wasmtime-host: --memory-mib needs a number");
                    std::process::exit(1);
                });
            }
            s if s.starts_with('-') => {
                eprintln!("wasmtime-host: unknown option {s}");
                std::process::exit(1);
            }
            s => {
                // One positional argument is the kernel path.
                if opts.kernel == PathBuf::from(DEFAULT_KERNEL) {
                    opts.kernel = PathBuf::from(s);
                } else {
                    eprintln!("wasmtime-host: unexpected argument {s}");
                    std::process::exit(1);
                }
            }
        }
        i += 1;
    }

    std::process::exit(run(&opts));
}
