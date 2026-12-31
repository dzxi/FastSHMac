use grep_matcher::Matcher;
use grep_regex::RegexMatcherBuilder;
include!("../shared/code.rs");
use anyhow::{ensure, Context, Result};
use std::{
    io::{Read, Write},
    path::Path,
};

fn source(path: &str) -> Result<(String, String)> {
    let file = std::fs::File::open(path).with_context(|| path.to_string())?;
    ensure!(
        file.metadata()?.is_file(),
        "expected a regular file: {path}"
    );
    let ext = Path::new(path)
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    let mut text = String::new();
    file.take(2 * 1024 * 1024 + 1).read_to_string(&mut text)?;
    ensure!(text.len() <= 2 * 1024 * 1024, "file exceeds 2 MiB");
    Ok((ext, text))
}

pub fn outline(paths: Vec<String>, max_lines: usize) -> Result<()> {
    let mut out = std::io::stdout().lock();
    let mut n = 0;
    for path in paths {
        let (ext, text) = source(&path)?;
        ensure!(has_outline_rules(&ext), "unsupported extension for {path}");
        let mut fence = super::render::FenceTracker::default();
        for (i, line) in text.trim_start_matches('\u{feff}').lines().enumerate() {
            if is_markdown_ext(&ext) && fence.feed_line(line) {
                continue;
            }
            if is_outline_line(&ext, line) {
                if max_lines != 0 && n >= max_lines {
                    return Ok(());
                }
                writeln!(out, "{path}:{}: {}", i + 1, line.trim())?;
                n += 1;
            }
        }
    }
    Ok(())
}

pub fn slice(specs: Vec<String>, context: usize, numbers: bool) -> Result<()> {
    let mut out = std::io::stdout().lock();
    for spec in specs {
        let target =
            parse_slice_target(&spec, context).context("expected FILE:1-10 or FILE#symbol")?;
        let path = match &target {
            SliceTarget::LineRanges(path, _) | SliceTarget::Symbol(path, _) => *path,
        };
        let (ext, text) = source(path)?;
        let lines: Vec<_> = text.trim_start_matches('\u{feff}').lines().collect();
        let ranges = match target {
            SliceTarget::LineRanges(_, ranges) => ranges,
            SliceTarget::Symbol(_, symbol) => {
                let ranges = resolve_symbol_spans(&ext, &lines, symbol);
                ensure!(
                    !ranges.is_empty(),
                    "{}",
                    missing_symbol_message(path, &ext, &lines, symbol)
                );
                ranges
            }
        };
        for (s, e) in ranges {
            if s > lines.len() {
                writeln!(out, "==> {path}:{s}-{e} (of {}, past EOF) <==", lines.len())?;
                continue;
            }
            let e = e.min(lines.len());
            writeln!(out, "==> {path}:{s}-{e} (of {}) <==", lines.len())?;
            for i in s..=e {
                if numbers {
                    write!(out, "{i}: ")?;
                }
                writeln!(out, "{}", lines[i - 1])?;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    include!("../shared/code_tests.rs");
}
