pub const DEFAULT_RUN_MAX_OUTPUT_BYTES: usize = 16_384;
pub const DEFAULT_BATCH_MAX_OUTPUT_BYTES: usize = 8_800;
pub const DEFAULT_CONSERVATIVE_MCP_MTU_BYTES: usize = 8_800;
pub const ANTIGRAVITY_MAX_WIRE_BYTES: usize = 9_200;

const MAX_ANSI_STRING_SEQ_BYTES: usize = 4096;
const MAX_CSI_SEQ_BYTES: usize = 256;

pub fn env_max_output_bytes() -> Option<usize> {
    std::env::var("FASTSH_MAX_OUTPUT_BYTES")
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
}

pub fn configured_max_output_bytes(default_bytes: usize) -> usize {
    env_max_output_bytes().unwrap_or(default_bytes)
}

/// Returns the default MCP wire MTU for a normalized client slug.
/// Confirmed large-window hosts (`claude-code`, `claude-desktop`, `codex`, `cursor`)
/// get `16,384 B`; Antigravity and unknown/unidentified clients default conservatively
/// to `8,800 B` so Antigravity's 10 KB inline spill cliff is never crossed accidentally.
pub fn host_default_run_mtu(client: &str) -> usize {
    match client {
        "claude-code" | "claude-desktop" | "codex" | "cursor" => DEFAULT_RUN_MAX_OUTPUT_BYTES,
        _ => DEFAULT_CONSERVATIVE_MCP_MTU_BYTES,
    }
}

/// Exact JSON string escape byte length (without surrounding quotes), matching
/// `serde_json::to_string(s).unwrap().len() - 2`.
pub(crate) fn json_escaped_len(s: &str) -> usize {
    let mut total = 0usize;
    for b in s.bytes() {
        total += match b {
            b'"' | b'\\' | b'\n' | b'\r' | b'\t' | 0x08 | 0x0C => 2,
            0x00..=0x1F => 6,
            _ => 1,
        };
    }
    total
}

/// Returns the Antigravity JSON-escaped wire byte ceiling (`Some(9200)`) when `raw_cap` is
/// enabled and at or below the default conservative `8,800 B` cap, or `None` when capping is
/// disabled (`0`) or the caller explicitly requested `> 8,800 B`.
pub(crate) fn antigravity_wire_cap(raw_cap: usize) -> Option<usize> {
    if raw_cap > 0 && raw_cap <= DEFAULT_CONSERVATIVE_MCP_MTU_BYTES {
        Some(ANTIGRAVITY_MAX_WIRE_BYTES)
    } else {
        None
    }
}

fn max_prefix_within_wire_budget(s: &str, limit_wire: usize) -> usize {
    let mut used = 0usize;
    for (idx, ch) in s.char_indices() {
        let mut buf = [0u8; 4];
        let enc = ch.encode_utf8(&mut buf);
        let w = json_escaped_len(enc);
        if used + w > limit_wire {
            return idx;
        }
        used += w;
    }
    s.len()
}

fn trim_utf8_fence_safe_to_wire_budget(text: &str, max_wire_bytes: usize) -> String {
    if max_wire_bytes == 0 {
        return String::new();
    }
    if json_escaped_len(text) <= max_wire_bytes && scan_unclosed_fence(text).is_none() {
        return text.to_string();
    }
    let idx = max_prefix_within_wire_budget(text, max_wire_bytes);
    let prefix = text[..idx].trim_end_matches('\r');
    let Some((open_start, close)) = scan_unclosed_fence(prefix) else {
        return prefix.to_string();
    };
    let close_wire = 2 + json_escaped_len(&close);
    let trimmed = prefix.trim_end_matches(['\r', '\n']);
    if json_escaped_len(trimmed) + close_wire <= max_wire_bytes {
        return format!("{trimmed}\n{close}");
    }
    if max_wire_bytes > close_wire {
        let idx2 = max_prefix_within_wire_budget(prefix, max_wire_bytes - close_wire);
        let prefix2 = prefix[..idx2].trim_end_matches(['\r', '\n']);
        match scan_unclosed_fence(prefix2) {
            None => return prefix2.to_string(),
            Some((_, close2)) => {
                let close2_wire = 2 + json_escaped_len(&close2);
                if json_escaped_len(prefix2) + close2_wire <= max_wire_bytes {
                    return format!("{prefix2}\n{close2}");
                }
            }
        }
    }
    prefix[..open_start]
        .trim_end_matches(['\r', '\n'])
        .to_string()
}

/// Strips ANSI/VT CSI, OSC, DCS, APC, PM, SOS, and ISO-2022 escape sequences while preserving plain UTF-8 text.
pub fn strip_ansi(input: &str) -> String {
    strip_ansi_cow(input).into_owned()
}

/// `Cow` variant of [`strip_ansi`]: borrows `input` unchanged when it contains no ESC byte, so
/// the common plain-text path avoids a full copy.
pub fn strip_ansi_cow(input: &str) -> Cow<'_, str> {
    if !input.as_bytes().contains(&0x1b) {
        return Cow::Borrowed(input);
    }
    Cow::Owned(strip_ansi_with_offset(input, 0).0)
}

/// Strips ANSI escape sequences from `input` while mapping byte offset `split_byte` in `input`
/// to the corresponding byte offset in the returned cleaned string.
pub(crate) fn strip_ansi_with_offset(input: &str, split_byte: usize) -> (String, usize) {
    let clamped_split = split_byte.min(input.len());
    if !input.as_bytes().contains(&0x1b) {
        return (input.to_string(), clamped_split);
    }
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut mapped_split: Option<usize> = None;
    let mut i = 0;
    while i < bytes.len() {
        if mapped_split.is_none() && i >= clamped_split {
            mapped_split = Some(out.len());
        }
        if bytes[i] == 0x1b {
            if i + 1 >= bytes.len() {
                break;
            }
            match bytes[i + 1] {
                b'[' => {
                    // CSI: ESC [ (params 0x30..=0x3f)* (inter 0x20..=0x2f)* (final 0x40..=0x7e)
                    let scan_end = i.saturating_add(2 + MAX_CSI_SEQ_BYTES).min(bytes.len());
                    let mut j = i + 2;
                    while j < scan_end && (0x20..=0x3f).contains(&bytes[j]) {
                        j += 1;
                    }
                    if j < scan_end && (0x40..=0x7e).contains(&bytes[j]) {
                        i = j + 1;
                    } else if j >= bytes.len() {
                        i = bytes.len();
                    } else {
                        i += 2;
                    }
                }
                b']' | b'P' | b'_' | b'^' | b'X' => {
                    // String-terminated control sequences: OSC (]), DCS (P), APC (_), PM (^), SOS (X).
                    // Bounded scan stops on BEL (0x07), ST (ESC \), or `\n` (preserving `\n`).
                    let scan_end = i
                        .saturating_add(2 + MAX_ANSI_STRING_SEQ_BYTES)
                        .min(bytes.len());
                    let mut j = i + 2;
                    let mut closed = false;
                    while j < scan_end {
                        if bytes[j] == 0x07 {
                            j += 1;
                            closed = true;
                            break;
                        }
                        if bytes[j] == 0x1b && j + 1 < bytes.len() && bytes[j + 1] == b'\\' {
                            j += 2;
                            closed = true;
                            break;
                        }
                        if bytes[j] == b'\n' {
                            closed = true;
                            break;
                        }
                        j += 1;
                    }
                    if closed {
                        i = j;
                    } else if j >= bytes.len() {
                        i = bytes.len();
                    } else {
                        i += 2;
                    }
                }
                _ => {
                    let b1 = bytes[i + 1];
                    if (0x20..=0x2f).contains(&b1) {
                        // ECMA-48 intermediate bytes (e.g. `ESC ( B` ISO-2022 charset switch) + final byte
                        let scan_end = i.saturating_add(2 + MAX_CSI_SEQ_BYTES).min(bytes.len());
                        let mut j = i + 2;
                        while j < scan_end && (0x20..=0x2f).contains(&bytes[j]) {
                            j += 1;
                        }
                        if j < scan_end && (0x30..=0x7e).contains(&bytes[j]) {
                            i = j + 1;
                        } else if j >= bytes.len() {
                            i = bytes.len();
                        } else {
                            i += 2;
                        }
                    } else if (0x30..=0x7e).contains(&b1) {
                        i += 2;
                    } else {
                        // Do not eat lead byte of a following UTF-8 char or control sequence.
                        i += 1;
                    }
                }
            }
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    let cleaned_split = mapped_split.unwrap_or(out.len());
    let text =
        String::from_utf8(out).unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned());
    let mut safe_split = cleaned_split.min(text.len());
    while safe_split > 0 && !text.is_char_boundary(safe_split) {
        safe_split -= 1;
    }
    (text, safe_split)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum SignalLevel {
    None,
    Warning,
    Error,
}

fn is_ident_word_boundary(raw_bytes: &[u8], lower_bytes: &[u8], pos: usize, end: usize) -> bool {
    let left_ok = pos == 0
        || (!lower_bytes[pos - 1].is_ascii_alphanumeric() && lower_bytes[pos - 1] != b'_')
        || (raw_bytes[pos].is_ascii_uppercase() && raw_bytes[pos - 1].is_ascii_lowercase());
    let right_ok = end >= lower_bytes.len()
        || (!lower_bytes[end].is_ascii_alphanumeric() && lower_bytes[end] != b'_');
    left_ok && right_ok
}

fn has_signal_word(trimmed: &str, lower: &str, kw: &str, suffixes: &[&str]) -> bool {
    let raw_bytes = trimmed.as_bytes();
    let lower_bytes = lower.as_bytes();
    if raw_bytes.len() != lower_bytes.len() {
        return lower.contains(kw);
    }
    let mut start = 0usize;
    while let Some(rel) = lower[start..].find(kw) {
        let pos = start + rel;
        let base_end = pos + kw.len();
        for suf in suffixes {
            if lower[base_end..].starts_with(suf) {
                let end = base_end + suf.len();
                if is_ident_word_boundary(raw_bytes, lower_bytes, pos, end) {
                    return true;
                }
            }
        }
        start = pos + 1;
    }
    false
}

fn contains_keyword_outside_zero_count(trimmed: &str, lower: &str, kw: &str, allow_plural_s: bool) -> bool {
    let raw_bytes = trimmed.as_bytes();
    let bytes = lower.as_bytes();
    let same_len = raw_bytes.len() == bytes.len();
    let mut start = 0usize;
    while let Some(rel) = lower[start..].find(kw) {
        let pos = start + rel;
        let mut after = pos + kw.len();
        if allow_plural_s && bytes.get(after) == Some(&b's') {
            after += 1;
        }
        if same_len && !is_ident_word_boundary(raw_bytes, bytes, pos, after) {
            start = pos + 1;
            continue;
        }

        // Ignore `<standalone '0'> <kw>` (e.g. "0 failed", "0 errors") while keeping "10 failed".
        let mut preceded_by_zero = false;
        let mut p = pos;
        while p > 0 && (bytes[p - 1] == b' ' || bytes[p - 1] == b'\t') {
            p -= 1;
        }
        if p > 0 && bytes[p - 1] == b'0' {
            let before_zero_is_boundary = p < 2 || !bytes[p - 2].is_ascii_alphanumeric();
            if before_zero_is_boundary {
                preceded_by_zero = true;
            }
        }

        // Ignore `<kw>[s][:|=] <standalone '0'>` (e.g. "Errors: 0", "failed: 0").
        let mut followed_by_zero = false;
        let mut q = pos + kw.len();
        if q < bytes.len() && bytes[q] == b's' {
            q += 1;
        }
        if q < bytes.len() && (bytes[q] == b':' || bytes[q] == b'=') {
            q += 1;
            while q < bytes.len() && (bytes[q] == b' ' || bytes[q] == b'\t') {
                q += 1;
            }
            if q < bytes.len() && bytes[q] == b'0' {
                let after_zero_is_boundary =
                    q + 1 >= bytes.len() || !bytes[q + 1].is_ascii_alphanumeric();
                if after_zero_is_boundary {
                    followed_by_zero = true;
                }
            }
        }

        if !preceded_by_zero && !followed_by_zero {
            return true;
        }
        start = pos + 1;
    }
    false
}

fn contains_cjk_error_outside_zero(trimmed: &str, kw: &str) -> bool {
    let mut start = 0usize;
    while let Some(rel) = trimmed[start..].find(kw) {
        let pos = start + rel;
        let before = trimmed[..pos].trim_end();
        let zero_prefixed = before
            .strip_suffix('0')
            .is_some_and(|rest| rest.chars().next_back().is_none_or(|c| !c.is_ascii_alphanumeric()))
            || before
                .strip_suffix("0个")
                .is_some_and(|rest| {
                    rest.chars().next_back().is_none_or(|c| !c.is_ascii_alphanumeric())
                })
            || before.ends_with('无')
            || before.ends_with("没有");
        if !zero_prefixed {
            return true;
        }
        start = pos + kw.len();
    }
    false
}

fn is_build_chatter_shape(trimmed: &str, lower: &str) -> bool {
    let prefix_match = trimmed.starts_with("Compiling ")
        || trimmed.starts_with("Downloading ")
        || trimmed.starts_with("Downloaded ")
        || trimmed.starts_with("Updating ")
        || trimmed.starts_with("Blocking waiting for file lock")
        || trimmed.starts_with("Locking ")
        || trimmed.starts_with("Fresh ")
        || trimmed.starts_with("Checking ");
    prefix_match
        && !lower.contains("error:")
        && !lower.contains("error[")
        && !contains_keyword_outside_zero_count(trimmed, lower, "failed", false)
        && !has_signal_word(trimmed, lower, "fatal", &[""])
        && !has_signal_word(trimmed, lower, "panic", &["", "s", "ked", "king"])
        && !lower.contains("warning:")
}

fn is_passing_test_shape(trimmed: &str, lower: &str) -> bool {
    let pass_shape = (trimmed.starts_with("test ") && trimmed.ends_with("... ok"))
        || trimmed.starts_with("PASS ")
        || trimmed.starts_with("PASSED ")
        || trimmed.ends_with(" PASSED")
        || (trimmed.contains(" PASSED [") && trimmed.ends_with("%]"))
        || trimmed.starts_with("--- PASS")
        || (trimmed.starts_with("ok  ") && trimmed.contains('\t'))
        || trimmed.starts_with("✓ ");
    pass_shape
        && !contains_keyword_outside_zero_count(trimmed, lower, "failed", false)
        && !has_signal_word(trimmed, lower, "panic", &["", "s", "ked", "king"])
        && !lower.contains("error:")
        && !has_signal_word(trimmed, lower, "traceback", &[""])
        && !has_signal_word(trimmed, lower, "assertion", &["", "s"])
}

pub(crate) fn classify_signal_line_lower(trimmed: &str, lower: &str) -> SignalLevel {
    if is_build_chatter_shape(trimmed, lower) || is_passing_test_shape(trimmed, lower) {
        return SignalLevel::None;
    }

    let starts_hard = lower.starts_with("error")
        || lower.starts_with("fatal")
        || lower.starts_with("panic")
        || lower.starts_with("fail")
        || trimmed.starts_with("--- FAIL:")
        || trimmed.starts_with("--- FAIL ")
        || trimmed.starts_with("● ")
        || trimmed.starts_with("× ")
        || trimmed.starts_with("✕ ");
    let explicit_warning_prefix = !starts_hard
        && !lower.contains("fatal error")
        && !lower.contains(": error:")
        && !lower.contains("error[")
        && (lower.starts_with("warning:")
            || lower.starts_with("warning[")
            || lower.starts_with("warn:")
            || lower.starts_with("warn ")
            || lower.starts_with("[warn")
            || lower.contains(": warning:")
            || lower.contains(": warning ")
            || lower.contains("] warn")
            || trimmed.starts_with("警告")
            || trimmed.starts_with("[警告"));
    if explicit_warning_prefix {
        return SignalLevel::Warning;
    }

    let has_exit_err = (lower.contains(" exit ")
        || lower.contains("exit code")
        || lower.contains("exit status"))
        && !lower.contains("exit code 0")
        && !lower.contains("exit code: 0")
        && !lower.contains("exit status 0")
        && !lower.contains("exit status: 0");

    let is_hard = contains_keyword_outside_zero_count(trimmed, lower, "error", true)
        || contains_keyword_outside_zero_count(trimmed, lower, "failed", false)
        || contains_keyword_outside_zero_count(trimmed, lower, "failure", true)
        || has_signal_word(trimmed, lower, "panic", &["", "s", "ked", "king"])
        || has_signal_word(trimmed, lower, "traceback", &[""])
        || has_signal_word(trimmed, lower, "assertion", &["", "s"])
        || has_signal_word(trimmed, lower, "exception", &["", "s"])
        || has_signal_word(trimmed, lower, "fatal", &[""])
        || lower.contains("caused by:")
        || has_signal_word(trimmed, lower, "segfault", &["", "ed"])
        || lower.contains("segmentation fault")
        || lower.contains("core dumped")
        || lower.contains("stack overflow")
        || lower.contains("out of memory")
        || has_signal_word(trimmed, lower, "unhandled", &[""])
        || has_signal_word(trimmed, lower, "aborted", &[""])
        || lower.contains("abort trap")
        || lower.contains("undefined reference")
        || lower.contains("unresolved external")
        || lower.contains("cannot find")
        || lower.contains("no such file")
        || lower.contains("permission denied")
        || lower.contains("command not found")
        || lower == "fail"
        || lower.starts_with("fail ")
        || lower.starts_with("fail:")
        || lower.starts_with("fail\t")
        || trimmed.starts_with("--- FAIL:")
        || trimmed.starts_with("--- FAIL ")
        || trimmed.starts_with("● ")
        || trimmed.starts_with("× ")
        || trimmed.starts_with("✕ ")
        || lower.starts_with("err:")
        || lower.starts_with("err ")
        || lower.starts_with("[err]")
        || trimmed.starts_with("E   ")
        || has_exit_err
        || contains_cjk_error_outside_zero(trimmed, "错误")
        || trimmed.contains("异常")
        || contains_cjk_error_outside_zero(trimmed, "失败")
        || trimmed.contains("致命")
        || trimmed.contains("报错")
        || trimmed.contains("崩溃")
        || contains_cjk_error_outside_zero(trimmed, "エラー")
        || contains_cjk_error_outside_zero(trimmed, "失敗")
        || trimmed.contains("例外")
        || trimmed.contains("致命的");
    if is_hard {
        return SignalLevel::Error;
    }

    if lower.contains("warning:")
        || lower.contains("[warn]")
        || lower.contains("warn:")
        || trimmed.contains("警告:")
        || trimmed.contains("警告：")
    {
        return SignalLevel::Warning;
    }

    SignalLevel::None
}

pub(crate) fn classify_signal_line(trimmed: &str) -> SignalLevel {
    if trimmed.is_empty() {
        return SignalLevel::None;
    }
    let lower = trimmed.to_ascii_lowercase();
    classify_signal_line_lower(trimmed, &lower)
}

pub(crate) fn is_hard_error_line(trimmed: &str) -> bool {
    classify_signal_line(trimmed) == SignalLevel::Error
}

fn is_structured_error_line_lower(trimmed: &str, lower: &str) -> bool {
    lower.starts_with("error:")
        || lower.starts_with("error[")
        || lower.starts_with("fatal:")
        || lower.starts_with("fatal error")
        || lower.starts_with("traceback (most recent call last)")
        || lower.starts_with("thread '")
        || lower.starts_with("failed ")
        || lower.starts_with("failed:")
        || lower == "fail"
        || lower.starts_with("fail ")
        || lower.starts_with("fail:")
        || lower.starts_with("fail\t")
        || trimmed.starts_with("--- FAIL:")
        || trimmed.starts_with("--- FAIL ")
        || trimmed.starts_with("● ")
        || trimmed.starts_with("× ")
        || trimmed.starts_with("✕ ")
        || lower.starts_with("panic:")
        || lower.starts_with("panicked at")
        || lower.starts_with("caused by:")
        || lower.starts_with("[error]")
        || lower.starts_with("[err]")
        || lower.starts_with("[fatal]")
        || lower.starts_with("err:")
        || lower.starts_with("exception:")
        || lower.starts_with("unhandled")
        || trimmed.starts_with("E   ")
        || trimmed.starts_with("错误:")
        || trimmed.starts_with("错误：")
        || trimmed.starts_with("异常:")
        || trimmed.starts_with("异常：")
        || trimmed.starts_with("致命")
        || trimmed.starts_with("报错")
        || trimmed.starts_with("エラー:")
        || trimmed.starts_with("失敗:")
        || trimmed.starts_with("例外:")
        || lower.contains(" [error]")
        || lower.contains(" [fatal]")
        || lower.contains(" error ")
        || lower.contains(": error:")
        || lower.contains(": error ")
        || lower.contains(": fatal error")
        || lower.contains("]: error")
}

#[allow(dead_code)]
pub(crate) fn is_structured_error_line(trimmed: &str) -> bool {
    if trimmed.is_empty() {
        return false;
    }
    let lower = trimmed.to_ascii_lowercase();
    classify_signal_line_lower(trimmed, &lower) == SignalLevel::Error
        && is_structured_error_line_lower(trimmed, &lower)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct LineSignal {
    pub level: SignalLevel,
    pub is_chatter_or_pass: bool,
    pub is_structured_error: bool,
}

pub(crate) fn analyze_signal_line_with_buf(trimmed: &str, lower_buf: &mut String) -> LineSignal {
    if trimmed.is_empty() {
        return LineSignal {
            level: SignalLevel::None,
            is_chatter_or_pass: false,
            is_structured_error: false,
        };
    }
    lower_buf.clear();
    lower_buf.push_str(trimmed);
    lower_buf.make_ascii_lowercase();
    let lower = lower_buf.as_str();
    if is_build_chatter_shape(trimmed, lower) || is_passing_test_shape(trimmed, lower) {
        return LineSignal {
            level: SignalLevel::None,
            is_chatter_or_pass: true,
            is_structured_error: false,
        };
    }
    let level = classify_signal_line_lower(trimmed, lower);
    let is_structured_error =
        level == SignalLevel::Error && is_structured_error_line_lower(trimmed, lower);
    LineSignal {
        level,
        is_chatter_or_pass: false,
        is_structured_error,
    }
}

pub(crate) fn is_build_chatter(trimmed: &str) -> bool {
    let lower = trimmed.to_ascii_lowercase();
    is_build_chatter_shape(trimmed, &lower)
}

pub(crate) fn is_passing_test_line(trimmed: &str) -> bool {
    let lower = trimmed.to_ascii_lowercase();
    is_passing_test_shape(trimmed, &lower)
}

fn is_build_chatter_buf(trimmed: &str, lower_buf: &mut String) -> bool {
    if trimmed.is_empty() {
        return false;
    }
    lower_buf.clear();
    lower_buf.push_str(trimmed);
    lower_buf.make_ascii_lowercase();
    is_build_chatter_shape(trimmed, lower_buf.as_str())
}

fn is_passing_test_line_buf(trimmed: &str, lower_buf: &mut String) -> bool {
    if trimmed.is_empty() {
        return false;
    }
    lower_buf.clear();
    lower_buf.push_str(trimmed);
    lower_buf.make_ascii_lowercase();
    is_passing_test_shape(trimmed, lower_buf.as_str())
}

/// Deterministic CLI noise compressor: folds verbose build/test chatter and exact duplicates
/// while preserving 100% of failure/error/panic diagnostics.
pub fn fold_compact(input: &str) -> String {
    let raw_lines: Vec<&str> = input.lines().collect();
    if raw_lines.is_empty() {
        return String::new();
    }

    let mut out: Vec<String> = Vec::with_capacity(raw_lines.len());
    let mut lower_buf = String::with_capacity(128);
    let mut i = 0;
    while i < raw_lines.len() {
        let trimmed = raw_lines[i].trim();

        if is_build_chatter_buf(trimmed, &mut lower_buf) {
            let start = i;
            while i < raw_lines.len() && is_build_chatter_buf(raw_lines[i].trim(), &mut lower_buf) {
                i += 1;
            }
            let count = i - start;
            if count > 4 {
                out.push(format!("[folded {count} build/compile progress lines]"));
            } else {
                for l in &raw_lines[start..i] {
                    out.push((*l).to_string());
                }
            }
            continue;
        }

        if is_passing_test_line_buf(trimmed, &mut lower_buf) {
            let start = i;
            while i < raw_lines.len()
                && is_passing_test_line_buf(raw_lines[i].trim(), &mut lower_buf)
            {
                i += 1;
            }
            let count = i - start;
            if count > 5 {
                out.push(format!("[folded {count} passing test lines]"));
            } else {
                for l in &raw_lines[start..i] {
                    out.push((*l).to_string());
                }
            }
            continue;
        }

        let line = raw_lines[i];
        let mut rep = 1usize;
        while i + rep < raw_lines.len() && raw_lines[i + rep] == line {
            rep += 1;
        }
        out.push(line.to_string());
        if rep > 2 {
            out.push(format!("... [repeated {} more times]", rep - 1));
        } else if rep == 2 {
            out.push(line.to_string());
        }
        i += rep;
    }

    let mut joined = out.join("\n");
    if input.ends_with('\n') && !joined.is_empty() {
        joined.push('\n');
    }
    joined
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CutMode {
    Head,
    HeadTail,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct BudgetFrame<'a> {
    pub header: &'a str,
    pub body: &'a str,
    pub footer: &'a str,
}

impl<'a> BudgetFrame<'a> {
    #[allow(dead_code)]
    pub(crate) fn body_budget(&self, max_bytes: usize) -> usize {
        if max_bytes == 0 {
            return 0;
        }
        max_bytes.saturating_sub(self.header.len() + self.footer.len())
    }

    pub(crate) fn render(&self, max_bytes: usize, mode: CutMode) -> String {
        self.render_with_note(max_bytes, mode, "")
    }

    pub(crate) fn render_with_note(&self, max_bytes: usize, mode: CutMode, note: &str) -> String {
        if max_bytes == 0 {
            return String::new();
        }
        let fixed = self.header.len() + self.footer.len();
        if fixed >= max_bytes {
            if self.header.is_empty() && self.footer.len() <= max_bytes {
                return fit_utf8_fence_safe(self.footer, max_bytes, CutMode::Head);
            }
            let combined = format!("{}{}", self.header, self.footer);
            return fit_utf8_fence_safe(&combined, max_bytes, CutMode::Head);
        }
        let body_budget = max_bytes - fixed;
        let fitted_body = if self.body.is_empty() {
            String::new()
        } else {
            match mode {
                CutMode::Head => fit_utf8_fence_safe(self.body, body_budget, CutMode::Head),
                CutMode::HeadTail => fit_head_tail_with_note(self.body, body_budget, note),
            }
        };
        let mut out =
            String::with_capacity(self.header.len() + fitted_body.len() + self.footer.len());
        out.push_str(self.header);
        out.push_str(&fitted_body);
        out.push_str(self.footer);
        if out.len() > max_bytes
            || ((out.contains("```") || out.contains("~~~"))
                && scan_unclosed_fence(&out).is_some())
        {
            let safe_body = fit_utf8_fence_safe(&fitted_body, body_budget, CutMode::Head);
            let mut rebuilt =
                String::with_capacity(self.header.len() + safe_body.len() + self.footer.len());
            rebuilt.push_str(self.header);
            rebuilt.push_str(&safe_body);
            rebuilt.push_str(self.footer);
            if rebuilt.len() <= max_bytes
                && (!(rebuilt.contains("```") || rebuilt.contains("~~~"))
                    || scan_unclosed_fence(&rebuilt).is_none())
            {
                rebuilt
            } else {
                fit_utf8_fence_safe(&rebuilt, max_bytes, CutMode::Head)
            }
        } else {
            out
        }
    }
}

fn scan_unclosed_fence(s: &str) -> Option<(usize, String)> {
    if !s.contains("```") && !s.contains("~~~") {
        return None;
    }
    let mut ft = digest::FenceTracker::default();
    let mut open_byte_start: Option<usize> = None;
    let mut offset = 0usize;
    for seg in s.split_inclusive('\n') {
        let line = seg.trim_end_matches(['\n', '\r']);
        let was_active = ft.closing_fence().is_some();
        ft.feed_line(line);
        let is_active = ft.closing_fence().is_some();
        if !was_active && is_active {
            open_byte_start = Some(offset);
        } else if was_active && !is_active {
            open_byte_start = None;
        }
        offset += seg.len();
    }
    ft.closing_fence()
        .map(|close| (open_byte_start.unwrap_or(0), close))
}

pub(crate) fn fit_utf8_fence_safe(text: &str, max_bytes: usize, mode: CutMode) -> String {
    if max_bytes == 0 {
        return String::new();
    }
    match mode {
        CutMode::Head => fit_head_utf8_fence_safe(text, max_bytes),
        CutMode::HeadTail => fit_head_tail_with_note(text, max_bytes, ""),
    }
}

fn fit_head_utf8_fence_safe(text: &str, max_bytes: usize) -> String {
    if max_bytes == 0 {
        return String::new();
    }
    let mut limit = max_bytes.min(text.len());
    if text.len() <= max_bytes {
        match scan_unclosed_fence(text) {
            None => return text.to_string(),
            Some((open_start, close)) => {
                let trimmed = text.trim_end_matches(['\r', '\n']);
                let need = close.len() + 1;
                if trimmed.len() + need <= max_bytes {
                    return format!("{trimmed}\n{close}");
                }
                if max_bytes > need {
                    limit = (max_bytes - need).min(text.len());
                } else {
                    return text[..open_start].trim_end_matches(['\r', '\n']).to_string();
                }
            }
        }
    }

    for _ in 0..4 {
        let cut = floor_char_boundary(text, limit);
        let snapped = if cut < text.len() {
            if let Some(nl) = text[..cut].rfind('\n') {
                if nl > 0 && nl >= cut / 3 {
                    nl
                } else {
                    cut
                }
            } else {
                cut
            }
        } else {
            cut
        };
        let prefix = text[..snapped].trim_end_matches('\r');
        match scan_unclosed_fence(prefix) {
            None => {
                if prefix.len() <= max_bytes {
                    return prefix.to_string();
                }
                limit = floor_char_boundary(prefix, max_bytes);
            }
            Some((open_start, close)) => {
                let trimmed = prefix.trim_end_matches('\n');
                let need = close.len() + 1;
                if trimmed.len() + need <= max_bytes {
                    return format!("{trimmed}\n{close}");
                }
                if max_bytes > need {
                    let next_limit = max_bytes - need;
                    if next_limit < limit {
                        limit = next_limit;
                        continue;
                    }
                }
                return prefix[..open_start]
                    .trim_end_matches(['\r', '\n'])
                    .to_string();
            }
        }
    }

    let fallback = text[..floor_char_boundary(text, max_bytes)].trim_end_matches('\r');
    if let Some((open_start, _)) = scan_unclosed_fence(fallback) {
        return fallback[..open_start]
            .trim_end_matches(['\r', '\n'])
            .to_string();
    }
    fallback.to_string()
}

pub fn truncate_cmd_header(cmd: &str, max_chars: usize) -> String {
    let single_line: String = cmd.split_whitespace().collect::<Vec<_>>().join(" ");
    let count = single_line.chars().count();
    if count <= max_chars || max_chars < 4 {
        return single_line;
    }
    let cut_byte = single_line
        .char_indices()
        .nth(max_chars - 1)
        .map(|(i, _)| i)
        .unwrap_or(single_line.len());
    BudgetFrame {
        header: "",
        body: &single_line[..cut_byte],
        footer: "…",
    }
    .render(cut_byte + "…".len(), CutMode::Head)
}

pub(crate) fn floor_char_boundary(s: &str, mut idx: usize) -> usize {
    idx = idx.min(s.len());
    while idx > 0 && !s.is_char_boundary(idx) {
        idx -= 1;
    }
    idx
}

pub(crate) fn ceil_char_boundary(s: &str, mut idx: usize) -> usize {
    idx = idx.min(s.len());
    while idx < s.len() && !s.is_char_boundary(idx) {
        idx += 1;
    }
    idx
}

fn balance_head_tail_fences(text: &str, head_end: usize, tail_start: usize) -> (String, String) {
    let head_raw = text[..head_end].trim_end_matches('\n');
    let mut head_ft = digest::FenceTracker::default();
    for line in head_raw.lines() {
        head_ft.feed_line(line);
    }
    let head = if let Some(close) = head_ft.closing_fence() {
        format!("{head_raw}\n{close}")
    } else {
        head_raw.to_string()
    };

    let tail_raw = text[tail_start..].trim_start_matches('\n');
    if tail_raw.is_empty() {
        return (head, String::new());
    }
    let mut pre_tail_ft = digest::FenceTracker::default();
    for line in text[..tail_start].lines() {
        pre_tail_ft.feed_line(line);
    }
    let mut tail = if let Some(open) = pre_tail_ft.closing_fence() {
        format!("{open}\n{tail_raw}")
    } else {
        tail_raw.to_string()
    };
    let mut tail_ft = digest::FenceTracker::default();
    for line in tail.lines() {
        tail_ft.feed_line(line);
    }
    if let Some(close) = tail_ft.closing_fence() {
        let trimmed_end = tail.trim_end_matches(['\r', '\n']);
        tail = format!("{trimmed_end}\n{close}");
    }
    (head, tail)
}

fn fit_head_tail_with_note(text: &str, max_bytes: usize, note: &str) -> String {
    if max_bytes == 0 {
        return String::new();
    }
    if text.len() <= max_bytes {
        return fit_head_utf8_fence_safe(text, max_bytes);
    }

    let total = text.len();
    let make_marker = |omitted: usize| -> String {
        if note.is_empty() {
            format!("\n\n... [output capped: {total} bytes total, {omitted} bytes omitted] ...\n\n")
        } else {
            format!(
                "\n\n... [output capped: {total} bytes total, {omitted} bytes omitted; {note}] ...\n\n"
            )
        }
    };
    let probe_marker = make_marker(total);
    if max_bytes > probe_marker.len() + 32 {
        let mut reserve = 0usize;
        for _ in 0..3 {
            let body_budget = max_bytes.saturating_sub(probe_marker.len() + reserve);
            if body_budget < 24 {
                break;
            }
            let head_target = body_budget / 2;
            let tail_target = body_budget - head_target;

            let mut head_end = floor_char_boundary(text, head_target);
            if let Some(nl) = text[..head_end].rfind('\n') {
                if nl > head_end / 3 {
                    head_end = nl + 1;
                }
            }

            let raw_tail_start = total.saturating_sub(tail_target);
            let mut tail_start = ceil_char_boundary(text, raw_tail_start.max(head_end));
            if let Some(nl) = text[tail_start..].find('\n') {
                if tail_start + nl + 1 < total {
                    tail_start += nl + 1;
                }
            }

            let (head, tail) = balance_head_tail_fences(text, head_end, tail_start);
            let omitted = total.saturating_sub(head_end + total.saturating_sub(tail_start));
            let marker = make_marker(omitted);
            let candidate = if tail.is_empty() {
                format!("{head}{}", marker.trim_end_matches('\n'))
            } else {
                format!("{head}{marker}{tail}")
            };
            if candidate.len() <= max_bytes {
                return candidate;
            }
            reserve += candidate.len() - max_bytes + 4;
        }
    }

    let compact_marker = if note.is_empty() {
        format!("\n... [capped: {total}B] ...")
    } else {
        format!("\n... [capped: {total}B; {note}] ...")
    };
    if max_bytes > compact_marker.len() + 8 {
        let candidate = BudgetFrame {
            header: "",
            body: text,
            footer: &compact_marker,
        }
        .render(max_bytes, CutMode::Head);
        if candidate.len() <= max_bytes {
            return candidate;
        }
    }

    if !note.is_empty() {
        let short = format!("[capped: {total}B; {note}]");
        if short.len() <= max_bytes {
            return short;
        }
    }
    let minimal = format!("[capped: {total}B]");
    if minimal.len() <= max_bytes {
        return minimal;
    }
    fit_head_utf8_fence_safe(text, max_bytes)
}

/// Strictly truncates UTF-8 `text` keeping head and tail so the returned string is NEVER longer
/// than `max_bytes` (when `max_bytes > 0`).
pub(crate) fn truncate_head_tail_strict(text: &str, max_bytes: usize, note: &str) -> String {
    if max_bytes == 0 || text.len() <= max_bytes {
        return text.to_string();
    }
    fit_head_tail_with_note(text, max_bytes, note)
}

fn close_unclosed_fence_str(s: &str) -> std::borrow::Cow<'_, str> {
    if let Some((_, close)) = scan_unclosed_fence(s) {
        let trimmed = s.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            std::borrow::Cow::Owned(close)
        } else {
            std::borrow::Cow::Owned(format!("{trimmed}\n{close}"))
        }
    } else {
        std::borrow::Cow::Borrowed(s)
    }
}

fn close_unclosed_fence(s: String) -> String {
    match close_unclosed_fence_str(&s) {
        Cow::Borrowed(_) => s,
        Cow::Owned(closed) => closed,
    }
}

/// Strict final envelope guard for error messages, session envelopes, and lists:
/// enforces valid UTF-8, balanced Markdown fences, and `len() <= max_bytes` (when > 0)
/// without creating spill files for tiny envelopes. Caps at or below the conservative MTU also
/// stay within the JSON-escaped wire ceiling (see [`antigravity_wire_cap`]).
pub fn cap_strict_envelope(text: String, max_bytes: usize) -> String {
    let capped = cap_strict_envelope_raw(text, max_bytes);
    match antigravity_wire_cap(max_bytes) {
        Some(wire_cap) if json_escaped_len(&capped) > wire_cap => {
            trim_utf8_fence_safe_to_wire_budget(&capped, wire_cap)
        }
        _ => capped,
    }
}

fn cap_strict_envelope_raw(text: String, max_bytes: usize) -> String {
    let cleaned = strip_ansi(&text);
    if max_bytes == 0 {
        return close_unclosed_fence_str(&cleaned).into_owned();
    }
    if cleaned.len() <= max_bytes {
        let closed = close_unclosed_fence_str(&cleaned);
        if closed.len() <= max_bytes {
            return closed.into_owned();
        }
    }
    fit_head_utf8_fence_safe(&cleaned, max_bytes)
}
