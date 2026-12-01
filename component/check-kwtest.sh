#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-2.0-or-later
# Copyright (C) 2026 Luiz Ribeiro
# Run the upstream kernel checks as PID 1 using a local test initramfs.
set -euo pipefail
root=$(cd "$(dirname "$0")/.." && pwd)
work=${KW_COMPONENT_CHECK_DIR:-$root/vendor/build/component-kwtest}
kernel=${1:-$root/vendor/build/kernel/vmlinux32.wasm}
initramfs=${2:-$root/vendor/build/initramfs/base-test.cpio}
mkdir -p "$work"
node "$root/kernel/tools/bundle.mjs" "$kernel" "$initramfs" -o "$work/test-bundle.wasm" \
  --cmdline 'console=hvc0 rdinit=/usr/bin/kwtest'
KW_COMPONENT_BUILD="$work" "$root/component/build.sh" "$work/test-bundle.wasm"
cargo run --release --locked --manifest-path "$root/component/host/Cargo.toml" -- \
  --shm boot "$work/unkernel.component.wasm" | tee "$work/kwtest.log"
grep -Fq 'kwtest: 0 failure(s)' "$work/kwtest.log"
