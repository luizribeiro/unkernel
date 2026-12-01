#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-2.0-or-later
# Copyright (C) 2026 Luiz Ribeiro
set -euo pipefail
adapter_source=$(cd "$(dirname "$0")" && pwd)
adapter_output=${1:-$adapter_source/adapter.wasm}
: "${CLANG:=clang}"
: "${WASM_LD:=wasm-ld}"
: "${ADAPTER_BASE:=469762048}"
: "${MEMORY_BYTES:=536870912}"
ld_help="$("$WASM_LD" --help)"
ld_stack=()
if [[ "$ld_help" == *--no-stack-first* ]]; then
  ld_stack=(--no-stack-first)
fi
"$CLANG" --target=wasm32-unknown-unknown -O2 -nostdlib -fno-builtin \
  -Wall -Wextra -Werror -c "$adapter_source/adapter.c" -o "$adapter_output.o"
"$WASM_LD" --no-entry --export-dynamic --import-memory=env,memory "${ld_stack[@]}" \
  --export=__global_base --export=__data_end --export=__stack_pointer \
  --export=__stack_low --export=__stack_high \
  --global-base="$ADAPTER_BASE" --initial-memory="$MEMORY_BYTES" \
  --max-memory="$MEMORY_BYTES" -z stack-size=65536 \
  "$adapter_output.o" -o "$adapter_output"
