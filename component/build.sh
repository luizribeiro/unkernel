#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-2.0-or-later
# Copyright (C) 2026 Luiz Ribeiro
set -euo pipefail

root="$(cd "$(dirname "$0")/.." && pwd)"
bundle="${1:-$root/vendor/build/bundle/unkernel.wasm}"
out="${KW_COMPONENT_BUILD:-$root/vendor/build/component}"
output="${2:-$out/unkernel.component.wasm}"
if (( $# > 2 )) || [[ "$bundle" == --help ]]; then
    echo "Usage: $0 [UP-KERNEL-BUNDLE [COMPONENT-OUTPUT]]"
    exit $(( $# > 2 ))
fi
if [[ ! -f "$bundle" ]]; then
    echo "Missing UP kernel bundle: $bundle" >&2
    exit 1
fi

: "${WASM_TOOLS:=wasm-tools}"
: "${CARGO:=cargo}"
: "${CLANG:=${WASI_SDK_PATH:+$WASI_SDK_PATH/bin/}clang}"
: "${WASM_LD:=${WASI_SDK_PATH:+$WASI_SDK_PATH/bin/}wasm-ld}"
if [[ -z "${WASM_OPT:-}" ]]; then
    for candidate in "$root/vendor/toolchain/binaryen/bin/wasm-opt" \
        "$root/vendor/toolchain/binaryen-version_133/bin/wasm-opt"; do
        if [[ -x "$candidate" ]]; then
            WASM_OPT="$candidate"
            break
        fi
    done
    : "${WASM_OPT:=wasm-opt}"
fi
for tool in "$WASM_TOOLS" "$WASM_OPT" "$CLANG" "$WASM_LD" "$CARGO"; do
    if ! command -v "$tool" >/dev/null; then
        echo "Missing component build tool: $tool" >&2
        exit 1
    fi
done

mkdir -p "$out" "$(dirname "$output")"
out="$(cd "$out" && pwd)"

# Memory is shared by the core modules in one instance. Linux can allocate
# below 384 MiB. The runtime, adapter and bundled files occupy disjoint ranges.
page_bytes=65536
memory_pages=$((512 * 1024 * 1024 / page_bytes))
linux_pages=$((384 * 1024 * 1024 / page_bytes))
memory_bytes=$((memory_pages * page_bytes))
runtime_base=$((linux_pages * page_bytes))
adapter_base=$((448 * 1024 * 1024))
asset_base=$((464 * 1024 * 1024))
# Keep the two scratch MiB defined in kernel/snapshot.h out of the boot data.
asset_end=$((510 * 1024 * 1024))
snapshot_base=$((511 * 1024 * 1024))
snapshot_data_base=$((snapshot_base + 64))

# New LLVM releases default to placing the C stack below the global base.
# Older ones already put it after data. Check the actual layout either way.
ld_help="$("$WASM_LD" --help)"
ld_stack=()
if [[ "$ld_help" == *--no-stack-first* ]]; then
    ld_stack=(--no-stack-first)
fi
ld_bounds=(--export=__global_base --export=__data_end --export=__stack_pointer
    --export=__stack_low --export=__stack_high)

"$CARGO" build --locked --manifest-path "$root/component/kernel/tool/Cargo.toml" \
    --target-dir "$out/tool-target"
build_tool="$out/tool-target/debug/unkernel-component-build"
"$build_tool" prepare "$bundle" "$out" "$linux_pages" "$memory_pages" "$asset_base" "$asset_end"
"$WASM_OPT" "$out/kernel-lowered.wasm" --all-features --disable-compact-imports -g --asyncify \
    --pass-arg=asyncify-imports@unkernel.wasm_switch_to,unkernel.wasm_snapshot_point,wasi_snapshot_preview1.poll_oneoff,wasi_snapshot_preview1.sched_yield,wasi_snapshot_preview1.proc_exit,wasi_snapshot_preview1.fd_write \
    -o "$out/kernel.wasm"

cat > "$out/memory.wat" <<EOF
(module
  (memory (export "memory") $memory_pages $memory_pages)
  (table (export "kernel_table") 7 7 funcref)
)
EOF
"$WASM_TOOLS" parse "$out/memory.wat" -o "$out/memory.wasm"
for module in kernel-call kernel-bind; do
    "$WASM_TOOLS" parse "$root/component/kernel/$module.wat" -o "$out/$module.wasm"
done

"$CLANG" --target=wasm32-unknown-unknown -O2 -ffreestanding -fno-builtin \
    -Wall -Wextra -Werror -c "$root/component/kernel/runtime.c" -o "$out/runtime.o"
"$WASM_LD" --no-entry --import-memory=env,memory "${ld_stack[@]}" "${ld_bounds[@]}" \
    --global-base="$runtime_base" \
    --initial-memory="$adapter_base" --max-memory="$memory_bytes" \
    -z stack-size=65536 "$out/runtime.o" -o "$out/runtime.wasm"

"$CLANG" --target=wasm32-unknown-unknown -O2 -ffreestanding -fno-builtin -mbulk-memory \
    -fno-delete-null-pointer-checks -Wall -Wextra -Werror \
    -c "$root/component/kernel/snapshot.c" -o "$out/snapshot.o"
# The lock occupies the first word of the snapshot range.
"$WASM_LD" --no-entry --import-memory=env,memory "${ld_stack[@]}" "${ld_bounds[@]}" \
    --global-base="$snapshot_data_base" \
    --initial-memory="$memory_bytes" --max-memory="$memory_bytes" \
    -z stack-size=65536 "$out/snapshot.o" -o "$out/snapshot.wasm"

CLANG="$CLANG" WASM_LD="$WASM_LD" ADAPTER_BASE="$adapter_base" MEMORY_BYTES="$memory_bytes" \
    "$root/component/adapter/build.sh" "$out/adapter.wasm"
"$build_tool" check-layout "$out/runtime.wasm" "$runtime_base" "$adapter_base"
"$build_tool" check-layout "$out/adapter.wasm" "$adapter_base" "$asset_base"
"$build_tool" check-layout "$out/snapshot.wasm" "$snapshot_data_base" "$memory_bytes"
staging="$(mktemp "$(dirname "$output")/.unkernel.XXXXXX")"
trap 'rm -f "$staging"' EXIT
WASM_TOOLS="$WASM_TOOLS" "$build_tool" pack "$root/component/package.wat.in" "$out" "$staging"
"$WASM_TOOLS" validate "$staging"
"$WASM_TOOLS" component targets "$root/component/wit" "$staging"
mv "$staging" "$output"
echo "$output"
