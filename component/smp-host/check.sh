#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-2.0-or-later
# Copyright (C) 2026 Luiz Ribeiro
# Boot the upstream SMP kernel on two native host threads and run kwtest.
set -euo pipefail
if (( $# > 3 )) || [[ ${1:-} == --help ]]; then
  echo "usage: $0 [UPSTREAM_BUNDLE [KWTEST_INITRAMFS [SS_HOST]]]"
  exit "$(( $# > 3 ))"
fi
root=$(cd "$(dirname "$0")/../.." && pwd)
bundle=${1:-$root/vendor/build/bundle/unkernel.wasm}
initrd=${2:-$root/vendor/build/initramfs/base-test.cpio}
work=${KW_SMP_HOST_CHECK_DIR:-$root/vendor/build/smp-host-check}
mkdir -p "$work"

"${NODE:-node}" --input-type=module - "$root" "$bundle" "$work/kernel-smp.wasm" <<'JS'
import { readFileSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { pathToFileURL } from "node:url";

const [root, bundle, output] = process.argv.slice(2);
const { smpKernelFromBundle } = await import(pathToFileURL(join(root, "js/core/kpatch.ts")));
const { kernelInfo, sections } = await import(pathToFileURL(join(root, "kernel/tools/bundle.mjs")));
const patched = await smpKernelFromBundle(readFileSync(bundle));
if (!patched) throw new Error(`bundle has no SMP kernel patch: ${bundle}`);
const kernel = Buffer.concat([
  patched.subarray(0, 8),
  ...sections(patched)
    .filter(({ name }) => !name?.startsWith("unkernel."))
    .map(({ start, end }) => patched.subarray(start, end)),
]);
const { smp, cpuStart } = kernelInfo(kernel);
if (!smp || !cpuStart) throw new Error("patched kernel does not support SMP");
writeFileSync(output, kernel);
JS

if [[ $# -eq 3 ]]; then
  host=("$3")
else
  host=(cargo run --release --locked --manifest-path "$root/component/smp-host/Cargo.toml" --)
fi
log="$work/kwtest.log"
"${host[@]}" --kernel "$work/kernel-smp.wasm" --initrd "$initrd" --cpus 2 \
  --cmdline 'console=hvc0 rdinit=/usr/bin/kwtest' 2>&1 | tee "$log"

for pattern in \
  '^ok   lse smp: [0-9]+ threads on 2 CPUs \(0x3\):' \
  '^ok   excl smp: [0-9]+ threads on 2 CPUs \(0x3\):' \
  '^ok   move: spread: .* ran on CPUs 0x3,' \
  '^ok   move: [1-9][0-9]* self-moves round 2 CPUs: 0 missed' \
  '^kwtest: 0 failure\(s\)' \
  'reboot: Power down'; do
  if ! grep -Eq "$pattern" "$log"; then
    echo "missing kwtest result ($pattern) in $log" >&2
    exit 1
  fi
done
