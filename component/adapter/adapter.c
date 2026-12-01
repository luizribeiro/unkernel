// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (C) 2026 Luiz Ribeiro
// Kernel imports, backed by instance-local state and standard WASI services.
#include <stddef.h>
#include <stdint.h>
#define EXPORT __attribute__((visibility("default")))
#define IMPORT(m, n) __attribute__((import_module(m), import_name(n)))
IMPORT("host", "monotonic_now") uint64_t monotonic_now(void);
IMPORT("host", "wall_now") void wall_now(uint32_t);
IMPORT("host", "random_u64") uint64_t random_u64(void);
#define INPUT_CAP 65536u
#define OUTPUT_CAP 1048576u
static uint8_t input[INPUT_CAP], output[OUTPUT_CAP];
static uint32_t in_head, in_count, out_head, out_count, irq_addr;
// Linux writes its panic message on fd 2. Preserve the tail even when the
// console ring is full, so reporting a panic can never block the kernel.
#define PANIC_CAP 4096u
static uint8_t panic_tail[PANIC_CAP];
static uint32_t panic_head, panic_count;
static int show_panic;
EXPORT void adapter_exit(uint32_t code) { show_panic = code == 253; }

static uint32_t initrd_addr, initrd_len, cmd_addr, cmd_len;
static uint32_t file_pos[32], file_open[32];
static uint8_t *ptr(uint32_t p) { return (uint8_t *)(uintptr_t)p; }
static int valid(uint32_t p, uint64_t n) {
  return (uint64_t)p + n <= (uint64_t)__builtin_wasm_memory_size(0) * 65536;
}
static uint32_t get32(uint32_t p) {
  uint8_t *b = ptr(p);
  return b[0] | b[1] << 8 | b[2] << 16 | (uint32_t)b[3] << 24;
}
static uint64_t get64(uint32_t p) {
  return get32(p) | ((uint64_t)get32(p + 4) << 32);
}
static void put16(uint32_t p, uint16_t n) {
  ptr(p)[0] = n;
  ptr(p)[1] = n >> 8;
}
static void put32(uint32_t p, uint32_t n) {
  put16(p, n);
  put16(p + 2, n >> 16);
}
static void put64(uint32_t p, uint64_t n) {
  put32(p, n);
  put32(p + 4, n >> 32);
}
static void copy(uint32_t dst, uint32_t src, uint32_t n) {
  while (n--)
    *ptr(dst++) = *ptr(src++);
}
static void zero(uint32_t p, uint32_t n) {
  while (n--)
    *ptr(p++) = 0;
}
EXPORT void adapter_configure(uint32_t rd, uint32_t rdlen, uint32_t cmd,
                              uint32_t cmdlen, uint32_t irq) {
  if (!valid(rd, rdlen) || !valid(cmd, cmdlen) || !valid(irq, 4))
    __builtin_trap();
  initrd_addr = rd;
  initrd_len = rdlen;
  cmd_addr = cmd;
  cmd_len = cmdlen;
  irq_addr = irq;
}
EXPORT uint32_t adapter_push_input(uint32_t p, uint32_t n) {
  if (!valid(p, n))
    return 0;
  if (n > INPUT_CAP - in_count)
    n = INPUT_CAP - in_count;
  for (uint32_t i = 0; i < n; i++)
    input[(in_head + in_count + i) % INPUT_CAP] = ptr(p)[i];
  in_count += n;
  if (n && irq_addr)
    put32(irq_addr, get32(irq_addr) | (1u << 1));
  return n;
}
EXPORT uint32_t adapter_read_output(uint32_t p, uint32_t n) {
  if (!valid(p, n))
    return 0;
  if (!out_count && show_panic) {
    if (n > panic_count)
      n = panic_count;
    for (uint32_t i = 0; i < n; i++)
      ptr(p)[i] = panic_tail[(panic_head + i) % PANIC_CAP];
    panic_head = (panic_head + n) % PANIC_CAP;
    panic_count -= n;
    return n;
  }
  if (n > out_count)
    n = out_count;
  for (uint32_t i = 0; i < n; i++)
    ptr(p)[i] = output[(out_head + i) % OUTPUT_CAP];
  out_head = (out_head + n) % OUTPUT_CAP;
  out_count -= n;
  return n;
}
EXPORT uint32_t adapter_output_queued(void) { return out_count; }
EXPORT uint32_t adapter_input_queued(void) { return in_count; }
EXPORT uint32_t args_sizes_get(uint32_t argc, uint32_t size) {
  if (!valid(argc, 4) || !valid(size, 4))
    return 21;
  put32(argc, 2);
  put32(size, 8 + cmd_len + 1);
  return 0;
}
EXPORT uint32_t args_get(uint32_t argv, uint32_t buf) {
  if (!valid(argv, 8) || !valid(buf, (uint64_t)cmd_len + 9))
    return 21;
  const char name[] = "vmlinux";
  for (uint32_t i = 0; i < 8; i++)
    ptr(buf)[i] = name[i];
  put32(argv, buf);
  put32(argv + 4, buf + 8);
  copy(buf + 8, cmd_addr, cmd_len);
  ptr(buf + 8 + cmd_len)[0] = 0;
  return 0;
}
static uint64_t clock_now(uint32_t id) {
  if (id)
    return monotonic_now();
  struct {
    uint64_t seconds;
    uint32_t nanoseconds;
  } wall;
  wall_now((uint32_t)(uintptr_t)&wall);
  return wall.seconds * 1000000000ULL + wall.nanoseconds;
}
EXPORT uint32_t clock_time_get(uint32_t id, uint64_t precision, uint32_t time) {
  (void)precision;
  if (id > 3)
    return 28;
  if (!valid(time, 8))
    return 21;
  put64(time, clock_now(id));
  return 0;
}
EXPORT uint32_t random_get(uint32_t p, uint32_t n) {
  if (!valid(p, n))
    return 21;
  while (n) {
    uint64_t bits = random_u64();
    uint32_t take = n < 8 ? n : 8;
    for (uint32_t i = 0; i < take; i++) {
      *ptr(p++) = bits;
      bits >>= 8;
    }
    n -= take;
  }
  return 0;
}
EXPORT uint32_t fd_write(uint32_t fd, uint32_t iovs, uint32_t n,
                         uint32_t written) {
  if (fd != 1 && fd != 2)
    return 8;
  if (!valid(iovs, (uint64_t)n * 8) || !valid(written, 4))
    return 21;
  uint32_t total = 0, requested = 0;
  for (uint32_t i = 0; i < n; i++) {
    uint32_t p = get32(iovs + 8 * i), len = get32(iovs + 8 * i + 4);
    if (!valid(p, len))
      return 21;
    if (fd == 2) {
      total += len;
      if (len >= PANIC_CAP) {
        p += len - PANIC_CAP;
        len = PANIC_CAP;
        panic_head = panic_count = 0;
      }
      uint32_t excess = panic_count + len > PANIC_CAP
                            ? panic_count + len - PANIC_CAP : 0;
      panic_head = (panic_head + excess) % PANIC_CAP;
      panic_count -= excess;
      for (uint32_t j = 0; j < len; j++)
        panic_tail[(panic_head + panic_count + j) % PANIC_CAP] = ptr(p)[j];
      panic_count += len;
      continue;
    }
    requested |= len;
    if (len > OUTPUT_CAP - out_count)
      len = OUTPUT_CAP - out_count;
    for (uint32_t j = 0; j < len; j++)
      output[(out_head + out_count + j) % OUTPUT_CAP] = ptr(p)[j];
    out_count += len;
    total += len;
    if (len < get32(iovs + 8 * i + 4)) {
      break;
    }
  }
  put32(written, total);
  return total || !requested ? 0 : 6;
}
EXPORT uint32_t fd_read(uint32_t fd, uint32_t iovs, uint32_t n, uint32_t read) {
  if (fd != 0 && (fd >= 32 || !file_open[fd]))
    return 8;
  if (!valid(iovs, (uint64_t)n * 8) || !valid(read, 4))
    return 21;
  uint32_t total = 0;
  for (uint32_t i = 0; i < n; i++) {
    uint32_t p = get32(iovs + 8 * i), want = get32(iovs + 8 * i + 4),
             len = want;
    if (!valid(p, len))
      return 21;
    uint32_t available = fd ? initrd_len - file_pos[fd] : in_count;
    if (len > available)
      len = available;
    if (fd) {
      copy(p, initrd_addr + file_pos[fd], len);
      file_pos[fd] += len;
    } else {
      for (uint32_t j = 0; j < len; j++)
        ptr(p)[j] = input[(in_head + j) % INPUT_CAP];
      in_head = (in_head + len) % INPUT_CAP;
      in_count -= len;
    }
    total += len;
    if (len < want)
      break;
  }
  put32(read, total);
  return !fd && !total && n ? 6 : 0;
}
EXPORT uint32_t fd_close(uint32_t fd) {
  if (fd < 4 || fd >= 32 || !file_open[fd])
    return 8;
  file_open[fd] = 0;
  return 0;
}
EXPORT uint32_t fd_prestat_get(uint32_t fd, uint32_t p) {
  if (fd != 3)
    return 8;
  if (!valid(p, 8))
    return 21;
  put32(p, 0);
  put32(p + 4, 1);
  return 0;
}
EXPORT uint32_t fd_prestat_dir_name(uint32_t fd, uint32_t p, uint32_t n) {
  if (fd != 3)
    return 8;
  if (!valid(p, n))
    return 21;
  if (n)
    *ptr(p) = '/';
  return 0;
}
EXPORT uint32_t path_open(uint32_t fd, uint32_t dirflags, uint32_t path,
                          uint32_t len, uint32_t flags, uint64_t rights,
                          uint64_t inheriting, uint32_t fdflags,
                          uint32_t opened) {
  (void)dirflags;
  (void)rights;
  (void)inheriting;
  (void)fdflags;
  if (fd != 3)
    return fd < 3 || (fd < 32 && file_open[fd]) ? 54 : 8;
  if (flags & 9)
    return 69;
  if (!valid(path, len) || !valid(opened, 4))
    return 21;
  while (len && *ptr(path) == '/') {
    path++;
    len--;
  }
  while (len >= 2 && ptr(path)[0] == '.' && ptr(path)[1] == '/') {
    path += 2;
    len -= 2;
  }
  const char name[] = "initrd";
  if (len != 6)
    return 44;
  for (uint32_t i = 0; i < 6; i++)
    if (ptr(path)[i] != name[i])
      return 44;
  if (flags & 2)
    return 54;
  for (uint32_t i = 4; i < 32; i++)
    if (!file_open[i]) {
      file_open[i] = 1;
      file_pos[i] = 0;
      put32(opened, i);
      return 0;
    }
  return 33;
}
EXPORT uint32_t fd_filestat_get(uint32_t fd, uint32_t p) {
  if (fd > 3 && (fd >= 32 || !file_open[fd]))
    return 8;
  if (!valid(p, 64))
    return 21;
  zero(p, 64);
  ptr(p)[16] = fd == 3 ? 3 : fd < 3 ? 2 : 4;
  put64(p + 24, 1);
  if (fd > 3)
    put64(p + 32, initrd_len);
  return 0;
}
// Poll preparation is separate so the dispatcher can suspend without having
// to save adapter call frames. Relative deadlines are captured once per poll.
static uint64_t poll_deadline[64];
EXPORT uint32_t adapter_poll_prepare(uint32_t subs, uint32_t n) {
  if (!n || n > 64)
    return 28;
  if (!valid(subs, (uint64_t)n * 48))
    return 21;
  for (uint32_t i = 0; i < n; i++) {
    uint32_t p = subs + 48 * i;
    if (ptr(p)[8] == 0) {
      uint32_t id = get32(p + 16);
      if (id > 3)
        return 28;
      uint64_t timeout = get64(p + 24), now = clock_now(id);
      poll_deadline[i] =
          ptr(p)[40] & 1
              ? timeout
              : (UINT64_MAX - now < timeout ? UINT64_MAX : now + timeout);
    }
  }
  return 0;
}
EXPORT uint64_t adapter_poll_deadline(uint32_t subs, uint32_t n) {
  uint64_t deadline = UINT64_MAX, now = monotonic_now();
  for (uint32_t i = 0; i < n; i++) {
    uint32_t p = subs + 48 * i;
    if (ptr(p)[8] != 0)
      continue;
    uint64_t c = clock_now(get32(p + 16)), d = poll_deadline[i];
    uint64_t remain = d > c ? d - c : 0;
    uint64_t mono = UINT64_MAX - now < remain ? UINT64_MAX : now + remain;
    if (mono < deadline)
      deadline = mono;
  }
  return deadline;
}
EXPORT uint32_t adapter_poll_finish(uint32_t subs, uint32_t events, uint32_t n,
                                    uint32_t count) {
  if (!n || n > 64)
    return 28;
  if (!valid(subs, (uint64_t)n * 48) || !valid(events, (uint64_t)n * 32) ||
      !valid(count, 4))
    return 21;
  uint32_t ready = 0;
  for (uint32_t i = 0; i < n; i++) {
    uint32_t p = subs + 48 * i, tag = ptr(p)[8], error = 0;
    uint64_t bytes = 0;
    if (tag == 0) {
      if (clock_now(get32(p + 16)) < poll_deadline[i])
        continue;
    } else {
      uint32_t fd = get32(p + 16);
      if (tag == 1 && fd == 0) {
        if (!in_count)
          continue;
        bytes = in_count;
      } else if (tag == 1 && fd >= 4 && fd < 32 && file_open[fd])
        bytes = initrd_len - file_pos[fd];
      else if (tag == 2 && (fd == 1 || fd == 2)) {
        if (out_count == OUTPUT_CAP)
          continue;
      } else
        error = tag > 2 ? 28 : 8;
    }
    uint32_t e = events + 32 * ready++;
    zero(e, 32);
    put64(e, get64(p));
    put16(e + 8, error);
    ptr(e)[10] = tag;
    put64(e + 16, bytes);
  }
  put32(count, ready);
  return 0;
}
EXPORT int32_t poll_prepare(uint32_t subs, uint32_t events, uint32_t n,
                            uint32_t count, uint32_t deadline_out) {
  if (!valid(deadline_out, 8))
    return 21;
  uint32_t err = adapter_poll_prepare(subs, n);
  if (err)
    return err;
  err = adapter_poll_finish(subs, events, n, count);
  if (err || get32(count))
    return err;
  uint64_t deadline = adapter_poll_deadline(subs, n);
  put64(deadline_out, deadline);
  return deadline == UINT64_MAX ? -1 : -2;
}
EXPORT uint32_t poll_finish(uint32_t subs, uint32_t events, uint32_t n,
                            uint32_t count) {
  return adapter_poll_finish(subs, events, n, count);
}
EXPORT uint32_t input_queued(void) { return in_count; }
EXPORT uint32_t wasm_driver_console_size(void) { return (24u << 16) | 80u; }
EXPORT void wasm_dump_stacktrace(uint64_t p, uint64_t max) {
  if (max && p < UINT32_MAX && valid(p, 1))
    *ptr(p) = 0;
}
EXPORT uint64_t wasm_init_flag(void) { return 0; }
EXPORT uint32_t wasm_cpu_count(void) { return 1; }
EXPORT int32_t wasm_cpu_start(uint32_t cpu, uint64_t task) {
  (void)cpu;
  (void)task;
  return -19;
}
EXPORT void wasm_stack_drop(uint64_t task) { (void)task; }

EXPORT uint32_t kw_host_jit_caps(void) { return 0; }
EXPORT int32_t kw_host_jit_compile(uint64_t p, uint64_t n, uint32_t slot,
                                   uint32_t flags) {
  (void)p;
  (void)n;
  (void)slot;
  (void)flags;
  return -1;
}
EXPORT void kw_host_jit_free(uint32_t slot) { (void)slot; }
#include "block.c"
EXPORT int64_t wasm_driver_fb_init(void) { return -19; }
EXPORT uint32_t wasm_driver_fb_mode(void) { return 0; }
EXPORT uint32_t wasm_driver_fb_attach(uint64_t p, uint32_t w, uint32_t h,
                                      uint32_t stride, uint32_t fmt) {
  (void)p;
  (void)w;
  (void)h;
  (void)stride;
  (void)fmt;
  return 0;
}
EXPORT int64_t wasm_driver_input_init(void) { return -19; }
EXPORT uint64_t wasm_driver_input_read(uint64_t p, uint64_t n) {
  (void)p;
  (void)n;
  return 0;
}
EXPORT void wasm_driver_input_state(uint32_t mask) { (void)mask; }
EXPORT int64_t wasm_driver_sound_init(void) { return -19; }
EXPORT void wasm_driver_sound_event(uint32_t ev, uint32_t rate, uint32_t ch,
                                    uint32_t fmt) {
  (void)ev;
  (void)rate;
  (void)ch;
  (void)fmt;
}
EXPORT int64_t wasm_driver_sound_write(uint64_t p, uint64_t n) {
  (void)p;
  (void)n;
  return -19;
}
#include "vsock.c"
#include "net.c"
#include "shm.c"
EXPORT uint32_t wasm_driver_virtio_init(uint32_t index) {
  (void)index;
  return 0;
}
EXPORT uint64_t wasm_driver_virtio_features(uint32_t dev) {
  (void)dev;
  return 0;
}
EXPORT int32_t wasm_driver_virtio_set_features(uint32_t dev,
                                               uint64_t features) {
  (void)dev;
  (void)features;
  return -19;
}
EXPORT void wasm_driver_virtio_config(uint32_t dev, uint32_t off, uint64_t p,
                                      uint32_t n, uint32_t wr) {
  (void)dev;
  (void)off;
  (void)p;
  (void)n;
  (void)wr;
}
EXPORT void wasm_driver_virtio_status(uint32_t dev, uint32_t status) {
  (void)dev;
  (void)status;
}
EXPORT uint32_t wasm_driver_virtio_queue_max(uint32_t dev, uint32_t index) {
  (void)dev;
  (void)index;
  return 0;
}
EXPORT int32_t wasm_driver_virtio_queue_set(uint32_t dev, uint32_t index,
                                            uint32_t n, uint64_t desc,
                                            uint64_t avail, uint64_t used) {
  (void)dev;
  (void)index;
  (void)n;
  (void)desc;
  (void)avail;
  (void)used;
  return -19;
}
EXPORT void wasm_driver_virtio_notify(uint32_t dev, uint32_t index) {
  (void)dev;
  (void)index;
}
EXPORT uint32_t wasm_driver_virtio_interrupt(uint32_t dev) {
  (void)dev;
  return 0;
}
