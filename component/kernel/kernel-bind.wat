;; SPDX-License-Identifier: GPL-2.0-or-later
;; Copyright (C) 2026 Luiz Ribeiro
(module
  (import "env" "kernel_table" (table $kernel 7 7 funcref))
  (import "kernel" "_start" (func $start))
  (import "kernel" "ret_from_fork" (func $fork (param i64 i64)))
  (import "kernel" "asyncify_start_unwind" (func $start-unwind (param i32)))
  (import "kernel" "asyncify_stop_unwind" (func $stop-unwind))
  (import "kernel" "asyncify_start_rewind" (func $start-rewind (param i32)))
  (import "kernel" "asyncify_stop_rewind" (func $stop-rewind))
  (import "kernel" "kw_resume" (func $resume))

  (elem (table $kernel) (i32.const 0) func
    $start $fork $start-unwind $stop-unwind $start-rewind $stop-rewind $resume)
)
