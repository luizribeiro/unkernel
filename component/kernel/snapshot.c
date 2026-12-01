// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (C) 2026 Luiz Ribeiro
#include <stdint.h>
#include "snapshot.h"

#define IMPORT(module, name) __attribute__((import_module(module), import_name(name)))
#define EXPORT(name) __attribute__((export_name(name)))

IMPORT("runtime", "snapshot-state") uint32_t vm_state(void);
IMPORT("runtime", "snapshot-arm") uint32_t snapshot_arm(void);
IMPORT("runtime", "snapshot-capture-state") uint32_t capture_state(void);
IMPORT("runtime", "snapshot-release") void snapshot_release(uint32_t success);
IMPORT("runtime", "snapshot-prepare-resume") uint32_t snapshot_prepare_resume(void);
IMPORT("host", "monotonic_now") uint64_t monotonic_now(void);
IMPORT("adapter", "snapshot_block_count") uint32_t block_count(void);
IMPORT("adapter", "snapshot_block_idle") uint32_t block_idle(void);
IMPORT("adapter", "snapshot_shm_idle") uint32_t shm_idle(void);
IMPORT("adapter", "snapshot_net_idle") uint32_t net_idle(void);
IMPORT("adapter", "snapshot_vsock_idle") uint32_t vsock_idle(void);

enum phase { IDLE, CAPTURING, RESTORING };
enum vm_state { NEW, RUNNING };
enum { CAPTURE_READY = 2, SNAPSHOT_VERSION = 2 };

struct image {
    uint32_t version, bytes;
    uint64_t monotonic_ns;
};

static struct {
    uint8_t some;
    struct image image;
} image_result;
static struct {
    uint32_t ptr, len;
} chunk_result;
static uint32_t restore_offset, restore_disks;
static _Alignas(16) uint8_t input[KW_SNAPSHOT_CHUNK];

static int devices_idle(void)
{
    return block_idle() && net_idle() && vsock_idle() && shm_idle();
}

EXPORT("snapshot-realloc")
void *snapshot_realloc(void *old, uint32_t old_size, uint32_t align, uint32_t size)
{
    if (old || old_size || align != 1 || size > sizeof(input))
        __builtin_trap();
    return input;
}

EXPORT("begin-capture")
const void *begin_capture(void)
{
    image_result.some = 0;
    if (snapshot_locked() || capture_state() != CAPTURE_READY || !devices_idle())
        return &image_result;

    image_result.image = (struct image){SNAPSHOT_VERSION, KW_SNAPSHOT_MEMORY, monotonic_now()};
    *snapshot_phase() = CAPTURING;
    image_result.some = 1;
    return &image_result;
}

EXPORT("request-capture")
uint32_t request_capture(void)
{
    return !snapshot_locked() && net_idle() && vsock_idle() && shm_idle() && snapshot_arm();
}

EXPORT("capture-status")
uint32_t capture_status(void)
{
    return capture_state();
}

static int valid_offset(uint32_t offset)
{
    return offset < KW_SNAPSHOT_MEMORY && offset % KW_SNAPSHOT_CHUNK == 0;
}

EXPORT("read-chunk")
const void *read_chunk(uint32_t offset)
{
    chunk_result.ptr = 0;
    chunk_result.len = 0;
    if (*snapshot_phase() == CAPTURING && valid_offset(offset)) {
        chunk_result.ptr = offset;
        chunk_result.len = KW_SNAPSHOT_CHUNK;
    }
    return &chunk_result;
}

EXPORT("end-capture")
void end_capture(uint32_t success)
{
    if (*snapshot_phase() != RESTORING) {
        snapshot_release(success && *snapshot_phase() == CAPTURING);
        *snapshot_phase() = IDLE;
    }
}

EXPORT("begin-restore")
uint32_t begin_restore(uint32_t version, uint32_t bytes, uint64_t monotonic_ns)
{
    (void)monotonic_ns;  // The host maintains the WASI monotonic clock epoch.
    if (snapshot_locked() || vm_state() != NEW || !devices_idle() ||
        version != SNAPSHOT_VERSION || bytes != KW_SNAPSHOT_MEMORY)
        return 0;

    restore_offset = 0;
    restore_disks = block_count();
    *snapshot_phase() = RESTORING;
    return 1;
}

EXPORT("write-chunk")
uint32_t write_chunk(uint32_t offset, const uint8_t *data, uint32_t len)
{
    if (*snapshot_phase() != RESTORING || offset != restore_offset ||
        !valid_offset(offset) || len != KW_SNAPSHOT_CHUNK)
        return 0;
    __builtin_memcpy((void *)(uintptr_t)offset, data, len);
    restore_offset += KW_SNAPSHOT_CHUNK;
    return 1;
}

EXPORT("finish-restore")
uint32_t finish_restore(void)
{
    if (*snapshot_phase() != RESTORING || restore_offset != KW_SNAPSHOT_MEMORY ||
        block_count() != restore_disks || !devices_idle() || !snapshot_prepare_resume())
        return 0;
    *snapshot_phase() = IDLE;
    return 1;
}
