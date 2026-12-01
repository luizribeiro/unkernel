// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (C) 2026 Luiz Ribeiro
//! Explicit localhost listeners relay to guest 127.0.0.1 through kwtty CONNECT.
//! OPEN/OPENED are framed; subsequent bytes are raw (including half-closes).
use crate::{Vm, exports::unkernel::vm::vm::SocketPhase};
use anyhow::{Result, ensure};
use std::io::{ErrorKind, Read, Write};
use std::net::{Ipv4Addr, Shutdown, SocketAddr, TcpListener, TcpStream};
use std::time::{Duration, Instant};
const LIMIT: usize = 65536;
const CONNECTIONS: usize = 4;

pub(crate) struct Forwarder {
    listener: Option<TcpListener>,
    port: u16,
    clients: Vec<Client>,
    closing: Vec<u32>,
}

fn reap_closing(closing: &mut Vec<u32>, mut close: impl FnMut(u32) -> Result<bool>) -> Result<()> {
    let mut index = 0;
    while index < closing.len() {
        if close(closing[index])? {
            closing.swap_remove(index);
        } else {
            index += 1;
        }
    }
    Ok(())
}
struct Client {
    host: TcpStream,
    socket: Option<u32>,
    started: Instant,
    open: Vec<u8>,
    open_at: usize,
    handshake: Vec<u8>,
    ready: bool,
    to_guest: Vec<u8>,
    to_host: Vec<u8>,
    host_eof: bool,
    guest_eof: bool,
    sent_eof: bool,
    host_shutdown: bool,
}
impl Forwarder {
    pub(crate) fn new(host_port: u16, guest_port: u16) -> Result<(Self, SocketAddr)> {
        ensure!(guest_port != 0, "guest forwarding port must be nonzero");
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, host_port))?;
        listener.set_nonblocking(true)?;
        let address = listener.local_addr()?;
        Ok((
            Self {
                listener: Some(listener),
                port: guest_port,
                clients: Vec::new(),
                closing: Vec::new(),
            },
            address,
        ))
    }
    pub(crate) fn pump(&mut self, vm: &mut Vm) -> Result<()> {
        while self.clients.len() < CONNECTIONS && self.listener.is_some() {
            let host = match self.listener.as_ref().unwrap().accept() {
                Ok((host, _)) => host,
                Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                Err(e) => return Err(e.into()),
            };
            host.set_nonblocking(true)?;
            let mut payload = vec![1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x86, 2, 0];
            payload.extend(self.port.to_le_bytes());
            payload.extend([7, 0, 0]); // Explicit default guest user, ignored by CONNECT.
            let mut open = vec![1, 1, payload.len() as u8, 0];
            open.extend(payload);
            self.clients.push(Client {
                host,
                socket: None,
                started: Instant::now(),
                open,
                open_at: 0,
                handshake: Vec::new(),
                ready: false,
                to_guest: Vec::new(),
                to_host: Vec::new(),
                host_eof: false,
                guest_eof: false,
                sent_eof: false,
                host_shutdown: false,
            });
        }
        let mut index = 0;
        while index < self.clients.len() {
            // A failed or refused local TCP connection is isolated to its relay.
            match self.clients[index].pump(vm) {
                Ok(true) => index += 1,
                Ok(false) => {
                    let client = self.clients.swap_remove(index);
                    if let Some(socket) = client.socket {
                        self.closing.push(socket);
                    }
                }
                Err(error) => return Err(error),
            }
        }
        reap_closing(&mut self.closing, |socket| vm.close_forward_socket(socket))
    }
}
impl Client {
    fn pump(&mut self, vm: &mut Vm) -> Result<bool> {
        if !self.ready && self.started.elapsed() > Duration::from_secs(10) {
            return Ok(false);
        }
        if self.socket.is_none() {
            match vm.socket_open(1022)? {
                Ok(id) => self.socket = Some(id),
                Err(11 | 19 | 24) => return Ok(true),
                Err(_) => return Ok(false),
            }
        }
        let id = self.socket.unwrap();
        if !self.ready {
            match vm.socket_status(id)? {
                Ok(info) if matches!(info.phase, SocketPhase::Connecting) => return Ok(true),
                Ok(info) if matches!(info.phase, SocketPhase::Open) => {}
                _ => return Ok(false),
            }
            if self.open_at < self.open.len() {
                match vm.socket_write(id, &self.open[self.open_at..])? {
                    Ok(n) => self.open_at += n as usize,
                    Err(11) => return Ok(true),
                    Err(_) => return Ok(false),
                }
                if self.open_at < self.open.len() {
                    return Ok(true);
                }
            }
            for _ in 0..2 {
                let wanted = if self.handshake.len() < 4 {
                    4
                } else {
                    let n = u16::from_le_bytes([self.handshake[2], self.handshake[3]]) as usize;
                    if n > 4096 {
                        return Ok(false);
                    }
                    4 + n
                };
                if self.handshake.len() < wanted {
                    match vm.socket_read(id, (wanted - self.handshake.len()) as u32)? {
                        Ok(data) if data.is_empty() => return Ok(false),
                        Ok(data) => self.handshake.extend(data),
                        Err(11) => return Ok(true),
                        Err(_) => return Ok(false),
                    }
                }
                if self.handshake.len() >= 4 {
                    let n = u16::from_le_bytes([self.handshake[2], self.handshake[3]]) as usize;
                    if self.handshake.len() == 4 + n {
                        if self.handshake[0] != 1 || n < 14 || self.handshake[4..6] != [1, 0] {
                            return Ok(false);
                        }
                        let features =
                            u32::from_le_bytes(self.handshake[6..10].try_into().unwrap());
                        if features & 2 == 0 {
                            return Ok(false);
                        }
                        self.ready = true;
                        break;
                    }
                }
            }
            if !self.ready {
                return Ok(true);
            }
        }
        if self.to_guest.len() < LIMIT && !self.host_eof {
            let mut bytes = [0u8; 4096];
            let room = (LIMIT - self.to_guest.len()).min(bytes.len());
            match self.host.read(&mut bytes[..room]) {
                Ok(0) => self.host_eof = true,
                Ok(n) => self.to_guest.extend_from_slice(&bytes[..n]),
                Err(e) if e.kind() == ErrorKind::WouldBlock => {}
                Err(_) => return Ok(false),
            }
        }
        if !self.to_guest.is_empty() {
            match vm.socket_write(id, &self.to_guest)? {
                Ok(n) => {
                    self.to_guest.drain(..n as usize);
                }
                Err(11) => {}
                Err(32) => {
                    self.to_guest.clear();
                    self.host_eof = true;
                    self.sent_eof = true;
                    let _ = self.host.shutdown(Shutdown::Read);
                }
                Err(_) => return Ok(false),
            }
        }
        if self.host_eof && self.to_guest.is_empty() && !self.sent_eof {
            match vm.socket_shutdown(id, 2)? {
                Ok(()) => self.sent_eof = true,
                Err(11) => {}
                Err(_) => return Ok(false),
            }
        }
        if self.to_host.len() < LIMIT && !self.guest_eof {
            match vm.socket_read(id, (LIMIT - self.to_host.len()).min(4096) as u32)? {
                Ok(data) if data.is_empty() => self.guest_eof = true,
                Ok(data) => self.to_host.extend(data),
                Err(11) => {}
                Err(_) => return Ok(false),
            }
        }
        if !self.to_host.is_empty() {
            match self.host.write(&self.to_host) {
                Ok(0) => return Ok(false),
                Ok(n) => {
                    self.to_host.drain(..n);
                }
                Err(e) if e.kind() == ErrorKind::WouldBlock => {}
                Err(_) => return Ok(false),
            }
        }
        if self.guest_eof && self.to_host.is_empty() && !self.host_shutdown {
            if self.host.shutdown(Shutdown::Write).is_err() {
                return Ok(false);
            }
            self.host_shutdown = true;
        }
        Ok(!(self.sent_eof && self.host_shutdown))
    }
}
impl Vm {
    /// Revoke a listener by its actual bound port (including ports selected
    /// by forward_tcp(0, ...)). Host sockets close immediately. Any guest close
    /// blocked by transport backpressure remains owned and is retried by step().
    /// Snapshots remain unavailable until those queued closes finish.
    pub fn remove_forward(&mut self, host_port: u16) -> Result<bool> {
        let index = self.forwards.iter().position(|forward| {
            forward.listener.as_ref().is_some_and(|listener| {
                listener
                    .local_addr()
                    .is_ok_and(|addr| addr.port() == host_port)
            })
        });
        let Some(index) = index else {
            return Ok(false);
        };
        let mut forward = self.forwards.swap_remove(index);
        drop(forward.listener.take());
        for client in forward.clients.drain(..) {
            if let Some(socket) = client.socket {
                forward.closing.push(socket);
            }
        }
        let result = reap_closing(&mut forward.closing, |socket| {
            self.close_forward_socket(socket)
        });
        if !forward.closing.is_empty() {
            self.forwards.push(forward);
        }
        result?;
        Ok(true)
    }
    /// Bind only host IPv4 loopback; any local host process may connect to the
    /// explicitly granted guest localhost service. There is no default listener.
    pub fn forward_tcp(&mut self, host_port: u16, guest_port: u16) -> Result<SocketAddr> {
        ensure!(
            self.forwards.len() < 4,
            "at most four port forwarding listeners"
        );
        let (forward, address) = Forwarder::new(host_port, guest_port)?;
        self.forwards.push(forward);
        Ok(address)
    }
    pub(crate) fn service_forwards(&mut self) -> Result<()> {
        let mut forwards = std::mem::take(&mut self.forwards);
        let result = (|| {
            for forward in &mut forwards {
                forward.pump(self)?;
            }
            Ok(())
        })();
        forwards.retain(|forward| {
            forward.listener.is_some() || !forward.clients.is_empty() || !forward.closing.is_empty()
        });
        self.forwards = forwards;
        result
    }

    fn close_forward_socket(&mut self, socket: u32) -> Result<bool> {
        self.budget()?;
        match self
            .guest
            .unkernel_vm_vm()
            .call_socket_close(&mut self.store, socket)?
        {
            Ok(()) | Err(9) => Ok(true),
            Err(11) => Ok(false),
            Err(errno) => anyhow::bail!("close forwarded guest stream: errno {errno}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn backpressured_guest_closes_keep_their_handles() -> Result<()> {
        let mut closing = vec![7, 9];
        reap_closing(&mut closing, |socket| Ok(socket != 7))?;
        assert_eq!(closing, [7]);
        assert!(reap_closing(&mut closing, |_| Err(anyhow::anyhow!("trap"))).is_err());
        assert_eq!(closing, [7]);
        reap_closing(&mut closing, |_| Ok(true))?;
        assert!(closing.is_empty());
        Ok(())
    }
}
