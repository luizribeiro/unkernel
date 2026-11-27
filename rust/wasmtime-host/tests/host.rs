// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (C) 2026 Pooya Parsa <pooya@pi0.io>
// The parts of the batch-mode host that can be checked without a built
// kernel: the controlled-trap mechanism proc_exit relies on (a host
// function's error must come back from the call as the same error,
// downcastable to KernelExit) and the wasm section parsers.

use wasmtime::{Config, Engine, Linker, Module, Store, Val};

use unkernel_wasmtime_host::{custom_sections, target_features, KernelExit};

/// proc_exit is the kernel's only exit path: a host function returning
/// Err(KernelExit) must surface through the call as an error that
/// downcasts to KernelExit with the same code (any other trap is fatal).
#[test]
fn proc_exit_trap_downcasts_to_kernel_exit() {
    let engine = Engine::new(&Config::default()).unwrap();
    let module = Module::new(
        &engine,
        r#"
            (module
              (import "w" "proc_exit" (func $exit (param i32)))
              (func (export "go") (param i32) (call $exit (local.get 0)))
            )
        "#,
    )
    .unwrap();
    let mut store = Store::new(&engine, ());
    let mut linker = Linker::new(&engine);
    linker
        .func_wrap(
            "w",
            "proc_exit",
            |caller: wasmtime::Caller<'_, ()>, code: i32| -> wasmtime::Result<()> {
                let _ = caller;
                Err(wasmtime::Error::new(KernelExit { code: code as u32 }))
            },
        )
        .unwrap();
    let instance = linker.instantiate(&mut store, &module).unwrap();
    let go = instance
        .get_typed_func::<(i32,), ()>(&mut store, "go")
        .unwrap();
    let err = go.call(&mut store, (253,)).unwrap_err();
    let ke = err
        .downcast_ref::<KernelExit>()
        .expect("the proc_exit trap must downcast to KernelExit");
    assert_eq!(ke.code, 253);
}

/// The batch mode's other controlled traps (task switching, SMP,
/// snapshots) are plain errors, so they must NOT downcast to KernelExit.
#[test]
fn other_traps_are_not_kernel_exits() {
    let engine = Engine::new(&Config::default()).unwrap();
    let module = Module::new(
        &engine,
        r#"
            (module
              (import "w" "wasm_switch_to" (func $s (param i64 i64) (result i64)))
              (func (export "go") (result i64) (call $s (i64.const 1) (i64.const 2)))
            )
        "#,
    )
    .unwrap();
    let mut store = Store::new(&engine, ());
    let mut linker = Linker::new(&engine);
    linker
        .func_wrap(
            "w",
            "wasm_switch_to",
            |_c: wasmtime::Caller<'_, ()>, _a: i64, _b: i64| -> wasmtime::Result<i64> {
                Err(wasmtime::Error::msg(
                    "task switching needs a JSPI or stack-switching host",
                ))
            },
        )
        .unwrap();
    let instance = linker.instantiate(&mut store, &module).unwrap();
    let go = instance
        .get_typed_func::<(), i64>(&mut store, "go")
        .unwrap();
    let err = go.call(&mut store, ()).unwrap_err();
    assert!(err.downcast_ref::<KernelExit>().is_none());
    // The Display of a trapped call is the wasm backtrace; the host's
    // own message (Error::msg) is the root cause.
    let why = err.root_cause().to_string();
    assert!(why.contains("JSPI or stack-switching host"), "{why}");
}

/// The bundle's custom sections (unkernel.initrd, unkernel.cmdline, ...)
/// are parsed out of the module bytes by the host before compiling.
#[test]
fn bundle_custom_sections_parse() {
    let mut wasm = vec![0, 0x61, 0x73, 0x6d, 1, 0, 0, 0]; // \0asm + version 1
    let mut sec = Vec::new();
    let name = b"unkernel.cmdline";
    let payload = b"console=hvc0 rdinit=/init";
    sec.push(name.len() as u8);
    sec.extend_from_slice(name);
    sec.extend_from_slice(payload);
    wasm.push(0); // custom section
    wasm.push(sec.len() as u8); // section size is a LEB128; < 128 here
    wasm.extend_from_slice(&sec);
    // A type section, so the module is not entirely custom.
    wasm.extend_from_slice(&[0x01, 0x04, 0x01, 0x60, 0x00, 0x00]);

    let secs = custom_sections(&wasm).unwrap();
    assert_eq!(secs.len(), 1);
    assert_eq!(secs[0].0, "unkernel.cmdline");
    assert_eq!(&wasm[secs[0].1.clone()], payload);

    // target_features: a count, then (prefix byte, name) pairs; '-' turns
    // a feature off (js/core/kernel.ts, moduleFeature).
    let mut tf = Vec::new();
    tf.push(2);
    tf.push(b'+');
    tf.push(8);
    tf.extend_from_slice(b"memory64");
    tf.push(b'-');
    tf.push(7);
    tf.extend_from_slice(b"atomics");
    let sec = {
        let mut s = Vec::new();
        let name = b"target_features";
        s.push(name.len() as u8);
        s.extend_from_slice(name);
        s.extend_from_slice(&tf);
        s
    };
    let mut w2 = vec![0, 0x61, 0x73, 0x6d, 1, 0, 0, 0];
    w2.push(0);
    w2.push(sec.len() as u8); // LEB128; < 128
    w2.extend_from_slice(&sec);
    w2.extend_from_slice(&[0x01, 0x04, 0x01, 0x60, 0x00, 0x00]);

    let feats = target_features(&w2);
    assert_eq!(feats.get("memory64").copied(), Some(true));
    assert_eq!(feats.get("atomics").copied(), Some(false));
}

/// A module without the sections the bundle carries parses to nothing
/// (the host then takes --initrd / --cmdline, or boots without them).
#[test]
fn plain_module_has_no_bundle_sections() {
    let mut wasm = vec![0, 0x61, 0x73, 0x6d, 1, 0, 0, 0];
    wasm.extend_from_slice(&[0x01, 0x04, 0x01, 0x60, 0x00, 0x00]);
    assert!(custom_sections(&wasm).unwrap().is_empty());
    assert!(target_features(&wasm).is_empty());
}
