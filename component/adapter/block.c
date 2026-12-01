// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (C) 2026 Luiz Ribeiro
// Included by adapter.c. kwblk submits in atomic context. Keep each kernel
// PDU alive until the caller supplies its completion, then raise IRQ 3.
#include "../kernel/snapshot.h"
#define BLOCK_DISKS 16u
#define BLOCK_QUEUE (BLOCK_DISKS * 32u)
#define BLOCK_BYTES (512u * 1024u)
static struct { uint64_t size; uint32_t flags; } drives[BLOCK_DISKS];
static uint32_t drive_count, probing;
static uint32_t requests[BLOCK_QUEUE], completions[BLOCK_QUEUE];
static uint32_t rq_head, rq_count, cq_head, cq_count;
static uint8_t transfer[BLOCK_BYTES];

EXPORT uint32_t block_attach(uint64_t size, uint32_t readonly) {
  if (snapshot_locked() || probing || !size || size % 512 || drive_count == BLOCK_DISKS)
    return 0;
  drives[drive_count].size = size;
  drives[drive_count++].flags = readonly ? 1 : 2; // RO or FLUSH
  return 1;
}

EXPORT int32_t wasm_driver_block_info(uint32_t dev, uint64_t p) {
  probing = 1;
  if (dev >= drive_count) return -19;
  if (p > UINT32_MAX || !valid(p, 16)) return -5;
  put64(p, drives[dev].size);
  put32(p + 8, drives[dev].flags);
  put32(p + 12, 512);
  return 0;
}

EXPORT int32_t wasm_driver_block_submit(uint64_t addr) {
  if (addr > UINT32_MAX || !valid(addr, 32)) return -5;
  uint32_t p = addr, dev = get32(p), op = get32(p + 4), n = get32(p + 24);
  uint64_t sector = get64(p + 8), len = get64(p + 16);
  if (dev >= drive_count) return -19;
  if (op > 2) return -95;
  if (op == 1 && (drives[dev].flags & 1)) return -30;
  if (op != 2 && (len > BLOCK_BYTES || len > drives[dev].size ||
                  sector > (drives[dev].size - len) / 512)) return -5;
  if (n > 128 || !valid(p, 32 + 16 * n)) return -5;
  if (op < 2) {
    uint64_t total = 0;
    for (uint32_t i = 0; i < n; i++) {
      uint32_t seg = p + 32 + 16 * i;
      uint64_t a = get64(seg), s = get64(seg + 8);
      if (a > UINT32_MAX || s > len - total || !valid(a, s)) return -5;
      total += s;
    }
    if (total != len) return -5;
  }
  if (rq_count + cq_count == BLOCK_QUEUE) return -5;
  requests[(rq_head + rq_count++) % BLOCK_QUEUE] = p;
  return 1;
}

static void block_copy(uint32_t p, uint32_t buffer, int scatter) {
  for (uint32_t i = 0; i < get32(p + 24); i++) {
    uint32_t seg = p + 32 + 16 * i;
    uint32_t addr = get64(seg), len = get64(seg + 8);
    if (scatter) copy(addr, buffer, len);
    else copy(buffer, addr, len);
    buffer += len;
  }
}

struct block_request {
  uint32_t disk, op;
  uint64_t offset;
  uint32_t size;
  const void *data;
  uint32_t data_len;
};

// Canonical ABI option<request>; field alignment of request is eight bytes.
static struct { uint8_t some; struct block_request request; } next_io;
EXPORT const void *block_next(void) {
  if (snapshot_locked()) {
    static const uint64_t none;
    return &none;
  }
  next_io.some = rq_count != 0;
  if (rq_count) {
    uint32_t p = requests[rq_head], op = get32(p + 4);
    uint32_t len = op == 2 ? 0 : get64(p + 16);
    if (op == 1) block_copy(p, (uint32_t)(uintptr_t)transfer, 0);
    next_io.request = (struct block_request){get32(p), op, get64(p+8)*512,
                                             len, transfer, op == 1 ? len : 0};
  }
  return &next_io;
}

EXPORT uint32_t block_complete(uint32_t success, uint32_t data, uint32_t len) {
  if (snapshot_locked() || !rq_count || !valid(data, len)) return 0;
  uint32_t p = requests[rq_head];
  if (len != (success && get32(p + 4) == 0 ? get64(p + 16) : 0)) return 0;
  if (success && get32(p + 4) == 0) block_copy(p, data, 1);
  put32(p + 28, success ? 0 : (uint32_t)-5);
  rq_count--;
  rq_head = (rq_head + 1) % BLOCK_QUEUE;
  completions[(cq_head + cq_count++) % BLOCK_QUEUE] = p;
  put32(irq_addr, get32(irq_addr) | (1u << 3));
  return 1;
}

EXPORT uint64_t wasm_driver_block_reap(void) {
  if (!cq_count) return 0;
  uint32_t p = completions[cq_head];
  cq_head = (cq_head + 1) % BLOCK_QUEUE;
  cq_count--;
  return p;
}
EXPORT uint32_t adapter_block_pending(void) { return cq_count; }
EXPORT uint32_t snapshot_block_count(void) { return drive_count; }
EXPORT uint32_t snapshot_block_idle(void) { return rq_count == 0 && cq_count == 0; }
