// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (C) 2026 Luiz Ribeiro
// Version 2 of arch/wasm/include/asm/kwprof.h, also consumed by js/core/profile.ts.
IMPORT("boot", "profile_ptr") uint32_t profile_ptr(void);
struct profile_header {
    uint32_t version, flags;
    uint64_t period;
    uint32_t cpus, slots, record_size, stride, rings, irq, files, max_files, path_size, nr_files;
};
struct kernel_sample {
    uint64_t pc, block, instructions;
    uint32_t thread, process;
    uint16_t cpu;
    uint8_t kind, tier;
    uint32_t file;
    char comm[16];
    uint64_t offset;
};
struct sample_ring {
    uint32_t head, dropped, pad0[6], tail, pad1[7];
    struct kernel_sample samples[];
};
struct profile_sample {
    uint64_t pc, instructions;
    uint32_t thread, process;
    struct byte_list comm, file;
    uint64_t offset;
};

static struct sample_ring *profile_ring(struct profile_header *h)
{
    if (!h || h->version != 2 || !h->cpus || !h->slots || h->record_size != sizeof(struct kernel_sample))
        return NULL;
    uint64_t base = (uintptr_t)h + (uint64_t)h->rings;
    uint64_t end = base + sizeof(struct sample_ring) + (uint64_t)h->slots * h->record_size;
    return end <= KW_LINUX_MEMORY ? (struct sample_ring *)(uintptr_t)base : NULL;
}
EXPORT("profile-set-period")
uint32_t profile_set_period(uint64_t instructions)
{
    if (snapshot_locked()) return 0;
    struct profile_header *h = (void *)(uintptr_t)profile_ptr();
    struct sample_ring *r = profile_ring(h);
    if (!r) return 0;
    if (instructions && !h->flags) r->tail = r->head;
    h->period = instructions;
    h->flags = instructions ? 2 : 0;
    return 1;
}
static struct byte_list profile_name(const void *data, uint32_t bound)
{
    const uint8_t *p = data;
    uint32_t n = 0;
    while (n < bound && p[n]) n++;
    return (struct byte_list){data, n};
}
EXPORT("profile-drain")
const void *profile_drain(void)
{
    static struct profile_sample batch[128];
    static struct { const struct profile_sample *samples; uint32_t len; } result;
    static const struct byte_list empty;
    if (snapshot_locked()) return &empty;
    struct profile_header *h = (void *)(uintptr_t)profile_ptr();
    struct sample_ring *r = profile_ring(h);
    if (!r) return &empty;
    uint32_t n = 0;
    while (r->tail != r->head && n < sizeof(batch) / sizeof(batch[0])) {
        struct kernel_sample *s = &r->samples[r->tail++ % h->slots];
        struct byte_list file = {0};
        if (s->file && s->file <= h->nr_files && s->file <= h->max_files && h->files &&
            h->path_size && (uint64_t)h->files + (uint64_t)s->file * h->path_size <= KW_LINUX_MEMORY) {
            const void *name = (const void *)(uintptr_t)(h->files + (s->file - 1) * h->path_size);
            file = profile_name(name, h->path_size);
        }
        batch[n++] = (struct profile_sample){s->pc, s->instructions, s->thread, s->process,
                                              profile_name(s->comm, sizeof(s->comm)), file, s->offset};
    }
    result.samples = batch;
    result.len = n;
    return &result;
}
EXPORT("profile-dropped")
uint32_t profile_dropped(void)
{
    struct sample_ring *r = snapshot_locked() ? NULL : profile_ring((void *)(uintptr_t)profile_ptr());
    return r ? r->dropped : 0;
}
