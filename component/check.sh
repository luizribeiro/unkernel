#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-2.0-or-later
# Copyright (C) 2026 Luiz Ribeiro
# Build the component from a normal upstream UP bundle and run a real guest.
set -euo pipefail
root=$(cd "$(dirname "$0")/.." && pwd)
bundle=${1:-$root/vendor/build/bundle/unkernel.wasm}
work=${KW_COMPONENT_BUILD:-$root/vendor/build/component}
artifact="$work/unkernel.component.wasm"
"$root/component/build.sh" "$bundle" "$artifact"
node "$root/component/adapter/check.mjs" "$work/adapter.wasm" "$bundle"
node "$root/component/adapter/check-vsock.mjs" "$work/adapter.wasm"
cargo test --locked --manifest-path "$root/component/host/Cargo.toml"
cargo run --release --locked --manifest-path "$root/component/host/Cargo.toml" -- verify-processes "$artifact"
