// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (C) 2026 Luiz Ribeiro
// Included by adapter.c: bounded virtio-vsock stream transport, host CID 2.
// All protocol state and packet bytes belong to this component instance.
#define VS_CONNECTIONS 8u
#define VS_WINDOW 65536u
#define VS_PAYLOAD 4096u
#define VS_HEADER 44u
#define VS_PACKETS 128u
#define VS_DATA_PACKETS (VS_PACKETS - 16u)
#define VS_OP_REQUEST 1u
#define VS_OP_RESPONSE 2u
#define VS_OP_RST 3u
#define VS_OP_SHUTDOWN 4u
#define VS_OP_RW 5u
#define VS_OP_CREDIT_UPDATE 6u
#define VS_OP_CREDIT_REQUEST 7u
#define VS_SHUT_READ 1u
#define VS_SHUT_WRITE 2u
#define VS_CONNECTING 0u
#define VS_OPEN 1u
#define VS_CLOSED 2u
#define VS_RESET 3u
#define CANON(name) EXPORT __attribute__((export_name(name)))

struct vs_connection {
  uint32_t id, local_port, remote_port, phase, error;
  uint32_t peer_alloc, peer_fwd, tx_count, rx_count, fwd_count;
  uint32_t rx_head, rx_len, own_shutdown, peer_shutdown;
  uint8_t credit_pending, credit_asked, inbound, accepted;
  uint8_t rx[VS_WINDOW];
};
struct vs_packet {
  uint32_t len;
  uint8_t bytes[VS_HEADER + VS_PAYLOAD];
};
static struct vs_connection vs_connections[VS_CONNECTIONS];
static struct vs_packet vs_packets[VS_PACKETS];
static uint32_t vs_packet_head, vs_packet_count, vs_guest_cid, vs_max_payload;
static uint32_t vs_next_id = 1, vs_next_port = 49152;
static uint8_t vs_read_scratch[VS_WINDOW];
static uint32_t vs_result[5];
static uint32_t vs_listener_port[VS_CONNECTIONS];
static uint8_t vs_listener_used[VS_CONNECTIONS];

static int vs_listening(uint32_t port) {
  for (uint32_t i = 0; i < VS_CONNECTIONS; i++)
    if (vs_listener_used[i] && vs_listener_port[i] == port)
      return 1;
  return 0;
}

static uint32_t vs_snapshot_busy(void) {
  static const uint32_t busy[] = {1, 16}; // Canonical result with EBUSY.
  return (uint32_t)(uintptr_t)busy;
}

static void vs_irq(void) {
  if (irq_addr)
    put32(irq_addr, get32(irq_addr) | (1u << 6));
}
static struct vs_connection *vs_find(uint32_t id) {
  for (uint32_t i = 0; i < VS_CONNECTIONS; i++)
    if (vs_connections[i].id == id && id)
      return &vs_connections[i];
  return NULL;
}
static uint32_t vs_credit(const struct vs_connection *c) {
  uint32_t outstanding = c->tx_count - c->peer_fwd;
  return c->peer_alloc > outstanding ? c->peer_alloc - outstanding : 0;
}
static int vs_queue(uint32_t local_port, uint32_t remote_port, uint32_t op,
                    uint32_t flags, uint32_t fwd, uint32_t data, uint32_t n) {
  if (vs_packet_count == VS_PACKETS || n > VS_PAYLOAD)
    return 0;
  struct vs_packet *packet =
      &vs_packets[(vs_packet_head + vs_packet_count) % VS_PACKETS];
  uint32_t p = (uint32_t)(uintptr_t)packet->bytes;
  zero(p, VS_HEADER);
  put64(p, 2);
  put64(p + 8, vs_guest_cid);
  put32(p + 16, local_port);
  put32(p + 20, remote_port);
  put32(p + 24, n);
  put16(p + 28, 1);
  put16(p + 30, op);
  put32(p + 32, flags);
  put32(p + 36, VS_WINDOW);
  put32(p + 40, fwd);
  if (n)
    copy(p + VS_HEADER, data, n);
  packet->len = VS_HEADER + n;
  vs_packet_count++;
  vs_irq();
  return 1;
}
static int vs_send(struct vs_connection *c, uint32_t op, uint32_t flags,
                   uint32_t data, uint32_t n) {
  return vs_queue(c->local_port, c->remote_port, op, flags, c->fwd_count, data,
                  n);
}
static void vs_flush_credit(void) {
  for (uint32_t i = 0; i < VS_CONNECTIONS; i++) {
    struct vs_connection *c = &vs_connections[i];
    if (c->id && c->phase == VS_OPEN && c->credit_pending &&
        vs_send(c, VS_OP_CREDIT_UPDATE, 0, 0, 0))
      c->credit_pending = 0;
  }
}
static void vs_reset(struct vs_connection *c, uint32_t error) {
  // Called only when a packet slot is available; callers backpressure guest
  // control traffic before changing state if all packet slots are occupied.
  vs_send(c, VS_OP_RST, 0, 0, 0);
  c->phase = VS_RESET;
  c->error = error;
}
static uint32_t vs_return(uint32_t error, uint32_t value) {
  vs_result[0] = error != 0;
  vs_result[1] = error ? error : value;
  return (uint32_t)(uintptr_t)vs_result;
}

EXPORT uint32_t adapter_vsock_pending(void) { return vs_packet_count; }
EXPORT uint32_t snapshot_vsock_idle(void) {
  if (vs_packet_count)
    return 0;
  for (uint32_t i = 0; i < VS_CONNECTIONS; i++)
    if (vs_connections[i].id || vs_listener_used[i])
      return 0;
  return 1;
}
EXPORT int32_t wasm_driver_vsock_init(uint32_t cid, uint32_t max) {
  if (!cid || max <= VS_HEADER)
    return -22;
  vs_guest_cid = cid;
  vs_max_payload = max - VS_HEADER;
  if (vs_max_payload > VS_PAYLOAD)
    vs_max_payload = VS_PAYLOAD;
  return 0;
}
EXPORT uint32_t wasm_driver_vsock_keep(uint32_t guest, uint32_t host) {
  (void)guest;
  (void)host;
  return 0; // Snapshots are disabled for this component.
}
EXPORT uint32_t wasm_driver_vsock_rx_len(void) {
  vs_flush_credit();
  return vs_packet_count ? vs_packets[vs_packet_head].len : 0;
}
EXPORT uint32_t wasm_driver_vsock_recv(uint64_t dst, uint32_t max) {
  if (!vs_packet_count)
    return 0;
  struct vs_packet *packet = &vs_packets[vs_packet_head];
  uint32_t len = packet->len;
  uint32_t take = max < len ? max : len;
  if (dst && (dst > UINT32_MAX || !valid((uint32_t)dst, take)))
    return 0;
  if (dst)
    copy((uint32_t)dst, (uint32_t)(uintptr_t)packet->bytes, take);
  vs_packet_head = (vs_packet_head + 1) % VS_PACKETS;
  vs_packet_count--;
  vs_flush_credit();
  // This also lets kwvsock retry a guest send previously refused with EAGAIN.
  vs_irq();
  return len;
}
EXPORT int32_t wasm_driver_vsock_send(uint64_t hdr, uint64_t data,
                                      uint32_t len) {
  if (hdr > UINT32_MAX || data > UINT32_MAX ||
      !valid((uint32_t)hdr, VS_HEADER) || !valid((uint32_t)data, len))
    return -22;
  uint32_t p = (uint32_t)hdr;
  uint32_t local = get32(p + 20), remote = get32(p + 16);
  uint32_t op = ptr(p)[30] | ((uint32_t)ptr(p)[31] << 8);
  if (get64(p) != vs_guest_cid || get64(p + 8) != 2 || get32(p + 24) != len)
    return -22;
  // Every incoming packet can require a reset or a credit response. Refuse
  // before mutating counters so Linux can safely retry this exact packet.
  if (vs_packet_count == VS_PACKETS)
    return -11;
  struct vs_connection *c = NULL;
  for (uint32_t i = 0; i < VS_CONNECTIONS; i++)
    if (vs_connections[i].id && vs_connections[i].local_port == local &&
        vs_connections[i].remote_port == remote) {
      c = &vs_connections[i];
      break;
    }
  if (!c && op == VS_OP_REQUEST && ptr(p)[28] == 1 && ptr(p)[29] == 0 && !len &&
      !get32(p + 32) && !get32(p + 40) && vs_next_id && vs_listening(local)) {
    for (uint32_t i = 0; i < VS_CONNECTIONS; i++)
      if (!vs_connections[i].id) {
        c = &vs_connections[i];
        zero((uint32_t)(uintptr_t)c, sizeof(*c));
        c->id = vs_next_id++;
        c->local_port = local;
        c->remote_port = remote;
        c->phase = VS_OPEN;
        c->peer_alloc = get32(p + 36);
        c->inbound = 1;
        vs_send(c, VS_OP_RESPONSE, 0, 0, 0);
        return 0;
      }
  }
  if (!c || ptr(p)[28] != 1 || ptr(p)[29] != 0) {
    if (op != VS_OP_RST)
      vs_queue(local, remote, VS_OP_RST, 0, 0, 0, 0);
    return 0;
  }
  if (op == VS_OP_RST) {
    uint32_t orderly =
        c->phase == VS_CLOSED || ((c->peer_shutdown & VS_SHUT_WRITE) &&
                                  (c->own_shutdown & VS_SHUT_WRITE));
    c->error = c->phase == VS_CONNECTING ? 111 : orderly ? 0 : 104;
    c->phase = c->error ? VS_RESET : VS_CLOSED;
    return 0;
  }
  if (c->phase == VS_CLOSED || c->phase == VS_RESET) {
    vs_send(c, VS_OP_RST, 0, 0, 0);
    return 0;
  }
  uint32_t before = vs_credit(c);
  uint32_t fwd = get32(p + 40);
  if (fwd - c->peer_fwd > c->tx_count - c->peer_fwd) {
    vs_reset(c, 71); // EPROTO: peer acknowledged bytes never sent.
    return 0;
  }
  c->peer_alloc = get32(p + 36);
  c->peer_fwd = fwd;
  if (vs_credit(c) > before)
    c->credit_asked = 0;
  switch (op) {
  case VS_OP_RESPONSE:
    if (c->phase != VS_CONNECTING)
      vs_reset(c, 71);
    else
      c->phase = VS_OPEN;
    break;
  case VS_OP_RW:
    if (c->phase != VS_OPEN || (c->peer_shutdown & VS_SHUT_WRITE) ||
        len > VS_WINDOW - c->rx_len) {
      vs_reset(c, 71);
      break;
    }
    c->rx_count += len;
    if (c->own_shutdown & VS_SHUT_READ) {
      c->fwd_count += len;
      c->credit_pending = 1;
    } else {
      for (uint32_t i = 0; i < len; i++)
        c->rx[(c->rx_head + c->rx_len + i) % VS_WINDOW] = ptr(data)[i];
      c->rx_len += len;
    }
    break;
  case VS_OP_SHUTDOWN: {
    uint32_t flags = get32(p + 32);
    if (c->phase != VS_OPEN || (flags & ~3u) || !flags) {
      vs_reset(c, 71);
      break;
    }
    c->peer_shutdown |= flags;
    if (c->peer_shutdown == 3) {
      vs_send(c, VS_OP_RST, 0, 0, 0);
      c->phase = VS_CLOSED;
    }
    break;
  }
  case VS_OP_CREDIT_REQUEST:
    vs_send(c, VS_OP_CREDIT_UPDATE, 0, 0, 0);
    break;
  case VS_OP_CREDIT_UPDATE:
    break;
  default:
    vs_reset(c, 71);
  }
  vs_flush_credit();
  return 0;
}

CANON("socket-open") uint32_t vs_socket_open(uint32_t port) {
  if (snapshot_locked())
    return vs_snapshot_busy();
  if (!vs_guest_cid)
    return vs_return(19, 0);
  if (port == UINT32_MAX)
    return vs_return(22, 0);
  if (vs_packet_count == VS_PACKETS)
    return vs_return(11, 0);
  struct vs_connection *c = NULL;
  for (uint32_t i = 0; i < VS_CONNECTIONS; i++)
    if (!vs_connections[i].id) {
      c = &vs_connections[i];
      break;
    }
  if (!c)
    return vs_return(24, 0);
  zero((uint32_t)(uintptr_t)c, sizeof(*c));
  // Never reuse ids or source ports: stale handles and delayed packets cannot
  // reach a new connection. Exhaustion is explicit after billions of opens.
  while (vs_next_port != UINT32_MAX && vs_listening(vs_next_port))
    vs_next_port++;
  if (!vs_next_id || vs_next_port == UINT32_MAX)
    return vs_return(24, 0);
  c->id = vs_next_id++;
  c->local_port = vs_next_port++;
  c->remote_port = port;
  c->phase = VS_CONNECTING;
  c->accepted = 1;
  vs_send(c, VS_OP_REQUEST, 0, 0, 0);
  return vs_return(0, c->id);
}
CANON("socket-listen") uint32_t vs_socket_listen(uint32_t port) {
  if (snapshot_locked())
    return vs_snapshot_busy();
  if (port == UINT32_MAX)
    return vs_return(22, 0);
  if (vs_listening(port))
    return vs_return(98, 0); // EADDRINUSE.
  for (uint32_t i = 0; i < VS_CONNECTIONS; i++)
    if (vs_connections[i].id && vs_connections[i].local_port == port)
      return vs_return(98, 0);
  for (uint32_t i = 0; i < VS_CONNECTIONS; i++)
    if (!vs_listener_used[i]) {
      vs_listener_used[i] = 1;
      vs_listener_port[i] = port;
      return vs_return(0, 0);
    }
  return vs_return(24, 0);
}
CANON("socket-accept") uint32_t vs_socket_accept(uint32_t port) {
  if (snapshot_locked())
    return vs_snapshot_busy();
  if (!vs_listening(port))
    return vs_return(9, 0);
  for (uint32_t i = 0; i < VS_CONNECTIONS; i++) {
    struct vs_connection *c = &vs_connections[i];
    if (c->id && c->inbound && !c->accepted && c->local_port == port) {
      c->accepted = 1;
      return vs_return(0, c->id);
    }
  }
  return vs_return(11, 0);
}
CANON("socket-unlisten") uint32_t vs_socket_unlisten(uint32_t port) {
  if (snapshot_locked())
    return vs_snapshot_busy();
  if (!vs_listening(port))
    return vs_return(9, 0);
  uint32_t pending = 0;
  for (uint32_t i = 0; i < VS_CONNECTIONS; i++) {
    struct vs_connection *c = &vs_connections[i];
    if (c->id && c->inbound && !c->accepted && c->local_port == port)
      pending++;
  }
  if (pending > VS_PACKETS - vs_packet_count)
    return vs_return(11, 0);
  for (uint32_t i = 0; i < VS_CONNECTIONS; i++) {
    struct vs_connection *c = &vs_connections[i];
    if (c->id && c->inbound && !c->accepted && c->local_port == port) {
      vs_send(c, VS_OP_RST, 0, 0, 0);
      c->id = 0;
    }
    if (vs_listener_used[i] && vs_listener_port[i] == port)
      vs_listener_used[i] = 0;
  }
  return vs_return(0, 0);
}
CANON("socket-read") uint32_t vs_socket_read(uint32_t id, uint32_t max) {
  if (snapshot_locked())
    return vs_snapshot_busy();
  struct vs_connection *c = vs_find(id);
  if (!c)
    return vs_return(9, 0);
  uint32_t n = c->rx_len < max ? c->rx_len : max;
  if (n > VS_WINDOW)
    n = VS_WINDOW;
  if (!n && max) {
    if (c->phase == VS_RESET)
      return vs_return(c->error, 0);
    if (c->phase != VS_CLOSED && !(c->peer_shutdown & VS_SHUT_WRITE) &&
        !(c->own_shutdown & VS_SHUT_READ))
      return vs_return(11, 0);
  }
  for (uint32_t i = 0; i < n; i++)
    vs_read_scratch[i] = c->rx[(c->rx_head + i) % VS_WINDOW];
  c->rx_head = (c->rx_head + n) % VS_WINDOW;
  c->rx_len -= n;
  c->fwd_count += n;
  if (n && c->phase == VS_OPEN) {
    c->credit_pending = 1;
    vs_flush_credit();
  }
  vs_result[0] = 0;
  vs_result[1] = (uint32_t)(uintptr_t)vs_read_scratch;
  vs_result[2] = n;
  return (uint32_t)(uintptr_t)vs_result;
}
CANON("socket-write")
uint32_t vs_socket_write(uint32_t id, uint32_t data, uint32_t len) {
  if (snapshot_locked())
    return vs_snapshot_busy();
  struct vs_connection *c = vs_find(id);
  if (!c)
    return vs_return(9, 0);
  if (!valid(data, len))
    return vs_return(14, 0);
  if (c->phase == VS_RESET)
    return vs_return(c->error, 0);
  if (c->phase == VS_CLOSED || (c->own_shutdown & VS_SHUT_WRITE) ||
      (c->peer_shutdown & VS_SHUT_READ))
    return vs_return(32, 0);
  if (c->phase == VS_CONNECTING)
    return vs_return(11, 0);
  if (!len)
    return vs_return(0, 0);
  uint32_t accepted = 0;
  while (accepted < len && vs_packet_count < VS_DATA_PACKETS) {
    uint32_t n = len - accepted;
    uint32_t credit = vs_credit(c);
    if (!credit)
      break;
    if (n > credit)
      n = credit;
    if (n > vs_max_payload)
      n = vs_max_payload;
    if (!vs_send(c, VS_OP_RW, 0, data + accepted, n))
      break;
    c->tx_count += n;
    accepted += n;
  }
  if (!vs_credit(c) && !c->credit_asked &&
      vs_send(c, VS_OP_CREDIT_REQUEST, 0, 0, 0))
    c->credit_asked = 1;
  return vs_return(accepted ? 0 : 11, accepted);
}
CANON("socket-shutdown")
uint32_t vs_socket_shutdown(uint32_t id, uint32_t flags) {
  if (snapshot_locked())
    return vs_snapshot_busy();
  struct vs_connection *c = vs_find(id);
  if (!c)
    return vs_return(9, 0);
  if (!flags || flags & ~3u)
    return vs_return(22, 0);
  if (c->phase == VS_RESET)
    return vs_return(c->error, 0);
  if (c->phase == VS_CLOSED)
    return vs_return(0, 0);
  if (c->phase == VS_CONNECTING)
    return vs_return(11, 0);
  flags |= c->own_shutdown;
  if (flags != c->own_shutdown) {
    if (!vs_send(c, VS_OP_SHUTDOWN, flags, 0, 0))
      return vs_return(11, 0);
    c->own_shutdown = flags;
    if (flags & VS_SHUT_READ) {
      c->fwd_count += c->rx_len;
      c->rx_len = 0;
    }
  }
  return vs_return(0, 0);
}
CANON("socket-close") uint32_t vs_socket_close(uint32_t id) {
  if (snapshot_locked())
    return vs_snapshot_busy();
  struct vs_connection *c = vs_find(id);
  if (!c)
    return vs_return(9, 0);
  if (c->phase == VS_OPEN || c->phase == VS_CONNECTING) {
    uint32_t op = c->phase == VS_CONNECTING ? VS_OP_RST : VS_OP_SHUTDOWN;
    if (!vs_send(c, op, 3, 0, 0))
      return vs_return(11, 0);
  }
  c->id = 0;
  return vs_return(0, 0);
}
CANON("socket-status") uint32_t vs_socket_status(uint32_t id) {
  if (snapshot_locked())
    return vs_snapshot_busy();
  struct vs_connection *c = vs_find(id);
  if (!c)
    return vs_return(9, 0);
  vs_result[0] = 0;
  vs_result[1] = c->phase;
  vs_result[2] = c->rx_len;
  uint32_t writable = c->phase == VS_OPEN &&
                              !(c->own_shutdown & VS_SHUT_WRITE) &&
                              !(c->peer_shutdown & VS_SHUT_READ)
                          ? vs_credit(c)
                          : 0;
  uint32_t room = vs_packet_count < VS_DATA_PACKETS
                      ? (VS_DATA_PACKETS - vs_packet_count) * vs_max_payload
                      : 0;
  vs_result[3] = writable < room ? writable : room;
  vs_result[4] = !c->rx_len && (c->phase == VS_CLOSED || c->phase == VS_RESET ||
                                (c->peer_shutdown & VS_SHUT_WRITE) ||
                                (c->own_shutdown & VS_SHUT_READ));
  return (uint32_t)(uintptr_t)vs_result;
}
