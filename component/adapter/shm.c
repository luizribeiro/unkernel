// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (C) 2026 Luiz Ribeiro
// Linux frees its temporary page list as soon as attach returns. Retain the
// addresses until detach, which the driver calls before it unpins the pages.
#define SHM_PAGE 4096u
#define SHM_PAGES (KW_LINUX_MEMORY / SHM_PAGE)
#define SHM_EXPORTS 4096u
#define SHM_COPY 65536u

struct shm_region {
  uint32_t id, generation;
  uint64_t size;
  uint8_t writable, guest_owned;
};
struct shm_pin { struct shm_region region; uint32_t start, count; };
static struct shm_pin shm_pins[SHM_EXPORTS];
static uint32_t shm_pages[SHM_PAGES], shm_used;
static uint8_t shm_bytes[SHM_COPY], shm_request[280];
static uint32_t shm_enabled, shm_probed, shm_tag;
enum { SHM_IDLE, SHM_QUEUED, SHM_SENT, SHM_ANSWERED };
static uint32_t shm_state;
static int32_t shm_answer;

static struct shm_pin *shm_find(uint32_t id) {
  for (uint32_t i = 0; i < SHM_EXPORTS; i++)
    if (shm_pins[i].region.id == id) return &shm_pins[i];
  return NULL;
}
EXPORT int32_t wasm_driver_shm_init(uint32_t request_size) {
  shm_probed = 1;
  if (request_size != sizeof(shm_request)) return -22;
  return shm_enabled ? 0 : -19;
}
EXPORT uint32_t wasm_driver_shm_request(uint64_t p, uint32_t n) {
  if (shm_state != SHM_QUEUED || n < sizeof(shm_request) ||
      p > UINT32_MAX || !valid(p, sizeof(shm_request))) return 0;
  copy(p, (uint32_t)(uintptr_t)shm_request, sizeof(shm_request));
  shm_state = SHM_SENT;
  return sizeof(shm_request);
}
EXPORT void wasm_driver_shm_detach(uint32_t id) {
  struct shm_pin *pin = id ? shm_find(id) : NULL;
  if (!pin) return;
  if (pin->count) {
    uint32_t end = pin->start + pin->count;
    for (uint32_t i = end; i < shm_used; i++)
      shm_pages[i - pin->count] = shm_pages[i];
    for (uint32_t i = 0; i < SHM_EXPORTS; i++)
      if (shm_pins[i].region.id && shm_pins[i].start >= end)
        shm_pins[i].start -= pin->count;
    shm_used -= pin->count;
  }
  pin->region.id = 0;
}
EXPORT void wasm_driver_shm_attach(uint32_t id, uint32_t flags, uint32_t generation,
                                   uint64_t size, uint64_t pages, uint32_t count) {
  wasm_driver_shm_detach(id);
  if (!id || size > KW_LINUX_MEMORY || count != (size + SHM_PAGE - 1) / SHM_PAGE ||
      count > SHM_PAGES - shm_used || pages > UINT32_MAX || !valid(pages, count * 4)) return;
  struct shm_pin *pin = shm_find(0);
  if (!pin) return;
  for (uint32_t i = 0; i < count; i++) {
    uint32_t page = get32(pages + i * 4);
    if (page % SHM_PAGE || page >= KW_LINUX_MEMORY) return;
    shm_pages[shm_used + i] = page;
  }
  pin->start = shm_used;
  pin->count = count;
  pin->region = (struct shm_region){id, generation, size, !!(flags & 1), !!(flags & 2)};
  shm_used += count;
}
EXPORT void wasm_driver_shm_reply(uint32_t tag, int32_t result) {
  if (shm_state == SHM_SENT && tag == shm_tag) {
    shm_answer = result;
    shm_state = SHM_ANSWERED;
  }
}
EXPORT uint32_t adapter_shm_pending(void) { return shm_state == SHM_QUEUED; }
EXPORT uint32_t snapshot_shm_idle(void) { return shm_state == SHM_IDLE; }

EXPORT uint32_t shm_enable(void) {
  if (snapshot_locked()) return vs_snapshot_busy();
  if (shm_probed && !shm_enabled) return vs_return(16, 0);
  shm_enabled = 1;
  return vs_return(0, 0);
}
EXPORT uint32_t shm_submit(uint32_t op, uint32_t id, uint32_t flags, uint64_t size,
                           uint32_t name, uint32_t len) {
  if (snapshot_locked()) return vs_snapshot_busy();
  if (!shm_enabled || !shm_probed) return vs_return(19, 0);
  if (shm_state != SHM_IDLE) return vs_return(16, 0);
  if (op > 4 || len > 255 || !valid(name, len)) return vs_return(22, 0);
  if (op < 2 && !len) return vs_return(22, 0);
  for (uint32_t i = 0; i < len; i++)
    if (!ptr(name)[i] || ptr(name)[i] == '/') return vs_return(22, 0);
  uint32_t p = (uint32_t)(uintptr_t)shm_request;
  zero(p, sizeof(shm_request));
  if (++shm_tag == 0) shm_tag = 1;
  put32(p, op + 1);
  put32(p + 4, shm_tag);
  put32(p + 8, id);
  put32(p + 12, flags);
  put64(p + 16, size);
  copy(p + 24, name, len);
  shm_state = SHM_QUEUED;
  put32(irq_addr, get32(irq_addr) | (1u << 7));
  return vs_return(0, 0);
}
EXPORT const void *shm_reply(void) {
  static const uint32_t none;
  static struct { uint32_t some; int32_t value; } answer;
  if (snapshot_locked() || shm_state != SHM_ANSWERED) return &none;
  answer.some = 1;
  answer.value = shm_answer;
  shm_state = SHM_IDLE;
  return &answer;
}
EXPORT const void *shm_info(uint32_t id) {
  static const uint64_t none;
  static struct { uint8_t some; struct shm_region region; } result;
  struct shm_pin *pin = id && !snapshot_locked() ? shm_find(id) : NULL;
  if (!pin) return &none;
  result.some = 1;
  result.region = pin->region;
  return &result;
}
static uint32_t shm_copy(uint32_t id, uint64_t offset, uint32_t len, uint32_t data, int writing) {
  struct shm_pin *pin = id ? shm_find(id) : NULL;
  if (!pin) return 2;
  if (writing && !pin->region.writable) return 13;
  if (len > SHM_COPY || offset > pin->region.size || len > pin->region.size - offset ||
      !valid(data, len)) return 22;
  while (len) {
    uint32_t within = offset % SHM_PAGE, n = SHM_PAGE - within;
    if (n > len) n = len;
    uint32_t page = shm_pages[pin->start + offset / SHM_PAGE] + within;
    if (writing) copy(page, data, n);
    else copy(data, page, n);
    len -= n;
    offset += n;
    data += n;
  }
  return 0;
}
EXPORT uint32_t shm_read(uint32_t id, uint64_t offset, uint32_t len) {
  static uint32_t result[3];
  if (snapshot_locked()) return vs_snapshot_busy();
  uint32_t data = (uint32_t)(uintptr_t)shm_bytes;
  uint32_t err = shm_copy(id, offset, len, data, 0);
  result[0] = !!err;
  result[1] = err ? err : data;
  result[2] = err ? 0 : len;
  return (uint32_t)(uintptr_t)result;
}
EXPORT uint32_t shm_write(uint32_t id, uint64_t offset, uint32_t data, uint32_t len) {
  if (snapshot_locked()) return vs_snapshot_busy();
  return vs_return(shm_copy(id, offset, len, data, 1), 0);
}
