;; SPDX-License-Identifier: GPL-2.0-or-later
;; Copyright (C) 2026 Luiz Ribeiro
;; A core WASI command that copies inherited stdin to a guest file and stdout.
(module
  (import "wasi_snapshot_preview1" "fd_read"
    (func $read (param i32 i32 i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "fd_write"
    (func $write (param i32 i32 i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "fd_close"
    (func $close (param i32) (result i32)))
  (import "wasi_snapshot_preview1" "path_open"
    (func $open (param i32 i32 i32 i32 i32 i64 i64 i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "proc_exit" (func $exit (param i32)))
  (memory (export "memory") 1)
  (data (i32.const 64) "/tmp/guest-wasi-result")

  (func $check (param i32)
    local.get 0
    if
      i32.const 42
      call $exit
      unreachable
    end)

  (func (export "_start") (local $file i32)
    (i32.store (i32.const 0) (i32.const 256))
    (i32.store (i32.const 4) (i32.const 64))
    (call $check (call $read (i32.const 0) (i32.const 0) (i32.const 1) (i32.const 8)))
    (i32.store (i32.const 4) (i32.load (i32.const 8)))
    (call $check (call $open
      (i32.const 3) (i32.const 1) (i32.const 64) (i32.const 22)
      (i32.const 9) (i64.const 64) (i64.const 0) (i32.const 0) (i32.const 12)))
    (local.set $file (i32.load (i32.const 12)))
    (call $check (call $write (local.get $file) (i32.const 0) (i32.const 1) (i32.const 8)))
    (call $check (call $close (local.get $file)))
    (call $check (call $write (i32.const 1) (i32.const 0) (i32.const 1) (i32.const 8)))
    (call $exit (i32.const 7)))
)
