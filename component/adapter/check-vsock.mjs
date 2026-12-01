// SPDX-License-Identifier: MIT
// Copyright (C) 2026 Luiz Ribeiro
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
const memory = new WebAssembly.Memory({ initial: 8192, maximum: 8192 });
const b = new Uint8Array(memory.buffer), v = new DataView(memory.buffer);
const { instance: { exports: a } } = await WebAssembly.instantiate(
  readFileSync(process.argv[2] ?? new URL('./adapter.wasm', import.meta.url)), {
    env: { memory }, host: {
      monotonic_now: () => 0n, wall_now: () => {}, random_u64: () => 0n,
    },
  });
const u32 = p => v.getUint32(p, true);
const set32 = (p, x) => v.setUint32(p, x, true);
const set64 = (p, x) => v.setBigUint64(p, BigInt(x), true);
const success = p => { assert.equal(u32(p), 0); return u32(p + 4); };
const error = (p, e) => { assert.equal(u32(p), 1); assert.equal(u32(p + 4), e); };
const text = s => new TextEncoder().encode(s);
a.adapter_configure(0, 0, 0, 0, 512);
error(a['socket-open'](1022), 19);
assert.equal(a.wasm_driver_vsock_init(3, 65536), 0);
function packet() {
  const n = a.wasm_driver_vsock_rx_len();
  assert(n >= 44);
  assert.equal(a.wasm_driver_vsock_recv(1000n, n), n);
  const out = {
    source: u32(1016), destination: u32(1020), len: u32(1024),
    op: v.getUint16(1030, true), flags: u32(1032),
    alloc: u32(1036), fwd: u32(1040), data: b.slice(1044, 1000 + n),
  };
  assert.equal(v.getBigUint64(1000, true), 2n);
  assert.equal(v.getBigUint64(1008, true), 3n);
  return out;
}
function fromGuest(port, op, { data = new Uint8Array(), flags = 0, alloc = 65536, fwd = 0, remote = 1022 } = {}) {
  b.fill(0, 100, 144);
  set64(100, 3); set64(108, 2);
  set32(116, remote); set32(120, port); set32(124, data.length);
  v.setUint16(128, 1, true); v.setUint16(130, op, true);
  set32(132, flags); set32(136, alloc); set32(140, fwd);
  b.set(data, 10000);
  return a.wasm_driver_vsock_send(100n, 10000n, data.length);
}
function open(alloc = 65536) {
  const id = success(a['socket-open'](1022));
  assert.equal(v.getUint32(512, true) & 64, 64);
  assert.equal(a.adapter_vsock_pending() > 0, true);
  const request = packet(); assert.equal(request.op, 1);
  assert.equal(request.destination, 1022); assert.equal(request.alloc, 65536);
  assert.equal(fromGuest(request.source, 2, { alloc }), 0);
  const p = a['socket-status'](id); assert.equal(success(p), 1);
  return { id, port: request.source };
}
const c = open(5);
error(a['socket-read'](c.id, 20), 11);
b.set(text('abcdefgh'), 20000);
assert.equal(success(a['socket-write'](c.id, 20000, 8)), 5);
let p = packet(); assert.equal(p.op, 5); assert.deepEqual(p.data, text('abcde'));
assert.equal(packet().op, 7);
error(a['socket-write'](c.id, 20000, 8), 11);
assert.equal(a.adapter_vsock_pending(), 0); // no credit-request ping-pong
assert.equal(fromGuest(c.port, 6, { alloc: 5, fwd: 5 }), 0);
assert.equal(success(a['socket-write'](c.id, 20000, 3)), 3);
p = packet(); assert.equal(p.op, 5); assert.equal(p.len, 3);
assert.equal(fromGuest(c.port, 5, { data: text('hello'), alloc: 5, fwd: 8 }), 0);
p = a['socket-status'](c.id); success(p); assert.equal(u32(p + 8), 5);
p = a['socket-read'](c.id, 3); const data = success(p);
assert.equal(new TextDecoder().decode(b.slice(data, data + u32(p + 8))), 'hel');
p = packet(); assert.equal(p.op, 6); assert.equal(p.fwd, 3);
assert.equal(fromGuest(c.port, 4, { flags: 2, alloc: 5, fwd: 8 }), 0);
p = a['socket-read'](c.id, 10); assert.equal(u32(p + 8), 2);success(p);
assert.equal(packet().fwd, 5);
p = a['socket-read'](c.id, 10);success(p);assert.equal(u32(p + 8), 0);
success(a['socket-shutdown'](c.id, 2));p = packet();assert.equal(p.op,4);assert.equal(p.flags,2);
error(a['socket-write'](c.id, 20000, 1), 32);
assert.equal(fromGuest(c.port, 3, { alloc:5,fwd:8 }),0);
p=a['socket-status'](c.id);assert.equal(success(p),2);
success(a['socket-close'](c.id));error(a['socket-status'](c.id),9);
// Connecting reset is ECONNREFUSED; a stale id never aliases a later open.
const refused=success(a['socket-open'](1022));p=packet();fromGuest(p.source,3);
error(a['socket-read'](refused,1),111);success(a['socket-close'](refused));
const conns=Array.from({length:8},()=>open());
error(a['socket-open'](1022),24);
// One bounded receive window, replenished only by explicit host reads.
const binary=new Uint8Array(65536);for(let i=0;i<binary.length;i++)binary[i]=i;
assert.equal(fromGuest(conns[0].port,5,{data:binary}),0);
p=a['socket-read'](conns[0].id,100000);const start=success(p);
assert.equal(u32(p+8),65536);assert.deepEqual(b.slice(start,start+65536),binary);
assert.equal(packet().fwd,65536);
assert.equal(fromGuest(conns[0].port,5,{data:binary}),0);
// An over-credit guest is reset; already buffered data is delivered first.
assert.equal(fromGuest(conns[0].port,5,{data:text('x')}),0);
assert.equal(packet().op,3);
p=a['socket-read'](conns[0].id,65536);success(p);assert.equal(u32(p+8),65536);
error(a['socket-read'](conns[0].id,1),71);
for(const conn of conns) success(a['socket-close'](conn.id));
while(a.adapter_vsock_pending())packet();
// A peer shutdown of both directions yields buffered data then clean EOF.
const closed=open();fromGuest(closed.port,5,{data:text('tail')});
fromGuest(closed.port,4,{flags:3});assert.equal(packet().op,3);
p=a['socket-read'](closed.id,100);success(p);assert.equal(u32(p+8),4);
p=a['socket-read'](closed.id,100);success(p);assert.equal(u32(p+8),0);
success(a['socket-close'](closed.id));
// Host packet queues impose partial writes, with control traffic reserved.
const pressure=open(1048576);
b.fill(7,100000,100000+1048576);
assert.equal(success(a['socket-write'](pressure.id,100000,1048576)),112*4096);
error(a['socket-write'](pressure.id,100000,1),11);
success(a['socket-shutdown'](pressure.id,2));
let total=0;while(a.adapter_vsock_pending()){p=packet();if(p.op===5)total+=p.len;}
assert.equal(total,112*4096);
success(a['socket-close'](pressure.id));while(a.adapter_vsock_pending())packet();
console.log('vsock: handshake/credit/binary/multiplex/shutdown/reset/bounds checks passed');
// Guest-initiated connections share the same bounded stream slots.
success(a['socket-listen'](564));
error(a['socket-listen'](564),98);error(a['socket-accept'](564),11);
assert.equal(a.snapshot_vsock_idle(),0);
assert.equal(fromGuest(564,1,{remote:50000}),0);
p=packet();assert.equal(p.op,2);assert.equal(p.source,564);assert.equal(p.destination,50000);
const incoming=success(a['socket-accept'](564));error(a['socket-accept'](564),11);
assert.equal(fromGuest(564,5,{remote:50000,data:text('9p request')}),0);
p=a['socket-read'](incoming,100);const inboundData=success(p);
assert.equal(new TextDecoder().decode(b.slice(inboundData,inboundData+u32(p+8))),'9p request');
packet();
b.set(text('9p reply'),20000);assert.equal(success(a['socket-write'](incoming,20000,8)),8);
p=packet();assert.equal(p.source,564);assert.equal(p.destination,50000);assert.deepEqual(p.data,text('9p reply'));
success(a['socket-unlisten'](564)); // accepted stream survives closing listener
assert.equal(success(a['socket-status'](incoming)),1);
assert.equal(fromGuest(564,1,{remote:50001}),0);assert.equal(packet().op,3);
success(a['socket-close'](incoming));packet();
success(a['socket-listen'](564));
for(let i=0;i<8;i++){assert.equal(fromGuest(564,1,{remote:50100+i}),0);assert.equal(packet().op,2);}
assert.equal(fromGuest(564,1,{remote:50200}),0);assert.equal(packet().op,3);
success(a['socket-unlisten'](564)); // pending accepts reset and release all slots
let resets=0;while(a.adapter_vsock_pending()){assert.equal(packet().op,3);resets++;}
assert.equal(resets,8);error(a['socket-accept'](564),9);assert.equal(a.snapshot_vsock_idle(),1);
console.log('vsock: incoming accept/response/data/unlisten/shared backlog checks passed');
