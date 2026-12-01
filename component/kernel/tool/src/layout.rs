// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (C) 2026 Luiz Ribeiro
use anyhow::{Context, Result, bail, ensure};
use std::{collections::BTreeMap, fs, path::Path};
use wasmparser::{ConstExpr, DataKind, Encoding, ExternalKind, Operator, Parser, Payload};

pub fn check(path: &Path, base: u32, end: u32) -> Result<()> {
    let binary = fs::read(path)?;
    let mut globals = Vec::new();
    let mut exports = BTreeMap::new();
    let mut initialized_end = base;
    for payload in Parser::new(0).parse_all(&binary) {
        match payload? {
            Payload::Version { encoding, .. } => {
                ensure!(encoding == Encoding::Module, "expected a core Wasm shim")
            }
            Payload::GlobalSection(section) => {
                for global in section {
                    globals.push(address(global?.init_expr)?);
                }
            }
            Payload::ExportSection(section) => {
                for export in section {
                    let export = export?;
                    if export.kind == ExternalKind::Global {
                        exports.insert(export.name, export.index);
                    }
                }
            }
            Payload::DataSection(section) => {
                for segment in section {
                    let segment = segment?;
                    let DataKind::Active {
                        memory_index: 0,
                        offset_expr,
                    } = segment.kind
                    else {
                        bail!("unexpected passive or multi-memory shim data segment");
                    };
                    let start = address(offset_expr)?.context("nonconstant shim data address")?;
                    let finish = start
                        .checked_add(u32::try_from(segment.data.len())?)
                        .context("shim data segment address overflowed")?;
                    ensure!(
                        start >= base && finish <= end,
                        "shim data segment is outside its reserved region"
                    );
                    initialized_end = initialized_end.max(finish);
                }
            }
            _ => (),
        }
    }

    let symbol = |name| -> Result<u32> {
        let index = *exports
            .get(name)
            .with_context(|| format!("missing {name} export"))?;
        globals
            .get(index as usize)
            .copied()
            .flatten()
            .with_context(|| format!("nonconstant {name} export"))
    };
    let data_end = symbol("__data_end")?;
    let sp = symbol("__stack_pointer")?;
    let stack_low = symbol("__stack_low")?;
    let stack_high = symbol("__stack_high")?;
    ensure!(
        base == symbol("__global_base")?
            && initialized_end <= data_end
            && data_end <= stack_low
            && stack_low < stack_high
            && stack_high <= end
            && sp == stack_high,
        "invalid data/stack layout in {} (region {base:#x}..{end:#x}, data ends {data_end:#x}, stack {stack_low:#x}..{stack_high:#x}, SP {sp:#x})",
        path.display()
    );
    Ok(())
}

fn address(expr: ConstExpr<'_>) -> Result<Option<u32>> {
    let mut operators = expr.get_operators_reader();
    let Operator::I32Const { value } = operators.read()? else {
        return Ok(None);
    };
    Ok((matches!(operators.read()?, Operator::End) && operators.eof()).then_some(value as u32))
}
