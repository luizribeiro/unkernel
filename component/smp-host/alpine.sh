#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-2.0-or-later
# Copyright (C) 2026 Luiz Ribeiro
set -euo pipefail
cd "$(dirname "$0")/../.."
build=vendor/build
host=$build/smp-host-target/release/ss-host
disk=$build/distro/alpine.erofs
bundle=$build/bundle/unkernel.wasm
smp=$build/smp-host-target/alpine-smp.wasm
[[ -r $disk && -r $bundle ]] || { echo "Alpine needs $disk and $bundle" >&2; exit 1; }
if [[ ! -x $host ]]; then
  cargo build --locked --release --manifest-path component/smp-host/Cargo.toml --target-dir "$build/smp-host-target"
fi
if [[ ! -s $smp || $bundle -nt $smp ]]; then
  tmp=$(mktemp "$smp.XXXXXX")
  trap 'rm -f "$tmp"' EXIT
  "${NODE:-node}" --input-type=module - "$bundle" "$tmp" <<'JS'
import { readFileSync, writeFileSync } from 'node:fs';
import { smpKernelFromBundle } from './js/core/kpatch.ts';
const kernel = await smpKernelFromBundle(readFileSync(process.argv[2]));
if (!kernel) throw new Error("kernel bundle has no SMP delta");
writeFileSync(process.argv[3], kernel);
JS
  mv "$tmp" "$smp"
  trap - EXIT
fi
if [[ -t 0 ]]; then
  tty_state=$(/bin/stty -g)
  trap '/bin/stty "$tty_state"' EXIT
  /bin/stty raw -echo
fi
"$host" --kernel "$smp" --cpus 2 --disk-ro "$disk" --cmdline 'console=hvc0'
