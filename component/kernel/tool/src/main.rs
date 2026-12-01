// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (C) 2026 Luiz Ribeiro
use anyhow::{Context, Result, bail};
use std::{env, path::Path};

mod cmdline;
mod layout;
mod pack;
mod prepare;

const PAGE_BYTES: u64 = 65536;

fn main() -> Result<()> {
    let args: Vec<_> = env::args().skip(1).collect();
    match args.as_slice() {
        [
            command,
            bundle,
            directory,
            linux_pages,
            memory_pages,
            asset_base,
            asset_end,
        ] if command == "prepare" => prepare::prepare(
            Path::new(bundle),
            Path::new(directory),
            linux_pages
                .parse()
                .context("invalid Linux memory page count")?,
            memory_pages
                .parse()
                .context("invalid shared memory page count")?,
            asset_base.parse().context("invalid boot asset address")?,
            asset_end.parse().context("invalid boot asset limit")?,
        ),
        [command, template, directory, output] if command == "pack" => {
            pack::pack(Path::new(template), Path::new(directory), Path::new(output))
        }
        [command, module, base, end] if command == "check-layout" => {
            layout::check(Path::new(module), base.parse()?, end.parse()?)
        }
        _ => bail!(
            "usage: unkernel-component-build prepare BUNDLE DIRECTORY LINUX_PAGES MEMORY_PAGES ASSET_BASE ASSET_END\n       unkernel-component-build pack TEMPLATE DIRECTORY OUTPUT\n       unkernel-component-build check-layout MODULE BASE END"
        ),
    }
}
