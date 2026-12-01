// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (C) 2026 Luiz Ribeiro
use anyhow::{Result, ensure};
use std::io::{Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
use std::time::Duration;
use unkernel_component_host::{Command, ExecOptions, Runtime};
fn main() -> Result<()> {
    let artifact = std::env::args().nth(1).expect("component path");
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let target = listener.local_addr()?;
    let accepted = Arc::new(AtomicUsize::new(0));
    let counter = accepted.clone();
    let content: Vec<u8> = (0..524288).map(|i| (i % 251) as u8).collect();
    let body = content.clone();
    std::thread::spawn(move || {
        for incoming in listener.incoming().take(4) {
            let mut stream = incoming.unwrap();
            counter.fetch_add(1, Ordering::SeqCst);
            stream
                .set_read_timeout(Some(Duration::from_secs(20)))
                .unwrap();
            stream
                .set_write_timeout(Some(Duration::from_secs(20)))
                .unwrap();
            let mut request = Vec::new();
            let mut buf = [0u8; 4096];
            while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                let n = stream.read(&mut buf).unwrap();
                if n == 0 {
                    break;
                }
                request.extend_from_slice(&buf[..n]);
            }
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            )
            .unwrap();
            for chunk in body.chunks(8192) {
                stream.write_all(chunk).unwrap();
            }
        }
    });
    eprintln!("network: compiling component");
    let runtime = Runtime::load(artifact)?;
    eprintln!("network: instantiating VM");
    let mut vm = runtime.instantiate()?;
    vm.enable_network(vec![
        format!("allowed.test:80={target}").parse()?,
        format!("other.test:80={target}").parse()?,
    ])?;
    eprintln!("network: booting VM");
    vm.boot()?;
    eprintln!("network: configuring guest");
    vm.configure_network()?;
    vm.configure_network()?; // managed hosts entries are idempotent.
    let mut root = Command::shell("/bin/busybox grep -c '10.0.2.100 allowed.test' /etc/hosts");
    root.user = Some("root".into());
    let hosts = vm.exec(&root, &[], &ExecOptions::default())?;
    ensure!(
        hosts.stdout == b"1\n",
        "duplicate managed hosts entries: {hosts:?}"
    );
    for name in ["allowed.test", "other.test", "allowed.test"] {
        eprintln!("network: fetching {name}");
        let output = vm.exec(
            &Command::new([
                "/bin/busybox",
                "wget",
                "-T",
                "15",
                "-q",
                "-O",
                "-",
                &format!("http://{name}/data"),
            ]),
            &[],
            &ExecOptions::default(),
        )?;
        ensure!(output.status.success(), "allowed fetch failed: {output:?}");
        ensure!(
            output.stdout == content,
            "large binary fetch corrupted: {} bytes",
            output.stdout.len()
        );
    }
    let denied = vm.exec(
        &Command::new([
            "/bin/busybox",
            "wget",
            "-T",
            "3",
            "-q",
            "-O",
            "-",
            "http://allowed.test:81/denied",
        ]),
        &[],
        &ExecOptions::default(),
    )?;
    ensure!(!denied.status.success(), "unapproved port succeeded");
    let denied = vm.exec(
        &Command::new([
            "/bin/busybox",
            "wget",
            "-T",
            "3",
            "-q",
            "-O",
            "-",
            "http://10.0.2.100:443/denied",
        ]),
        &[],
        &ExecOptions::default(),
    )?;
    ensure!(!denied.status.success(), "unapproved TLS port succeeded");
    ensure!(
        accepted.load(Ordering::SeqCst) == 3,
        "unapproved connection opened a host socket"
    );
    let snapshot_dir = tempfile::tempdir()?;
    let snapshot = snapshot_dir.path().join("offline.snapshot");
    let timeout = Duration::from_secs(15);
    let deadline = std::time::Instant::now() + timeout;
    while let Err(error) = vm.detach_network() {
        ensure!(
            std::time::Instant::now() < deadline,
            "network did not quiesce: {error}"
        );
        vm.step()?;
        std::thread::sleep(Duration::from_millis(1));
    }
    vm.save_snapshot(&snapshot)?;
    drop(vm);
    let mut vm = runtime.restore_snapshot(&snapshot, |_| Ok(()))?;
    let probe = Command::new([
        "/bin/busybox",
        "wget",
        "-T",
        "2",
        "-q",
        "-O",
        "-",
        "http://allowed.test/data",
    ]);
    let denied = vm.exec(&probe, &[], &ExecOptions::default())?;
    ensure!(
        !denied.status.success() && accepted.load(Ordering::SeqCst) == 3,
        "restore inherited the previous host network grant"
    );
    vm.enable_network(vec![format!("allowed.test:80={target}").parse()?])?;
    vm.configure_network()?;
    let granted = vm.exec(&probe, &[], &ExecOptions::default())?;
    ensure!(
        granted.status.success() && granted.stdout == content,
        "re-granted route failed"
    );
    eprintln!("network: checking guest TCP port forwarding");
    let command = Command::shell(
        r#"cat >/tmp/component-http <<'SCRIPT'
#!/bin/sh
cr=$(printf '\r')
while IFS= read -r line; do
    [ -z "$line" ] || [ "$line" = "$cr" ] || continue
    break
done
printf 'HTTP/1.0 200 OK\r\nContent-Length: 16\r\n\r\nFORWARD_GUEST_OK'
SCRIPT
chmod 700 /tmp/component-http
exec /bin/busybox nc -lk -s 127.0.0.1 -p 18080 -e /tmp/component-http"#,
    );
    let mut server = vm.spawn(&command, &ExecOptions::default())?;
    let readiness = Command::shell(
        "for i in 1 2 3 4 5; do /bin/busybox wget -q -O - http://127.0.0.1:18080/ && exit 0; sleep 0.1; done; exit 1",
    );
    let ready = vm.exec(&readiness, &[], &ExecOptions::default())?;
    ensure!(
        ready.status.success(),
        "guest HTTP service failed to start: {ready:?}"
    );
    let address = vm.forward_tcp(0, 18080)?;
    ensure!(
        address.ip().is_loopback(),
        "forward listener exposed outside loopback"
    );
    let (send, receive) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let result = (|| -> Result<Vec<u8>> {
            let mut stream = TcpStream::connect(address)?;
            stream.set_read_timeout(Some(Duration::from_secs(20)))?;
            stream.write_all(b"GET / HTTP/1.0\r\nHost: guest\r\n\r\n")?;
            stream.shutdown(Shutdown::Write)?;
            let mut response = Vec::new();
            stream.read_to_end(&mut response)?;
            Ok(response)
        })();
        let _ = send.send(result);
    });
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    let response = loop {
        if let Ok(response) = receive.try_recv() {
            break response?;
        }
        ensure!(
            std::time::Instant::now() < deadline,
            "guest port forwarding timed out"
        );
        vm.step()?;
        std::thread::sleep(Duration::from_millis(1));
    };
    ensure!(
        response
            .windows(b"FORWARD_GUEST_OK".len())
            .any(|w| w == b"FORWARD_GUEST_OK"),
        "forwarded HTTP response corrupted: {:?}",
        String::from_utf8_lossy(&response)
    );
    server.close(&mut vm)?;
    println!(
        "network: allowed named endpoints/shared port, binary512KiB, half-close, repeated connections, denied ports, idempotent hosts and guest TCP forwarding passed"
    );
    Ok(())
}
