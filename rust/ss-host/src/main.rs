// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (C) 2026 Pooya Parsa <pooya@pi0.io>
// Boot the unkernel kernel (a wasm module) on the wasmtime crate with real
// task switching: every kernel task runs on its own native stack, and the
// kernel's wasm_switch_to import performs a genuine context switch between
// them. See the crate docs (lib.rs) and NOTES.md.
//
//   ss-host [--kernel PATH] [--initrd FILE] [--cmdline STRING]
//           [--memory-mib N]
//
// Defaults: --kernel vendor/build/bundle/unkernel.wasm (the bundle's
// initramfs and command line, if it has them), --memory-mib 1024. The
// process exit code is the kernel's (proc_exit's code: 0 power off, 1
// halt, 2 restart, 253 panic), or 1 for a host-side failure, or 255 for
// a trap.
//
//   ss-host /tmp/unkernel-npm/package/dist/unkernel.wasm \
//           --cmdline "console=hvc0 rdinit=/bin/busybox echo hello"

use std::env;
use std::path::PathBuf;

use unkernel_ss_host::{run, RunOptions};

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
                eprintln!("ss-host: {a} needs a value");
                std::process::exit(1);
            })
        };
        match a.as_str() {
            "--help" | "-h" => {
                println!("usage: ss-host [--kernel PATH] [--initrd FILE] [--cmdline STRING] [--memory-mib N]");
                return;
            }
            "--kernel" => opts.kernel = PathBuf::from(next()),
            "--initrd" => opts.initrd = Some(PathBuf::from(next())),
            "--cmdline" => opts.cmdline = Some(next()),
            "--memory-mib" => {
                opts.memory_mib = next().parse().unwrap_or_else(|_| {
                    eprintln!("ss-host: --memory-mib needs a number");
                    std::process::exit(1);
                });
            }
            s if s.starts_with('-') => {
                eprintln!("ss-host: unknown option {s}");
                std::process::exit(1);
            }
            s => {
                // One positional argument is the kernel path.
                if opts.kernel == PathBuf::from(DEFAULT_KERNEL) {
                    opts.kernel = PathBuf::from(s);
                } else {
                    eprintln!("ss-host: unexpected argument {s}");
                    std::process::exit(1);
                }
            }
        }
        i += 1;
    }

    std::process::exit(run(&opts));
}
