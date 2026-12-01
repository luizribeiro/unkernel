// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (C) 2026 Luiz Ribeiro
use anyhow::{Context, Result, bail, ensure};
use std::{
    env,
    fmt::Write as _,
    fs,
    io::Write as _,
    path::Path,
    process::{Command, Stdio},
};
use wasm_encoder::{Component, ComponentSectionId, RawSection};
use wasmparser::{Encoding, Parser, Payload, TypeRef};

const MODULES: &[&str] = &[
    "memory",
    "boot",
    "kernel-call",
    "adapter",
    "runtime",
    "kernel",
    "kernel-bind",
    "snapshot",
];

pub fn pack(template: &Path, directory: &Path, output: &Path) -> Result<()> {
    let mut modules = Vec::new();
    for name in MODULES {
        let path = directory.join(format!("{name}.wasm"));
        modules.push(fs::read(&path).with_context(|| format!("read {}", path.display()))?);
    }
    let kernel = &modules[MODULES.iter().position(|name| *name == "kernel").unwrap()];
    let mut declarations = String::new();
    for name in MODULES {
        writeln!(declarations, "(core module ${name}-module)")?;
    }
    let wat = fs::read_to_string(template)?
        .replace("@MODULES@", &declarations)
        .replace("@IMPORTS@", &kernel_imports(kernel)?);
    let wasm_tools = env::var_os("WASM_TOOLS").unwrap_or_else(|| "wasm-tools".into());
    let mut compiler = Command::new(wasm_tools)
        .args(["parse", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    compiler
        .stdin
        .take()
        .context("wasm-tools stdin")?
        .write_all(wat.as_bytes())?;
    let skeleton = compiler.wait_with_output()?;
    ensure!(
        skeleton.status.success(),
        "could not parse the component wiring template"
    );

    // Replace only the top-level placeholder module sections in the template.
    // All instance indices come from the template and stay fixed after replacement.
    let layout = skeleton.stdout;
    let mut component = Component::new();
    let mut modules = modules.iter();
    let mut depth = 0;
    for item in Parser::new(0).parse_all(&layout) {
        let item = item?;
        if depth > 0 {
            match item {
                Payload::End(_) => depth -= 1,
                Payload::ModuleSection { .. } | Payload::ComponentSection { .. } => depth += 1,
                _ => (),
            }
        } else if let Payload::ModuleSection { .. } = item {
            let module = modules
                .next()
                .context("unexpected module in component template")?;
            component.section(&RawSection {
                id: ComponentSectionId::CoreModule.into(),
                data: module,
            });
            depth = 1;
        } else if let Some((id, range)) = item.as_section() {
            ensure!(
                !matches!(item, Payload::ComponentSection { .. }),
                "unexpected nested component in component template"
            );
            component.section(&RawSection {
                id,
                data: &layout[range.start as usize..range.end as usize],
            });
        }
    }
    ensure!(
        modules.next().is_none(),
        "missing module in component template"
    );
    fs::write(output, component.finish())?;
    Ok(())
}

fn kernel_imports(kernel: &[u8]) -> Result<String> {
    let mut preview1 = String::new();
    let mut unkernel = String::new();
    for item in Parser::new(0).parse_all(kernel) {
        match item? {
            Payload::Version { encoding, .. } => ensure!(
                encoding == Encoding::Module,
                "expected a core WebAssembly kernel"
            ),
            Payload::ImportSection(imports) => {
                for import in imports.into_imports() {
                    let import = import?;
                    let (group, provider) = match (import.module, import.name, import.ty) {
                        ("env", "memory", TypeRef::Memory(_)) => continue,
                        (
                            "unkernel",
                            "wasm_switch_to" | "wasm_snapshot_point",
                            TypeRef::Func(_),
                        ) => (&mut unkernel, "runtime"),
                        (
                            "wasi_snapshot_preview1",
                            "poll_oneoff" | "sched_yield" | "proc_exit" | "fd_write",
                            TypeRef::Func(_),
                        ) => (&mut preview1, "runtime"),
                        ("unkernel", _, TypeRef::Func(_)) => (&mut unkernel, "adapter"),
                        ("wasi_snapshot_preview1", _, TypeRef::Func(_)) => {
                            (&mut preview1, "adapter")
                        }
                        _ => bail!(
                            "unsupported kernel import {}/{}",
                            import.module,
                            import.name
                        ),
                    };
                    let name = wat_string(import.name);
                    writeln!(group, "  (export {name} (func ${provider} {name}))")?;
                }
                break;
            }
            _ => (),
        }
    }
    Ok(format!(
        "(core instance $wasi_snapshot_preview1\n{preview1})\n(core instance $unkernel\n{unkernel})"
    ))
}

fn wat_string(name: &str) -> String {
    let mut quoted = String::from("\"");
    for byte in name.bytes() {
        match byte {
            b'"' | b'\\' | 0..=31 | 127..=255 => write!(quoted, "\\{byte:02x}").unwrap(),
            _ => quoted.push(char::from(byte)),
        }
    }
    quoted.push('"');
    quoted
}
