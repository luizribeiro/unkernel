// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (C) 2026 Luiz Ribeiro
#include <stddef.h>
#include <stdint.h>
#include "snapshot.h"

#define IMPORT(module, name) __attribute__((import_module(module), import_name(name)))
#define EXPORT(name) __attribute__((export_name(name)))

IMPORT("kernel-call", "_start") void kernel_start(void);
IMPORT("kernel-call", "kw_resume") void kernel_resume(void);
IMPORT("kernel-call", "ret_from_fork") void kernel_fork(uint64_t prev, uint64_t next);
IMPORT("kernel-call", "asyncify_start_unwind") void start_unwind(uint32_t *data);
IMPORT("kernel-call", "asyncify_stop_unwind") void stop_unwind(void);
IMPORT("kernel-call", "asyncify_start_rewind") void start_rewind(uint32_t *data);
IMPORT("kernel-call", "asyncify_stop_rewind") void stop_rewind(void);

IMPORT("boot", "init_task_ptr") uint32_t init_task_ptr(void);
IMPORT("boot", "initrd_ptr") uint32_t initrd_ptr(void);
IMPORT("boot", "initrd_len") uint32_t initrd_len(void);
IMPORT("boot", "cmdline_ptr") uint32_t cmdline_ptr(void);
IMPORT("boot", "cmdline_len") uint32_t cmdline_len(void);
IMPORT("boot", "irq_ptr") uint32_t irq_ptr(void);

IMPORT("adapter", "adapter_configure") void configure(uint32_t rd, uint32_t rdlen,
                                                       uint32_t cmd, uint32_t cmdlen,
                                                       uint32_t irq);
IMPORT("adapter", "adapter_push_input") uint32_t push_input(const void *data, uint32_t len);
IMPORT("adapter", "adapter_read_output") uint32_t read_output(void *data, uint32_t len);
IMPORT("adapter", "adapter_input_queued") uint32_t input_queued(void);
IMPORT("adapter", "adapter_shm_pending") uint32_t shm_pending(void);
IMPORT("adapter", "adapter_net_pending") uint32_t net_pending(void);
IMPORT("adapter", "adapter_block_pending") uint32_t block_pending(void);
IMPORT("adapter", "adapter_exit") void adapter_exit(uint32_t code);
IMPORT("adapter", "adapter_vsock_pending") uint32_t vsock_pending(void);
IMPORT("adapter", "fd_write") uint32_t write_console(uint32_t fd, uint32_t iovs,
                                                     uint32_t count, uint32_t *written);
IMPORT("adapter", "poll_prepare") int32_t poll_prepare(uint32_t subs, uint32_t events,
                                                      uint32_t count, uint32_t *ready,
                                                      uint64_t *deadline);
IMPORT("adapter", "poll_finish") uint32_t poll_finish(uint32_t subs, uint32_t events,
                                                      uint32_t count, uint32_t *ready);
IMPORT("host", "monotonic_now") uint64_t monotonic_now(void);

enum stop { NO_STOP, SWITCH, YIELD, POLL, WRITE, SNAPSHOT, EXIT };
enum step_tag { PROGRESS, WAIT_INPUT, TIMER, EXITED };
enum vm_state { NEW, RUNNING, STOPPED };
enum root { FORK, BOOT, RESTORE };
enum capture_state { CAPTURE_IDLE, CAPTURE_PENDING, CAPTURE_READY, CAPTURE_FAILED };
enum { SNAPSHOT_IRQ = 1u << 8 };

// Linux's shadow stacks stay on its own heap. Asyncify uses these separate
// buffers to save Wasm call frames. The first two words are its cursor and end.
// The boot command caps Linux at 448 threads, leaving slots for the idle
// task and switch/exit bookkeeping. A guest can still raise its sysctl.
#define TASK_LIMIT 512
#define FRAME_BYTES (64 * 1024)
#define SWITCH_BUDGET 256
#define EXIT_TASK_LIMIT 255
static _Alignas(8) uint8_t frames[TASK_LIMIT][FRAME_BYTES];

struct task {
    uint64_t id, parent, resumed_by;
    enum stop saved_at;
    uint32_t data[2];
    uint32_t frame_start;
    enum root root;
};

static struct task tasks[TASK_LIMIT];
static struct task *active;
static enum vm_state state;
static enum stop stopping;
static uint64_t next_id;
static uint8_t next_is_new, prev_dead, rewinding;
static enum step_tag wait_kind;
static uint64_t wait_deadline;
static uint32_t exit_code;
static enum capture_state capture;
static int32_t snapshot_reply;

static struct task *find_task(uint64_t id)
{
    for (uint32_t slot = 0; slot < TASK_LIMIT; slot++)
        if (tasks[slot].id == id)
            return &tasks[slot];
    return NULL;
}

static struct task *new_task(uint64_t id, uint64_t parent, enum root root)
{
    if (!id)
        __builtin_trap();
    struct task *task = find_task(0);
    if (!task)
        return NULL;
    task->id = id;
    task->parent = parent;
    task->root = root;
    task->saved_at = NO_STOP;
    uint8_t *frame = frames[task - tasks];
    task->frame_start = (uint32_t)(uintptr_t)frame;
    task->data[1] = task->frame_start + FRAME_BYTES;
    return task;
}

static void terminate(uint32_t code)
{
    active = NULL;
    state = STOPPED;
    exit_code = code;
}

static void suspend(enum stop reason)
{
    active->saved_at = reason;
    active->data[0] = active->frame_start;
    stopping = reason;
    start_unwind(active->data);
}

static void finish_rewind(enum stop reason)
{
    if (active->saved_at != reason || active->data[0] != active->frame_start)
        __builtin_trap();
    stop_rewind();
    rewinding = 0;
    active->saved_at = NO_STOP;
}

EXPORT("wasm_switch_to")
uint64_t wasm_switch_to(uint64_t prev, uint64_t next, uint32_t is_new, uint32_t dead)
{
    if (active->id != prev)
        __builtin_trap();
    if (rewinding) {
        finish_rewind(SWITCH);
        return active->resumed_by;
    }
    next_id = next;
    next_is_new = is_new != 0;
    prev_dead = dead != 0;
    suspend(SWITCH);
    return 0;
}

EXPORT("poll_oneoff")
uint32_t poll_oneoff(uint32_t subs, uint32_t events, uint32_t count, uint32_t *ready)
{
    if (rewinding) {
        finish_rewind(POLL);
        return poll_finish(subs, events, count, ready);
    }

    int32_t result = poll_prepare(subs, events, count, ready, &wait_deadline);
    if (result >= 0)
        return (uint32_t)result;
    wait_kind = result == -1 ? WAIT_INPUT : TIMER;
    suspend(POLL);
    return 0;
}

EXPORT("sched_yield")
uint32_t sched_yield(void)
{
    if (rewinding)
        finish_rewind(YIELD);
    else
        suspend(YIELD);
    return 0;
}

EXPORT("fd_write")
uint32_t fd_write(uint32_t fd, uint32_t iovs, uint32_t count, uint32_t *written)
{
    if (rewinding)
        finish_rewind(WRITE);
    uint32_t result = write_console(fd, iovs, count, written);
    if (result == 6)  // Preview 1 EAGAIN: the console queue must be drained.
        suspend(WRITE);
    return result;
}

EXPORT("proc_exit")
void proc_exit(uint32_t code)
{
    adapter_exit(code);
    exit_code = code;
    suspend(EXIT);
}

EXPORT("wasm_snapshot_point")
int32_t wasm_snapshot_point(int32_t result, uint64_t blocker, uint64_t free_map, uint64_t free_bits)
{
    (void)blocker;
    (void)free_map;
    (void)free_bits;
    if (rewinding) {
        finish_rewind(SNAPSHOT);
        return snapshot_reply;
    }
    if (capture != CAPTURE_PENDING)
        return -16; // EBUSY: no caller requested a snapshot.
    if (result) {
        capture = CAPTURE_FAILED;
        return 0;
    }
    capture = CAPTURE_READY;
    suspend(SNAPSHOT);
    return 0;
}

static void run_task(void)
{
    stopping = NO_STOP;
    if (active->saved_at != NO_STOP) {
        rewinding = 1;
        start_rewind(active->data);
    }

    // Re-enter the same root; Asyncify skips the initial side effects on rewind.
    if (active->root == BOOT)
        kernel_start();
    else if (active->root == RESTORE)
        kernel_resume();
    else
        kernel_fork(active->parent, active->id);

    if (stopping == NO_STOP || rewinding)
        __builtin_trap();
    stop_unwind();
}

static void switch_task(void)
{
    if (!next_id)
        __builtin_trap();
    uint64_t prev = active->id;
    if (prev_dead)
        active->id = 0;

    struct task *next = find_task(next_id);
    if (next_is_new) {
        if (next)
            next->id = 0;
        next = new_task(next_id, prev, FORK);
        if (!next) {
            terminate(EXIT_TASK_LIMIT);
            return;
        }
    } else if (!next || next->saved_at != SWITCH) {
        __builtin_trap();
    }
    next->resumed_by = prev;
    active = next;
}

// Canonical ABI result areas for the VM interface. All pointers are wasm32.
struct byte_list {
    const void *data;
    uint32_t len;
};
struct boot_status {
    uint8_t tag;
    struct byte_list error;
};
static struct boot_status boot_result;
struct step_status {
    uint8_t tag;
    union {
        uint64_t deadline;
        uint32_t exit_code;
    } payload;
};
static struct step_status step_result;
static struct byte_list output_result;
static uint8_t output_scratch[64 * 1024];

EXPORT("cabi_realloc")
void *cabi_realloc(void *old, uint32_t old_size, uint32_t align, uint32_t size)
{
    // The VM interface has one list<u8> input per call and no nested inputs.
    if (old || old_size || !align || align > 16 || size > KW_VM_INPUT_BYTES)
        __builtin_trap();
    return (void *)(uintptr_t)(size ? KW_VM_INPUT_BASE : align);
}

EXPORT("snapshot-state")
uint32_t snapshot_state(void)
{
    return state;
}

EXPORT("snapshot-arm")
uint32_t snapshot_arm(void)
{
    if (state != RUNNING || capture != CAPTURE_IDLE || !active)
        return 0;
    volatile uint32_t *irqs = (volatile uint32_t *)(uintptr_t)irq_ptr();
    *irqs |= SNAPSHOT_IRQ;
    capture = CAPTURE_PENDING;
    return 1;
}

EXPORT("snapshot-capture-state")
uint32_t snapshot_capture_state(void)
{
    return capture;
}

EXPORT("snapshot-release")
void snapshot_release(uint32_t success)
{
    if (capture == CAPTURE_PENDING) {
        volatile uint32_t *irqs = (volatile uint32_t *)(uintptr_t)irq_ptr();
        *irqs &= ~SNAPSHOT_IRQ;
    }
    snapshot_reply = success ? 0 : -16;
    capture = CAPTURE_IDLE;
}

EXPORT("snapshot-prepare-resume")
uint32_t snapshot_prepare_resume(void)
{
    if (state != RUNNING || capture != CAPTURE_READY || stopping != SNAPSHOT)
        return 0;
    // All Linux tasks were parked at the snapshot hook. Restore follows
    // kw_resume rather than rewinding the old idle task or saved call frames.
    for (uint32_t slot = 0; slot < TASK_LIMIT; slot++)
        tasks[slot].id = 0;
    active = new_task(init_task_ptr(), 0, RESTORE);
    capture = CAPTURE_IDLE;
    stopping = NO_STOP;
    rewinding = 0;
    volatile uint32_t *irqs = (volatile uint32_t *)(uintptr_t)irq_ptr();
    *irqs = input_queued() ? 1u << 1 : 0;
    return active != NULL;
}

EXPORT("boot")
const void *vm_boot(void)
{
    if (snapshot_locked()) {
        static const char error[] = "snapshot transfer in progress";
        static const struct boot_status locked = {1, {error, sizeof(error) - 1}};
        return &locked;
    }
    if (state != NEW) {
        static const char error[] = "boot requires a fresh VM instance";
        boot_result.tag = 1;
        boot_result.error = (struct byte_list){error, sizeof(error) - 1};
    } else {
        configure(initrd_ptr(), initrd_len(), cmdline_ptr(), cmdline_len(), irq_ptr());
        active = new_task(init_task_ptr(), 0, BOOT);
        if (!active)
            __builtin_trap();
        state = RUNNING;
        boot_result.tag = 0;
    }
    return &boot_result;
}

EXPORT("push-input")
uint32_t vm_push_input(const void *data, uint32_t len)
{
    return state == RUNNING && !snapshot_locked() ? push_input(data, len) : 0;
}

EXPORT("read-output")
const void *vm_read_output(uint32_t max)
{
    if (snapshot_locked()) {
        static const struct byte_list empty;
        return &empty;
    }
    if (max > sizeof(output_scratch))
        max = sizeof(output_scratch);
    output_result.data = output_scratch;
    output_result.len = read_output(output_scratch, max);
    return &output_result;
}

EXPORT("step")
const void *vm_step(void)
{
    if (snapshot_locked() || capture == CAPTURE_READY) {
        static const struct step_status locked = {.tag = WAIT_INPUT};
        return &locked;
    }
    if (state == RUNNING && capture != CAPTURE_PENDING && stopping == POLL && !input_queued() && !vsock_pending() && !block_pending() && !net_pending() && !shm_pending() &&
        (wait_kind == WAIT_INPUT || monotonic_now() < wait_deadline)) {
        step_result.tag = wait_kind;
        step_result.payload.deadline = wait_deadline;
        return &step_result;
    }

    uint32_t switches = 0;
    while (state == RUNNING && switches < SWITCH_BUDGET) {
        run_task();
        switch (stopping) {
        case SWITCH:
            switch_task();
            switches++;
            continue;
        case YIELD:
        case WRITE:
        case SNAPSHOT:
            break;
        case POLL:
            step_result.tag = wait_kind;
            step_result.payload.deadline = wait_deadline;
            return &step_result;
        case EXIT:
            terminate(exit_code);
            break;
        default:
            __builtin_trap();
        }
        break;
    }

    step_result.tag = state == RUNNING ? PROGRESS : EXITED;
    step_result.payload.exit_code = state == NEW ? 1 : exit_code;
    return &step_result;
}

EXPORT("shutdown")
void vm_shutdown(void)
{
    if (state != STOPPED && !snapshot_locked())
        terminate(0);
}

#include "profile.c"
