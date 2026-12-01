// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (C) 2026 Luiz Ribeiro
use anyhow::{Context, Result, bail, ensure};
use std::{collections::BTreeMap, fs, path::Path};
use wasm_encoder::{
    BlockType, CodeSection, ConstExpr, DataSection, Encode, ExportKind, ExportSection, Function,
    FunctionSection, ImportSection, Instruction, MemoryType, Module, RawSection, TypeSection,
    ValType,
};
use wasmparser::{Encoding, ExternalKind, FunctionBody, Operator, Parser, Payload, TypeRef};

use crate::PAGE_BYTES;

pub fn prepare(
    bundle: &Path,
    directory: &Path,
    linux_pages: u32,
    memory_pages: u32,
    asset_base: u32,
    asset_end: u32,
) -> Result<()> {
    ensure!(
        linux_pages > 0 && linux_pages < memory_pages && memory_pages < 65536,
        "invalid component memory limits"
    );
    ensure!(
        u64::from(asset_base) >= u64::from(linux_pages) * PAGE_BYTES,
        "the boot assets overlap Linux RAM"
    );
    ensure!(
        asset_base < asset_end && u64::from(asset_end) <= u64::from(memory_pages) * PAGE_BYTES,
        "invalid boot asset bounds"
    );

    let binary = fs::read(bundle).with_context(|| format!("read {}", bundle.display()))?;
    let mut kernel = Module::new();
    let mut exports = BTreeMap::new();
    let mut global_values = Vec::new();
    let mut code = CodeSection::new();
    let mut function_count = 0;
    let mut has_memory = false;
    let mut reads_size = false;
    let mut assets = BTreeMap::new();

    for item in Parser::new(0).parse_all(&binary) {
        let item = item?;
        let section = item.as_section();
        match item {
            Payload::Version { encoding, .. } => {
                ensure!(
                    encoding == Encoding::Module,
                    "expected a core WebAssembly kernel bundle"
                );
            }
            Payload::CustomSection(custom) if custom.name().starts_with("unkernel.") => {
                ensure!(
                    assets.insert(custom.name(), custom.data()).is_none(),
                    "duplicate bundle section {}",
                    custom.name()
                );
                continue;
            }
            Payload::ImportSection(imports) => {
                for import in imports.into_imports() {
                    let import = import?;
                    match (import.module, import.name, import.ty) {
                        ("env", "memory", TypeRef::Memory(memory)) => {
                            ensure!(
                                !has_memory
                                    && !memory.memory64
                                    && !memory.shared
                                    && memory.page_size_log2.is_none(),
                                "expected one unshared Wasm32 kernel memory with standard pages"
                            );
                            ensure!(
                                memory.initial <= u64::from(linux_pages)
                                    && memory
                                        .maximum
                                        .is_none_or(|max| max >= u64::from(memory_pages)),
                                "kernel memory limits do not fit the component memory layout"
                            );
                            has_memory = true;
                        }
                        ("unkernel", "wasm_cpu_start", _) => bail!("expected the UP kernel"),
                        ("unkernel" | "wasi_snapshot_preview1", _, TypeRef::Func(_)) => (),
                        _ => bail!(
                            "unsupported kernel import {}/{}",
                            import.module,
                            import.name
                        ),
                    }
                }
            }
            Payload::MemorySection(_) => bail!("the UP kernel must import memory"),
            Payload::GlobalSection(globals) => {
                for global in globals {
                    let global = global?;
                    let mut expression = global.init_expr.get_operators_reader();
                    let value = match expression.read()? {
                        Operator::I32Const { value } => u32::try_from(value).ok(),
                        Operator::I64Const { value } => u32::try_from(value).ok(),
                        _ => None,
                    };
                    let immutable_const = !global.ty.mutable
                        && matches!(expression.read()?, Operator::End)
                        && expression.eof();
                    global_values.push(value.filter(|_| immutable_const));
                }
            }
            Payload::ExportSection(entries) => {
                for export in entries {
                    let export = export?;
                    ensure!(
                        exports
                            .insert(export.name, (export.kind, export.index))
                            .is_none(),
                        "duplicate kernel export {}",
                        export.name
                    );
                }
                let mut roots = ExportSection::new();
                for name in ["_start", "ret_from_fork", "kw_resume"] {
                    let (ExternalKind::Func, index) = exports
                        .get(name)
                        .copied()
                        .with_context(|| format!("missing {name} kernel export"))?
                    else {
                        bail!("kernel export {name} is not a function");
                    };
                    roots.export(name, ExportKind::Func, index);
                }
                kernel.section(&roots);
                continue;
            }
            Payload::CodeSectionStart { count, .. } if count > 0 => {
                function_count = count;
                continue;
            }
            Payload::CodeSectionEntry(body) => {
                reads_size |= rewrite_body(&binary, body, &mut code, linux_pages as i32)?;
                if code.len() == function_count {
                    kernel.section(&code);
                }
            }
            _ => (),
        }
        if let Some((id, range)) = section {
            kernel.section(&RawSection {
                id,
                data: &binary[range.start as usize..range.end as usize],
            });
        }
    }

    ensure!(
        has_memory && reads_size,
        "missing the kernel memory or its size queries"
    );
    let address = |name| -> Result<u32> {
        let Some(&(ExternalKind::Global, index)) = exports.get(name) else {
            bail!("missing {name} kernel global export");
        };
        let value = global_values
            .get(index as usize)
            .copied()
            .flatten()
            .filter(|&value| value > 0 && u64::from(value) < u64::from(linux_pages) * PAGE_BYTES);
        value.with_context(|| format!("missing a constant address for kernel global {name}"))
    };
    let asset = |name| {
        assets
            .get(name)
            .copied()
            .filter(|data| !data.is_empty())
            .with_context(|| format!("missing {name} bundle section"))
    };
    ensure!(
        matches!(exports.get("do_sysctl_args"), Some((ExternalKind::Func, _))),
        "the component requires kernel support for sysctl boot arguments"
    );
    let cmdline = crate::cmdline::limit_threads(asset("unkernel.cmdline")?)?;
    let boot = boot_module(
        memory_pages,
        asset_base,
        asset_end,
        asset("unkernel.initrd")?,
        &cmdline,
        address("init_task")?,
        address("wasm_host_irqs")?,
        if exports.contains_key("kw_prof") {
            address("kw_prof")?
        } else {
            0
        },
    )?;
    fs::write(directory.join("kernel-lowered.wasm"), kernel.finish())?;
    fs::write(directory.join("boot.wasm"), boot)?;
    Ok(())
}

// Preserve the original locals and all instructions except the two memory
// queries. Nothing is relocated, and function/global/table indices stay fixed.
fn rewrite_body(
    binary: &[u8],
    body: FunctionBody<'_>,
    code: &mut CodeSection,
    linux_pages: i32,
) -> Result<bool> {
    let mut operators = body.get_operators_reader()?;
    let range = body.range();
    let mut start = range.start as usize;
    let mut rewritten = Vec::new();
    let mut reads_size = false;
    while !operators.eof() {
        let (operator, offset) = operators.read_with_offset()?;
        match operator {
            Operator::MemorySize { mem: 0 } => {
                rewritten.extend_from_slice(&binary[start..offset as usize]);
                Instruction::I32Const(linux_pages).encode(&mut rewritten);
                reads_size = true;
            }
            Operator::MemoryGrow { mem: 0 } => {
                rewritten.extend_from_slice(&binary[start..offset as usize]);
                // A fixed-size memory accepts zero growth and rejects everything else.
                for replacement in [
                    Instruction::If(BlockType::Result(ValType::I32)),
                    Instruction::I32Const(-1),
                    Instruction::Else,
                    Instruction::I32Const(linux_pages),
                    Instruction::End,
                ] {
                    replacement.encode(&mut rewritten);
                }
            }
            Operator::MemorySize { .. } | Operator::MemoryGrow { .. } => {
                bail!("unexpected kernel memory index at {offset:#x}");
            }
            _ => continue,
        }
        start = operators.original_position() as usize;
    }
    let end = range.end as usize;
    if rewritten.is_empty() {
        code.raw(&binary[start..end]);
    } else {
        rewritten.extend_from_slice(&binary[start..end]);
        code.raw(&rewritten);
    }
    Ok(reads_size)
}

fn boot_module(
    memory_pages: u32,
    base: u32,
    end: u32,
    initrd: &[u8],
    cmdline: &[u8],
    init_task: u32,
    irq: u32,
    profiler: u32,
) -> Result<Vec<u8>> {
    let initrd_len = u32::try_from(initrd.len())?;
    let cmdline_len = u32::try_from(cmdline.len())?;
    let cmdline_addr = base
        .checked_add(initrd_len)
        .context("initrd range overflowed")?;
    ensure!(
        u64::from(cmdline_addr) + u64::from(cmdline_len) <= u64::from(end),
        "bundled boot files exceed the reserved space below snapshot scratch"
    );

    let mut module = Module::new();
    let mut types = TypeSection::new();
    types.ty().function([], [ValType::I32]);
    let mut imports = ImportSection::new();
    imports.import(
        "env",
        "memory",
        MemoryType {
            minimum: u64::from(memory_pages),
            maximum: Some(u64::from(memory_pages)),
            memory64: false,
            shared: false,
            page_size_log2: None,
        },
    );

    let mut functions = FunctionSection::new();
    let mut exports = ExportSection::new();
    let mut code = CodeSection::new();
    for (name, value) in [
        ("initrd_ptr", base),
        ("initrd_len", initrd_len),
        ("cmdline_ptr", cmdline_addr),
        ("cmdline_len", cmdline_len),
        ("init_task_ptr", init_task),
        ("irq_ptr", irq),
        ("profile_ptr", profiler),
    ] {
        exports.export(name, ExportKind::Func, functions.len());
        functions.function(0);
        let mut body = Function::new([]);
        body.instruction(&Instruction::I32Const(value as i32));
        body.instruction(&Instruction::End);
        code.function(&body);
    }

    let mut data = DataSection::new();
    data.active(
        0,
        &ConstExpr::i32_const(base as i32),
        initrd.iter().copied(),
    );
    data.active(
        0,
        &ConstExpr::i32_const(cmdline_addr as i32),
        cmdline.iter().copied(),
    );
    module
        .section(&types)
        .section(&imports)
        .section(&functions)
        .section(&exports)
        .section(&code)
        .section(&data);
    Ok(module.finish())
}
