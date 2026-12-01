// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (c) 2026 Luiz Ribeiro
use anyhow::{Context, Result, bail, ensure};
use std::io::{IsTerminal, Read, Write};
use std::time::Duration;
use unkernel_component_host::{
    Command, Endpoint, ExecOptions, MAX_FILE_BYTES, Runtime, StepResult, Vm, verify,
    verify_processes,
};

fn main() -> Result<()> {
    let mut args = std::env::args().skip(1).peekable();
    let mut disks = Vec::new();
    let mut endpoints: Vec<Endpoint> = Vec::new();
    let mut mounts: Vec<(String, String, bool)> = Vec::new();
    let mut shm = false;
    let mut wasi_programs = false;
    let mut forwards: Vec<(u16, u16)> = Vec::new();
    while args.peek().is_some_and(|arg| {
        matches!(
            arg.as_str(),
            "--disk-ro"
                | "--disk-rw"
                | "--net-endpoint"
                | "--mount"
                | "--mount-ro"
                | "--mount-rw"
                | "--shm"
                | "--wasi-programs"
                | "--forward"
        )
    }) {
        let flag = args.next().unwrap();
        if flag == "--shm" {
            shm = true;
            continue;
        }
        if flag == "--wasi-programs" {
            wasi_programs = true;
            continue;
        }
        let value = args
            .next()
            .with_context(|| format!("missing value for {flag}"))?;
        if flag == "--net-endpoint" {
            endpoints.push(value.parse()?);
        } else if flag == "--forward" {
            let (host, guest) = value
                .split_once(':')
                .context("forward requires HOSTPORT:GUESTPORT")?;
            forwards.push((host.parse()?, guest.parse()?));
        } else if matches!(flag.as_str(), "--mount" | "--mount-ro" | "--mount-rw") {
            let (name, path) = value
                .split_once('=')
                .context("mount requires NAME=HOST_DIR")?;
            mounts.push((name.into(), path.into(), flag != "--mount-rw"));
        } else {
            disks.push((value, flag == "--disk-ro"));
        }
    }
    let mode = args.next().unwrap_or_else(|| "help".to_owned());
    if mode == "help" || mode == "--help" {
        println!(
            "Usage: unkernel-component-host [--disk-ro PATH | --disk-rw PATH]... MODE COMPONENT [ARGS]\n  [--net-endpoint NAME:PORT=NUMERIC_IP:PORT]... (before MODE)\n  [--mount NAME=HOST_DIR | --mount-ro NAME=HOST_DIR | --mount-rw NAME=HOST_DIR]...\n  [--shm] (run, boot or snapshot)\n  [--wasi-programs] (run or boot)\n  [--forward HOSTPORT:GUESTPORT]... (run or boot, binds 127.0.0.1 only)\n\nModes:\n  verify               Console/VM verifier\n  verify-processes     Structured commands, files, cancellation and bounds\n  verify-task-limit    Scheduler continuation exhaustion\n  verify-snapshot      Saved state, restore and policy checks\n  verify-mounts        Host directory workspace operations and confinement\n  verify-guest-wasi PROGRAM.wasm\n  snapshot FILE [SHELL-COMMAND]\n  restore FILE SHELL-COMMAND\n  boot                 Bidirectional console until guest exit (stdin EOF keeps VM alive)\n  bench [GUEST-TCC]     Median headless workloads (3 iterations)\n  imports              List component imports\n  run SHELL-COMMAND\n  run [--user NAME_OR_UID] [--cwd DIR] [--env KEY=VALUE]... [--stdin-file PATH]\n      [--cancel-after-ms MS] -- PROGRAM [ARG]...\n\nrun uses kwtty pipes and writes raw stdout/stderr separately. Piped host stdin\nis forwarded unless --stdin-file is supplied. Restore takes the exact component\nand the same ordered, explicitly attached disk images as capture.\nUNKERNEL_TIMEOUT_SECONDS bounds waits (default 180). Each VM has 512 MiB\nmemory and 20 billion fuel per export call."
        );
        return Ok(());
    }
    let path = args.next().context("missing component path; use --help")?;
    let rest: Vec<String> = args.collect();
    let timeout = Duration::from_secs(
        std::env::var("UNKERNEL_TIMEOUT_SECONDS")
            .ok()
            .map(|value| value.parse::<u64>())
            .transpose()?
            .unwrap_or(180),
    );
    if mode == "bench" {
        ensure!(
            mounts.is_empty() && !shm && !wasi_programs && forwards.is_empty(),
            "benchmark takes disk grants only"
        );
        ensure!(
            endpoints.is_empty(),
            "benchmark uses guest-local workloads without networking"
        );
        ensure!(rest.len() <= 1, "bench takes COMPONENT [GUEST-TCC-PATH]");
        let iterations = std::env::var("UNKERNEL_BENCH_ITERATIONS")
            .ok()
            .map(|value| value.parse::<usize>())
            .transpose()?
            .unwrap_or(3);
        unkernel_component_host::benchmark::benchmark(
            std::path::Path::new(&path),
            rest.first().map(std::path::Path::new),
            iterations,
            timeout,
            &disks,
        )?;
        return Ok(());
    }
    ensure!(
        endpoints.is_empty() || matches!(mode.as_str(), "run" | "boot" | "snapshot" | "restore"),
        "network grants are supported by run, boot, snapshot and restore"
    );
    let runtime = Runtime::load(path)?;
    ensure!(
        mounts.is_empty() || matches!(mode.as_str(), "run" | "boot"),
        "directory mounts are supported by run and boot modes"
    );
    ensure!(
        !shm || matches!(mode.as_str(), "run" | "boot" | "snapshot"),
        "--shm is supported by run, boot and snapshot"
    );
    ensure!(
        !wasi_programs || matches!(mode.as_str(), "run" | "boot"),
        "--wasi-programs is supported by run and boot"
    );
    ensure!(
        forwards.is_empty() || matches!(mode.as_str(), "run" | "boot"),
        "--forward is supported by run and boot"
    );
    match mode.as_str() {
        "imports" => {
            ensure!(
                rest.is_empty() && disks.is_empty(),
                "imports takes only a component path"
            );
            for import in runtime.imports() {
                println!("{import}");
            }
        }
        "verify" => {
            ensure!(
                rest.is_empty() && disks.is_empty(),
                "console verifier uses the bundled initramfs without host disks"
            );
            verify(&runtime, timeout)?;
            println!(
                "PASS: BusyBox shell, external command, exit status, pipe, timer, fork/wait, persistent state, two isolated VMs, console backpressure, guest poweroff, shutdown"
            );
        }
        "verify-processes" => {
            ensure!(
                rest.is_empty() && disks.is_empty(),
                "process verifier uses the bundled initramfs without host disks"
            );
            verify_processes(&runtime, timeout)?;
            println!(
                "PASS: structured argv/env/cwd, binary stdin/stdout/files, separate stderr, exit status, partial frames, size bounds, cancellation and VM reuse"
            );
        }
        "verify-guest-wasi" => {
            let [program] = rest.as_slice() else {
                bail!("verify-guest-wasi takes COMPONENT PROGRAM.wasm");
            };
            ensure!(disks.is_empty(), "WASI verifier takes no disks");
            let binary = std::fs::read(program)?;
            unkernel_component_host::verify_guest_wasi(&runtime, &binary, timeout)?;
            println!("PASS: guest kwwasi runs a real WASI program through the bounded host bridge");
        }
        "verify-mounts" => {
            ensure!(
                rest.is_empty() && disks.is_empty(),
                "mount verifier takes only a component path"
            );
            unkernel_component_host::mount::verify_mounts(&runtime, timeout)?;
            println!(
                "PASS: host directory mounts, binary I/O, repository edits, read-only enforcement, symlink confinement and cleanup"
            );
        }
        "verify-snapshot" => {
            ensure!(
                rest.is_empty() && disks.is_empty(),
                "snapshot verifier takes only a component path"
            );
            unkernel_component_host::verify_snapshot(&runtime, timeout)?;
            println!("PASS: snapshot state, clocks, isolation, limits and restore");
        }
        "verify-task-limit" => {
            ensure!(
                rest.is_empty() && disks.is_empty(),
                "task-limit verifier takes only a component path"
            );
            let mut vm = runtime.instantiate()?;
            vm.boot()?;
            vm.wait_for(b"# ", timeout)?;
            let options = ExecOptions {
                timeout,
                ..Default::default()
            };
            let limit = vm.exec(
                &Command::new(["/bin/busybox", "cat", "/proc/sys/kernel/threads-max"]),
                &[],
                &options,
            )?;
            ensure!(
                limit.status.success(),
                "could not read the Linux thread limit"
            );
            let threads: u32 = std::str::from_utf8(&limit.stdout)?.trim().parse()?;
            ensure!(
                threads > 0 && threads <= 448,
                "unexpected Linux threads-max: {threads}"
            );

            let pressure = vm.exec(
                &Command::shell(
                    "pids=; trap 'kill $pids 2>/dev/null; wait' EXIT; \
                 i=0; while [ $i -lt 600 ]; do /bin/busybox sleep 30 & \
                 pids=\"$pids $!\"; i=$((i+1)); done",
                ),
                &[],
                &options,
            )?;
            let stderr = String::from_utf8_lossy(&pressure.stderr);
            ensure!(
                !pressure.status.success() && stderr.contains("Resource temporarily unavailable"),
                "fork pressure did not reach Linux EAGAIN: {stderr}"
            );
            ensure!(
                vm.exec(&Command::new(["/bin/busybox", "true"]), &[], &options)?
                    .status
                    .success(),
                "VM did not accept new work after fork pressure"
            );

            let mut raise = Command::shell(
                "echo 1024 > /proc/sys/kernel/threads-max && cat /proc/sys/kernel/threads-max",
            );
            raise.user = Some("root".into());
            let increased = vm.exec(&raise, &[], &options)?;
            ensure!(
                increased.status.success() && increased.stdout == b"1024\n",
                "could not raise Linux threads-max for the defensive-backstop test"
            );
            vm.send(
                b"i=0; while [ $i -lt 600 ]; do /bin/busybox sleep 60 & i=$((i+1)); done; wait\n",
                timeout,
            )?;
            ensure!(
                vm.wait_for_exit(timeout)? == 255,
                "expected task-limit exit 255"
            );
            ensure!(
                matches!(vm.step()?, StepResult::Exited(255)),
                "task-limit exit not stable"
            );
            println!(
                "PASS: fork pressure returns EAGAIN, the VM runs again, and a privileged override reaches stable exit 255"
            );
        }
        "snapshot" => {
            let [destination, script @ ..] = rest.as_slice() else {
                bail!("snapshot takes COMPONENT FILE [SHELL-COMMAND]");
            };
            ensure!(
                script.len() <= 1,
                "snapshot takes COMPONENT FILE [SHELL-COMMAND]"
            );
            let mut vm = runtime.instantiate()?;
            attach_disks(&mut vm, &disks)?;
            if shm {
                vm.enable_shm()?;
            }
            if !endpoints.is_empty() {
                vm.enable_network(endpoints.clone())?;
            }
            vm.boot()?;
            let capture = (|| -> Result<()> {
                if !endpoints.is_empty() {
                    vm.configure_network()?;
                }
                let options = ExecOptions {
                    timeout,
                    ..Default::default()
                };
                // The default user and distro determine the console prompt.
                // Use kwtty itself to wait for a running workspace.
                let command = match script.first() {
                    Some(script) => Command::shell(script),
                    None => Command::new(["/bin/busybox", "true"]),
                };
                let output = vm.exec(&command, &[], &options)?;
                std::io::stdout().write_all(&output.stdout)?;
                std::io::stderr().write_all(&output.stderr)?;
                ensure!(
                    output.status.success(),
                    "snapshot command exited with {}",
                    output.status.code()
                );
                let deadline = std::time::Instant::now() + timeout;
                while let Err(error) = vm.detach_network() {
                    ensure!(
                        std::time::Instant::now() < deadline,
                        "network stayed busy before capture: {error}"
                    );
                    vm.step()?;
                    std::thread::sleep(Duration::from_millis(1));
                }
                // Deliver the kwtty close before asking the kernel to park.
                vm.step()?;
                vm.save_snapshot(destination)
            })();
            if let Err(error) = capture {
                if let Err(cleanup) = vm.shutdown_clean(timeout) {
                    return Err(error.context(format!("guest shutdown also failed: {cleanup:#}")));
                }
                return Err(error);
            }
        }
        "restore" => {
            let [source, script] = rest.as_slice() else {
                bail!("restore takes COMPONENT FILE SHELL-COMMAND");
            };
            let mut vm = runtime.restore_snapshot(source, |vm| attach_disks(vm, &disks))?;
            if !endpoints.is_empty() {
                vm.enable_network(endpoints.clone())?;
                vm.configure_network()?;
            }
            let options = ExecOptions {
                timeout,
                ..Default::default()
            };
            let status = run_command(
                &mut vm,
                &Command::shell(script),
                &read_input(None)?,
                &options,
            )?;
            std::process::exit(status);
        }
        "boot" => {
            ensure!(rest.is_empty(), "boot takes only a component path");
            let mut vm = runtime.instantiate()?;
            attach_disks(&mut vm, &disks)?;
            if shm {
                vm.enable_shm()?;
            }
            if wasi_programs {
                vm.enable_wasi_programs()?;
            }
            for (host, guest) in &forwards {
                let addr = vm.forward_tcp(*host, *guest)?;
                eprintln!("forward {addr} -> guest 127.0.0.1:{guest}");
            }
            for (name, path, read_only) in &mounts {
                vm.add_mount(name, path, *read_only)?;
            }
            if !endpoints.is_empty() {
                vm.enable_network(endpoints.clone())?;
            }
            vm.boot()?;
            let setup = (|| -> Result<()> {
                if !endpoints.is_empty() {
                    vm.configure_network()?;
                }
                if !mounts.is_empty() {
                    vm.mount_directories(timeout)?;
                }
                Ok(())
            })();
            if let Err(error) = setup {
                let _ = vm.shutdown_clean(timeout);
                return Err(error);
            }
            std::process::exit(drive_console(&mut vm, timeout)?);
        }
        "run" => {
            let (command, mut options, stdin_file) = parse_command(&rest)?;
            options.timeout = timeout;
            let input = read_input(stdin_file.as_deref())?;
            let mut vm = runtime.instantiate()?;
            attach_disks(&mut vm, &disks)?;
            if shm {
                vm.enable_shm()?;
            }
            if wasi_programs {
                vm.enable_wasi_programs()?;
            }
            for (host, guest) in &forwards {
                let addr = vm.forward_tcp(*host, *guest)?;
                eprintln!("forward {addr} -> guest 127.0.0.1:{guest}");
            }
            for (name, path, read_only) in &mounts {
                vm.add_mount(name, path, *read_only)?;
            }
            if !endpoints.is_empty() {
                vm.enable_network(endpoints.clone())?;
            }
            vm.boot()?;
            let setup = (|| -> Result<()> {
                if !endpoints.is_empty() {
                    vm.configure_network()?;
                }
                if !mounts.is_empty() {
                    vm.mount_directories(timeout)?;
                }
                Ok(())
            })();
            if let Err(error) = setup {
                let _ = vm.shutdown_clean(timeout);
                return Err(error);
            }
            std::process::exit(run_command(&mut vm, &command, &input, &options)?);
        }
        _ => bail!("unknown operation {mode}; use --help"),
    }
    Ok(())
}

fn drive_console(vm: &mut Vm, timeout: Duration) -> Result<i32> {
    let (sender, receiver) =
        std::sync::mpsc::sync_channel::<std::result::Result<Vec<u8>, String>>(16);
    std::thread::spawn(move || {
        let mut stdin = std::io::stdin().lock();
        let mut bytes = [0u8; 4096];
        loop {
            match stdin.read(&mut bytes) {
                Ok(0) => break,
                Ok(n) => {
                    if sender.send(Ok(bytes[..n].to_vec())).is_err() {
                        break;
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(error) => {
                    let _ = sender.send(Err(error.to_string()));
                    break;
                }
            }
        }
    });
    let deadline = std::time::Instant::now() + timeout;
    let mut pending = Vec::new();
    let mut offset = 0;
    loop {
        ensure!(
            std::time::Instant::now() < deadline,
            "VM boot execution timeout"
        );
        if offset == pending.len() {
            match receiver.try_recv() {
                Ok(Ok(bytes)) => {
                    pending = bytes;
                    offset = 0;
                }
                Ok(Err(error)) => bail!("console stdin: {error}"),
                // EOF closes only the host input channel, never the guest VM.
                Err(
                    std::sync::mpsc::TryRecvError::Empty
                    | std::sync::mpsc::TryRecvError::Disconnected,
                ) => (),
            }
        }
        if offset < pending.len() {
            offset += vm.push_input(&pending[offset..])?;
        }
        let result = vm.step();
        std::io::stdout().write_all(&vm.take_output())?;
        std::io::stdout().flush()?;
        match result? {
            StepResult::Exited(code) => return Ok(code.min(255) as i32),
            StepResult::Timer(_) | StepResult::WaitForInput => {
                std::thread::sleep(Duration::from_millis(1))
            }
            StepResult::Progress => (),
        }
    }
}

fn run_command(vm: &mut Vm, command: &Command, input: &[u8], options: &ExecOptions) -> Result<i32> {
    let output = match vm.exec(command, input, options) {
        Ok(output) => output,
        Err(error) => {
            if let Some(partial) = error.downcast_ref::<unkernel_component_host::ProcessFailure>() {
                std::io::stdout().write_all(&partial.stdout)?;
                std::io::stderr().write_all(&partial.stderr)?;
            }
            if let Err(cleanup) = vm.shutdown_clean(options.timeout) {
                return Err(error.context(format!("guest shutdown also failed: {cleanup:#}")));
            }
            return Err(error);
        }
    };
    std::io::stdout().write_all(&output.stdout)?;
    std::io::stderr().write_all(&output.stderr)?;
    std::io::stdout().flush()?;
    std::io::stderr().flush()?;
    vm.shutdown_clean(options.timeout)?;
    Ok(output.status.code().clamp(0, 255))
}

fn attach_disks(vm: &mut Vm, disks: &[(String, bool)]) -> Result<()> {
    for (path, read_only) in disks {
        vm.attach_disk(path, *read_only)?;
    }
    Ok(())
}

fn read_input(path: Option<&str>) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    if let Some(path) = path {
        std::fs::File::open(path)?
            .take(MAX_FILE_BYTES as u64 + 1)
            .read_to_end(&mut bytes)?;
    } else if !std::io::stdin().is_terminal() {
        std::io::stdin()
            .take(MAX_FILE_BYTES as u64 + 1)
            .read_to_end(&mut bytes)?;
    }
    ensure!(
        bytes.len() <= MAX_FILE_BYTES,
        "stdin exceeds {MAX_FILE_BYTES} bytes"
    );
    Ok(bytes)
}

fn parse_command(args: &[String]) -> Result<(Command, ExecOptions, Option<String>)> {
    if args.len() == 1 && !args[0].starts_with("--") {
        return Ok((Command::shell(&args[0]), ExecOptions::default(), None));
    }
    let mut options = ExecOptions::default();
    let mut env = Vec::new();
    let mut cwd = None;
    let mut user = None;
    let mut stdin_file = None;
    let mut index = 0;
    while index < args.len() && args[index] != "--" {
        let flag = &args[index];
        let value = args
            .get(index + 1)
            .with_context(|| format!("missing value for {flag}"))?;
        match flag.as_str() {
            "--cwd" => cwd = Some(value.clone()),
            "--user" => user = Some(value.clone()),
            "--env" => {
                let (key, value) = value.split_once('=').context("--env requires KEY=VALUE")?;
                env.push((key.to_owned(), value.to_owned()));
            }
            "--stdin-file" => stdin_file = Some(value.clone()),
            "--cancel-after-ms" => {
                options.cancel_after = Some(Duration::from_millis(value.parse()?))
            }
            _ => bail!("unknown run option {flag}; put -- before PROGRAM"),
        }
        index += 2;
    }
    ensure!(
        args.get(index).is_some_and(|arg| arg == "--") && index + 1 < args.len(),
        "run requires a shell command or -- PROGRAM [ARG]..."
    );
    let mut command = Command::new(args[index + 1..].iter().cloned());
    command.env = env;
    command.cwd = cwd;
    command.user = user;
    Ok((command, options, stdin_file))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn structured_cli_preserves_arguments() -> Result<()> {
        let args = [
            "--cwd",
            "/tmp",
            "--env",
            "A=a=b",
            "--",
            "/bin/echo",
            "one two",
            "'literal'",
        ];
        let (command, _, _) = parse_command(&args.map(String::from))?;
        assert_eq!(command.argv, ["/bin/echo", "one two", "'literal'"]);
        assert_eq!(command.env, [("A".to_owned(), "a=b".to_owned())]);
        assert_eq!(command.cwd.as_deref(), Some("/tmp"));
        assert!(parse_command(&["--env".into(), "bad".into()]).is_err());
        Ok(())
    }
}
