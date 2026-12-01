// SPDX-License-Identifier: MIT
// Copyright (C) 2026 Luiz Ribeiro
import assert from 'node:assert/strict';
import {readFileSync} from 'node:fs';

const memory = new WebAssembly.Memory({initial : 8192, maximum : 8192});
const bytes = new Uint8Array(memory.buffer), view = new DataView(memory.buffer);
let now = 100n;
const {instance : {exports : a}} = await WebAssembly.instantiate(
    readFileSync(process.argv[2] ?? new URL('./adapter.wasm', import.meta.url)),
    {
      env : {memory},
      host : {
        monotonic_now : () => now,
        wall_now : p => {
          view.setBigUint64(p, 1700000000n, true);
          view.setUint32(p + 8, 123, true);
        },
        random_u64 : () => 0x123456789abcdef0n,
      },
    });
const set32 = (p, x) => view.setUint32(p, x, true);
const set64 = (p, x) => view.setBigUint64(p, x, true);
const get32 = p => view.getUint32(p, true);
const get64 = p => view.getBigUint64(p, true);
bytes.set(new TextEncoder().encode('initrd bytes'), 10000);
bytes.set(new TextEncoder().encode('console=hvc0'), 11000);
a.adapter_configure(10000, 12, 11000, 12, 12000);
assert.equal(a.args_sizes_get(200, 204), 0);
assert.equal(get32(200), 2);
assert.equal(get32(204), 21);
assert.equal(a.args_get(300, 400), 0);
assert.equal(new TextDecoder().decode(bytes.subarray(400, 408)), 'vmlinux\0');
assert.equal(a.clock_time_get(0, 0n, 220), 0);
assert.equal(get64(220), 1700000000000000123n);
assert.equal(a.random_get(250, 9), 0);
assert.deepEqual(Array.from(bytes.subarray(250, 259)),
                 [ 240, 222, 188, 154, 120, 86, 52, 18, 240 ]);
bytes.set(new TextEncoder().encode('initrd'), 500);
assert.equal(a.path_open(3, 0, 500, 6, 0, 0n, 0n, 0, 208), 0);
const fd = get32(208);
set32(600, 700);
set32(604, 20);
assert.equal(a.fd_read(fd, 600, 1, 212), 0);
assert.equal(get32(212), 12);
assert.equal(new TextDecoder().decode(bytes.subarray(700, 712)),
             'initrd bytes');
assert.equal(a.fd_read(fd, 600, 1, 212), 0);
assert.equal(get32(212), 0);
assert.equal(a.fd_close(fd), 0);
assert.equal(a.fd_read(fd, 600, 1, 212), 8);
assert.equal(a.fd_read(0, 600, 1, 212), 6);
bytes.set([ 65, 66, 67 ], 800);
assert.equal(a.adapter_push_input(800, 3), 3);
assert.equal(get32(12000), 2);
assert.equal(a.adapter_input_queued(), 3);
assert.equal(a.fd_read(0, 600, 1, 212), 0);
assert.equal(get32(212), 3);
assert.deepEqual(Array.from(bytes.subarray(700, 703)), [ 65, 66, 67 ]);
set32(604, 3);
assert.equal(a.fd_write(1, 600, 1, 212), 0);
assert.equal(a.adapter_read_output(900, 100), 3);
assert.deepEqual(Array.from(bytes.subarray(900, 903)), [ 65, 66, 67 ]);
// Input-only polling yields; adding bytes completes the original poll.
set64(1000, 77n);
bytes[1008] = 1;
set32(1016, 0);
assert.equal(a.poll_prepare(1000, 2000, 1, 3000, 3016), -1);
assert.equal(get32(3000), 0);
a.adapter_push_input(800, 3);
assert.equal(a.poll_finish(1000, 2000, 1, 3000), 0);
assert.equal(get32(3000), 1);
assert.equal(get64(2000), 77n);
assert.equal(get64(2016), 3n);
// Relative timer deadline must stay fixed across a suspension.
bytes[1008] = 0;
set32(1016, 1);
set64(1024, 50n);
bytes[1040] = 0;
assert.equal(a.poll_prepare(1000, 2000, 1, 3000, 3016), -2);
assert.equal(get64(3016), 150n);
now = 149n;
assert.equal(a.poll_finish(1000, 2000, 1, 3000), 0);
assert.equal(get32(3000), 0);
now = 150n;
assert.equal(a.poll_finish(1000, 2000, 1, 3000), 0);
assert.equal(get32(3000), 1);
// Zero-timeout checks must complete synchronously.
set64(1024, 0n);
assert.equal(a.poll_prepare(1000, 2000, 1, 3000, 3016), 0);
// kwblk probes the image before accepting requests. A pending read scatters
// into both segments only after a complete, successful response.
assert.equal(a.block_attach(513n, 0), 0);
assert.equal(a.block_attach(2048n, 1), 1);
assert.equal(a.wasm_driver_block_info(0, 13000n), 0);
assert.equal(get64(13000), 2048n);
assert.equal(get32(13008), 1); // read-only
assert.equal(a.wasm_driver_block_info(1, 13000n), -19);
assert.equal(a.block_attach(2048n, 0), 0);
const pdu = 13100;
set32(pdu, 0);
set32(pdu + 4, 1);
set64(pdu + 8, 1n);
set64(pdu + 16, 512n);
set32(pdu + 24, 2);
set64(pdu + 32, 14000n);
set64(pdu + 40, 192n);
set64(pdu + 48, 14500n);
set64(pdu + 56, 320n);
assert.equal(a.wasm_driver_block_submit(BigInt(pdu)), -30);
set32(pdu + 4, 0);
assert.equal(a.wasm_driver_block_submit(BigInt(pdu)), 1);
const request = a.block_next();
assert.equal(bytes[request], 1);
assert.equal(get64(request + 16), 512n);
assert.equal(get32(request + 24), 512);
bytes.fill(73, 15000, 15512);
assert.equal(a.block_complete(1, 15000, 511), 0);
assert.equal(a.block_complete(1, 15000, 512), 1);
assert.ok(bytes.subarray(14000, 14192).every(b => b === 73));
assert.ok(bytes.subarray(14500, 14820).every(b => b === 73));
assert.equal(a.wasm_driver_block_reap(), BigInt(pdu));
assert.equal(a.wasm_driver_block_reap(), 0n);
assert.equal(a.wasm_driver_net_init(0n), -19n);
assert.equal(a.kw_host_jit_caps(), 0);
// Queue capacity is finite and short writes preserve existing output.
bytes.fill(42, 4000, 4000 + 65536);
assert.equal(a.adapter_push_input(4000, 65536), 65533);
assert.equal(a.adapter_push_input(4000, 1), 0);
set32(600, 4000);
set32(604, 65536);
for (let i = 0; i < 16; i++)
  assert.equal(a.fd_write(1, 600, 1, 212), 0);
assert.equal(a.adapter_output_queued(), 1048576);
assert.equal(a.fd_write(1, 600, 1, 212), 6);
// A full console cannot block a panic write. Only the final 4 KiB of fd 2
// are exposed, after stdout, when the kernel reports its panic exit code.
set32(604, 5000);
bytes.fill(11, 4000, 9000);
bytes.fill(12, 8995, 9000);
assert.equal(a.fd_write(2, 600, 1, 212), 0);
assert.equal(get32(212), 5000);
a.adapter_exit(253);
for (let i = 0; i < 16; i++)
  assert.equal(a.adapter_read_output(200000, 65536), 65536);
assert.equal(a.adapter_read_output(200000, 65536), 4096);
assert.ok(bytes.subarray(200000, 204091).every(b => b === 11));
assert.ok(bytes.subarray(204091, 204096).every(b => b === 12));
assert.equal(a.adapter_read_output(200000, 65536), 0);
assert.equal(a.clock_time_get(1, 0n, -4), 21);
console.log(
    'adapter: argv/initrd/clock/random/console/poll/device checks passed');
if (process.argv[3]) {
  await WebAssembly.instantiate(readFileSync(process.argv[3]), {
    env : {memory},
    unkernel : {...a, wasm_switch_to : () => 0n, wasm_snapshot_point : () => 0},
    wasi_snapshot_preview1 : {
      ...a,
      poll_oneoff : () => 0,
      sched_yield : () => 0,
      proc_exit : () => {}
    },
  });
  console.log('adapter: all real kernel import signatures match');
}
