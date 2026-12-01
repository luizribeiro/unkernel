// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (C) 2026 Pooya Parsa <pooya@pi0.io>
// Run one Unkernel guest per process on the native AArch64 stack-switching host.

use std::env;
use std::path::PathBuf;

use unkernel_ss_host::{run, RunOptions};

const DEFAULT_KERNEL: &str = "vendor/build/bundle/unkernel.wasm";
const DEFAULT_MEMORY_MIB: u64 = 1024;

fn main() {
    let mut opts = RunOptions {
        kernel: PathBuf::from(DEFAULT_KERNEL),
        initrd: None,
        disk_ro: None,
        cmdline: None,
        memory_mib: DEFAULT_MEMORY_MIB,
        cpus: 1,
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
                println!("usage: ss-host [--kernel PATH] [--initrd FILE] [--cmdline STRING] [--memory-mib N] [--cpus N] [--disk-ro IMAGE]");
                return;
            }
            "--kernel" => opts.kernel = PathBuf::from(next()),
            "--disk-ro" => opts.disk_ro = Some(PathBuf::from(next())),
            "--initrd" => opts.initrd = Some(PathBuf::from(next())),
            "--cmdline" => opts.cmdline = Some(next()),
            "--cpus" => {
                opts.cpus = next().parse().unwrap_or_else(|_| {
                    eprintln!("ss-host: --cpus needs a number");
                    std::process::exit(1);
                });
            }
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
