// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (C) 2026 Luiz Ribeiro
#ifndef KW_COMPONENT_SNAPSHOT_H
#define KW_COMPONENT_SNAPSHOT_H

#include <stdint.h>

// The last two MiB are outside the snapshot and always above the boot assets.
#define KW_VM_INPUT_BASE (510u * 1024u * 1024u)
#define KW_VM_INPUT_BYTES (1024u * 1024u)
#define KW_SNAPSHOT_BASE (511u * 1024u * 1024u)
#define KW_SNAPSHOT_CHUNK 65536u
#define KW_SNAPSHOT_MEMORY (464u * 1024u * 1024u)
#define KW_LINUX_MEMORY (384u * 1024u * 1024u)

static inline volatile uint32_t *snapshot_phase(void)
{
    return (volatile uint32_t *)(uintptr_t)KW_SNAPSHOT_BASE;
}

static inline int snapshot_locked(void)
{
    return *snapshot_phase() != 0;
}

#endif
