// SPDX-License-Identifier: MIT
// Copyright (C) 2026 Luiz Ribeiro
// node component/check-workspace.mjs HOST COMPONENT BUNDLE DISTRO [GUEST_TCC]
import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { mkdtemp, readFile, rm } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { createImageFromKwsparse } from "../js/node/disk.ts";

const [host, component, bundle, distro, compiler] = process.argv.slice(2);
if (!distro) throw new Error("expected HOST COMPONENT BUNDLE DISTRO [GUEST_TCC]");
const module = await WebAssembly.compile(await readFile(bundle));
const [template] = WebAssembly.Module.customSections(module, "unkernel.datadisk");
if (!template) throw new Error("bundle has no data disk template");
const dir = await mkdtemp(join(tmpdir(), "unkernel-workspace-"));
try {
  const data = join(dir, "data.ext4");
  await createImageFromKwsparse(data, new Uint8Array(template));
  const args = ["--disk-ro", distro, "--disk-rw", data, "run", component];
  // Each invocation starts a fresh process and store, opening the disk again.
  const run = (script, input) => execFileSync(host, [...args, "--", "/bin/sh", "-eu", "-c", script],
    { input, encoding: "utf8", timeout: 240_000 });
  run(`grep -qx upper=data /run/kw-base
mkdir -p $HOME/project
printf 'BEGIN { print 6 * 7 }\\n' > $HOME/project/test.awk`);
  assert.equal(run("awk -f $HOME/project/test.awk"), "42\n");
  if (compiler) {
    // A freestanding compiler and _start avoid any dependency on a guest SDK.
    run(`cd $HOME/project
cat > tcc
chmod 700 tcc
cat > main.c <<'SRC'
void _start(void) { __asm__ volatile("mov x0, #42\\nmov x8, #93\\n.long 0xd4000001"); }
SRC
./tcc -nostdlib -static -o app main.c`, await readFile(compiler));
    assert.equal(run("cd $HOME/project; rc=0; ./app || rc=$?; echo \"$rc\""), "42\n");
  }
  console.log("PASS: writable distro overlay survives a fresh host process");
} finally {
  await rm(dir, { recursive: true, force: true });
}
