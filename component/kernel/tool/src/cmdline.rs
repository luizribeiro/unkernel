// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (C) 2026 Luiz Ribeiro
use anyhow::{Result, ensure};

const THREAD_LIMIT: u32 = 448;

pub fn limit_threads(input: &[u8]) -> Result<Vec<u8>> {
    let mut limit = THREAD_LIMIT;
    let mut existing = Vec::new();
    let mut start = 0;
    let mut quoted = false;
    for (end, byte) in input
        .iter()
        .copied()
        .chain(std::iter::once(b' '))
        .enumerate()
    {
        if byte == b'"' {
            quoted = !quoted;
        } else if byte.is_ascii_whitespace() && !quoted {
            if let Ok(arg) = std::str::from_utf8(&input[start..end]) {
                let arg = arg.trim_matches('"');
                if arg == "--" {
                    break;
                }
                if let Some((name, value)) = arg.split_once('=')
                    && name
                        .split(['.', '/'])
                        .eq(["sysctl", "kernel", "threads-max"])
                {
                    existing.push(start..end);
                    if let Some(value) = thread_count(value.trim_matches('"').trim())
                        && value > 0
                    {
                        limit = limit.min(value);
                    }
                }
            }
            start = end + 1;
        }
    }

    // Prepend before any init arguments and retain the original spelling and
    // quoting of unrelated options. Linux must see only one threads-max value.
    let mut cmdline = format!("sysctl.kernel.threads-max={limit}").into_bytes();
    cmdline.push(b' ');
    let mut trailing = 0;
    for span in existing {
        cmdline.extend_from_slice(&input[trailing..span.start]);
        trailing = span.end;
    }
    cmdline.extend_from_slice(&input[trailing..]);
    ensure!(
        cmdline.len() < 512,
        "component boot arguments exceed the kernel's 511-byte limit"
    );
    Ok(cmdline)
}

fn thread_count(value: &str) -> Option<u32> {
    if let Some(hex) = value
        .strip_prefix("0x")
        .or_else(|| value.strip_prefix("0X"))
    {
        u32::from_str_radix(hex, 16).ok()
    } else if value.starts_with('0') {
        u32::from_str_radix(value, 8).ok()
    } else {
        value.parse().ok()
    }
}

#[cfg(test)]
mod tests {
    use super::limit_threads;

    #[test]
    fn preserves_lower_kernel_limit_and_quoted_arguments() {
        let input = b"foo=\"sysctl.kernel.threads-max=3 --\" sysctl/kernel/threads-max=\"0170\" \
                      sysctl.kernel.threads-max=900 -- sysctl.kernel.threads-max=768";
        assert_eq!(limit_threads(input).unwrap(),
            b"sysctl.kernel.threads-max=120 foo=\"sysctl.kernel.threads-max=3 --\"   -- sysctl.kernel.threads-max=768");
    }

    #[test]
    fn adds_a_limit_with_no_override() {
        assert_eq!(
            limit_threads(b"console=hvc0").unwrap(),
            b"sysctl.kernel.threads-max=448 console=hvc0"
        );
    }
}
