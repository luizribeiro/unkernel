;; SPDX-License-Identifier: GPL-2.0-or-later
;; Copyright (C) 2026 Luiz Ribeiro
;; The binder fills the table after the instrumented kernel is instantiated.
(module
  (import "env" "kernel_table" (table $kernel 7 7 funcref))

  (func (export "_start")
    i32.const 0
    call_indirect $kernel)
  (func (export "ret_from_fork") (param i64 i64)
    local.get 0
    local.get 1
    i32.const 1
    call_indirect $kernel (param i64 i64))
  (func (export "asyncify_start_unwind") (param i32)
    local.get 0
    i32.const 2
    call_indirect $kernel (param i32))
  (func (export "asyncify_stop_unwind")
    i32.const 3
    call_indirect $kernel)
  (func (export "asyncify_start_rewind") (param i32)
    local.get 0
    i32.const 4
    call_indirect $kernel (param i32))
  (func (export "asyncify_stop_rewind")
    i32.const 5
    call_indirect $kernel)
  (func (export "kw_resume")
    i32.const 6
    call_indirect $kernel)
)
