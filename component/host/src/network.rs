// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (C) 2026 Luiz Ribeiro
//! Explicit outbound grants: synthetic IPv4 endpoints map to fixed numeric
//! host SocketAddrs. Neither DNS nor arbitrary guest addresses open sockets.
use crate::{Command, ExecOptions, Vm};
use anyhow::{Result, bail, ensure};
use smoltcp::iface::{Config, Interface, SocketHandle, SocketSet};
use smoltcp::phy::{Checksum, Device, DeviceCapabilities, Medium, RxToken, TxToken};
use smoltcp::socket::tcp::{Socket, SocketBuffer, State};
use smoltcp::time::Instant as NetInstant;
use smoltcp::wire::{EthernetAddress, IpAddress, IpCidr, IpEndpoint, Ipv4Address};
use std::collections::VecDeque;
use std::io::{ErrorKind, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpStream};
use std::str::FromStr;
use std::time::{Duration, Instant};
const FRAME_LIMIT: usize = 128;
const BUFFER: usize = 65536;
const COPIES: usize = 2;

#[derive(Clone, Debug)]
pub struct Endpoint {
    pub name: String,
    pub guest_port: u16,
    pub target: SocketAddr,
}
impl FromStr for Endpoint {
    type Err = anyhow::Error;
    fn from_str(value: &str) -> Result<Self> {
        let (guest, target) = value
            .split_once('=')
            .ok_or_else(|| anyhow::anyhow!("endpoint must be NAME:PORT=NUMERIC_IP:PORT"))?;
        let (name, port) = guest
            .rsplit_once(':')
            .ok_or_else(|| anyhow::anyhow!("endpoint guest name needs :PORT"))?;
        ensure!(
            !name.is_empty()
                && name.len() <= 253
                && name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'.'),
            "invalid endpoint hostname"
        );
        let guest_port = port.parse::<u16>()?;
        let target = target.parse::<SocketAddr>()?;
        ensure!(
            guest_port != 0 && target.port() != 0,
            "endpoint ports must be nonzero"
        );
        Ok(Self {
            name: name.to_ascii_lowercase(),
            guest_port,
            target,
        })
    }
}
struct Rx(Vec<u8>);
struct Tx<'a>(&'a mut VecDeque<Vec<u8>>);
impl RxToken for Rx {
    fn consume<R, F: FnOnce(&[u8]) -> R>(self, f: F) -> R {
        f(&self.0)
    }
}
impl TxToken for Tx<'_> {
    fn consume<R, F: FnOnce(&mut [u8]) -> R>(self, len: usize, f: F) -> R {
        let mut packet = vec![0; len];
        let result = f(&mut packet);
        self.0.push_back(packet);
        result
    }
}
#[derive(Default)]
struct Frames {
    rx: VecDeque<Vec<u8>>,
    tx: VecDeque<Vec<u8>>,
}
impl Device for Frames {
    type RxToken<'a> = Rx;
    type TxToken<'a> = Tx<'a>;
    fn receive(&mut self, _: NetInstant) -> Option<(Rx, Tx<'_>)> {
        if self.tx.len() >= FRAME_LIMIT {
            return None;
        }
        self.rx
            .pop_front()
            .map(|packet| (Rx(packet), Tx(&mut self.tx)))
    }
    fn transmit(&mut self, _: NetInstant) -> Option<Tx<'_>> {
        (self.tx.len() < FRAME_LIMIT).then_some(Tx(&mut self.tx))
    }
    fn capabilities(&self) -> DeviceCapabilities {
        let mut caps = DeviceCapabilities::default();
        caps.medium = Medium::Ethernet;
        caps.max_transmission_unit = 1514;
        // kwnet advertises CHECKSUM_PARTIAL and TSO. Guest L4 checksums
        // are intentionally unfinished; replies carry full checksums.
        caps.checksum.tcp = Checksum::Tx;
        caps.checksum.udp = Checksum::Tx;
        caps
    }
}
struct Relay {
    handle: SocketHandle,
    endpoint: IpEndpoint,
    target: SocketAddr,
    stream: Option<TcpStream>,
    attempted: bool,
    shutdown_write: bool,
}
/// Bounded IPv4/TCP relay. Construction grants exactly the supplied endpoints.
/// Local DHCP assigns 10.0.2.15/24; names exist only in guest /etc/hosts.
/// There is no router, external DNS, IPv6, UDP forwarding or inbound listener.
pub struct Network {
    iface: Interface,
    device: Frames,
    sockets: SocketSet<'static>,
    relays: Vec<Relay>,
    hosts: Vec<(String, Ipv4Address)>,
    origin: Instant,
}
impl Network {
    pub fn new(endpoints: Vec<Endpoint>) -> Result<Self> {
        ensure!(
            !endpoints.is_empty() && endpoints.len() <= 8,
            "grant one to eight network endpoints"
        );
        let mut hosts = Vec::<(String, Ipv4Address)>::new();
        let mut mappings = Vec::new();
        for endpoint in endpoints {
            // Public fields still receive the same validation as CLI syntax.
            let endpoint: Endpoint = format!(
                "{}:{}={}",
                endpoint.name, endpoint.guest_port, endpoint.target
            )
            .parse()?;
            let ip = if let Some((_, ip)) = hosts.iter().find(|(name, _)| name == &endpoint.name) {
                *ip
            } else {
                let ip = Ipv4Address::new(10, 0, 2, 100 + hosts.len() as u8);
                hosts.push((endpoint.name, ip));
                ip
            };
            let guest = IpEndpoint::new(IpAddress::Ipv4(ip), endpoint.guest_port);
            ensure!(
                !mappings.iter().any(|(g, _)| *g == guest),
                "duplicate guest network endpoint"
            );
            mappings.push((guest, endpoint.target));
        }
        let mut device = Frames::default();
        let mut config = Config::new(EthernetAddress([0x52, 0x55, 0x0a, 0, 2, 2]).into());
        config.random_seed = 0x8c71af302b99d751;
        let mut iface = Interface::new(config, &mut device, NetInstant::from_millis(0));
        iface.update_ip_addrs(|addresses| {
            for (_, ip) in &hosts {
                addresses
                    .push(IpCidr::new(IpAddress::Ipv4(*ip), 24))
                    .unwrap();
            }
        });
        let mut sockets = SocketSet::new(Vec::new());
        let mut relays = Vec::new();
        for (endpoint, target) in mappings {
            for _ in 0..COPIES {
                let mut socket = Socket::new(
                    SocketBuffer::new(vec![0; BUFFER]),
                    SocketBuffer::new(vec![0; BUFFER]),
                );
                socket.listen(endpoint)?;
                socket.set_timeout(Some(smoltcp::time::Duration::from_secs(30)));
                let handle = sockets.add(socket);
                relays.push(Relay {
                    handle,
                    endpoint,
                    target,
                    stream: None,
                    attempted: false,
                    shutdown_write: false,
                });
            }
        }
        Ok(Self {
            iface,
            device,
            sockets,
            relays,
            hosts,
            origin: Instant::now(),
        })
    }
    /// Install only locally declared names; no host resolver is invoked.
    pub fn guest_command(&self) -> Command {
        let mut script = String::from(
            "set -e; /bin/busybox ip link set eth0 up; /bin/busybox ip addr replace 10.0.2.15/24 dev eth0; [ -e /etc/hosts ] || printf '127.0.0.1 localhost\\n' > /etc/hosts; tmp=/etc/.hosts.unkernel-component.$$; trap 'rm -f \"$tmp\"' EXIT; /bin/busybox awk '$0 == \"# BEGIN UNKERNEL COMPONENT NETWORK\" { managed=1; next } $0 == \"# END UNKERNEL COMPONENT NETWORK\" { managed=0; next } !managed { print }' /etc/hosts > \"$tmp\"; printf '%s\\n' '# BEGIN UNKERNEL COMPONENT NETWORK' >> \"$tmp\"; ",
        );
        for (name, ip) in &self.hosts {
            script.push_str(&format!("printf '%s\\n' '{ip} {name}' >> \"$tmp\"; "));
        }
        script.push_str("printf '%s\\n' '# END UNKERNEL COMPONENT NETWORK' >> \"$tmp\"; /bin/busybox cat \"$tmp\" > /etc/hosts;");
        let mut command = Command::shell(script);
        command.user = Some("root".into());
        command
    }
    pub fn configure_guest(&self, vm: &mut Vm) -> Result<()> {
        let result = vm.exec(&self.guest_command(), &[], &ExecOptions::default())?;
        ensure!(
            result.status.success(),
            "configure guest network failed: {:?}",
            result
        );
        Ok(())
    }
    pub(crate) fn idle(&self) -> bool {
        self.device.rx.is_empty()
            && self.device.tx.is_empty()
            && self.relays.iter().all(|relay| {
                relay.stream.is_none()
                    && matches!(
                        self.sockets.get::<Socket>(relay.handle).state(),
                        State::Listen | State::Closed | State::TimeWait
                    )
            })
    }
    pub fn active_connections(&self) -> usize {
        self.relays.iter().filter(|r| r.stream.is_some()).count()
    }
    /// Advance Ethernet/TCP and nonblocking host streams in bounded batches.
    pub fn pump(&mut self, vm: &mut Vm) -> Result<()> {
        for _ in 0..FRAME_LIMIT {
            if self.device.rx.len() >= FRAME_LIMIT {
                break;
            }
            let frame = vm.net_output()?;
            if frame.is_empty() {
                break;
            }
            if let Some(reply) = dhcp(&frame) {
                if self.device.tx.len() < FRAME_LIMIT {
                    self.device.tx.push_back(reply);
                }
            } else {
                self.device.rx.push_back(frame);
            }
        }
        let now =
            NetInstant::from_millis(self.origin.elapsed().as_millis().min(i64::MAX as u128) as i64);
        self.iface.poll(now, &mut self.device, &mut self.sockets);
        for relay in &mut self.relays {
            let socket = self.sockets.get_mut::<Socket>(relay.handle);
            if socket.state() == State::Closed || socket.state() == State::TimeWait {
                relay.stream = None;
                relay.attempted = false;
                relay.shutdown_write = false;
                socket.abort();
                socket.listen(relay.endpoint)?;
            }
            if socket.state() == State::Established && !relay.attempted {
                relay.attempted = true;
                // target is a parsed SocketAddr, never a hostname. The only
                // host socket constructor is behind this exact grant match.
                match TcpStream::connect_timeout(&relay.target, Duration::from_millis(250)) {
                    Ok(stream) => {
                        stream.set_nonblocking(true)?;
                        relay.stream = Some(stream);
                    }
                    Err(_) => {
                        socket.abort();
                        continue;
                    }
                }
            }
            let Some(stream) = relay.stream.as_mut() else {
                continue;
            };
            let mut failed = false;
            if socket.can_recv() {
                socket.recv(|bytes| match stream.write(bytes) {
                    Ok(n) => (n, ()),
                    Err(e) if e.kind() == ErrorKind::WouldBlock => (0, ()),
                    Err(_) => {
                        failed = true;
                        (0, ())
                    }
                })?;
            }
            if !socket.may_recv() && !relay.shutdown_write {
                let _ = stream.shutdown(Shutdown::Write);
                relay.shutdown_write = true;
            }
            if socket.can_send() {
                let mut eof = false;
                socket.send(|bytes| match stream.read(bytes) {
                    Ok(0) => {
                        eof = true;
                        (0, ())
                    }
                    Ok(n) => (n, ()),
                    Err(e) if e.kind() == ErrorKind::WouldBlock => (0, ()),
                    Err(_) => {
                        failed = true;
                        (0, ())
                    }
                })?;
                if eof {
                    socket.close();
                }
            }
            if failed {
                socket.abort();
                relay.stream = None;
            }
        }
        self.iface.poll(now, &mut self.device, &mut self.sockets);
        while let Some(frame) = self.device.tx.front() {
            match vm.net_input(frame)? {
                Ok(()) => {
                    self.device.tx.pop_front();
                }
                Err(11) => break,
                Err(errno) => bail!("guest network input errno {errno}"),
            }
        }
        Ok(())
    }
}
// A local DHCP responder only. It neither resolves names nor sends host UDP.
fn dhcp(frame: &[u8]) -> Option<Vec<u8>> {
    if frame.len() < 14 + 20 + 8 + 240
        || frame[12..14] != [8, 0]
        || frame[14] >> 4 != 4
        || frame[23] != 17
    {
        return None;
    }
    let iplen = (frame[14] & 15) as usize * 4;
    if iplen < 20 || frame.len() < 14 + iplen + 8 + 240 {
        return None;
    }
    let udp = 14 + iplen;
    if frame[udp..udp + 4] != [0, 68, 0, 67] {
        return None;
    }
    let payload = &frame[udp + 8..];
    if payload[0] != 1
        || payload[1] != 1
        || payload[2] != 6
        || payload[236..240] != [99, 130, 83, 99]
    {
        return None;
    }
    let mut message = 0;
    let mut at = 240;
    while at < payload.len() {
        let tag = payload[at];
        at += 1;
        if tag == 255 {
            break;
        }
        if tag == 0 {
            continue;
        }
        if at >= payload.len() {
            return None;
        }
        let len = payload[at] as usize;
        at += 1;
        if at + len > payload.len() {
            return None;
        }
        if tag == 53 && len == 1 {
            message = payload[at];
        }
        at += len;
    }
    let reply = match message {
        1 => 2,
        3 => 5,
        _ => return None,
    };
    let mut out = vec![0u8; 342];
    out[..6].fill(255);
    out[6..12].copy_from_slice(&[0x52, 0x55, 0x0a, 0, 2, 2]);
    out[12..14].copy_from_slice(&[8, 0]);
    out[14] = 0x45;
    out[16..18].copy_from_slice(&328u16.to_be_bytes());
    out[22] = 64;
    out[23] = 17;
    out[26..30].copy_from_slice(&[10, 0, 2, 2]);
    out[30..34].fill(255);
    out[34..36].copy_from_slice(&67u16.to_be_bytes());
    out[36..38].copy_from_slice(&68u16.to_be_bytes());
    out[38..40].copy_from_slice(&308u16.to_be_bytes());
    let boot = &mut out[42..];
    boot[0] = 2;
    boot[1] = 1;
    boot[2] = 6;
    boot[4..8].copy_from_slice(&payload[4..8]);
    boot[10] = 0x80;
    boot[16..20].copy_from_slice(&[10, 0, 2, 15]);
    boot[20..24].copy_from_slice(&[10, 0, 2, 2]);
    boot[28..44].copy_from_slice(&payload[28..44]);
    boot[236..240].copy_from_slice(&[99, 130, 83, 99]);
    let opts = [
        53, 1, reply, 54, 4, 10, 0, 2, 2, 51, 4, 0, 1, 81, 128, 1, 4, 255, 255, 255, 0, 26, 2, 5,
        220, 255,
    ];
    boot[240..240 + opts.len()].copy_from_slice(&opts);
    let mut sum: u32 = out[14..34]
        .chunks_exact(2)
        .map(|b| u16::from_be_bytes([b[0], b[1]]) as u32)
        .sum();
    while sum >> 16 != 0 {
        sum = (sum & 65535) + (sum >> 16);
    }
    out[24..26].copy_from_slice(&(!(sum as u16)).to_be_bytes());
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn grants_never_resolve_target_hostnames() {
        assert!(
            "allowed.test:443=example.com:443"
                .parse::<Endpoint>()
                .is_err()
        );
        assert!("allowed.test:443=127.0.0.1:443".parse::<Endpoint>().is_ok());
        assert!("allowed.test:443=[::1]:443".parse::<Endpoint>().is_ok());
        assert!(
            "bad'$(touch /tmp/pwn):80=127.0.0.1:80"
                .parse::<Endpoint>()
                .is_err()
        );
        assert!("allowed.test:0=127.0.0.1:443".parse::<Endpoint>().is_err());
    }
    #[test]
    fn duplicate_grants_and_public_field_bypass_are_rejected() {
        let endpoint: Endpoint = "allowed.test:443=127.0.0.1:443".parse().unwrap();
        assert!(Network::new(vec![endpoint.clone(), endpoint]).is_err());
        assert!(
            Network::new(vec![Endpoint {
                name: "bad\nname".into(),
                guest_port: 80,
                target: "127.0.0.1:80".parse().unwrap()
            }])
            .is_err()
        );
    }
}
